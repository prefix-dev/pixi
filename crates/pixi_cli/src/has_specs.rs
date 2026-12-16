use indexmap::IndexMap;
use miette::IntoDiagnostic;
use pep508_rs::Requirement;
use pixi_core::Workspace;
use pixi_pypi_spec::PypiPackageName;
use rattler_conda_types::{
    MatchSpec, PackageName, ParseMatchSpecError, ParseMatchSpecOptions, RepodataRevision,
};

/// A package argument that isn't a usable match spec.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum SpecsError {
    #[error(transparent)]
    Parse(#[from] ParseMatchSpecError),

    #[error("could not find exact package name in MatchSpec '{0}'")]
    NoExactName(String),
}

/// A trait to facilitate extraction of packages data from arguments
pub(crate) trait HasSpecs {
    /// returns packages passed as arguments to the command
    fn packages(&self) -> Vec<&str>;

    fn specs(&self) -> Result<IndexMap<PackageName, MatchSpec>, SpecsError> {
        self.packages()
            .iter()
            .map(|package| {
                let spec = MatchSpec::from_str(
                    package,
                    ParseMatchSpecOptions::lenient().with_repodata_revision(RepodataRevision::V3),
                )?;
                let name = spec
                    .name
                    .as_exact()
                    .cloned()
                    .ok_or_else(|| SpecsError::NoExactName(spec.to_string()))?;
                Ok((name, spec))
            })
            .collect()
    }

    fn pypi_deps(
        &self,
        project: &Workspace,
    ) -> miette::Result<IndexMap<PypiPackageName, Requirement>> {
        self.packages()
            .iter()
            .map(|package| {
                let dep = Requirement::parse(package, project.root()).into_diagnostic()?;
                let name = PypiPackageName::from_normalized(dep.clone().name)
                    .with_source(package.to_string());
                Ok((name, dep))
            })
            .collect()
    }
}
