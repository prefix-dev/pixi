use itertools::Itertools;
use pixi_spec::ExcludeNewer;
use rattler_conda_types::{
    ChannelConfig, ChannelOrMultiChannel, ChannelUrl, MultiChannelError, MultiChannels,
    NamedChannelOrUrl, ParseChannelError,
};
use toml_edit::{Table, Value};

/// A channel with an optional priority.
/// If the priority is not specified, it is assumed to be 0.
/// The higher the priority, the more important the channel is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrioritizedChannel {
    pub channel: NamedChannelOrUrl,
    pub priority: Option<i32>,
    pub exclude_newer: Option<ExcludeNewer>,
}

impl PrioritizedChannel {
    /// The prioritized channels contain a priority, sort on this priority.
    /// Higher priority comes first. [-10, 1, 0 ,2] -> [2, 1, 0, -10]
    pub fn sort_channels_by_priority<'a, I>(
        channels: I,
    ) -> impl Iterator<Item = &'a NamedChannelOrUrl>
    where
        I: IntoIterator<Item = &'a crate::PrioritizedChannel>,
    {
        channels
            .into_iter()
            .sorted_by(|a, b| {
                let a = a.priority.unwrap_or(0);
                let b = b.priority.unwrap_or(0);
                b.cmp(&a)
            })
            .map(|prioritized_channel| &prioritized_channel.channel)
    }

    /// Returns this channel with the metadata that `requested` specifies,
    /// keeping the metadata that `requested` omits.
    pub(crate) fn merge_metadata(&self, requested: &PrioritizedChannel) -> PrioritizedChannel {
        PrioritizedChannel {
            channel: self.channel.clone(),
            priority: requested.priority.or(self.priority),
            exclude_newer: requested.exclude_newer.or(self.exclude_newer),
        }
    }
}

/// The identity of a channel when editing a `channels` list: URLs compare
/// without a trailing slash in their path, paths and names by equality.
// TODO: move this into rattler_conda_types as a normalization on
// `NamedChannelOrUrl`, whose `as_str` already ignores a trailing slash but
// whose `Eq`/`Hash` do not.
pub(crate) fn channel_identity(channel: &NamedChannelOrUrl) -> NamedChannelOrUrl {
    match channel {
        NamedChannelOrUrl::Url(url) => {
            let mut url = url.clone();
            let path = url.path().trim_end_matches('/').to_string();
            url.set_path(&path);
            NamedChannelOrUrl::Url(url)
        }
        _ => channel.clone(),
    }
}

impl From<NamedChannelOrUrl> for PrioritizedChannel {
    fn from(value: NamedChannelOrUrl) -> Self {
        Self {
            channel: value,
            priority: None,
            exclude_newer: None,
        }
    }
}

impl From<(NamedChannelOrUrl, Option<i32>)> for PrioritizedChannel {
    fn from((value, prio): (NamedChannelOrUrl, Option<i32>)) -> Self {
        Self {
            channel: value,
            priority: prio,
            exclude_newer: None,
        }
    }
}

impl From<PrioritizedChannel> for Value {
    fn from(channel: PrioritizedChannel) -> Self {
        match (channel.priority, channel.exclude_newer) {
            (Some(priority), exclude_newer) => {
                let mut table = Table::new().into_inline_table();
                table.insert("channel", channel.channel.to_string().into());
                table.insert("priority", i64::from(priority).into());
                if let Some(exclude_newer) = exclude_newer {
                    table.insert("exclude-newer", exclude_newer.to_string().into());
                }
                Value::InlineTable(table)
            }
            (None, Some(exclude_newer)) => {
                let mut table = Table::new().into_inline_table();
                table.insert("channel", channel.channel.to_string().into());
                table.insert("exclude-newer", exclude_newer.to_string().into());
                Value::InlineTable(table)
            }
            (None, None) => Value::String(toml_edit::Formatted::new(channel.channel.to_string())),
        }
    }
}

/// Flatten priority tiers for consumers that only need the ordered URLs.
pub fn channel_urls(channels: &[ChannelOrMultiChannel]) -> impl Iterator<Item = &ChannelUrl> {
    channels
        .iter()
        .flat_map(ChannelOrMultiChannel::channels)
        .map(|channel| &channel.base_url)
}

/// An error that can occur when resolving channels against multichannels.
#[derive(Debug, Clone, thiserror::Error, miette::Diagnostic)]
pub enum ResolveChannelsError {
    #[error(transparent)]
    MultiChannel(Box<MultiChannelError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Overlap(Box<ChannelOverlapError>),
}

/// A channel of a multichannel is also requested on its own or through
/// another multichannel, which would put it in two priority tiers.
#[derive(Debug, Clone, thiserror::Error, miette::Diagnostic)]
#[error(
    "'{channel}' is a channel of multichannel '{multichannel}' and is also requested {elsewhere}"
)]
#[diagnostic(help("a channel can only have one priority, so request it once"))]
pub struct ChannelOverlapError {
    channel: String,
    multichannel: String,
    elsewhere: String,
}

impl From<MultiChannelError> for ResolveChannelsError {
    fn from(err: MultiChannelError) -> Self {
        Self::MultiChannel(Box::new(err))
    }
}

impl From<ParseChannelError> for ResolveChannelsError {
    fn from(err: ParseChannelError) -> Self {
        Self::MultiChannel(Box::new(err.into()))
    }
}

/// Resolves `channels`, in order of preference, against `multichannels`: a
/// name that refers to a multichannel resolves to it, anything else to a
/// single channel.
///
/// A channel of a multichannel must not be requested a second time, on its
/// own or through another multichannel, because the channels of a
/// multichannel share one priority tier and a channel can only be in one.
pub fn resolve_channels(
    channels: impl IntoIterator<Item = NamedChannelOrUrl>,
    multichannels: &MultiChannels,
    channel_config: &ChannelConfig,
) -> Result<Vec<ChannelOrMultiChannel>, ResolveChannelsError> {
    resolve_channels_from(channels, &[multichannels], channel_config)
}

/// Look up each requested name in order. Resolve members in the defining
/// scope only: a config group must not shadow a workspace group's member.
pub fn resolve_channels_from(
    channels: impl IntoIterator<Item = NamedChannelOrUrl>,
    scopes: &[&MultiChannels],
    channel_config: &ChannelConfig,
) -> Result<Vec<ChannelOrMultiChannel>, ResolveChannelsError> {
    let resolved = channels
        .into_iter()
        .map(|channel| resolve_channel_from(channel, scopes, channel_config))
        .collect::<Result<Vec<_>, _>>()?;

    for (index, group) in resolved.iter().enumerate() {
        let Some(multichannel) = group.multi_channel_name() else {
            continue;
        };
        for member in group.channels() {
            let other = resolved.iter().enumerate().find(|(other_index, other)| {
                *other_index != index
                    && other
                        .channels()
                        .iter()
                        .any(|channel| channel.base_url == member.base_url)
            });
            if let Some((_, other)) = other {
                return Err(ResolveChannelsError::Overlap(Box::new(
                    ChannelOverlapError {
                        channel: member.base_url.to_string(),
                        multichannel: multichannel.to_string(),
                        elsewhere: match other.multi_channel_name() {
                            Some(name) => format!("through multichannel '{name}'"),
                            None => "on its own".to_string(),
                        },
                    },
                )));
            }
        }
    }
    Ok(resolved)
}

/// Resolves `channel` against `multichannels`: a name that refers to one of
/// them, possibly with a platform selector, resolves to that multichannel
/// and anything else to a single channel, exactly as without multichannels.
pub fn resolve_channel(
    channel: NamedChannelOrUrl,
    multichannels: &MultiChannels,
    channel_config: &ChannelConfig,
) -> Result<ChannelOrMultiChannel, MultiChannelError> {
    resolve_channel_from(channel, &[multichannels], channel_config)
}

fn resolve_channel_from(
    channel: NamedChannelOrUrl,
    scopes: &[&MultiChannels],
    channel_config: &ChannelConfig,
) -> Result<ChannelOrMultiChannel, MultiChannelError> {
    if let NamedChannelOrUrl::Name(name) = &channel {
        let base = name
            .strip_suffix(']')
            .and_then(|name| name.rfind('[').map(|start| &name[..start]))
            .unwrap_or(name);
        if let Some(multichannels) = scopes.iter().find(|scope| scope.contains(base)) {
            return channel.into_channel_or_multi_channel(multichannels, channel_config);
        }
    }
    Ok(ChannelOrMultiChannel::Channel(
        channel.into_channel(channel_config)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(channels: &[&str]) -> Result<Vec<Option<String>>, String> {
        let multichannels = MultiChannels::from_iter([
            ("grp".to_string(), vec![NamedChannelOrUrl::Name("a".into())]),
            (
                "other".to_string(),
                vec![
                    NamedChannelOrUrl::Name("b".into()),
                    NamedChannelOrUrl::Name("a".into()),
                ],
            ),
        ]);
        resolve_channels(
            channels
                .iter()
                .map(|channel| channel.parse::<NamedChannelOrUrl>().unwrap()),
            &multichannels,
            &ChannelConfig::default_with_root_dir("/".into()),
        )
        .map(|resolved| {
            resolved
                .iter()
                .map(|channel| channel.multi_channel_name().map(str::to_string))
                .collect()
        })
        .map_err(|err| err.to_string())
    }

    #[test]
    fn test_resolve_channels() {
        assert_eq!(
            resolve(&["grp", "b"]).unwrap(),
            vec![Some("grp".to_string()), None]
        );
        // A selector on a channel that is not a multichannel stays part of
        // the channel, as without multichannels.
        assert_eq!(resolve(&["../a[osx-64]"]).unwrap(), vec![None]);
    }

    /// A channel can only be in one priority tier.
    #[test]
    fn test_resolve_channels_rejects_overlap() {
        insta::assert_snapshot!(
            resolve(&["a", "grp"]).unwrap_err(),
            @"'https://conda.anaconda.org/a/' is a channel of multichannel 'grp' and is also requested on its own"
        );
        insta::assert_snapshot!(
            resolve(&["grp", "other"]).unwrap_err(),
            @"'https://conda.anaconda.org/a/' is a channel of multichannel 'grp' and is also requested through multichannel 'other'"
        );
    }
}
