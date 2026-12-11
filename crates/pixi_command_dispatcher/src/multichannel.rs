//! Multichannels as the command dispatcher sees them.
//!
//! Environment specs keep their channels as a flat, ordered list of URLs so
//! that every consumer that does not care about multichannels (backend
//! discovery, installs, cache keys) keeps working unchanged. The grouping is
//! carried next to it as a list of [`MultiChannelUrls`], and only the solve
//! uses it to put the channels of one multichannel in a shared priority tier.

use rattler_conda_types::{Channel, ChannelOrMultiChannel, ChannelUrl, MultiChannel};
use rattler_repodata_gateway::{MultiSource, Source};
use serde::Serialize;

/// The channel urls of a named multichannel, in order of preference.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct MultiChannelUrls {
    /// The name of the multichannel.
    pub name: String,
    /// The urls of the channels of the multichannel, in order of preference.
    pub channels: Vec<ChannelUrl>,
}

impl From<&MultiChannel> for MultiChannelUrls {
    fn from(multi_channel: &MultiChannel) -> Self {
        Self {
            name: multi_channel.name.clone(),
            channels: multi_channel
                .channels
                .iter()
                .map(|channel| channel.base_url.clone())
                .collect(),
        }
    }
}

/// Splits resolved channels into the flat list of channel urls and the
/// multichannels among them.
pub fn split_channels<'a>(
    channels: impl IntoIterator<Item = &'a ChannelOrMultiChannel>,
) -> (Vec<ChannelUrl>, Vec<MultiChannelUrls>) {
    let mut urls = Vec::new();
    let mut multichannels = Vec::new();
    for channel in channels {
        urls.extend(channel.channels().iter().map(|c| c.base_url.clone()));
        if let ChannelOrMultiChannel::MultiChannel(multi_channel) = channel {
            multichannels.push(MultiChannelUrls::from(multi_channel));
        }
    }
    (urls, multichannels)
}

/// Converts `channels` into gateway sources, grouping the channels of every
/// multichannel into one [`MultiSource`] at the position of its first
/// channel.
///
/// The multichannels must come from resolved [`MultiChannel`]s, which rattler
/// already checked to be non-empty and free of duplicate channels.
pub fn gateway_sources(channels: &[ChannelUrl], multichannels: &[MultiChannelUrls]) -> Vec<Source> {
    let mut sources = Vec::with_capacity(channels.len());
    let mut emitted = Vec::new();
    for channel in channels {
        match multichannels
            .iter()
            .find(|multi_channel| multi_channel.channels.contains(channel))
        {
            None => sources.push(Source::Channel(Channel::from_url(channel.clone()))),
            Some(multi_channel) => {
                if emitted.contains(&multi_channel.name) {
                    continue;
                }
                emitted.push(multi_channel.name.clone());
                let members = multi_channel
                    .channels
                    .iter()
                    .cloned()
                    .map(|url| Source::Channel(Channel::from_url(url)))
                    .collect();
                sources.push(Source::Multi(
                    MultiSource::new(multi_channel.name.as_str(), members)
                        .expect("a resolved multichannel is non-empty and has no duplicates"),
                ));
            }
        }
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn url(s: &str) -> ChannelUrl {
        ChannelUrl::from(Url::parse(s).unwrap())
    }

    fn describe(sources: &[Source]) -> Vec<String> {
        sources
            .iter()
            .map(|source| match source {
                Source::Channel(channel) => channel.base_url.to_string(),
                Source::Multi(multi) => format!("multi:{}", multi.name()),
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn groups_multichannel_at_its_first_member() {
        let main = url("https://repo.anaconda.com/pkgs/main/");
        let r = url("https://repo.anaconda.com/pkgs/r/");
        let forge = url("https://conda.anaconda.org/conda-forge/");
        let multichannels = vec![MultiChannelUrls {
            name: "defaults".into(),
            channels: vec![main.clone(), r.clone()],
        }];
        // A member that is listed out of order still lands in its group,
        // which keeps the position of the group's first member.
        let sources = gateway_sources(&[forge.clone(), r, main], &multichannels);
        assert_eq!(
            describe(&sources),
            vec![forge.to_string(), "multi:defaults".to_string()]
        );
    }
}
