use rattler_conda_types::ParseStrictness;
use std::{collections::HashSet, str::FromStr};

use indexmap::IndexSet;
use itertools::Itertools;

use pixi_toml::TomlEnum;
use rattler_conda_types::{
    GenericVirtualPackage, PackageName, Subdir, Version, package::BuildString,
    virtual_package_detector::VirtualPackageName,
};
use serde::{Serialize, ser::SerializeMap};
use toml_span::{
    DeserError, Deserialize, Error, ErrorKind, Span, Spanned, Value,
    de_helpers::{TableHelper, expected},
    value::ValueInner,
};

use crate::{
    PixiPlatform, PixiPlatformName,
    platform::{
        is_default_build_string, manifest_record, solver_record, subdir_default_virtual_packages,
    },
    system_requirements::{SystemRequirements, virtual_packages_for_subdir},
};

/// This type is used to represent the platform in the manifest file. The
/// [`Subdir`] type from rattler contains more platforms than we actually
/// support like `noarch`. And this type allows us to alias some common
/// misspellings.
#[derive(
    Debug, Clone, Copy, Eq, PartialEq, strum::EnumString, strum::Display, strum::VariantNames,
)]
#[strum(serialize_all = "kebab-case")]
pub enum TomlPlatform {
    #[strum(serialize = "linux-32")]
    Linux32,
    #[strum(serialize = "linux-64")]
    Linux64,

    LinuxAarch64,
    LinuxArmv6l,
    LinuxArmv7l,
    LinuxPpc64le,
    LinuxPpc64,

    #[strum(serialize = "linux-s390x")]
    LinuxS390X,

    LinuxRiscv32,
    LinuxRiscv64,

    #[strum(serialize = "osx-64")]
    Osx64,
    OsxArm64,

    #[strum(serialize = "win-32")]
    Win32,
    #[strum(serialize = "win-64")]
    Win64,
    WinArm64,

    EmscriptenWasm32,
    WasiWasm32,

    ZosZ,
}

impl From<TomlPlatform> for Subdir {
    fn from(value: TomlPlatform) -> Self {
        match value {
            TomlPlatform::Linux32 => Subdir::Linux32,
            TomlPlatform::Linux64 => Subdir::Linux64,
            TomlPlatform::LinuxAarch64 => Subdir::LinuxAarch64,
            TomlPlatform::LinuxArmv6l => Subdir::LinuxArmV6l,
            TomlPlatform::LinuxArmv7l => Subdir::LinuxArmV7l,
            TomlPlatform::LinuxPpc64le => Subdir::LinuxPpc64le,
            TomlPlatform::LinuxPpc64 => Subdir::LinuxPpc64,
            TomlPlatform::LinuxS390X => Subdir::LinuxS390X,
            TomlPlatform::LinuxRiscv32 => Subdir::LinuxRiscv32,
            TomlPlatform::LinuxRiscv64 => Subdir::LinuxRiscv64,
            TomlPlatform::Osx64 => Subdir::Osx64,
            TomlPlatform::OsxArm64 => Subdir::OsxArm64,
            TomlPlatform::Win32 => Subdir::Win32,
            TomlPlatform::Win64 => Subdir::Win64,
            TomlPlatform::WinArm64 => Subdir::WinArm64,
            TomlPlatform::EmscriptenWasm32 => Subdir::EmscriptenWasm32,
            TomlPlatform::WasiWasm32 => Subdir::WasiWasm32,
            TomlPlatform::ZosZ => Subdir::ZosZ,
        }
    }
}

impl<'de> Deserialize<'de> for TomlPlatform {
    fn deserialize(value: &mut Value<'de>) -> Result<Self, DeserError> {
        TomlEnum::deserialize(value).map(TomlEnum::into_inner)
    }
}

impl<'de> pixi_toml::DeserializeAs<'de, Subdir> for TomlPlatform {
    fn deserialize_as(value: &mut Value<'de>) -> Result<Subdir, DeserError> {
        TomlPlatform::deserialize(value).map(Subdir::from)
    }
}

/// How a friendly virtual-package key's value is mapped onto a
/// [`GenericVirtualPackage`].
#[derive(Debug, Clone, Copy)]
enum VirtualPackageValueKind {
    /// The value is a version string with an optional build string and lands
    /// in the corresponding `GenericVirtualPackage` fields.
    Version,
    /// The value is a microarchitecture string, optionally prefixed by
    /// `version=`. The microarchitecture lands in `build_string`; plain names
    /// default to version `0`.
    Microarch,
    /// The package is presence-only: `version` is always `0` and
    /// `build_string` is left empty. This is the shape of `__amdgpu`.
    Presence,
}

/// A friendly manifest shortcut for a virtual package.
struct FriendlyVirtualPackage {
    /// Canonical key. This is the form pixi writes back when serializing.
    key: &'static str,
    /// Alternative input keys accepted as synonyms for [`Self::key`].
    aliases: &'static [&'static str],
    /// The conda virtual-package name the key maps to (e.g. `__osx`).
    conda_name: &'static str,
    kind: VirtualPackageValueKind,
}

/// Friendly TOML keys accepted inside an inline platform entry. Order is
/// load-bearing: the auto-derived platform name concatenates these keys in
/// this exact sequence so two manifests that declare the same packages in
/// different key order share a name.
const FRIENDLY_VIRTUAL_PACKAGES: &[FriendlyVirtualPackage] = &[
    FriendlyVirtualPackage {
        key: "cuda",
        aliases: &[],
        conda_name: "__cuda",
        kind: VirtualPackageValueKind::Version,
    },
    FriendlyVirtualPackage {
        key: "amdgpu",
        aliases: &[],
        conda_name: "__amdgpu",
        kind: VirtualPackageValueKind::Presence,
    },
    FriendlyVirtualPackage {
        key: "archspec",
        aliases: &[],
        conda_name: "__archspec",
        kind: VirtualPackageValueKind::Microarch,
    },
    FriendlyVirtualPackage {
        key: "glibc",
        aliases: &[],
        conda_name: "__glibc",
        kind: VirtualPackageValueKind::Version,
    },
    FriendlyVirtualPackage {
        key: "linux",
        aliases: &[],
        conda_name: "__linux",
        kind: VirtualPackageValueKind::Version,
    },
    FriendlyVirtualPackage {
        key: "macos",
        aliases: &["osx"],
        conda_name: "__osx",
        kind: VirtualPackageValueKind::Version,
    },
    FriendlyVirtualPackage {
        key: "windows",
        aliases: &[],
        conda_name: "__win",
        kind: VirtualPackageValueKind::Version,
    },
];

/// TOML representation of a workspace platform entry.
///
/// Supports two serializations:
///
/// ```toml
/// # Bare-string form (backwards-compatible): name == subdir, no virtual packages.
/// platforms = ["linux-64"]
///
/// # Inline-table form: a conda subdir plus declared virtual packages.
/// platforms = [
///   { subdir = "linux-64", cuda = "12.0", glibc = "2.28" },
///   { name = "gpu", subdir = "linux-64", cuda = { driver = "12.0", arch = "8.6" } },
///   { name = "jetson", subdir = "linux-aarch64", cuda = "12.8", archspec = "armv8.2a" },
///   { name = "rocm", subdir = "linux-64", amdgpu = "gfx90a" },
/// ]
/// ```
///
/// In the inline-table form:
///
/// * `subdir` carries the conda subdir. It can be omitted when `name` is
///   itself a valid conda subdir.
///   `platform` is a deprecated alias; the two keys cannot be used together.
/// * `name` is the workspace-scoped label features and the lockfile reference
///   the entry by. It's optional; when omitted, it's auto-derived from
///   `subdir` and the declared virtual packages so the entry still has a
///   stable identifier.
/// * Each remaining key is a virtual-package shortcut: `cuda`, `amdgpu`,
///   `archspec`, `glibc`, `linux`, `macos` (alias `osx`), `windows`. Their
///   values are conda version strings (or, for `archspec`, a microarchitecture
///   string). `cuda` also accepts a `{ driver, arch }` table that declares
///   `__cuda` plus the coupled `__cuda_arch` (GPU compute capability); `arch`
///   requires `driver`. `amdgpu` is either `true`, declaring the
///   presence-only `__amdgpu`, or an AMDGPU target name like `"gfx90a"` that
///   declares `__amdgpu` plus the coupled `__amdgpu_arch` (AMDGPU ISA version).
/// * Other keys must start with `__` and declare raw virtual packages with
///   `"version"` or `"version=build_string"` values.
pub struct TomlPixiPlatform {
    pub platform: PixiPlatform,
    pub deprecated_platform_key: Option<Span>,
}

impl TomlPixiPlatform {
    pub fn into_inner(self) -> PixiPlatform {
        self.platform
    }
}

impl From<PixiPlatform> for TomlPixiPlatform {
    fn from(platform: PixiPlatform) -> Self {
        Self {
            platform,
            deprecated_platform_key: None,
        }
    }
}

impl<'de> Deserialize<'de> for TomlPixiPlatform {
    fn deserialize(value: &mut Value<'de>) -> Result<Self, DeserError> {
        match value.take() {
            ValueInner::String(s) => {
                let subdir = Subdir::from_str(&s).map_err(|e| Error {
                    kind: ErrorKind::Custom(e.to_string().into()),
                    span: value.span,
                    line_info: None,
                })?;
                Ok(PixiPlatform::from_subdir(subdir).into())
            }
            inner @ ValueInner::Table(_) => {
                let table_span = value.span;
                let mut th = TableHelper::new(&mut Value::with_span(inner, table_span))?;

                let name_value: Option<Spanned<String>> = th.optional("name");
                let subdir_key = th.table.get_key_value("subdir").map(|(key, _)| key.span);
                let deprecated_platform_key =
                    th.table.get_key_value("platform").map(|(key, _)| key.span);
                if let (Some(first), Some(span)) = (subdir_key, deprecated_platform_key) {
                    return Err(Error {
                        kind: ErrorKind::DuplicateKey {
                            key: "subdir".to_string(),
                            first,
                        },
                        span,
                        line_info: None,
                    }
                    .into());
                }
                let subdir_value: Option<Spanned<String>> = if subdir_key.is_some() {
                    th.optional("subdir")
                } else {
                    th.optional("platform")
                };

                let mut declared: Vec<GenericVirtualPackage> = Vec::new();
                // `cuda` and `amdgpu` are the friendly keys with non-version
                // forms, so they are parsed before the generic scalar-only
                // loop (which then skips them -- the keys have already been
                // consumed).
                declared.extend(take_cuda_entry(&mut th)?);
                declared.extend(take_amdgpu_entry(&mut th)?);
                for entry in FRIENDLY_VIRTUAL_PACKAGES {
                    if let Some(raw) = take_friendly_value(&mut th, entry)? {
                        declared.push(build_friendly_virtual_package(
                            entry.conda_name,
                            entry.kind,
                            &raw,
                        )?);
                    }
                }

                let custom_keys: Vec<String> = th
                    .table
                    .keys()
                    .filter(|key| key.name.starts_with("__"))
                    .map(|key| key.name.as_ref().to_owned())
                    .collect();
                for key_name in custom_keys {
                    let (key, mut entry_value) = th
                        .table
                        .remove_entry(key_name.as_str())
                        .expect("just enumerated");
                    let gvp = parse_custom_virtual_package(
                        key.name.as_ref(),
                        key.span,
                        &mut entry_value,
                    )?;
                    if declared.iter().any(|declared| declared.name == gvp.name) {
                        return Err(Error {
                            kind: ErrorKind::Custom(
                                format!(
                                    "'{}' is declared more than once",
                                    gvp.name.as_normalized(),
                                )
                                .into(),
                            ),
                            span: key.span,
                            line_info: None,
                        }
                        .into());
                    }
                    declared.push(gvp);
                }

                th.finalize(None)?;

                let subdir =
                    resolve_subdir(subdir_value.as_ref(), name_value.as_ref(), table_span)?;

                let name = match name_value {
                    Some(n) => parse_pixi_platform_name(&n)?,
                    None => synthesize_name(subdir, &declared, table_span)?,
                };

                let platform =
                    PixiPlatform::new_with_defaults(name, subdir, declared).map_err(|e| {
                        // The subdir-platform error has an actionable fix
                        // (drop the VPs or rename); the coupling error speaks
                        // for itself, so don't bolt the rename hint onto it.
                        let message = match e {
                            crate::platform::PixiPlatformError::IsSubdirPlatform => format!(
                                "platform entry rejected: {e}; either drop the virtual packages or give the entry a `name` distinct from its subdir",
                            ),
                            other => other.to_string(),
                        };
                        Error {
                            kind: ErrorKind::Custom(message.into()),
                            span: table_span,
                            line_info: None,
                        }
                    })?;
                Ok(TomlPixiPlatform {
                    platform,
                    deprecated_platform_key,
                })
            }
            other => Err(expected("a string or table", other, value.span).into()),
        }
    }
}

impl<'de> pixi_toml::DeserializeAs<'de, PixiPlatform> for TomlPixiPlatform {
    fn deserialize_as(value: &mut Value<'de>) -> Result<PixiPlatform, DeserError> {
        TomlPixiPlatform::deserialize(value).map(TomlPixiPlatform::into_inner)
    }
}

impl Serialize for TomlPixiPlatform {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let platform = &self.platform;
        let name = platform.name().as_str();
        let subdir_str = platform.subdir().to_string();
        let declared = platform.manifest_virtual_package_records();

        let entries = platform_inline_entries(
            &declared,
            Some(&subdir_default_virtual_packages(platform.subdir())),
        );
        // Subdir platforms (`name == subdir`) carry the subdir defaults, but
        // the defaults are filtered out by `platform_inline_entries` so
        // `entries` ends up empty -- the bare-string shape covers them exactly.
        // Falls through to the inline-table shape as soon as there is a
        // non-default virtual package or a custom name.
        if name == subdir_str && entries.is_empty() {
            return serializer.serialize_str(name);
        }

        let emit_name = !platform.has_name_derived_from(&declared);

        let count = 1 + usize::from(emit_name) + entries.len();
        let mut map = serializer.serialize_map(Some(count))?;
        if emit_name {
            map.serialize_entry("name", name)?;
        }
        map.serialize_entry("subdir", &subdir_str)?;
        for entry in &entries {
            match entry {
                InlinePlatformEntry::Scalar { key, value, .. } => {
                    map.serialize_entry(key, value)?;
                }
                InlinePlatformEntry::CudaTable { driver, arch } => {
                    map.serialize_entry(
                        "cuda",
                        &CudaTableRepr {
                            driver: driver.as_str(),
                            arch: arch.as_str(),
                        },
                    )?;
                }
                InlinePlatformEntry::AmdGpu { target_name: None } => {
                    map.serialize_entry("amdgpu", &true)?;
                }
                InlinePlatformEntry::AmdGpu {
                    target_name: Some(target_name),
                } => {
                    map.serialize_entry("amdgpu", target_name)?;
                }
            }
        }
        map.end()
    }
}

/// Take a friendly virtual-package value from the table, accepting either the
/// canonical key or any of its aliases. Errors if more than one spelling of
/// the same package is present.
fn take_friendly_value<'de>(
    th: &mut TableHelper<'de>,
    entry: &FriendlyVirtualPackage,
) -> Result<Option<Spanned<String>>, Error> {
    let mut found: Option<Spanned<String>> = None;
    for key in std::iter::once(entry.key).chain(entry.aliases.iter().copied()) {
        let Some(raw) = th.optional::<Spanned<String>>(key) else {
            continue;
        };
        if found.is_some() {
            return Err(Error {
                kind: ErrorKind::Custom(
                    format!("'{key}' is an alias for '{}'; set only one", entry.key).into(),
                ),
                span: raw.span,
                line_info: None,
            });
        }
        found = Some(raw);
    }
    Ok(found)
}

fn build_friendly_virtual_package(
    conda_name: &str,
    kind: VirtualPackageValueKind,
    raw: &Spanned<String>,
) -> Result<GenericVirtualPackage, Error> {
    let package_name =
        PackageName::try_from(conda_name).expect("static virtual-package name is valid");
    match kind {
        VirtualPackageValueKind::Version => {
            crate::platform::parse_versioned_virtual_package(package_name, &raw.value).map_err(
                |message| Error {
                    kind: ErrorKind::Custom(message.into()),
                    span: raw.span,
                    line_info: None,
                },
            )
        }
        VirtualPackageValueKind::Microarch => {
            let (version, microarch) =
                match raw.value.split_once('=') {
                    Some((version, microarch)) => {
                        let version = Version::from_str(version, ParseStrictness::Lenient)
                            .map_err(|e| Error {
                                kind: ErrorKind::Custom(
                                    format!(
                                        "'{}' is not a valid version and build string: {e}",
                                        raw.value
                                    )
                                    .into(),
                                ),
                                span: raw.span,
                                line_info: None,
                            })?;
                        (version, microarch)
                    }
                    None => (Version::major(0), raw.value.as_str()),
                };
            if microarch.is_empty() {
                return Err(Error {
                    kind: ErrorKind::Custom(
                        "'archspec' requires a non-empty microarchitecture string".into(),
                    ),
                    span: raw.span,
                    line_info: None,
                });
            }
            let build_string =
                crate::platform::parse_archspec_build_string(microarch).map_err(|message| {
                    Error {
                        kind: ErrorKind::Custom(message.into()),
                        span: raw.span,
                        line_info: None,
                    }
                })?;
            Ok(GenericVirtualPackage {
                name: package_name,
                version,
                build_string,
            })
        }
        VirtualPackageValueKind::Presence => {
            crate::platform::validate_virtual_package(&package_name, &raw.value, "").map_err(
                |message| Error {
                    kind: ErrorKind::Custom(message.into()),
                    span: raw.span,
                    line_info: None,
                },
            )?;
            Ok(GenericVirtualPackage {
                name: package_name,
                version: Version::major(0),
                build_string: BuildString::new_unchecked("0"),
            })
        }
    }
}

/// Parse the optional `cuda` key. Either a bare version string
/// (`cuda = "12.0"` -> `__cuda`) or
/// a `{ driver, arch }` table (`driver` -> `__cuda`, optional `arch` ->
/// `__cuda_arch`). Returns the CUDA virtual packages in canonical order
/// (driver before arch).
///
/// Enforces the CEP coupling at parse time: `arch` without `driver` is
/// rejected, as is an empty `cuda = {}` table. Unknown inner keys (e.g. a
/// `drivers` typo) are rejected by the nested `finalize`.
fn take_cuda_entry<'de>(
    th: &mut TableHelper<'de>,
) -> Result<Vec<GenericVirtualPackage>, DeserError> {
    let Some((_key, mut value)) = th.table.remove_entry("cuda") else {
        return Ok(Vec::new());
    };
    let span = value.span;
    match value.take() {
        ValueInner::String(s) => {
            let driver = Spanned {
                value: s.into_owned(),
                span,
            };
            Ok(vec![build_friendly_virtual_package(
                "__cuda",
                VirtualPackageValueKind::Version,
                &driver,
            )?])
        }
        inner @ ValueInner::Table(_) => {
            let mut inner_value = Value::with_span(inner, span);
            let mut inner_th = TableHelper::new(&mut inner_value)?;
            let driver: Option<Spanned<String>> = inner_th.optional("driver");
            let arch: Option<Spanned<String>> = inner_th.optional("arch");
            inner_th.finalize(None)?;
            match (driver, arch) {
                (Some(driver), arch) => {
                    let mut out = vec![build_friendly_virtual_package(
                        "__cuda",
                        VirtualPackageValueKind::Version,
                        &driver,
                    )?];
                    if let Some(arch) = arch {
                        out.push(build_friendly_virtual_package(
                            "__cuda_arch",
                            VirtualPackageValueKind::Version,
                            &arch,
                        )?);
                    }
                    Ok(out)
                }
                (None, Some(arch)) => Err(Error {
                    kind: ErrorKind::Custom(
                        "`cuda.arch` requires `cuda.driver`: `__cuda_arch` is only valid alongside `__cuda`".into(),
                    ),
                    span: arch.span,
                    line_info: None,
                }
                .into()),
                (None, None) => Err(Error {
                    kind: ErrorKind::Custom(
                        "`cuda` table must set `driver` (and optionally `arch`)".into(),
                    ),
                    span,
                    line_info: None,
                }
                .into()),
            }
        }
        other => Err(expected("a version string or a table", other, span).into()),
    }
}

/// Parse the optional `amdgpu` key. Either `amdgpu = true` (-> the
/// presence-only `__amdgpu`) or an AMDGPU target name like
/// `amdgpu = "gfx90a"` (-> `__amdgpu` plus `__amdgpu_arch`, the ISA version
/// the target name stands for). Returns the AMD GPU virtual packages in
/// canonical order (presence before arch).
///
/// `__amdgpu` carries no information beyond presence, so a target name implies
/// it. `amdgpu = false` declares nothing and is rejected.
fn take_amdgpu_entry<'de>(
    th: &mut TableHelper<'de>,
) -> Result<Vec<GenericVirtualPackage>, DeserError> {
    let Some((_key, mut value)) = th.table.remove_entry("amdgpu") else {
        return Ok(Vec::new());
    };
    let span = value.span;
    let presence = GenericVirtualPackage {
        name: PackageName::try_from("__amdgpu").expect("static virtual-package name is valid"),
        version: Version::major(0),
        build_string: BuildString::new_unchecked("0"),
    };
    match value.take() {
        ValueInner::Boolean(true) => Ok(vec![presence]),
        ValueInner::Boolean(false) => Err(Error {
            kind: ErrorKind::Custom(
                "`amdgpu = false` declares nothing; remove the key to declare a platform without an AMD GPU".into(),
            ),
            span,
            line_info: None,
        }
        .into()),
        ValueInner::String(target_name) => {
            let version =
                crate::platform::amdgpu_arch_from_target_name(&target_name).map_err(|message| {
                    Error {
                        kind: ErrorKind::Custom(message.into()),
                        span,
                        line_info: None,
                    }
                })?;
            Ok(vec![
                presence,
                GenericVirtualPackage {
                    name: PackageName::try_from("__amdgpu_arch")
                        .expect("static virtual-package name is valid"),
                    version,
                    build_string: BuildString::new_unchecked("0"),
                },
            ])
        }
        other => Err(expected("`true` or an AMDGPU target name like \"gfx90a\"", other, span).into()),
    }
}

fn parse_custom_virtual_package(
    key: &str,
    key_span: Span,
    value: &mut Value<'_>,
) -> Result<GenericVirtualPackage, Error> {
    let name = VirtualPackageName::try_from(key)
        .map_err(|error| Error {
            kind: ErrorKind::Custom(
                format!("'{key}' is not a valid virtual-package key: {error}").into(),
            ),
            span: key_span,
            line_info: None,
        })?
        .into_package_name();
    let value_span = value.span;
    let s = match value.take() {
        ValueInner::String(s) => s,
        other => {
            return Err(Error {
                kind: ErrorKind::Wanted {
                    expected: "a string",
                    found: other.type_str(),
                },
                span: value_span,
                line_info: None,
            });
        }
    };
    crate::platform::parse_versioned_virtual_package(name, &s).map_err(|message| Error {
        kind: ErrorKind::Custom(message.into()),
        span: value_span,
        line_info: None,
    })
}

fn resolve_subdir(
    subdir_value: Option<&Spanned<String>>,
    name_value: Option<&Spanned<String>>,
    table_span: Span,
) -> Result<Subdir, DeserError> {
    if let Some(p) = subdir_value {
        return Subdir::from_str(&p.value).map_err(|e| {
            Error {
                kind: ErrorKind::Custom(e.to_string().into()),
                span: p.span,
                line_info: None,
            }
            .into()
        });
    }
    if let Some(n) = name_value {
        return Subdir::from_str(&n.value).map_err(|_| {
            Error {
                kind: ErrorKind::Custom(
                    format!(
                        "'{}' is not a conda subdir; set 'subdir' explicitly when using a custom name",
                        n.value,
                    )
                    .into(),
                ),
                span: n.span,
                line_info: None,
            }
            .into()
        });
    }
    Err(Error {
        kind: ErrorKind::Custom(
            "a platform entry must set at least one of 'name' or 'subdir'".into(),
        ),
        span: table_span,
        line_info: None,
    }
    .into())
}

fn parse_pixi_platform_name(name: &Spanned<String>) -> Result<PixiPlatformName, DeserError> {
    PixiPlatformName::try_from(name.value.as_str()).map_err(|_| {
        Error {
            kind: ErrorKind::Custom(
                format!(
                    "'{}' is not a valid platform name (allowed: alphanumeric, '-')",
                    name.value,
                )
                .into(),
            ),
            span: name.span,
            line_info: None,
        }
        .into()
    })
}

fn synthesize_name(
    subdir: Subdir,
    declared: &[GenericVirtualPackage],
    span: Span,
) -> Result<PixiPlatformName, DeserError> {
    let raw = synthesize_name_string(subdir, declared);
    PixiPlatformName::try_from(raw.as_str()).map_err(|e| {
        Error {
            kind: ErrorKind::Custom(
                format!(
                    "auto-derived platform name '{raw}' is not valid ({e}); set 'name' explicitly",
                )
                .into(),
            ),
            span,
            line_info: None,
        }
        .into()
    })
}

/// One entry in [`inline_virtual_package_specs`]'s return value.
///
/// Pairs rendered `key=value` text with the underlying virtual packages for
/// identity and satisfaction checks.
#[derive(Debug, Clone)]
pub struct InlineVirtualPackage {
    /// The conda virtual package(s) the entry represents. Usually one, but the
    /// grouped `cuda = { driver, arch }` and `amdgpu = "gfx.."` entries carry
    /// both the device and its architecture package so callers can
    /// satisfaction-check each.
    pub packages: Vec<GenericVirtualPackage>,
    /// Friendly keys are preferred; raw packages retain their canonical `__name`
    /// keys. Coupled CUDA packages use `cuda = { driver, arch }`, and coupled
    /// AMD GPU packages use `amdgpu = "gfx.."`.
    pub rendered: String,
}

/// Render a platform's declared virtual packages as the inline `key=value`
/// strings used in `pixi.toml` and `pixi workspace platform add`, paired
/// with the underlying conda VP so callers can run match logic against
/// them.
///
/// Built-in entries use friendly keys in canonical order. Raw entries sort
/// alphabetically and retain their canonical `__name` keys.
/// Subdir defaults are filtered out, so only customised entries appear.
pub fn inline_virtual_package_specs(
    declared: &[GenericVirtualPackage],
    baseline: Option<&[GenericVirtualPackage]>,
) -> Vec<InlineVirtualPackage> {
    let by_name: std::collections::HashMap<&str, &GenericVirtualPackage> = declared
        .iter()
        .map(|gvp| (gvp.name.as_normalized(), gvp))
        .collect();
    let lookup =
        |conda_name: &str| (*by_name.get(conda_name).expect("entry came from `declared`")).clone();
    // Detected records render in manifest spelling, like their names; the
    // returned packages keep the records as given.
    let spelled: Vec<_> = declared.iter().map(manifest_record).collect();
    platform_inline_entries(&spelled, baseline)
        .into_iter()
        .map(|entry| match entry {
            InlinePlatformEntry::Scalar {
                key,
                value,
                conda_name,
            } => InlineVirtualPackage {
                packages: vec![lookup(&conda_name)],
                rendered: render_key_value(&key, &value),
            },
            InlinePlatformEntry::CudaTable { driver, arch } => InlineVirtualPackage {
                packages: vec![lookup("__cuda"), lookup("__cuda_arch")],
                rendered: render_cuda_table(&driver, &arch),
            },
            InlinePlatformEntry::AmdGpu { target_name: None } => InlineVirtualPackage {
                packages: vec![lookup("__amdgpu")],
                rendered: "amdgpu".to_string(),
            },
            InlinePlatformEntry::AmdGpu {
                target_name: Some(target_name),
            } => InlineVirtualPackage {
                packages: vec![lookup("__amdgpu"), lookup("__amdgpu_arch")],
                rendered: render_key_value("amdgpu", &target_name),
            },
        })
        .collect()
}

/// Render the grouped CUDA inline table verbatim as it appears in `pixi.toml`,
/// so the `list`/`info` display matches the on-disk shape exactly.
fn render_cuda_table(driver: &str, arch: &str) -> String {
    format!("cuda = {{ driver = \"{driver}\", arch = \"{arch}\" }}")
}

/// Render a classified key/value pair, omitting the value when it is `"0"`.
fn render_key_value(key: &str, value: &str) -> String {
    if value == "0" {
        key.to_string()
    } else {
        format!("{key}={value}")
    }
}

/// Build the canonical auto-derived name for `(subdir, declared)`.
///
/// The form is `<subdir>[-<key>-<value>...]`, with built-in keys emitted in
/// the order they appear in [`FRIENDLY_VIRTUAL_PACKAGES`] and all other keys
/// appended alphabetically. Values are sanitized so the result still passes
/// [`PixiPlatformName::try_from`] (non-alphanumeric characters collapse to a
/// single `-` and leading/trailing dashes are stripped).
pub(crate) fn synthesize_name_string(subdir: Subdir, declared: &[GenericVirtualPackage]) -> String {
    // Detector spelling names the same platform as manifest spelling.
    let declared: Vec<_> = declared.iter().map(manifest_record).collect();
    let (friendly, raw) =
        classify_virtual_packages(&declared, Some(&subdir_default_virtual_packages(subdir)));
    let mut parts: Vec<String> = vec![subdir.as_str().to_string()];
    for (key, value) in friendly {
        parts.push(format!("{key}-{}", sanitize_name_segment(&value)));
    }
    for (key, value) in raw {
        let stripped = key.trim_start_matches('_');
        let key_seg = sanitize_name_segment(stripped);
        let val_seg = sanitize_name_segment(&value);
        parts.push(format!("{key_seg}-{val_seg}"));
    }
    parts.join("-")
}

fn sanitize_name_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_was_dash = false;
        } else if !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    while out.starts_with('-') {
        out.remove(0);
    }
    out
}

/// `(friendly_key, value)` pair: the friendly key is one of
/// [`FRIENDLY_VIRTUAL_PACKAGES`] (a `&'static str`), the value is the
/// rendered string a user would type after the `=`.
type FriendlyEntry = (&'static str, String);

/// `(conda_name, value)` pair for a package without a built-in shortcut.
type RawEntry = (String, String);

/// Classify each declared virtual package into either a built-in shortcut
/// `(key, value)` entry or an arbitrary entry. Built-in entries follow
/// [`FRIENDLY_VIRTUAL_PACKAGES`] order and arbitrary entries sort by canonical
/// conda name.
///
/// Virtual packages whose value matches the subdir default
/// (`is_subdir_default`) are filtered out so that materialised defaults
/// don't leak into the on-disk shape or the synthesised platform name.
fn classify_virtual_packages(
    declared: &[GenericVirtualPackage],
    baseline: Option<&[GenericVirtualPackage]>,
) -> (Vec<FriendlyEntry>, Vec<RawEntry>) {
    let customised: Vec<&GenericVirtualPackage> = declared
        .iter()
        .filter(|gvp| {
            baseline.is_none_or(|base| {
                let record = solver_record(gvp);
                !base.iter().any(|default| solver_record(default) == record)
            })
        })
        .collect();

    let mut friendly = Vec::new();
    let mut consumed: HashSet<&str> = HashSet::new();

    for entry in FRIENDLY_VIRTUAL_PACKAGES {
        let Some(package) = customised
            .iter()
            .find(|p| p.name.as_normalized() == entry.conda_name)
        else {
            continue;
        };
        let fits = match entry.kind {
            VirtualPackageValueKind::Version => {
                is_default_build_string(package.build_string.as_str())
            }
            VirtualPackageValueKind::Microarch => {
                package.version == Version::major(0) && !package.build_string.is_empty()
            }
            VirtualPackageValueKind::Presence => {
                package.version == Version::major(0)
                    && is_default_build_string(package.build_string.as_str())
            }
        };
        if !fits {
            // Odd shape: don't take the friendly slot; fall through to raw.
            continue;
        }
        let value = match entry.kind {
            VirtualPackageValueKind::Version | VirtualPackageValueKind::Presence => {
                package.version.to_string()
            }
            VirtualPackageValueKind::Microarch => package.build_string.to_string(),
        };
        consumed.insert(entry.conda_name);
        friendly.push((entry.key, value));
    }

    let mut leftover: Vec<&GenericVirtualPackage> = customised
        .iter()
        .filter(|p| !consumed.contains(p.name.as_normalized()))
        .copied()
        .collect();
    leftover.sort_by(|a, b| a.name.as_normalized().cmp(b.name.as_normalized()));

    let raw: Vec<RawEntry> = leftover
        .into_iter()
        .map(|package| {
            let value = if is_default_build_string(package.build_string.as_str())
                && package.name.as_normalized() != "__archspec"
            {
                package.version.to_string()
            } else {
                format!("{}={}", package.version, package.build_string)
            };
            (package.name.as_normalized().to_string(), value)
        })
        .collect();

    (friendly, raw)
}

/// A declared virtual package in its friendly on-disk/on-line form, after the
/// coupled GPU packages are grouped. Every renderer (TOML serialize, the
/// document editor, the `key=value` list/`info` display) goes through
/// [`platform_inline_entries`] so the `cuda` and `amdgpu` grouping lives in
/// exactly one place.
enum InlinePlatformEntry {
    /// A flat entry using a friendly key or canonical escape hatch.
    /// `conda_name` is the canonical virtual-package name it represents.
    Scalar {
        key: String,
        value: String,
        conda_name: String,
    },
    /// The grouped CUDA table `cuda = { driver, arch }`. Only emitted when both
    /// `__cuda` and `__cuda_arch` are present.
    CudaTable { driver: String, arch: String },
    /// `__amdgpu`, written as `amdgpu = true` without an architecture and as
    /// its target name `amdgpu = "gfx90a"` when `__amdgpu_arch` is present
    /// too.
    AmdGpu { target_name: Option<String> },
}

/// Serde shape for the nested `cuda = { driver, arch }` table.
#[derive(Serialize)]
struct CudaTableRepr<'a> {
    driver: &'a str,
    arch: &'a str,
}

/// Classify `declared` into ordered friendly entries, grouping `__cuda` +
/// `__cuda_arch` into a single [`InlinePlatformEntry::CudaTable`] and
/// `__amdgpu` (+ `__amdgpu_arch`) into a single
/// [`InlinePlatformEntry::AmdGpu`].
///
/// Wraps [`classify_virtual_packages`] (whose flat output still drives name
/// synthesis) and only reshapes the rendering, so the auto-derived platform
/// name stays independent of the grouping. A lone `__cuda_arch` or
/// `__amdgpu_arch` falls through to a direct scalar, as does an
/// `__amdgpu_arch` that has no target-name spelling.
fn platform_inline_entries(
    declared: &[GenericVirtualPackage],
    baseline: Option<&[GenericVirtualPackage]>,
) -> Vec<InlinePlatformEntry> {
    let (friendly, raw) = classify_virtual_packages(declared, baseline);
    // The arch values live in the raw bucket (no friendly key maps to an
    // architecture package); pull them out so the friendly `cuda` and
    // `amdgpu` entries can absorb them.
    let raw_value = |conda_name: &str| {
        raw.iter()
            .find(|(name, _)| name == conda_name)
            .map(|(_, value)| value.clone())
    };
    let cuda_arch = raw_value("__cuda_arch");
    let amdgpu_target_name =
        raw_value("__amdgpu_arch").and_then(|isa| crate::platform::amdgpu_target_name(&isa));

    let mut entries = Vec::with_capacity(friendly.len() + raw.len());
    let mut folded: Vec<&str> = Vec::new();
    for (key, value) in friendly {
        if key == "cuda"
            && let Some(arch) = cuda_arch.clone()
        {
            entries.push(InlinePlatformEntry::CudaTable {
                driver: value,
                arch,
            });
            folded.push("__cuda_arch");
        } else if key == "amdgpu" {
            if amdgpu_target_name.is_some() {
                folded.push("__amdgpu_arch");
            }
            entries.push(InlinePlatformEntry::AmdGpu {
                target_name: amdgpu_target_name.clone(),
            });
        } else {
            let conda_name = FRIENDLY_VIRTUAL_PACKAGES
                .iter()
                .find(|entry| entry.key == key)
                .map(|entry| entry.conda_name.to_string())
                .expect("friendly entry comes from FRIENDLY_VIRTUAL_PACKAGES");
            entries.push(InlinePlatformEntry::Scalar {
                key: key.to_string(),
                value,
                conda_name,
            });
        }
    }
    for (conda_name, value) in raw {
        // Arch entries folded into a `cuda` or `amdgpu` entry above.
        if folded.contains(&conda_name.as_str()) {
            continue;
        }
        entries.push(InlinePlatformEntry::Scalar {
            key: conda_name.clone(),
            value,
            conda_name,
        });
    }
    entries
}

/// Render the `platforms` array that replaces a legacy `[system-requirements]`
/// table: one entry per subdir, each carrying only the requirements that apply
/// there.
///
/// A requirement equal to the subdir's default is still written out, where the
/// serializer would drop it. `subdirs` may be empty, which falls back to a
/// single `linux-64` entry.
pub(crate) fn system_requirements_as_platforms(
    sysreqs: &SystemRequirements,
    subdirs: &[Subdir],
) -> String {
    // Two platforms can share a subdir; emitting it twice would give two
    // entries the same `my-` name.
    let unique: IndexSet<Subdir> = if subdirs.is_empty() {
        IndexSet::from([Subdir::Linux64])
    } else {
        subdirs.iter().copied().collect()
    };

    let candidates = sysreqs.to_declared_virtual_packages();
    let rendered = unique
        .iter()
        .map(|&subdir| suggested_platform_entry(&candidates, subdir))
        .format(", ");
    format!("platforms = [{rendered}]")
}

/// One suggested `platforms` entry for `subdir`.
fn suggested_platform_entry(candidates: &[GenericVirtualPackage], subdir: Subdir) -> String {
    let declared = virtual_packages_for_subdir(candidates, subdir);
    let entries = platform_inline_entries(&declared, None);
    if entries.is_empty() {
        return format!("\"{subdir}\"");
    }
    let pairs = entries
        .iter()
        .map(|entry| match entry {
            InlinePlatformEntry::Scalar { key, value, .. } => format!("{key} = \"{value}\""),
            InlinePlatformEntry::CudaTable { driver, arch } => render_cuda_table(driver, arch),
            InlinePlatformEntry::AmdGpu { target_name: None } => "amdgpu = true".to_string(),
            InlinePlatformEntry::AmdGpu {
                target_name: Some(target_name),
            } => format!("amdgpu = \"{target_name}\""),
        })
        .format(", ");
    // Without an explicit name, a requirement equal to the subdir default
    // collapses the name back to the bare subdir, which is then rejected as
    // `IsSubdirPlatform`.
    format!("{{ name = \"my-{subdir}\", subdir = \"{subdir}\", {pairs} }}")
}

/// Render a [`PixiPlatform`] as a [`toml_edit::Value`] using the same
/// bare-string vs inline-table shape as the serde `Serialize` impl above.
/// This lets the document-editor rewrite the `platforms` array without
/// going through serde.
pub(crate) fn pixi_platform_to_toml_value(platform: &PixiPlatform) -> toml_edit::Value {
    let name = platform.name().as_str();
    let subdir_str = platform.subdir().to_string();
    let declared = platform.manifest_virtual_package_records();

    let entries = platform_inline_entries(
        &declared,
        Some(&subdir_default_virtual_packages(platform.subdir())),
    );
    if name == subdir_str && entries.is_empty() {
        return toml_edit::Value::from(name);
    }

    let mut table = toml_edit::InlineTable::new();
    if !platform.has_name_derived_from(&declared) {
        table.insert("name", name.into());
    }
    table.insert("subdir", subdir_str.into());
    for entry in entries {
        match entry {
            InlinePlatformEntry::Scalar { key, value, .. } => {
                table.insert(&key, value.into());
            }
            InlinePlatformEntry::CudaTable { driver, arch } => {
                let mut inner = toml_edit::InlineTable::new();
                inner.insert("driver", driver.into());
                inner.insert("arch", arch.into());
                table.insert("cuda", toml_edit::Value::InlineTable(inner));
            }
            InlinePlatformEntry::AmdGpu { target_name: None } => {
                table.insert("amdgpu", true.into());
            }
            InlinePlatformEntry::AmdGpu {
                target_name: Some(target_name),
            } => {
                table.insert("amdgpu", target_name.into());
            }
        }
    }
    toml_edit::Value::InlineTable(table)
}

#[cfg(test)]
mod test {
    use insta::{assert_debug_snapshot, assert_snapshot};
    use pixi_test_utils::format_parse_error;
    use rattler_conda_types::ParseStrictness;
    use strum::VariantNames;

    use super::*;
    use crate::toml::FromTomlStr;

    #[test]
    fn test_deserialize() {
        assert_debug_snapshot!(TomlPlatform::VARIANTS);
    }

    #[derive(Debug)]
    #[allow(dead_code)]
    struct TopLevel {
        platform: PixiPlatform,
    }

    impl<'de> Deserialize<'de> for TopLevel {
        fn deserialize(value: &mut Value<'de>) -> Result<Self, DeserError> {
            let mut th = TableHelper::new(value)?;
            let platform = th.required::<TomlPixiPlatform>("platform")?.into_inner();
            th.finalize(None)?;
            Ok(TopLevel { platform })
        }
    }

    fn virtual_package_specs(platform: &PixiPlatform) -> Vec<String> {
        platform
            .manifest_virtual_package_records()
            .iter()
            .map(|package| {
                if is_default_build_string(package.build_string.as_str()) {
                    format!("{}={}", package.name.as_normalized(), package.version)
                } else {
                    format!(
                        "{}={}={}",
                        package.name.as_normalized(),
                        package.version,
                        package.build_string
                    )
                }
            })
            .collect()
    }

    #[test]
    fn test_workspace_platform_bare_string() {
        // The bare-string form parses to a subdir platform with the subdir
        // defaults materialised.
        let parsed = TopLevel::from_toml_str(r#"platform = "linux-64""#).unwrap();
        assert_eq!(parsed.platform.name().as_str(), "linux-64");
        assert_eq!(parsed.platform.subdir(), Subdir::Linux64);
        assert!(parsed.platform.is_subdir_platform());
        assert_eq!(
            parsed.platform.manifest_virtual_package_records(),
            crate::PixiPlatform::from_subdir(Subdir::Linux64).manifest_virtual_package_records(),
        );
    }

    /// Bare subdir as `name`: same outcome as the bare-string form -- the
    /// platform is a subdir platform carrying the materialised defaults.
    #[test]
    fn test_workspace_platform_name_only_is_subdir() {
        let parsed = TopLevel::from_toml_str(r#"platform = { name = "osx-arm64" }"#).unwrap();
        assert_eq!(parsed.platform.name().as_str(), "osx-arm64");
        assert_eq!(parsed.platform.subdir(), Subdir::OsxArm64);
        assert!(parsed.platform.is_subdir_platform());
        assert_eq!(
            parsed.platform.manifest_virtual_package_records(),
            crate::PixiPlatform::from_subdir(Subdir::OsxArm64).manifest_virtual_package_records(),
        );
    }

    /// `subdir` alone: subdir taken from the value, name auto-derived to the
    /// same string, no VPs.
    #[test]
    fn test_workspace_platform_only_subdir_key() {
        let parsed = TopLevel::from_toml_str(r#"platform = { subdir = "linux-64" }"#).unwrap();
        assert_eq!(parsed.platform.name().as_str(), "linux-64");
        assert_eq!(parsed.platform.subdir(), Subdir::Linux64);
        assert!(parsed.platform.is_subdir_platform());
    }

    #[test]
    fn test_workspace_platform_legacy_alias_preserves_identity() {
        for fields in [
            r#"subdir = "linux-64""#,
            r#"subdir = "linux-64", cuda = "12.0""#,
            r#"name = "gpu", subdir = "linux-64", cuda = "12.0""#,
        ] {
            let canonical = TopLevel::from_toml_str(&format!("platform = {{ {fields} }}")).unwrap();
            let legacy = TopLevel::from_toml_str(&format!(
                "platform = {{ {} }}",
                fields.replace("subdir =", "platform =")
            ))
            .unwrap();
            assert_eq!(canonical.platform.name(), legacy.platform.name());
            assert!(canonical.platform.has_same_definition(&legacy.platform));
            assert_eq!(
                serde_json::to_value(TomlPixiPlatform::from(canonical.platform)).unwrap(),
                serde_json::to_value(TomlPixiPlatform::from(legacy.platform)).unwrap(),
            );
        }
    }

    #[test]
    fn test_workspace_platform_friendly_virtual_packages_auto_name() {
        let parsed = TopLevel::from_toml_str(
            r#"platform = { subdir = "linux-64", cuda = "12.0", glibc = "2.28" }"#,
        )
        .unwrap();
        assert_eq!(parsed.platform.subdir(), Subdir::Linux64);
        assert_eq!(
            virtual_package_specs(&parsed.platform),
            vec![
                "__cuda=12.0".to_string(),
                "__glibc=2.28".to_string(),
                "__unix=0".to_string(),
                "__linux=4.18".to_string(),
                "__archspec=0=x86_64".to_string(),
            ]
        );
        // `glibc = "2.28"` matches the linux-64 default and is elided from the
        // synthesised name, leaving only the truly customised `cuda`.
        assert_eq!(parsed.platform.name().as_str(), "linux-64-cuda-12-0");
    }

    #[test]
    fn test_workspace_platform_arbitrary_virtual_packages_need_no_client_support() {
        let parsed = TopLevel::from_toml_str(
            r#"platform = { name = "detected", subdir = "linux-64", __amdgpu = "0", __site_service = "2=h1" }"#,
        )
        .unwrap();
        let custom: Vec<String> = virtual_package_specs(&parsed.platform)
            .into_iter()
            .filter(|package| {
                package.starts_with("__amdgpu") || package.starts_with("__site_service")
            })
            .collect();
        assert_eq!(custom, ["__amdgpu=0", "__site_service=2=h1"]);
        let json = serde_json::to_value(TomlPixiPlatform::from(parsed.platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "detected",
                "subdir": "linux-64",
                "amdgpu": true,
                "__site_service": "2=h1",
            }),
        );
    }

    fn raw_names_and_values_round_trip(
        toml_input: &str,
        expected_name: &str,
        expected_subdir: Subdir,
        expected_json_entries: &[(&str, &str)],
        expected_records: &[(&str, &str, &str)],
    ) {
        let parsed = TopLevel::from_toml_str(toml_input).unwrap();
        let json = serde_json::to_value(TomlPixiPlatform::from(parsed.platform.clone())).unwrap();
        for &(key, value) in expected_json_entries {
            assert_eq!(json[key], value);
        }
        let encoded = format!(
            "platform = {}",
            pixi_platform_to_toml_value(&parsed.platform)
        );
        let restored = TopLevel::from_toml_str(&encoded).unwrap();
        assert_eq!(restored.platform.name().as_str(), expected_name);
        assert_eq!(restored.platform.subdir(), expected_subdir);
        let restored_records = restored.platform.manifest_virtual_package_records();
        for &(name, version, build) in expected_records {
            let package = restored_records
                .iter()
                .find(|package| package.name.as_normalized() == name)
                .unwrap();
            assert_eq!(
                package.version,
                Version::from_str(version, ParseStrictness::Strict).unwrap()
            );
            assert_eq!(package.build_string, build);
        }
    }

    #[test]
    fn raw_names_and_values_round_trip_linux() {
        let toml_input = r#"platform = { name = "custom", subdir = "linux-64", glibc = "2.34", linux = "6.1", __name = "1=h1", __platform = "2=h2", __windows = "3=h3", __macos = "4=h4", __site_service = "2=h1", __amdgpu = "0=h1", __amdgpu_arch = "9.0.16", __cuda = "12.0=h1", __cuda_arch = "8.6=h2", __archspec = "5=zen2" }"#;
        let expected_name = "custom";
        let expected_subdir = Subdir::Linux64;
        let expected_json_entries = [
            ("__name", "1=h1"),
            ("__platform", "2=h2"),
            ("__site_service", "2=h1"),
            ("__amdgpu", "0=h1"),
            ("__archspec", "5=zen2"),
            ("glibc", "2.34"),
            ("linux", "6.1"),
        ];
        let expected_records = [
            ("__glibc", "2.34", "0"),
            ("__linux", "6.1", "0"),
            ("__name", "1", "h1"),
            ("__platform", "2", "h2"),
            ("__windows", "3", "h3"),
            ("__macos", "4", "h4"),
            ("__site_service", "2", "h1"),
            ("__amdgpu", "0", "h1"),
            ("__amdgpu_arch", "9.0.16", "0"),
            ("__cuda", "12.0", "h1"),
            ("__cuda_arch", "8.6", "h2"),
            ("__archspec", "5", "zen2"),
        ];
        raw_names_and_values_round_trip(
            toml_input,
            expected_name,
            expected_subdir,
            &expected_json_entries,
            &expected_records,
        );
    }

    #[test]
    fn raw_names_and_values_round_trip_windows() {
        let toml_input = r#"platform = { name = "custom", subdir = "win-64", windows = "11",  __windows = "3=h3" }"#;
        let expected_name = "custom";
        let expected_subdir = Subdir::Win64;
        let expected_json_entries = [("__windows", "3=h3"), ("windows", "11")];
        let expected_records = [("__win", "11", "0"), ("__windows", "3", "h3")];
        raw_names_and_values_round_trip(
            toml_input,
            expected_name,
            expected_subdir,
            &expected_json_entries,
            &expected_records,
        );
    }

    #[test]
    fn raw_names_and_values_round_trip_macos() {
        let toml_input = r#"platform = { name = "custom", subdir = "osx-arm64", macos = "14", __macos = "4=h4" }"#;
        let expected_name = "custom";
        let expected_subdir = Subdir::OsxArm64;
        let expected_json_entries = [("__macos", "4=h4"), ("macos", "14")];
        let expected_records = [("__osx", "14", "0"), ("__macos", "4", "h4")];
        raw_names_and_values_round_trip(
            toml_input,
            expected_name,
            expected_subdir,
            &expected_json_entries,
            &expected_records,
        );
    }

    #[test]
    fn os_mismatch_vp_linux_rejected() {
        let toml_input = r#"platform = { name = "custom", subdir = "linux-64", macos = "14" }"#;
        let err = TopLevel::from_toml_str(toml_input).unwrap_err();
        assert!(
            err.to_string()
                .contains("virtual package '__osx' cannot be used with subdir 'linux-64'"),
            "{err}"
        );

        let toml_input = r#"platform = { name = "custom", subdir = "linux-64", __win = "11" }"#;
        let err = TopLevel::from_toml_str(toml_input).unwrap_err();
        assert!(
            err.to_string()
                .contains("virtual package '__win' cannot be used with subdir 'linux-64'"),
            "{err}"
        );
    }

    #[test]
    fn os_mismatch_vp_windows_rejected() {
        let toml_input = r#"platform = { name = "custom", subdir = "win-64", glibc = "2.34" }"#;
        let err = TopLevel::from_toml_str(toml_input).unwrap_err();
        assert!(
            err.to_string()
                .contains("virtual package '__glibc' cannot be used with subdir 'win-64'"),
            "{err}"
        );
    }

    #[test]
    fn os_mismatch_vp_macos_rejected() {
        let toml_input = r#"platform = { name = "custom", subdir = "osx-arm64", glibc = "2.34" }"#;
        let err = TopLevel::from_toml_str(toml_input).unwrap_err();
        assert!(
            err.to_string()
                .contains("virtual package '__glibc' cannot be used with subdir 'osx-arm64'"),
            "{err}"
        );
    }

    #[test]
    fn friendly_and_canonical_declarations_of_the_same_package_are_rejected() {
        for declarations in [
            r#"cuda = "12", __cuda = "13""#,
            r#"windows = "10", __win = "11""#,
        ] {
            let input =
                format!(r#"platform = {{ name = "custom", subdir = "linux-64", {declarations} }}"#);
            assert!(TopLevel::from_toml_str(&input).is_err());
        }
    }

    #[test]
    fn unprefixed_custom_names_and_builtin_typos_are_rejected() {
        for key in ["cud", "cdua", "site_service", "cuda_arch"] {
            let input =
                format!(r#"platform = {{ name = "custom", subdir = "linux-64", {key} = "12" }}"#);
            let mut value = toml_span::parse(&input).unwrap();
            let error = TopLevel::deserialize(&mut value).unwrap_err();
            assert!(error.errors.iter().any(|error| matches!(
                &error.kind,
                ErrorKind::UnexpectedKeys { keys, expected }
                    if keys.iter().any(|(name, _)| name == key)
                        && expected.iter().any(|name| name == "cuda")
            )));
        }
    }

    #[test]
    fn test_workspace_platform_archspec_goes_to_build_string() {
        let parsed = TopLevel::from_toml_str(
            r#"platform = { subdir = "linux-64", archspec = "x86_64_v3" }"#,
        )
        .unwrap();
        let records = parsed.platform.manifest_virtual_package_records();
        let package = &records[0];
        assert_eq!(package.name.as_normalized(), "__archspec");
        assert_eq!(package.version, Version::major(0));
        assert_eq!(package.build_string, "x86_64_v3");
        // The synthesised name sanitises the underscores into dashes.
        assert_eq!(
            parsed.platform.name().as_str(),
            "linux-64-archspec-x86-64-v3"
        );
    }

    #[test]
    fn test_workspace_platform_archspec_rejects_unknown_names() {
        // The dashed spelling of a known microarchitecture gets a hint.
        let input = r#"platform = { subdir = "linux-64", archspec = "x86-64-v3" }"#;
        let rendered = format_parse_error(input, TopLevel::from_toml_str(input).unwrap_err());
        assert!(
            rendered.contains("did you mean 'x86_64_v3'"),
            "expected a did-you-mean hint, got: {rendered}",
        );
        let input = r#"platform = { subdir = "linux-aarch64", archspec = "armv8-a" }"#;
        let rendered = format_parse_error(input, TopLevel::from_toml_str(input).unwrap_err());
        assert!(
            rendered.contains("'armv8-a' is not a known archspec microarchitecture"),
            "expected an unknown-name error, got: {rendered}",
        );
    }

    /// Friendly key order in the TOML source must not affect the auto-derived
    /// name: it follows the canonical order from `FRIENDLY_VIRTUAL_PACKAGES`.
    #[test]
    fn test_workspace_platform_friendly_virtual_packages_order_independent() {
        let a = TopLevel::from_toml_str(
            r#"platform = { subdir = "linux-64", cuda = "12.0", glibc = "2.28" }"#,
        )
        .unwrap();
        let b = TopLevel::from_toml_str(
            r#"platform = { subdir = "linux-64", glibc = "2.28", cuda = "12.0" }"#,
        )
        .unwrap();
        assert_eq!(a.platform.name(), b.platform.name());
        assert_eq!(
            virtual_package_specs(&a.platform),
            virtual_package_specs(&b.platform)
        );
    }

    #[test]
    fn test_workspace_platform_explicit_name_overrides_auto() {
        let parsed = TopLevel::from_toml_str(
            r#"platform = { name = "jetson-nano", subdir = "linux-aarch64", cuda = "12.8" }"#,
        )
        .unwrap();
        assert_eq!(parsed.platform.name().as_str(), "jetson-nano");
        assert_eq!(parsed.platform.subdir(), Subdir::LinuxAarch64);
        assert_eq!(
            virtual_package_specs(&parsed.platform),
            vec![
                "__cuda=12.8".to_string(),
                "__unix=0".to_string(),
                "__linux=4.18".to_string(),
                "__glibc=2.28".to_string(),
                "__archspec=0=aarch64".to_string(),
            ]
        );
    }

    /// `osx` is accepted as an alias for the `macos` friendly key, and the
    /// canonical `macos` spelling is used when serializing back.
    #[test]
    fn test_workspace_platform_osx_alias_for_macos() {
        let via_osx =
            TopLevel::from_toml_str(r#"platform = { subdir = "osx-arm64", osx = "13.5" }"#)
                .unwrap();
        let via_macos =
            TopLevel::from_toml_str(r#"platform = { subdir = "osx-arm64", macos = "13.5" }"#)
                .unwrap();
        assert_eq!(via_osx.platform.name(), via_macos.platform.name());
        assert_eq!(
            virtual_package_specs(&via_osx.platform),
            virtual_package_specs(&via_macos.platform),
        );
        let json = serde_json::to_value(TomlPixiPlatform::from(via_osx.platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "subdir": "osx-arm64", "macos": "13.5" }),
        );
    }

    /// Declaring both `macos` and its `osx` alias on one entry is rejected.
    #[test]
    fn test_workspace_platform_osx_and_macos_conflict() {
        let input = r#"platform = { subdir = "osx-arm64", macos = "13.5", osx = "14.0" }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("'osx' is an alias for 'macos'"),
            "expected alias-conflict error, got: {rendered}",
        );
    }

    #[test]
    fn test_workspace_platform_cuda_table_parses() {
        // The `cuda` table expands to `__cuda` + `__cuda_arch`.
        let parsed = TopLevel::from_toml_str(
            r#"platform = { subdir = "linux-64", cuda = { driver = "12.0", arch = "8.6" } }"#,
        )
        .unwrap();
        assert_eq!(parsed.platform.subdir(), Subdir::Linux64);
        assert_eq!(
            virtual_package_specs(&parsed.platform),
            vec![
                "__cuda=12.0".to_string(),
                "__cuda_arch=8.6".to_string(),
                "__unix=0".to_string(),
                "__linux=4.18".to_string(),
                "__glibc=2.28".to_string(),
                "__archspec=0=x86_64".to_string(),
            ]
        );
        assert_eq!(
            parsed.platform.name().as_str(),
            "linux-64-cuda-12-0-cuda-arch-8-6"
        );
    }

    /// A bare `cuda = "12.0"` is exactly equivalent to `cuda = { driver = "12.0" }`.
    #[test]
    fn test_workspace_platform_cuda_table_driver_only_equals_scalar() {
        let scalar =
            TopLevel::from_toml_str(r#"platform = { subdir = "linux-64", cuda = "12.0" }"#)
                .unwrap();
        let table = TopLevel::from_toml_str(
            r#"platform = { subdir = "linux-64", cuda = { driver = "12.0" } }"#,
        )
        .unwrap();
        assert_eq!(scalar.platform.name(), table.platform.name());
        assert_eq!(
            virtual_package_specs(&scalar.platform),
            virtual_package_specs(&table.platform),
        );
    }

    /// `arch` without `driver` violates the CEP coupling and is rejected.
    #[test]
    fn test_workspace_platform_cuda_arch_without_driver_rejected() {
        let input = r#"platform = { subdir = "linux-64", cuda = { arch = "8.6" } }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("`cuda.arch` requires `cuda.driver`"),
            "expected coupling error, got: {rendered}",
        );
    }

    /// A lone `__cuda_arch` (no `cuda` anywhere) is rejected by the model.
    #[test]
    fn test_workspace_platform_cuda_arch_without_cuda_rejected() {
        let input = r#"platform = { name = "gpu", subdir = "linux-64", __cuda_arch = "8.6" }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("`__cuda_arch` requires `__cuda`"),
            "expected coupling error, got: {rendered}",
        );
    }

    #[test]
    fn test_workspace_platform_cuda_table_unknown_key_rejected() {
        let input =
            r#"platform = { subdir = "linux-64", cuda = { driver = "12.0", drivers = "x" } }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("drivers"),
            "expected unknown-inner-key error, got: {rendered}",
        );
    }

    #[test]
    fn test_workspace_platform_cuda_table_empty_rejected() {
        let input = r#"platform = { subdir = "linux-64", cuda = {} }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("`cuda` table must set `driver`"),
            "expected empty-table error, got: {rendered}",
        );
    }

    #[test]
    fn test_workspace_platform_invalid_name() {
        let input = r#"platform = { name = "bad name", subdir = "linux-64" }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        assert_snapshot!(format_parse_error(input, error), @r#"
         × 'bad name' is not a valid platform name (allowed: alphanumeric, '-')
          ╭─[pixi.toml:1:22]
        1 │ platform = { name = "bad name", subdir = "linux-64" }
          ·                      ────────
          ╰────
        "#);
    }

    #[test]
    fn test_workspace_platform_custom_name_without_platform() {
        let input = r#"platform = { name = "linux-64-cuda" }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        assert_snapshot!(format_parse_error(input, error), @r#"
         × 'linux-64-cuda' is not a conda subdir; set 'subdir' explicitly when using a custom name
          ╭─[pixi.toml:1:22]
        1 │ platform = { name = "linux-64-cuda" }
          ·                      ─────────────
          ╰────
        "#);
    }

    #[test]
    fn test_workspace_platform_empty_table_rejected() {
        let input = r#"platform = {}"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("must set at least one of 'name' or 'subdir'"),
            "expected error to mention required keys, got: {rendered}",
        );
    }

    #[test]
    fn test_workspace_platform_unknown_subdir() {
        let input = r#"platform = "bogus-platform""#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("bogus-platform"),
            "expected error to mention the bad subdir, got: {rendered}",
        );
    }

    #[test]
    fn test_workspace_platform_arbitrary_key_uses_detector_name_rules() {
        let input = r#"platform = { subdir = "linux-64", __AMDGPU = "0" }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("not a valid virtual-package key"),
            "expected detector-name validation error, got: {rendered}",
        );
    }

    #[test]
    fn test_workspace_platform_archspec_requires_value() {
        let input = r#"platform = { subdir = "linux-64", archspec = "" }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("'archspec' requires a non-empty microarchitecture string"),
            "expected archspec emptiness error, got: {rendered}",
        );
    }

    /// Bad version strings on a friendly key surface the conda-version parse
    /// error (rather than dropping the cause silently or pointing at the wrong
    /// span). Conda versions are very permissive, so the input here uses
    /// characters that the version grammar genuinely rejects.
    #[test]
    fn test_workspace_platform_friendly_key_invalid_version_rejected() {
        let input = r#"platform = { subdir = "linux-64", cuda = "@@@" }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        let rendered = format_parse_error(input, error);
        assert!(
            rendered.contains("'@@@' is not a valid version"),
            "expected friendly-key version error, got: {rendered}",
        );
    }

    fn platform_with_packages(
        name: &str,
        subdir: Subdir,
        declared: Vec<GenericVirtualPackage>,
    ) -> PixiPlatform {
        // A subdir-named entry with no user declarations is the
        // subdir-platform shape; construct it via `from_subdir` so the
        // materialised defaults end up in the declared list.
        if name == subdir.as_str() && declared.is_empty() {
            return PixiPlatform::from_subdir(subdir);
        }
        PixiPlatform::new(
            PixiPlatformName::try_from(name).expect("valid platform name"),
            subdir,
            declared,
        )
        .expect("test inputs respect the subdir-platform invariant")
    }

    fn version_virtual_package(name: &str, version: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: PackageName::try_from(name).unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    fn archspec_virtual_package(microarch: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: PackageName::try_from("__archspec").unwrap(),
            version: Version::major(0),
            build_string: BuildString::new_unchecked(microarch),
        }
    }

    #[test]
    fn test_serialize_bare_string() {
        let platform = platform_with_packages("linux-64", Subdir::Linux64, Vec::new());
        let json = serde_json::to_value(TomlPixiPlatform::from(platform)).unwrap();
        assert_eq!(json, serde_json::Value::String("linux-64".into()));
    }

    #[test]
    fn test_serialize_auto_named_omits_name() {
        let platform = platform_with_packages(
            "linux-64-cuda-12-0",
            Subdir::Linux64,
            vec![version_virtual_package("__cuda", "12.0")],
        );
        let json = serde_json::to_value(TomlPixiPlatform::from(platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "subdir": "linux-64",
                "cuda": "12.0",
            }),
        );
    }

    #[test]
    fn test_serialize_explicit_name_emitted() {
        let platform = platform_with_packages(
            "jetson-nano",
            Subdir::LinuxAarch64,
            vec![version_virtual_package("__cuda", "12.8")],
        );
        let json = serde_json::to_value(TomlPixiPlatform::from(platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "jetson-nano",
                "subdir": "linux-aarch64",
                "cuda": "12.8",
            }),
        );
    }

    #[test]
    fn test_serialize_archspec_uses_build_string() {
        let platform = platform_with_packages(
            "linux-64-archspec-x86-64-v3",
            Subdir::Linux64,
            vec![archspec_virtual_package("x86_64_v3")],
        );
        let json = serde_json::to_value(TomlPixiPlatform::from(platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "subdir": "linux-64",
                "archspec": "x86_64_v3",
            }),
        );
    }

    #[test]
    fn detected_platform_name_survives_manifest_serialization() {
        let detected = crate::platform::host::platform_from_detected(
            Subdir::Linux64,
            vec![GenericVirtualPackage {
                name: "__archspec".parse().unwrap(),
                version: Version::major(1),
                build_string: BuildString::new_unchecked("zen2"),
            }],
        )
        .unwrap();
        let encoded = format!("platform = {}", pixi_platform_to_toml_value(&detected));
        let restored = TopLevel::from_toml_str(&encoded).unwrap();
        assert_eq!(restored.platform.name(), detected.name());
    }

    #[test]
    fn detected_records_render_as_manifest_shorthand_and_round_trip() {
        let declared = PixiPlatform::new_with_defaults(
            PixiPlatformName::try_from("declared").unwrap(),
            Subdir::Linux64,
            vec![
                archspec_virtual_package("zen2"),
                version_virtual_package("__cuda", "12.4"),
            ],
        )
        .unwrap();
        let detected = crate::platform::host::platform_from_detected(
            Subdir::Linux64,
            declared.solver_virtual_package_records().into_owned(),
        )
        .unwrap();
        let json = serde_json::to_value(TomlPixiPlatform::from(detected.clone())).unwrap();
        assert!(json.get("name").is_none());
        assert_eq!(json["archspec"], "zen2");
        assert_eq!(json["cuda"], "12.4");
        assert!(json.get("__archspec").is_none());
        assert!(json.get("__cuda").is_none());
        assert!(json.get("__unix").is_none());

        let rendered = pixi_platform_to_toml_value(&detected);
        let table = rendered.as_inline_table().unwrap();
        assert!(table.get("name").is_none());
        assert_eq!(table.get("archspec").unwrap().as_str(), Some("zen2"));
        assert_eq!(table.get("cuda").unwrap().as_str(), Some("12.4"));
        assert!(table.get("__unix").is_none());
        let restored = TopLevel::from_toml_str(&format!("platform = {rendered}")).unwrap();
        assert_eq!(restored.platform.name(), detected.name());
        assert!(restored.platform.has_same_definition(&detected));
    }

    /// `__cuda` + `__cuda_arch` serialize as the grouped `cuda` table.
    #[test]
    fn test_serialize_cuda_table() {
        let platform = platform_with_packages(
            "linux-64-cuda-12-0-cuda-arch-8-6",
            Subdir::Linux64,
            vec![
                version_virtual_package("__cuda", "12.0"),
                version_virtual_package("__cuda_arch", "8.6"),
            ],
        );
        let json = serde_json::to_value(TomlPixiPlatform::from(platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "subdir": "linux-64",
                "cuda": { "driver": "12.0", "arch": "8.6" },
            }),
        );
    }

    /// `__cuda` alone still serializes as the bare scalar, not a table.
    #[test]
    fn test_serialize_cuda_driver_only_stays_scalar() {
        let platform = platform_with_packages(
            "linux-64-cuda-12-0",
            Subdir::Linux64,
            vec![version_virtual_package("__cuda", "12.0")],
        );
        let json = serde_json::to_value(TomlPixiPlatform::from(platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "subdir": "linux-64", "cuda": "12.0" }),
        );
    }

    #[test]
    fn test_roundtrip_builtin_package_with_build_string() {
        let input = r#"platform = { subdir = "linux-64", cuda = "12.0=h1" }"#;
        let parsed = TopLevel::from_toml_str(input).unwrap();
        let json = serde_json::to_value(TomlPixiPlatform::from(parsed.platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "subdir": "linux-64", "__cuda": "12.0=h1" })
        );
    }

    #[test]
    fn detected_records_render_in_manifest_spelling() {
        let detected = |name: &str, version: &str, build: &str| GenericVirtualPackage {
            name: name.parse().unwrap(),
            version: version.parse().unwrap(),
            build_string: BuildString::new_unchecked(build),
        };
        let declared = [
            detected("__unix", "0", "0"),
            detected("__osx", "15.1", "0"),
            detected("__archspec", "1", "m4"),
        ];
        let specs = inline_virtual_package_specs(
            &declared,
            Some(&subdir_default_virtual_packages(Subdir::OsxArm64)),
        );
        let rendered: Vec<_> = specs.iter().map(|spec| spec.rendered.as_str()).collect();
        assert_eq!(rendered, ["archspec=m4", "macos=15.1"]);
        // The records themselves are not rewritten.
        assert_eq!(specs[0].packages, [declared[2].clone()]);
    }

    #[test]
    fn unknown_archspec_build_round_trips() {
        let parsed = TopLevel::from_toml_str(
            r#"platform = { name = "unknown-arch", subdir = "linux-64", __archspec = "1=0" }"#,
        )
        .unwrap();
        let encoded = format!(
            "platform = {}",
            pixi_platform_to_toml_value(&parsed.platform)
        );
        let restored = TopLevel::from_toml_str(&encoded).unwrap();
        assert_eq!(restored.platform.name(), parsed.platform.name());
        assert_eq!(
            restored.platform.manifest_virtual_package_records(),
            parsed.platform.manifest_virtual_package_records()
        );
    }

    #[test]
    fn test_roundtrip_cuda_table() {
        let original =
            r#"platform = { subdir = "linux-64", cuda = { driver = "12.0", arch = "8.6" } }"#;
        let parsed = TopLevel::from_toml_str(original).unwrap();
        let json = serde_json::to_value(TomlPixiPlatform::from(parsed.platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "subdir": "linux-64",
                "cuda": { "driver": "12.0", "arch": "8.6" },
            }),
        );
    }

    #[test]
    fn test_roundtrip_friendly_table() {
        // `glibc = "2.28"` is exactly the linux-64 default, so it's elided
        // from the serialised shape (the next parse will re-materialise it
        // from defaults). `cuda` has no default and survives the round-trip.
        let original = r#"platform = { subdir = "linux-64", cuda = "12.0", glibc = "2.28" }"#;
        let parsed = TopLevel::from_toml_str(original).unwrap();
        let json = serde_json::to_value(TomlPixiPlatform::from(parsed.platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "subdir": "linux-64",
                "cuda": "12.0",
            }),
        );
    }

    #[test]
    fn test_roundtrip_named_table() {
        let original = r#"platform = { name = "jetson", subdir = "linux-aarch64", cuda = "12.8" }"#;
        let parsed = TopLevel::from_toml_str(original).unwrap();
        let json = serde_json::to_value(TomlPixiPlatform::from(parsed.platform)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "jetson",
                "subdir": "linux-aarch64",
                "cuda": "12.8",
            }),
        );
    }

    #[test]
    fn test_roundtrip_bare_string() {
        let parsed = TopLevel::from_toml_str(r#"platform = "linux-64""#).unwrap();
        let json = serde_json::to_value(TomlPixiPlatform::from(parsed.platform)).unwrap();
        assert_eq!(json, serde_json::Value::String("linux-64".into()));
    }

    #[test]
    fn test_workspace_platform_amdgpu_target_name_parses() {
        // A target name expands to `__amdgpu` + the `__amdgpu_arch` ISA
        // version it stands for, and is identical to declaring them via raw
        // keys, auto-name included.
        let parsed =
            TopLevel::from_toml_str(r#"platform = { subdir = "linux-64", amdgpu = "gfx90a" }"#)
                .unwrap();
        assert_eq!(
            virtual_package_specs(&parsed.platform),
            vec![
                "__amdgpu=0".to_string(),
                "__amdgpu_arch=9.0.10".to_string(),
                "__unix=0".to_string(),
                "__linux=4.18".to_string(),
                "__glibc=2.28".to_string(),
                "__archspec=0=x86_64".to_string(),
            ]
        );
        assert_eq!(
            parsed.platform.name().as_str(),
            "linux-64-amdgpu-0-amdgpu-arch-9-0-10"
        );

        let raw = TopLevel::from_toml_str(
            r#"platform = { subdir = "linux-64", __amdgpu = "0", __amdgpu_arch = "9.0.10" }"#,
        )
        .unwrap();
        assert_eq!(raw.platform.name(), parsed.platform.name());
        assert_eq!(
            virtual_package_specs(&raw.platform),
            virtual_package_specs(&parsed.platform),
        );
    }

    #[test]
    fn test_workspace_platform_amdgpu_true_parses() {
        let parsed =
            TopLevel::from_toml_str(r#"platform = { subdir = "linux-64", amdgpu = true }"#)
                .unwrap();
        assert_eq!(
            virtual_package_specs(&parsed.platform)[0],
            "__amdgpu=0".to_string()
        );
        assert!(
            !virtual_package_specs(&parsed.platform)
                .iter()
                .any(|spec| spec.starts_with("__amdgpu_arch"))
        );
        assert_eq!(parsed.platform.name().as_str(), "linux-64-amdgpu-0");
    }

    #[test]
    fn test_workspace_platform_amdgpu_isa_version_suggests_target_name() {
        let input = r#"platform = { subdir = "linux-64", amdgpu = "9.0.10" }"#;
        let error = TopLevel::from_toml_str(input).unwrap_err();
        assert_snapshot!(format_parse_error(input, error), @r#"
         × '9.0.10' is not an AMDGPU target name, write it as 'gfx90a'
          ╭─[pixi.toml:1:45]
        1 │ platform = { subdir = "linux-64", amdgpu = "9.0.10" }
          ·                                             ──────
          ╰────
        "#);
    }

    /// Inputs that declare nothing, or break the CEP shape of the AMD GPU
    /// packages, are rejected.
    #[test]
    fn test_workspace_platform_amdgpu_invalid_shapes_rejected() {
        for (input, expected) in [
            (
                r#"platform = { subdir = "linux-64", amdgpu = false }"#,
                "`amdgpu = false` declares nothing",
            ),
            (
                r#"platform = { subdir = "linux-64", amdgpu = "gfx90a:xnack-" }"#,
                "'gfx90a:xnack-' is not an AMDGPU target name",
            ),
            (
                r#"platform = { subdir = "linux-64", amdgpu = "mi250" }"#,
                "expected something like 'gfx90a' or 'gfx1100'",
            ),
            (
                r#"platform = { subdir = "linux-64", amdgpu = { arch = "gfx90a" } }"#,
                "expected `true` or an AMDGPU target name",
            ),
            (
                r#"platform = { name = "gpu", subdir = "linux-64", __amdgpu_arch = "9.0.10" }"#,
                "`__amdgpu_arch` requires `__amdgpu`",
            ),
            (
                r#"platform = { name = "gpu", subdir = "linux-64", __amdgpu = "1" }"#,
                "its version is always '0'",
            ),
            (
                r#"platform = { subdir = "linux-64", amdgpu = true, __amdgpu = "0" }"#,
                "is declared more than once",
            ),
        ] {
            let error = TopLevel::from_toml_str(input).unwrap_err();
            let rendered = format_parse_error(input, error);
            assert!(
                rendered.contains(expected),
                "{input}: expected '{expected}', got: {rendered}",
            );
        }
    }

    #[test]
    fn test_sanitize_name_segment_examples() {
        assert_eq!(sanitize_name_segment("12.0"), "12-0");
        assert_eq!(sanitize_name_segment("x86-64-v3"), "x86-64-v3");
        assert_eq!(sanitize_name_segment("1.2.3"), "1-2-3");
        assert_eq!(sanitize_name_segment("..."), "");
        assert_eq!(sanitize_name_segment("-leading"), "leading");
        assert_eq!(sanitize_name_segment("trailing-"), "trailing");
    }
}
