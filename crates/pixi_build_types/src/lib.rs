#[deny(missing_docs)]
mod capabilities;
mod channel_configuration;
mod conda_package_metadata;
mod extra_group_name;
mod input_glob_set;
pub mod procedures;
mod project_model;
mod variant;

use std::{fmt::Display, sync::LazyLock};

pub use capabilities::{BackendCapabilities, FrontendCapabilities};
pub use channel_configuration::ChannelConfiguration;
pub use conda_package_metadata::CondaPackageMetadata;
pub use extra_group_name::{ExtraGroupName, InvalidExtraGroupName, MAX_EXTRA_GROUP_NAME_LEN};
pub use input_glob_set::InputGlobSet;
pub use project_model::{
    BinaryPackageSpec, ConditionalExpression, ConstraintSpec, GitReference, GitSpec, NamedSpec,
    PackageSpec, PathSpec, PinBound, PinCompatibleSpec, PinExpression, PinSubpackageSpec,
    ProjectModel, RunExports, SourcePackageLocationSpec, SourcePackageName, SourcePackageSpec,
    Target, TargetSelector, Targets, UrlSpec,
};
use rattler_conda_types::{
    GenericVirtualPackage, PackageName, Subdir, Version, VersionSpec,
    version_spec::{LogicalOperator, RangeOperator},
};
use serde::{Deserialize, Serialize};
pub use variant::VariantValue;

// Version 0: Initial version (removed)
// Version 1: Added conda/outputs and conda/build_v1
// Version 2: Name in project models can be `None`.
// Version 3: Outputs with the same name must have unique variants.
// Version 4: (BREAKING) Add matchspec fields to source record, cleanup types, remove version from project model and streamline use of directory vs dir.
// Version 5: (BREAKING) Serialize match specs in `conda/build_v1` as
//   structured objects instead of strings, add extra dependency groups,
//   and add `if(<expression>)` target selectors that are passed through
//   to rattler-build. Older backends would silently mishandle them.
// Version 6: (BREAKING) Add `run_exports` to the project model targets.
//   Older backends would silently drop the declared run-exports from the
//   built packages.
// Version 7: (BREAKING) Add `pin-subpackage` and `pin-compatible` specs to
//   the project model dependency and run-export tables. Older backends
//   error on (or don't know) the pin variants.
// Version 8: The `manifest_path` of a package discovered from a `package.xml`
//   is the `package.xml` itself instead of its directory. Version 7 backends
//   handle both; pixi-build-ros requires version 8 because its outputs refer
//   to each other through that path.

/// The constraint for the pixi build api version package
/// Adding this constraint when solving a pixi build backend environment ensures
/// that a backend is selected that uses the same interface version as Pixi does
pub static PIXI_BUILD_API_VERSION_NAME: LazyLock<PackageName> =
    LazyLock::new(|| PackageName::new_unchecked("pixi-build-api-version"));
pub const PIXI_BUILD_API_VERSION_LOWER: u64 = 7;
pub const PIXI_BUILD_API_VERSION_CURRENT: u64 = 8;
pub const PIXI_BUILD_API_VERSION_UPPER: u64 = PIXI_BUILD_API_VERSION_CURRENT + 1;
pub static PIXI_BUILD_API_VERSION_SPEC: LazyLock<VersionSpec> = LazyLock::new(|| {
    VersionSpec::Group(
        LogicalOperator::And,
        Vec::from([
            VersionSpec::Range(
                RangeOperator::GreaterEquals,
                Version::major(PIXI_BUILD_API_VERSION_LOWER),
            ),
            VersionSpec::Range(
                RangeOperator::Less,
                Version::major(PIXI_BUILD_API_VERSION_UPPER),
            ),
        ]),
    )
});

/// A type that represents the version of the Pixi Build API.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct PixiBuildApiVersion(pub u64);

impl PixiBuildApiVersion {
    /// Constructs this type from a `Version` object.
    pub fn from_version(version: &Version) -> Option<Self> {
        let first_segment = version.segments().next()?;
        if first_segment.component_count() == 1 {
            first_segment
                .components()
                .next()
                .and_then(|c| c.as_number())
                .map(PixiBuildApiVersion)
        } else {
            None
        }
    }

    /// Returns the "current" version of the Pixi Build API.
    pub fn current() -> Self {
        PixiBuildApiVersion(PIXI_BUILD_API_VERSION_CURRENT)
    }

    /// Returns the backend capabilities that are expected for this version.
    pub fn expected_backend_capabilities(&self) -> BackendCapabilities {
        match self.0 {
            1 => BackendCapabilities {
                provides_conda_outputs: Some(true),
                provides_conda_build_v1: Some(true),
            },
            2 => BackendCapabilities {
                ..Self(1).expected_backend_capabilities()
            },
            3 => BackendCapabilities {
                ..Self(2).expected_backend_capabilities()
            },
            4 => BackendCapabilities {
                ..Self(3).expected_backend_capabilities()
            },
            5 => BackendCapabilities {
                ..Self(4).expected_backend_capabilities()
            },
            6 => BackendCapabilities {
                ..Self(5).expected_backend_capabilities()
            },
            7 => BackendCapabilities {
                ..Self(6).expected_backend_capabilities()
            },
            8 => BackendCapabilities {
                ..Self(7).expected_backend_capabilities()
            },
            _ => BackendCapabilities::default(),
        }
    }

    /// Returns true if this version of the protocol supports the name field in
    /// the project model to be `None`.
    pub fn supports_name_none(&self) -> bool {
        self.0 >= 2
    }

    /// Returns true if this version of the protocol guarantees that outputs
    /// with the same name have unique variants.
    pub fn supports_unique_variants(&self) -> bool {
        self.0 >= 3
    }
}

impl Display for PixiBuildApiVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A platform and associated virtual packages
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformAndVirtualPackages {
    /// The platform
    pub platform: Subdir,

    /// Virtual packages associated with the platform. Or `None` if the virtual
    /// packages are not specified.
    pub virtual_packages: Option<Vec<GenericVirtualPackage>>,
}
