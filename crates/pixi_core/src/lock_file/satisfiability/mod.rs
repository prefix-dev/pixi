pub mod legacy;
pub mod pypi_metadata;

mod environment;
mod errors;
mod platform;
mod pypi;
mod source_record;

#[cfg(test)]
mod tests;

// Public surface preserved verbatim from the pre-split `mod.rs`. Some
// of these items were `pub` in the previous monolithic file but never
// re-exported up to `lock_file::*`; rustc surfaces those as "unused
// import" warnings now that they live behind module-internal `use`
// statements. Allow them at the re-export site so the public surface
// matches the pre-split module exactly.
#[allow(unused_imports)]
pub use environment::{PypiNoBuildCheck, verify_environment_satisfiability};
#[allow(unused_imports)]
pub use errors::{
    BuildOrHostEnv, DuplicateEntry, EnvironmentUnsat, ExcludeNewerMismatch, IndexesMismatch,
    LocalMetadataMismatch, PlatformUnsat, SolveGroupUnsat, SourceRunDepKind,
    SourceTreeHashMismatch,
};
pub(crate) use platform::resolve_lock_platform;
#[allow(unused_imports)]
pub use platform::{
    CondaPackageIdx, Dependency, DevRequirement, PlatformSatisfiabilityResult, PypiPackageIdx,
    VerifiedIndividualEnvironment, VerifySatisfiabilityContext, resolve_dev_dependencies,
    resolve_environment_dev_dependencies, resolve_lock_platform_for,
    verify_platform_satisfiability, verify_solve_group_satisfiability,
};
#[allow(unused_imports)]
pub(crate) use pypi::{pypi_satisfies_editable, pypi_satisfies_requirement};
