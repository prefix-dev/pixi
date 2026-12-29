//! Keep the URL shorthand for plain channels and read older URL-only sidecars.

use rattler_conda_types::{Channel, ChannelOrMultiChannel, ChannelUrl, MultiChannel};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Tier {
    Single(ChannelUrl),
    Detailed(Channel),
    Group {
        name: String,
        channels: Vec<Channel>,
    },
}

pub fn serialize<S: Serializer>(
    channels: &[ChannelOrMultiChannel],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(channels.iter().map(|tier| match tier {
        ChannelOrMultiChannel::Channel(channel)
            if channel.platforms.is_none() && channel.name.is_none() =>
        {
            Tier::Single(channel.base_url.clone())
        }
        ChannelOrMultiChannel::Channel(channel) => Tier::Detailed(channel.clone()),
        ChannelOrMultiChannel::MultiChannel(group) => Tier::Group {
            name: group.name.clone(),
            channels: group.channels.clone(),
        },
    }))
}

pub fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ChannelOrMultiChannel>, D::Error> {
    Ok(Vec::<Tier>::deserialize(deserializer)?
        .into_iter()
        .map(|tier| match tier {
            Tier::Single(base_url) => Channel {
                base_url,
                name: None,
                platforms: None,
            }
            .into(),
            Tier::Detailed(channel) => channel.into(),
            Tier::Group { name, channels } => MultiChannel { name, channels }.into(),
        })
        .collect())
}
