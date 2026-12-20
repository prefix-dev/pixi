use pixi_toml::DeserializeAs;
use rattler_conda_types::{ParseStrictness, ParseVersionError, Version, VersionWithSource};
use toml_span::{DeserError, Error, ErrorKind, Value};

/// Deserializes a [`Version`] or [`VersionWithSource`] leniently, so a `-`
/// reads as `_`, as conda does. A [`VersionWithSource`] stores the `_` form,
/// so a version parsed this way never puts a `-` into a package filename.
///
/// Use it with [`pixi_toml::TomlWith`] for versions users write in a
/// manifest.
pub(crate) struct TomlLenientVersion;

fn parse<T>(
    value: &mut Value<'_>,
    from_str: fn(&str, ParseStrictness) -> Result<T, ParseVersionError>,
) -> Result<T, DeserError> {
    let span = value.span;
    let str = value.take_string("a string".into())?;
    from_str(&str, ParseStrictness::Lenient).map_err(|e| {
        Error {
            kind: ErrorKind::Custom(e.to_string().into()),
            span,
            line_info: None,
        }
        .into()
    })
}

impl<'de> DeserializeAs<'de, Version> for TomlLenientVersion {
    fn deserialize_as(value: &mut Value<'de>) -> Result<Version, DeserError> {
        parse(value, Version::from_str)
    }
}

impl<'de> DeserializeAs<'de, VersionWithSource> for TomlLenientVersion {
    fn deserialize_as(value: &mut Value<'de>) -> Result<VersionWithSource, DeserError> {
        parse(value, VersionWithSource::from_str)
    }
}
