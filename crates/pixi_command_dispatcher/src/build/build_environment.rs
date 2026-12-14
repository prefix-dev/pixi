use pixi_manifest::platform::host::probe_machine;
use rattler_conda_types::{GenericVirtualPackage, Subdir};
use rattler_virtual_packages::DetectVirtualPackageError;
use serde::Serialize;

/// Contains information about the build and host environments.
#[derive(Debug, Clone, Hash, Eq, PartialEq, Serialize)]
pub struct BuildEnvironment {
    pub host_platform: Subdir,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub host_virtual_packages: Vec<GenericVirtualPackage>,
    pub build_platform: Subdir,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub build_virtual_packages: Vec<GenericVirtualPackage>,
}

impl BuildEnvironment {
    /// Constructs a new build environment where the host environment is the same as the build environment.
    pub fn to_build_from_build(&self) -> Self {
        Self {
            host_platform: self.build_platform,
            host_virtual_packages: self.build_virtual_packages.clone(),
            build_platform: self.build_platform,
            build_virtual_packages: self.build_virtual_packages.clone(),
        }
    }
}

impl Default for BuildEnvironment {
    fn default() -> Self {
        let platform = Subdir::current().unwrap_or(Subdir::NoArch);
        let packages = probe_machine(platform, pixi_config::get_cache_dir().ok().as_deref())
            .unwrap_or_default();
        Self::simple(platform, packages)
    }
}

impl BuildEnvironment {
    /// Constructs a build environment that targets a specific `target_platform`
    /// from the current platform.
    pub fn simple_cross(target_platform: Subdir) -> Result<Self, DetectVirtualPackageError> {
        let build_platform = Subdir::current().unwrap_or(Subdir::NoArch);
        Ok(Self {
            host_platform: target_platform,
            host_virtual_packages: vec![],
            build_platform,
            build_virtual_packages: probe_machine(
                build_platform,
                pixi_config::get_cache_dir().ok().as_deref(),
            )?,
        })
    }

    /// Constructs a build environment that targets a specific `target_platform`
    pub fn simple(platform: Subdir, virtual_packages: Vec<GenericVirtualPackage>) -> Self {
        Self {
            host_platform: platform,
            host_virtual_packages: virtual_packages.clone(),
            build_platform: platform,
            build_virtual_packages: virtual_packages,
        }
    }
}
