use rattler_conda_types::{ParseStrictness, Version};
use toml_span::{
    DeserError, Error, ErrorKind, Value,
    de_helpers::{TableHelper, expected},
    value::ValueInner,
};

use crate::{LibCSystemRequirement, SystemRequirements, system_requirements::LibCFamilyAndVersion};

/// A [`Version`] parsed leniently, so `-` reads as `_`.
///
/// System requirements describe the host system and are only compared against
/// detected virtual packages, so they never end up in a package filename.
struct LenientVersion(Version);

impl<'de> toml_span::Deserialize<'de> for LenientVersion {
    fn deserialize(value: &mut Value<'de>) -> Result<Self, DeserError> {
        let span = value.span;
        let str = value.take_string("a string".into())?;
        Version::from_str(&str, ParseStrictness::Lenient)
            .map(Self)
            .map_err(|e| {
                Error {
                    kind: ErrorKind::Custom(e.to_string().into()),
                    span,
                    line_info: None,
                }
                .into()
            })
    }
}

impl<'de> toml_span::Deserialize<'de> for SystemRequirements {
    fn deserialize(value: &mut Value<'de>) -> Result<Self, DeserError> {
        let mut th = TableHelper::new(value)?;

        let macos = th
            .optional::<LenientVersion>("macos")
            .map(|version| version.0);
        let linux = th
            .optional::<LenientVersion>("linux")
            .map(|version| version.0);
        let cuda = th
            .optional::<LenientVersion>("cuda")
            .map(|version| version.0);
        let libc = th.optional("libc");
        let archspec = th.optional("archspec");

        th.finalize(None)?;

        Ok(Self {
            macos,
            linux,
            cuda,
            archspec,
            libc,
        })
    }
}

impl<'de> toml_span::Deserialize<'de> for LibCSystemRequirement {
    fn deserialize(value: &mut Value<'de>) -> Result<Self, DeserError> {
        match value.take() {
            ValueInner::String(str) => {
                let version =
                    Version::from_str(&str, ParseStrictness::Lenient).map_err(|e| Error {
                        kind: ErrorKind::Custom(e.to_string().into()),
                        span: value.span,
                        line_info: None,
                    })?;
                Ok(LibCSystemRequirement::GlibC(version))
            }
            ValueInner::Table(table) => {
                let mut th = TableHelper::from((table, value.span));

                let family = th.optional("family");
                let LenientVersion(version) = th.required("version")?;

                th.finalize(None)?;
                Ok(LibCSystemRequirement::OtherFamily(LibCFamilyAndVersion {
                    family,
                    version,
                }))
            }
            inner => Err(expected("a string or table", inner, value.span).into()),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::toml::FromTomlStr;
    use insta::assert_snapshot;
    use pixi_test_utils::format_parse_error;
    use rattler_virtual_packages::{Cuda, LibC, Linux, Osx, VirtualPackage};

    #[test]
    fn system_requirements_works() {
        let file_content = r#"
        linux = "5.11"
        cuda = "12.2"
        macos = "10.15"
        libc = { family = "glibc", version = "2.12" }
        "#;

        let system_requirements: SystemRequirements =
            SystemRequirements::from_toml_str(file_content).unwrap();

        let expected_requirements: Vec<VirtualPackage> = vec![
            VirtualPackage::Linux(Linux {
                version: Version::from_str("5.11", ParseStrictness::Strict).unwrap(),
            }),
            VirtualPackage::Cuda(Cuda {
                version: Version::from_str("12.2", ParseStrictness::Strict).unwrap(),
            }),
            VirtualPackage::Osx(Osx {
                version: Version::from_str("10.15", ParseStrictness::Strict).unwrap(),
            }),
            VirtualPackage::LibC(LibC {
                version: Version::from_str("2.12", ParseStrictness::Strict).unwrap(),
                family: "glibc".to_string(),
            }),
        ];

        assert_eq!(
            system_requirements.virtual_packages(),
            expected_requirements
        );
    }

    #[test]
    fn system_requirements_read_dashes_as_underscores() {
        let file_content = r#"
        linux = "5.4-1"
        cuda = "12.2-1"
        macos = "10.15-1"
        libc = { family = "glibc", version = "2.12-1" }
        "#;
        let system_requirements = SystemRequirements::from_toml_str(file_content).unwrap();
        let version = |v| Version::from_str(v, ParseStrictness::Strict).unwrap();
        assert_eq!(system_requirements.linux, Some(version("5.4_1")));
        assert_eq!(system_requirements.cuda, Some(version("12.2_1")));
        assert_eq!(system_requirements.macos, Some(version("10.15_1")));
        assert_eq!(
            system_requirements.libc,
            Some(LibCSystemRequirement::OtherFamily(LibCFamilyAndVersion {
                family: Some("glibc".to_string()),
                version: version("2.12_1"),
            }))
        );

        let system_requirements = SystemRequirements::from_toml_str(r#"libc = "2.17-1""#).unwrap();
        assert_eq!(
            system_requirements.libc,
            Some(LibCSystemRequirement::GlibC(version("2.17_1")))
        );
    }

    #[test]
    fn test_version_misspelled() {
        let input = r#"
        libc = { veion = "2.12" }
        "#;

        let result = SystemRequirements::from_toml_str(input).unwrap_err();
        assert_snapshot!(format_parse_error(input, result));
    }

    #[test]
    fn test_unknown_key() {
        let input = r#"
        lib = "2.12"
        "#;

        let result = SystemRequirements::from_toml_str(input).unwrap_err();
        assert_snapshot!(format_parse_error(input, result));
    }

    #[test]
    fn test_family_misspelled() {
        let input = r#"
        [libc]
        version = "2.12"
        fam = "glibc"
        "#;

        let result = SystemRequirements::from_toml_str(input).unwrap_err();
        assert_snapshot!(format_parse_error(input, result));
    }

    #[test]
    fn test_libc_misspelled() {
        let input = r#"
        [lic]
        version = "2.12"
        family = "glibc"
        "#;

        let result = SystemRequirements::from_toml_str(input).unwrap_err();
        assert_snapshot!(format_parse_error(input, result));
    }
}
