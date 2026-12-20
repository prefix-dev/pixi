//! Derive conda `c_stdlib` build variants from a platform's system
//! requirements (recorded as declared virtual packages).

use pixi_manifest::PixiPlatform;
use pixi_utils::variants::VariantValue;
use rattler_conda_types::ChannelUrl;

/// conda build-variant key naming the C stdlib provider for a build.
const C_STDLIB: &str = "c_stdlib";
/// conda build-variant key carrying the minimum C stdlib version.
const C_STDLIB_VERSION: &str = "c_stdlib_version";
/// conda-forge channel name. The providers below are conda-forge packages, so
/// the derivation only applies when the workspace builds against this channel.
const CONDA_FORGE: &str = "conda-forge";

/// How [`derive_stdlib_variants`] turns the declared virtual-package version
/// into the `c_stdlib_version` build variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdlibVersionPin {
    /// Pin to the exact version, truncated to `major.minor` (the providers are
    /// published at that precision, so a patch-level pin like `15.1.1` would
    /// resolve to no candidate). Used by the workspace/lock-file flow, where
    /// this value feeds the build hash and must stay stable.
    Exact,
    /// Bound the target with `<=` the full declared version, letting the solve
    /// pick the highest published provider candidate at or below it. Used by
    /// `pixi global`: its installs are local to the machine, so tracking the
    /// device's exact (and often unpublished, e.g. `15.7.1`) version this way
    /// is both correct and free of the lock-file stability constraint.
    AtMost,
}

/// Whether any resolved channel is conda-forge.
///
/// Matched on the final non-empty path segment of the resolved channel URL, so
/// both the bare name `conda-forge` and full forms like
/// `https://prefix.dev/conda-forge` count.
fn channels_target_conda_forge<'a>(channels: impl IntoIterator<Item = &'a ChannelUrl>) -> bool {
    channels.into_iter().any(|channel| {
        channel
            .url()
            .path_segments()
            .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
            == Some(CONDA_FORGE)
    })
}

/// Translate a platform's declared system requirements into the
/// `c_stdlib`/`c_stdlib_version` build-variant pair.
///
/// The variant *keys* are generic conda build-variant keys; only the providers
/// they map to (`macosx_deployment_target`, `sysroot`) are conda-forge
/// conventions. Build backends pin the minimum OS/libc target through the
/// `stdlib('c')` recipe function, which resolves against these two variants.
/// Pixi already records the target as virtual packages on the [`PixiPlatform`]
/// (`__osx` / `__glibc`), so we derive the variant pair from those instead of
/// making users spell it out by hand in `[workspace.build-variants]`:
///
/// | subdir    | virtual package | `c_stdlib`                 | `c_stdlib_version`    |
/// |-----------|-----------------|----------------------------|-----------------------|
/// | `osx-*`   | `__osx`         | `macosx_deployment_target` | the `__osx` version   |
/// | `linux-*` | `__glibc`       | `sysroot`                  | the `__glibc` version |
///
/// How the version becomes a variant depends on `pin` (see [`StdlibVersionPin`]):
/// the workspace flow pins it exactly (keeping build hashes and lock files
/// stable), while `pixi global` bounds it with `<=` so the solve can pick the
/// highest published provider candidate the machine can build against.
///
/// Because the providers are conda-forge packages, this returns an empty vec
/// unless one of `channels` is conda-forge. It also returns empty on Windows
/// (no meaningful stdlib version) and when the platform declares no matching
/// virtual package.
///
// TODO(#6175): handle `__musl` (musl libc) and `__cuda` -> `cuda_compiler_version`.
pub fn derive_stdlib_variants<'a>(
    platform: &PixiPlatform,
    channels: impl IntoIterator<Item = &'a ChannelUrl>,
    pin: StdlibVersionPin,
) -> Vec<(String, VariantValue)> {
    if !channels_target_conda_forge(channels) {
        return Vec::new();
    }

    let subdir = platform.subdir();
    let (vp_name, provider) = if subdir.is_osx() {
        ("__osx", "macosx_deployment_target")
    } else if subdir.is_linux() {
        ("__glibc", "sysroot")
    } else {
        return Vec::new();
    };

    let manifest_records = platform.manifest_virtual_package_records();
    let Some(declared) = manifest_records
        .iter()
        .find(|vp| vp.name.as_normalized() == vp_name)
    else {
        return Vec::new();
    };

    let stdlib_version = match pin {
        // The providers are only published at `major.minor`, so a patch-level
        // declared version (e.g. `__osx = 15.1.1`) would pin to a nonexistent
        // candidate. Truncate to `major.minor`, keeping shorter versions as-is.
        StdlibVersionPin::Exact => declared
            .version
            .with_segments(0..2)
            .unwrap_or_else(|| declared.version.clone())
            .to_string(),
        // Bound the target instead of pinning it, so the solve selects the
        // highest published provider candidate at or below the declared
        // version (see [`StdlibVersionPin::AtMost`]).
        StdlibVersionPin::AtMost => format!("<={}", declared.version),
    };

    vec![
        (
            C_STDLIB.to_string(),
            VariantValue::String(provider.to_string()),
        ),
        (
            C_STDLIB_VERSION.to_string(),
            VariantValue::String(stdlib_version),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use rattler_conda_types::ParseStrictness;
    use std::str::FromStr;

    use pixi_manifest::{PixiPlatform, PixiPlatformName};
    use rattler_conda_types::{GenericVirtualPackage, Subdir, Version, package::BuildString};
    use url::Url;

    use super::*;

    fn vp(name: &str, version: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: name.parse().unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    /// Build a platform declaring exactly `packages`.
    fn make_platform(
        name: &str,
        subdir: Subdir,
        packages: Vec<GenericVirtualPackage>,
    ) -> PixiPlatform {
        PixiPlatform::new(PixiPlatformName::from_str(name).unwrap(), subdir, packages).unwrap()
    }

    fn channel(url: &str) -> Vec<ChannelUrl> {
        vec![ChannelUrl::from(Url::parse(url).unwrap())]
    }

    fn conda_forge() -> Vec<ChannelUrl> {
        channel("https://conda.anaconda.org/conda-forge")
    }

    fn into_map(
        pairs: Vec<(String, VariantValue)>,
    ) -> std::collections::BTreeMap<String, VariantValue> {
        pairs.into_iter().collect()
    }

    #[test]
    fn osx_derives_macosx_deployment_target() {
        let platform = make_platform("mac", Subdir::OsxArm64, vec![vp("__osx", "13.5")]);
        let variants = into_map(derive_stdlib_variants(
            &platform,
            &conda_forge(),
            StdlibVersionPin::Exact,
        ));

        assert_eq!(
            variants.get("c_stdlib"),
            Some(&VariantValue::String(
                "macosx_deployment_target".to_string()
            ))
        );
        assert_eq!(
            variants.get("c_stdlib_version"),
            Some(&VariantValue::String("13.5".to_string()))
        );
    }

    #[test]
    fn linux_derives_sysroot_from_glibc() {
        let platform = make_platform("lin", Subdir::Linux64, vec![vp("__glibc", "2.28")]);
        let variants = into_map(derive_stdlib_variants(
            &platform,
            &conda_forge(),
            StdlibVersionPin::Exact,
        ));

        assert_eq!(
            variants.get("c_stdlib"),
            Some(&VariantValue::String("sysroot".to_string()))
        );
        assert_eq!(
            variants.get("c_stdlib_version"),
            Some(&VariantValue::String("2.28".to_string()))
        );
    }

    /// `AtMost` bounds the target with `<=` and keeps the full declared version
    /// (no `major.minor` truncation), so `pixi global` can track a patch-level
    /// host version like `15.7.1` that the exact pin could never resolve.
    #[test]
    fn atmost_bounds_full_version() {
        let platform = make_platform("mac", Subdir::OsxArm64, vec![vp("__osx", "15.7.1")]);
        let variants = into_map(derive_stdlib_variants(
            &platform,
            &conda_forge(),
            StdlibVersionPin::AtMost,
        ));

        assert_eq!(
            variants.get("c_stdlib_version"),
            Some(&VariantValue::String("<=15.7.1".to_string()))
        );
    }

    #[test]
    fn windows_skips() {
        let platform = make_platform("windows-10", Subdir::Win64, vec![vp("__win", "10.0")]);
        assert!(
            derive_stdlib_variants(&platform, &conda_forge(), StdlibVersionPin::Exact).is_empty()
        );
    }

    /// A linux platform that declares no `__glibc` (only an unrelated VP)
    /// produces nothing rather than inventing a version.
    #[test]
    fn linux_without_glibc_skips() {
        let platform = make_platform("lin-cuda", Subdir::Linux64, vec![vp("__cuda", "12.0")]);
        assert!(
            derive_stdlib_variants(&platform, &conda_forge(), StdlibVersionPin::Exact).is_empty()
        );
    }

    /// Bare subdir platforms carry pixi's portable defaults (`__glibc=2.28`,
    /// `__osx=13.0`), so derivation works off them too -- no custom virtual
    /// packages required.
    #[test]
    fn bare_subdir_derives_from_defaults() {
        let linux = into_map(derive_stdlib_variants(
            &PixiPlatform::from_subdir(Subdir::Linux64),
            &conda_forge(),
            StdlibVersionPin::Exact,
        ));
        assert_eq!(
            linux.get("c_stdlib_version"),
            Some(&VariantValue::String("2.28".to_string()))
        );

        let osx = into_map(derive_stdlib_variants(
            &PixiPlatform::from_subdir(Subdir::OsxArm64),
            &conda_forge(),
            StdlibVersionPin::Exact,
        ));
        assert_eq!(
            osx.get("c_stdlib_version"),
            Some(&VariantValue::String("13.0".to_string()))
        );
    }

    /// conda-forge referenced by full URL still gates the derivation on.
    #[test]
    fn conda_forge_by_url_derives() {
        let platform = make_platform("mac", Subdir::OsxArm64, vec![vp("__osx", "13.5")]);
        let variants = into_map(derive_stdlib_variants(
            &platform,
            &channel("https://prefix.dev/conda-forge"),
            StdlibVersionPin::Exact,
        ));
        assert_eq!(
            variants.get("c_stdlib"),
            Some(&VariantValue::String(
                "macosx_deployment_target".to_string()
            ))
        );
    }

    /// The providers are conda-forge packages, so a workspace that doesn't build
    /// against conda-forge derives nothing.
    #[test]
    fn non_conda_forge_channel_skips() {
        let platform = make_platform("mac", Subdir::OsxArm64, vec![vp("__osx", "13.5")]);
        assert!(
            derive_stdlib_variants(
                &platform,
                &channel("https://prefix.dev/my-channel"),
                StdlibVersionPin::Exact,
            )
            .is_empty()
        );
    }

    #[test]
    fn no_channels_skips() {
        let platform = make_platform("mac", Subdir::OsxArm64, vec![vp("__osx", "13.5")]);
        assert!(derive_stdlib_variants(&platform, &[], StdlibVersionPin::Exact).is_empty());
    }
}
