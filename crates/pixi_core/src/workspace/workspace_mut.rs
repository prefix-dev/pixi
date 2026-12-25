use rattler_conda_types::ParseStrictness;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    str::FromStr,
    sync::Arc,
};

use crate::lock_file::{
    LoadLockFileError, SolveCondaEnvironmentError, UpdateLockFileError, UpdatePrefixError,
    WriteLockFileError,
};
use indexmap::IndexMap;
use itertools::Itertools;
use miette::{Diagnostic, NamedSource};
use pep440_rs::VersionSpecifiers;
use pep508_rs::{Requirement, VersionOrUrl::VersionSpecifier};
use pixi_command_dispatcher::SolvePixiEnvironmentError::MissingChannel;
use pixi_config::PinningStrategy;
use pixi_diff::LockFileDiff;
use pixi_manifest::{
    AddDependencyError, AddDependencyOutcome, DependencyOverwriteBehavior, FeatureName,
    FeaturesExt, HasFeaturesIter, LoadManifestsError, ManifestDocument, ManifestKind,
    PixiPlatformName, PypiDependencyLocation, SpecType, TargetSelector, TomlError,
    WorkspaceManifest, WorkspaceManifestMut,
    script::{ScriptManifest, conda::CondaScriptManifest},
    toml::TomlDocument,
    utils::WithSourceCode,
};
use pixi_pypi_spec::{PixiPypiSpec, PypiPackageName};
use pixi_spec::PixiSpec;
use rattler_conda_types::{MatchSpec, NamelessMatchSpec, PackageName, Version};
use rattler_lock::LockFile;
use thiserror::Error;
use toml_edit::DocumentMut;

use crate::{
    Workspace,
    environment::LockFileUsage,
    lock_file::{LockFileDerivedData, UpdateContext},
    workspace::{
        CommandDispatcherBuilderError, MatchSpecs, NON_SEMVER_PACKAGES, PypiDeps, SkippedPackage,
        SourceSpecs, UpdateDeps, WorkspaceStorage, grouped_environment::GroupedEnvironment,
        workspace_script::ScriptSource,
    },
};

#[derive(Debug, Error, Diagnostic)]
pub enum AddSpecsError {
    #[error("pixi does not support wildcard dependencies")]
    WildcardDependency,

    #[error(transparent)]
    #[diagnostic(transparent)]
    AddDependency(#[from] AddDependencyError),
}

/// An error that can occur while adding dependencies and updating the lock
/// file and prefix to match.
#[derive(Debug, Error, Diagnostic)]
pub enum UpdateDependenciesError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    HostProbe(#[from] crate::host::HostProbeError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    AddDependency(#[from] AddDependencyError),

    #[error("failed to save the workspace manifest")]
    SaveManifest(#[source] std::io::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LoadLockFile(#[from] LoadLockFileError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CommandDispatcherBuilder(#[from] CommandDispatcherBuilderError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UpdateLockFile(#[from] UpdateLockFileError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    WriteLockFile(#[from] WriteLockFileError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UpdatePrefix(#[from] UpdatePrefixError),
}

/// Edits made to one manifest target that still need pins from the solved lock file.
pub struct PendingDependencyUpdate {
    affects_default: bool,
    affected: Vec<(String, PixiPlatformName)>,
    feature: FeatureName,
    targets: Vec<TargetSelector>,
    editable: bool,
    conda_packages: HashSet<PackageName>,
    pypi_packages: HashSet<pep508_rs::PackageName>,
    conda_pins: IndexMap<PackageName, (SpecType, NamelessMatchSpec)>,
    pypi_pins: PypiDeps,
}

struct OriginalContent {
    manifest: WorkspaceManifest,
    source: String,
}

/// This struct represents a safe mutable representation of a [`Workspace`].
///
/// It offers methods to mutate the in-memory [`Workspace`] together with the
/// TOML representation of the manifest files it wraps.
///
/// A [`Workspace`] does not contain the original source code from which it is
/// derived. It only contains references to the files on disk. This struct,
/// however, parses the original source code into a TOMl representation which
/// can then be modified.
///
/// You can turn a non-mutable workspace into a [`WorkspaceMut`] by calling
/// [`Workspace::modify`]. This function will consume the original workspace and
/// return a mutable workspace.
///
/// Any changes made to this struct are *not* persisted until the
/// [`WorkspaceMut::save`] method is called. If the changes should be reverted
/// to the original state (in case of an error for instance) the
/// [`WorkspaceMut::revert`] method can be used. If the struct is dropped
/// without calling either [`WorkspaceMut::save`] or [`WorkspaceMut::revert`]
/// the changes are also reverted.
pub struct WorkspaceMut {
    // This is an option to indicate whether this instance has been consumed. Both `save` and
    // `revert` return the original workspace from which this instance was created and return this
    // field. However, the drop function still needs to be run afterward which cannot happen if we
    // already consumed this field. To facilitate this, we use an option from which the `Workspace`
    // is "taken" when consumed while keeping this instance in a valid state.
    workspace: Option<Workspace>,

    // The original manifest and string content of the manifest on disk. This
    // is used when reverting changes.
    original: Option<OriginalContent>,

    // Defines whether the content on disk has been modified. E.g. whether
    // there are intermediate changes that have not been saved.
    modified: bool,

    // The parsed toml document.
    workspace_manifest_document: ManifestDocument,

    // Reports solve, download and install progress to the user. `None` keeps
    // the work silent, which is what non-terminal consumers want.
    progress: Option<Arc<pixi_reporters::TopLevelProgress>>,
}

impl WorkspaceMut {
    /// Constructs a new [`WorkspaceMut`] by lightly parsing the files from
    /// which the workspace was created.
    ///
    /// Prefer to use [`Workspace::modify`] over this function.
    pub(super) fn new(workspace: Workspace) -> Result<Self, LoadManifestsError> {
        // Read the contents of the file
        let contents = workspace.workspace.provenance.read()?.into_inner();

        let workspace_manifest_document = match &workspace.storage {
            WorkspaceStorage::Script(script) => match script.source() {
                ScriptSource::Pep723(manifest) => {
                    ManifestDocument::from_script((**manifest).clone())
                        .expect("a loaded script must remain valid")
                }
                ScriptSource::CondaScript(manifest) => {
                    match ManifestDocument::from_conda_script((**manifest).clone()) {
                        Ok(document) => document,
                        Err(error) => {
                            return Err(Box::new(WithSourceCode {
                                error: TomlError::Generic(pixi_manifest::GenericError::new(
                                    error.to_string(),
                                )),
                                source: NamedSource::new(
                                    manifest.path().to_string_lossy(),
                                    Arc::from(contents.as_str()),
                                ),
                            })
                            .into());
                        }
                    }
                }
            },
            WorkspaceStorage::Project => {
                let toml = match DocumentMut::from_str(&contents) {
                    Ok(document) => TomlDocument::new(document),
                    Err(err) => {
                        return Err(Box::new(WithSourceCode {
                            source: NamedSource::new(
                                workspace.workspace.provenance.path.to_string_lossy(),
                                Arc::from(contents),
                            ),
                            error: TomlError::from(err),
                        })
                        .into());
                    }
                };
                match workspace.workspace.provenance.kind {
                    ManifestKind::Pyproject => ManifestDocument::PyProjectToml(toml),
                    ManifestKind::Pixi => ManifestDocument::PixiToml(toml),
                    ManifestKind::MojoProject => ManifestDocument::MojoProjectToml(toml),
                    ManifestKind::Pep723 | ManifestKind::CondaScript => {
                        unreachable!("script workspaces use script storage")
                    }
                }
            }
        };

        Ok(Self {
            original: Some(OriginalContent {
                manifest: workspace.workspace.value.clone(),
                source: contents.clone(),
            }),
            modified: false,

            workspace: Some(workspace),
            workspace_manifest_document,
            progress: None,
        })
    }

    /// Constructs a new workspace from the contents of a string. This
    /// workspace has no backing on disk until saved.
    pub fn from_template(
        manifest_path: PathBuf,
        contents: String,
    ) -> Result<Self, LoadManifestsError> {
        // Parse the document directly from the string.
        let toml = match DocumentMut::from_str(&contents) {
            Ok(document) => TomlDocument::new(document),
            Err(err) => {
                return Err(Box::new(WithSourceCode {
                    source: NamedSource::new(manifest_path.to_string_lossy(), Arc::from(contents)),
                    error: TomlError::from(err),
                })
                .into());
            }
        };

        // Parse the content into a workspace
        let workspace = Workspace::from_str(&manifest_path, &contents)?;

        let workspace_manifest_document = match workspace.workspace.provenance.kind {
            ManifestKind::Pyproject => ManifestDocument::PyProjectToml(toml),
            ManifestKind::Pixi => ManifestDocument::PixiToml(toml),
            ManifestKind::MojoProject => ManifestDocument::MojoProjectToml(toml),
            ManifestKind::Pep723 | ManifestKind::CondaScript => {
                unreachable!("templates cannot be scripts")
            }
        };

        Ok(Self {
            original: None,
            modified: true, // The content is not on disk yet, so we are in a modified state.

            workspace: Some(workspace),
            workspace_manifest_document,
            progress: None,
        })
    }

    /// Reports the progress of any solve, download or install this instance
    /// triggers. Without it the work runs silently.
    pub fn with_progress(mut self, progress: Arc<pixi_reporters::TopLevelProgress>) -> Self {
        self.progress = Some(progress);
        self
    }

    /// The progress reporter attached with [`Self::with_progress`], if any.
    pub fn progress(&self) -> Option<&Arc<pixi_reporters::TopLevelProgress>> {
        self.progress.as_ref()
    }

    /// Returns the kind of manifest this workspace is derived from.
    fn kind(&self) -> ManifestKind {
        self.workspace_manifest_document.kind()
    }

    /// Forget the platforms pixi picked for a script that declares none, so an
    /// edit sees the empty list the script actually has.
    ///
    /// A script's `platforms` are injected into the parsed manifest at load
    /// time, which makes them look declared to every mutation: an add would
    /// find the platform "already there" and write nothing. Nothing is lost by
    /// dropping them, since they are recomputed on the next load.
    pub fn forget_implicit_script_platforms(&mut self) {
        if !self
            .workspace
            .as_ref()
            .expect("workspace is not available")
            .script_platforms_are_implicit()
        {
            return;
        }
        self.workspace
            .as_mut()
            .expect("workspace is not available")
            .invalidate_environment_hosts();
        self.workspace
            .as_mut()
            .expect("workspace is not available")
            .workspace
            .value
            .workspace
            .platforms
            .clear();
        // `use_platform_composition` was set from the injected platforms. With
        // none left, an environment resolves its platform by subdir name, which
        // is what an empty `platforms` parses to.
        self.workspace
            .as_mut()
            .expect("workspace is not available")
            .workspace
            .value
            .workspace
            .use_platform_composition = true;
    }

    /// Returns a [`WorkspaceManifestMut`] which implements methods to modify a
    /// workspace manifest both in memory and on-disk.
    #[must_use]
    pub fn manifest(&mut self) -> WorkspaceManifestMut<'_> {
        let workspace = self.workspace.as_mut().expect("workspace is not available");
        workspace.invalidate_environment_hosts();
        WorkspaceManifestMut {
            workspace: &mut workspace.workspace.value,
            document: &mut self.workspace_manifest_document,
        }
    }

    /// Returns a reference to the in-memory representation of the workspace.
    ///
    /// Any previous changes made to the workspace are reflected in the returned
    /// value.
    pub fn workspace(&self) -> &Workspace {
        self.workspace.as_ref().expect("workspace is not available")
    }

    /// Returns a reference to the underlying workspace manifest document.
    pub fn document(&self) -> &ManifestDocument {
        &self.workspace_manifest_document
    }

    /// Maps workspace platform names to the [`TargetSelector`]s used to key
    /// their target tables (e.g. `--platform` arguments of `pixi add`).
    pub fn target_selectors_for_platforms(
        &self,
        platforms: &[PixiPlatformName],
    ) -> Vec<TargetSelector> {
        let workspace = &self.workspace().workspace.value.workspace;
        platforms
            .iter()
            .map(|name| workspace.target_selector_for_platform(name))
            .collect()
    }

    /// An internal method to save the changes to the workspace manifest to disk
    /// without consuming the instance.
    ///
    /// This is useful if an operation needs to save the changes but still needs
    /// to continue the modification. The changes are reverted when the
    /// instance is dropped without calling [`Self::save`].
    pub async fn save_inner(&mut self) -> Result<(), std::io::Error> {
        let manifest_path = self.workspace().workspace.provenance.path.clone();
        let new_contents = self
            .workspace_manifest_document
            .render()
            .map_err(std::io::Error::other)?;
        pixi_utils::atomic_write::atomic_write(&manifest_path, new_contents).await?;
        self.modified = true;

        if let WorkspaceStorage::Script(script) = &mut self
            .workspace
            .as_mut()
            .expect("workspace is not available")
            .storage
        {
            let source = match script.source() {
                ScriptSource::Pep723(_) => {
                    let manifest = ScriptManifest::from_path(&manifest_path)
                        .map_err(std::io::Error::other)?
                        .ok_or_else(|| {
                            std::io::Error::other(
                                "saved script no longer contains a PEP 723 metadata block",
                            )
                        })?;
                    ScriptSource::Pep723(Box::new(manifest))
                }
                ScriptSource::CondaScript(_) => {
                    let manifest = CondaScriptManifest::from_path(&manifest_path)
                        .map_err(std::io::Error::other)?
                        .ok_or_else(|| {
                            std::io::Error::other(
                                "saved script no longer contains a conda-script block",
                            )
                        })?;
                    ScriptSource::CondaScript(Box::new(manifest))
                }
            };
            script.replace_manifest(source);
        }
        Ok(())
    }

    /// Save the changes to the workspace manifest to disk and return the
    /// modified [`Workspace`].
    pub async fn save(mut self) -> Result<Workspace, std::io::Error> {
        self.save_inner().await?;
        Ok(self.workspace.take().expect("workspace is not available"))
    }

    /// Revert the changes made to the workspace manifest and returns the
    /// unmodified [`Workspace`].
    pub async fn revert(mut self) -> Result<Workspace, std::io::Error> {
        let mut workspace = self.workspace.take().expect("workspace is not available");
        if let Some(original) = self.original.take() {
            workspace.workspace.value = original.manifest;
            // Like `Drop`, only touch the file if the changes were written.
            if self.modified {
                pixi_utils::atomic_write::atomic_write(
                    &workspace.workspace.provenance.path,
                    original.source,
                )
                .await?;
            }
            workspace.invalidate_environment_hosts();
        }

        Ok(workspace)
    }

    /// Update the manifest with the given package specs, and upgrade the
    /// packages if possible
    ///
    /// 1. Modify the manifest with the given package specs, if no version is
    ///    given, use `no-pin` strategy
    /// 2. Update the lock file
    /// 3. Given packages without version restrictions will get a semver
    ///    restriction
    #[allow(clippy::too_many_arguments)]
    pub async fn update_dependencies(
        &mut self,
        match_specs: MatchSpecs,
        pypi_deps: PypiDeps,
        source_specs: SourceSpecs,
        no_install: bool,
        lock_file_update_config: &LockFileUsage,
        feature_name: &FeatureName,
        targets: &[TargetSelector],
        editable: bool,
        dry_run: bool,
        overwrite_behavior: DependencyOverwriteBehavior,
    ) -> Result<(Option<UpdateDeps>, Vec<SkippedPackage>), UpdateDependenciesError> {
        let (pending, skipped_packages) = self.stage_dependency_update(
            match_specs,
            pypi_deps,
            source_specs,
            feature_name,
            targets,
            editable,
            overwrite_behavior,
        )?;
        // Save Python-backed manifests before resolving so tools like `pixi
        // build` and `uv` observe the changes.
        if matches!(self.kind(), ManifestKind::Pyproject | ManifestKind::Pep723) {
            self.save_inner()
                .await
                .map_err(UpdateDependenciesError::SaveManifest)?;
        }

        if *lock_file_update_config != LockFileUsage::Update {
            return Ok((None, skipped_packages));
        }

        self.workspace().refresh_environment_hosts().await?;

        let original_lock_file = self
            .workspace()
            .load_lock_file()
            .await?
            .into_lock_file_or_empty_with_warning();
        let default_environment_is_affected = pending.affects_default;
        let unlocked_lock_file = self.unlock_dependency_update(&pending, &original_lock_file);
        // Held across the solve and install so the caller's summary output is
        // not written over bars that have finished but are still rendered.
        let _clear_progress = pixi_reporters::TopLevelProgress::clear_when_done(self.progress());

        let LockFileDerivedData {
            workspace: _, // We don't need the project here
            lock_file,
            package_cache,
            uv_context,
            updated_conda_prefixes,
            updated_pypi_prefixes,
            command_dispatcher,
            glob_hash_cache,
            io_concurrency_limit,
            build_caches,
            ..
        } = UpdateContext::builder(
            self.workspace(),
            self.workspace()
                .command_dispatcher_builder(self.progress.as_ref())?
                .finish(),
        )
        .with_lock_file(unlocked_lock_file)
        .with_no_install(no_install || dry_run)
        .finish()
        .await?
        .update()
        .await
        .map_err(|mut e| {
            if let UpdateLockFileError::SolveConda(SolveCondaEnvironmentError::SolveFailed {
                source,
                ..
            }) = &mut e
                && let MissingChannel(missing) = source.as_mut()
            {
                missing.advice = Some(format!(
                    "To add the missing channel to a workspace, use:\n\n  {}",
                    console::style(format!("pixi workspace channel add {}", missing.channel))
                        .bold(),
                ));
            }
            e
        })?;

        let implicit_constraints = self.finish_dependency_update(pending, &lock_file)?;

        // Save Python-backed manifests again after applying resolved constraints.
        if matches!(self.kind(), ManifestKind::Pyproject | ManifestKind::Pep723) {
            self.save_inner()
                .await
                .map_err(UpdateDependenciesError::SaveManifest)?;
        }

        // Re-wrap the derived data under the longer-lived workspace
        // reference.
        let mut updated_lock_file = LockFileDerivedData::from_input_lock_file(
            self.workspace(),
            lock_file,
            package_cache,
            command_dispatcher,
            glob_hash_cache,
        );
        updated_lock_file.updated_conda_prefixes = updated_conda_prefixes;
        updated_lock_file.updated_pypi_prefixes = updated_pypi_prefixes;
        updated_lock_file.uv_context = uv_context;
        updated_lock_file.io_concurrency_limit = io_concurrency_limit;
        updated_lock_file.build_caches = build_caches;
        if !dry_run {
            updated_lock_file.write_to_disk()?;
        }
        if !no_install
            && !dry_run
            && self.workspace().environments().len() == 1
            && default_environment_is_affected
        {
            updated_lock_file
                .install_after_edit(&self.workspace().default_environment())
                .await?;
        }

        let lock_file_diff =
            LockFileDiff::from_lock_files(&original_lock_file, &updated_lock_file.into_lock_file());

        Ok((
            Some(UpdateDeps {
                implicit_constraints,
                lock_file_diff,
            }),
            skipped_packages,
        ))
    }

    /// Stage ordinary dependency edits in memory without writing or solving. A caller
    /// can stage several target tables before solving them together.
    #[allow(clippy::too_many_arguments)]
    pub fn stage_dependency_update(
        &mut self,
        match_specs: MatchSpecs,
        pypi_deps: PypiDeps,
        source_specs: SourceSpecs,
        feature_name: &FeatureName,
        targets: &[TargetSelector],
        editable: bool,
        overwrite_behavior: DependencyOverwriteBehavior,
    ) -> Result<(PendingDependencyUpdate, Vec<SkippedPackage>), AddDependencyError> {
        let mut conda_specs_to_add_constraints_for = IndexMap::new();
        let mut pypi_specs_to_add_constraints_for = IndexMap::new();
        let mut conda_packages = HashSet::new();
        let mut pypi_packages = HashSet::new();
        let mut skipped_packages = Vec::new();
        let channel_config = self.workspace().channel_config();
        for (name, (spec, spec_type)) in match_specs {
            let (_, nameless_spec) = spec.into_nameless();
            let pixi_spec =
                PixiSpec::from_nameless_matchspec(nameless_spec.clone(), &channel_config);

            let outcome = self.manifest().add_dependency(
                &name,
                &pixi_spec,
                spec_type,
                targets,
                feature_name,
                overwrite_behavior,
            )?;
            match outcome {
                AddDependencyOutcome::Added => {
                    if nameless_spec.version.is_none() {
                        conda_specs_to_add_constraints_for
                            .insert(name.clone(), (spec_type, nameless_spec));
                    }
                    conda_packages.insert(name);
                }
                AddDependencyOutcome::AlreadyExists | AddDependencyOutcome::InheritsWorkspace => {
                    skipped_packages.push(SkippedPackage {
                        name: name.as_normalized().to_string(),
                        inherits_workspace: outcome == AddDependencyOutcome::InheritsWorkspace,
                    });
                }
            }
        }

        for (name, (spec, spec_type)) in source_specs {
            let pixi_spec = PixiSpec::from(spec);

            self.manifest().add_dependency(
                &name,
                &pixi_spec,
                spec_type,
                targets,
                feature_name,
                overwrite_behavior,
            )?;
        }

        for (name, (spec, pixi_spec, location)) in pypi_deps {
            let added = self.manifest().add_pep508_dependency(
                (&spec, pixi_spec.as_ref()),
                targets,
                feature_name,
                Some(editable),
                overwrite_behavior,
                location,
            )?;
            if added {
                if spec.version_or_url.is_none() {
                    pypi_specs_to_add_constraints_for
                        .insert(name.clone(), (spec, pixi_spec, location));
                }
                pypi_packages.insert(name.as_normalized().clone());
            } else {
                skipped_packages.push(SkippedPackage {
                    name: name.as_normalized().to_string(),
                    inherits_workspace: false,
                });
            }
        }

        let (affects_default, affected) = self.update_scope(feature_name, targets);
        Ok((
            PendingDependencyUpdate {
                affects_default,
                affected,
                feature: feature_name.clone(),
                targets: targets.to_vec(),
                editable,
                conda_pins: conda_specs_to_add_constraints_for,
                pypi_pins: pypi_specs_to_add_constraints_for,
                conda_packages,
                pypi_packages,
            },
            skipped_packages,
        ))
    }

    fn update_scope(
        &self,
        feature_name: &FeatureName,
        targets: &[TargetSelector],
    ) -> (bool, Vec<(String, PixiPlatformName)>) {
        let affected_environments = self
            .workspace()
            .environments()
            .iter()
            // Filter out any environment that does not contain the feature we modified
            .filter(|e| e.features().any(|f| f.name == *feature_name))
            // Expand the selection to also included any environment that shares the same solve
            // group
            .flat_map(|e| {
                GroupedEnvironment::from(e.clone())
                    .environments()
                    .collect_vec()
            })
            .unique()
            .collect_vec();
        let default_affected =
            affected_environments.contains(&self.workspace().default_environment());
        tracing::debug!(
            "environments affected by the add command: {}",
            affected_environments
                .iter()
                .map(|e| e.name())
                .format(", ")
                .to_string()
        );
        // The edited target tables apply to every workspace platform their
        // selector matches. `None` means "no selector given" (the default
        // target), which affects all platforms.
        let affected_platform_names: Option<HashSet<PixiPlatformName>> = (!targets.is_empty())
            .then(|| {
                self.workspace()
                    .workspace
                    .value
                    .workspace
                    .platforms
                    .iter()
                    .filter(|platform| targets.iter().any(|target| target.matches(platform)))
                    .map(|platform| platform.name().clone())
                    .collect()
            });
        let affect_environment_and_platforms = affected_environments
            .into_iter()
            // Create an iterator over all environment and platform combinations
            .flat_map(|e| e.platforms().into_iter().map(move |p| (e.clone(), p)))
            // Filter out any platform that is not affected by the changes.
            .filter(|(_, platform)| {
                affected_platform_names
                    .as_ref()
                    .is_none_or(|names| names.contains(platform))
            })
            .map(|(e, p)| (e.name().to_string(), p))
            .collect_vec();
        (default_affected, affect_environment_and_platforms)
    }

    /// Remove the selected packages from the lock preferences only in the environments
    /// and platforms that use the edited target.
    pub fn unlock_dependency_update(
        &self,
        pending: &PendingDependencyUpdate,
        lock: &LockFile,
    ) -> LockFile {
        self.workspace().unlock_packages(
            lock,
            &pending.conda_packages,
            &pending.pypi_packages,
            pending
                .affected
                .iter()
                .map(|(e, p)| (e.as_str(), p.clone()))
                .collect(),
        )
    }

    /// Replace temporary loose requirements with normal workspace pins from the solved lock.
    pub fn finish_dependency_update(
        &mut self,
        pending: PendingDependencyUpdate,
        lock_file: &LockFile,
    ) -> Result<HashMap<String, String>, AddDependencyError> {
        let mut implicit_constraints = HashMap::new();
        if !pending.conda_pins.is_empty() {
            let conda_constraints = self.update_conda_specs_from_lock_file(
                lock_file,
                pending.conda_pins,
                pending.affected.clone(),
                &pending.feature,
                &pending.targets,
            )?;
            implicit_constraints.extend(conda_constraints);
        }

        if !pending.pypi_pins.is_empty() {
            let pypi_constraints = self.update_pypi_specs_from_lock_file(
                lock_file,
                pending.pypi_pins,
                pending.affected,
                &pending.feature,
                &pending.targets,
                pending.editable,
            )?;
            implicit_constraints.extend(pypi_constraints);
        }

        Ok(implicit_constraints)
    }

    // Take some conda and PyPI deps as Vecs of MatchSpecs and Requirements, and add them
    // for given platforms and a given feature
    pub fn add_specs(
        &mut self,
        conda_deps: Vec<MatchSpec>,
        pypi_deps: Vec<Requirement>,
        targets: &[TargetSelector],
        feature_name: &FeatureName,
    ) -> Result<(), AddSpecsError> {
        for spec in conda_deps {
            // Determine the name of the package to add
            let (name_matcher, spec) = spec.clone().into_nameless();
            let Some(name) = name_matcher.as_exact() else {
                return Err(AddSpecsError::WildcardDependency);
            };
            let spec = PixiSpec::from_nameless_matchspec(spec, &self.workspace().channel_config());
            self.manifest().add_dependency(
                name,
                &spec,
                SpecType::Run,
                // No platforms required as you can't define them in the yaml
                targets,
                feature_name,
                DependencyOverwriteBehavior::Overwrite,
            )?;
        }
        for requirement in pypi_deps {
            self.manifest().add_pep508_dependency(
                (&requirement, None),
                // No platforms required as you can't define them in the yaml
                targets,
                feature_name,
                None,
                DependencyOverwriteBehavior::Overwrite,
                None,
            )?;
        }
        Ok(())
    }

    /// Update the conda specs of newly added packages based on the contents of
    /// the updated lock file.
    fn update_conda_specs_from_lock_file(
        &mut self,
        updated_lock_file: &LockFile,
        conda_specs_to_add_constraints_for: IndexMap<PackageName, (SpecType, NamelessMatchSpec)>,
        affect_environment_and_platforms: Vec<(String, PixiPlatformName)>,
        feature_name: &FeatureName,
        targets: &[TargetSelector],
    ) -> Result<HashMap<String, String>, AddDependencyError> {
        let mut implicit_constraints = HashMap::new();

        // Determine the conda records that were affected by the add.
        let conda_records = affect_environment_and_platforms
            .into_iter()
            // Get all the conda and pypi records for the combination of environments and
            // platforms
            .filter_map(|(env, platform)| {
                let locked_env = updated_lock_file.environment(&env)?;
                let lock_platform = updated_lock_file.platform(&platform.to_string())?;
                locked_env.conda_repodata_records(lock_platform).ok()?
            })
            .flatten()
            .collect_vec();

        let channel_config = self.workspace().channel_config();
        for (name, (spec_type, spec)) in conda_specs_to_add_constraints_for {
            let mut pinning_strategy = self.workspace().config().pinning_strategy;

            // Edge case: some packages are a special case where we want to pin the minor
            // version by default. This is done to avoid early user confusion
            // when the minor version changes and environments magically start breaking.
            // This move a `>=3.13, <4` to a `>=3.13, <3.14` constraint.
            if NON_SEMVER_PACKAGES.contains(&name.as_normalized()) && pinning_strategy.is_none() {
                tracing::info!(
                    "Pinning {} to minor version by default",
                    name.as_normalized()
                );
                pinning_strategy = Some(PinningStrategy::Minor);
            }
            let version_constraint = pinning_strategy
                .unwrap_or_default()
                .determine_version_constraint(conda_records.iter().filter_map(|record| {
                    if record.package_record.name == name {
                        Some(record.package_record.version.version())
                    } else {
                        None
                    }
                }));

            if let Some(version_constraint) = version_constraint {
                implicit_constraints
                    .insert(name.as_source().to_string(), version_constraint.to_string());
                let spec = NamelessMatchSpec {
                    version: Some(version_constraint),
                    ..spec
                };

                let pixi_spec = PixiSpec::from_nameless_matchspec(spec.clone(), &channel_config);

                self.manifest().add_dependency(
                    &name,
                    &pixi_spec,
                    spec_type,
                    targets,
                    feature_name,
                    DependencyOverwriteBehavior::Overwrite,
                )?;
            }
        }

        Ok(implicit_constraints)
    }

    /// Update the pypi specs of newly added packages based on the contents of
    /// the updated lock file.
    fn update_pypi_specs_from_lock_file(
        &mut self,
        updated_lock_file: &LockFile,
        pypi_specs_to_add_constraints_for: IndexMap<
            PypiPackageName,
            (
                Requirement,
                Option<PixiPypiSpec>,
                Option<PypiDependencyLocation>,
            ),
        >,
        affect_environment_and_platforms: Vec<(String, PixiPlatformName)>,
        feature_name: &FeatureName,
        targets: &[TargetSelector],
        editable: bool,
    ) -> Result<HashMap<String, String>, AddDependencyError> {
        let mut implicit_constraints = HashMap::new();

        let affect_environment_and_platforms = affect_environment_and_platforms
            .iter()
            .filter_map(|(env, platform)| {
                updated_lock_file
                    .environment(env)
                    .map(|e| (e, platform.clone()))
            })
            .collect_vec();

        let pypi_records = affect_environment_and_platforms
            // Get all the conda and pypi records for the combination of environments and
            // platforms
            .iter()
            .filter_map(|(env, platform)| {
                let lock_platform = env.lock_file().platform(&platform.to_string())?;
                env.pypi_packages(lock_platform)
            })
            .flatten()
            .collect_vec();

        let pinning_strategy = self
            .workspace()
            .config()
            .pinning_strategy
            .unwrap_or_default();

        // Determine the versions of the packages in the lock file
        for (name, (req, pixi_req, location)) in pypi_specs_to_add_constraints_for {
            let version_constraint = pinning_strategy.determine_version_constraint(
                pypi_records
                    .iter()
                    .filter_map(|data| {
                        if data.name() == name.as_normalized() {
                            data.version().and_then(|v| {
                                Version::from_str(&v.to_string(), ParseStrictness::Lenient).ok()
                            })
                        } else {
                            None
                        }
                    })
                    .collect_vec()
                    .iter(),
            );

            let version_spec = version_constraint
                .and_then(|spec| VersionSpecifiers::from_str(&spec.to_string()).ok());
            if let Some(version_spec) = version_spec {
                implicit_constraints.insert(name.as_source().to_string(), version_spec.to_string());
                let req = Requirement {
                    version_or_url: Some(VersionSpecifier(version_spec)),
                    ..req
                };

                self.manifest().add_pep508_dependency(
                    (&req, pixi_req.as_ref()),
                    targets,
                    feature_name,
                    Some(editable),
                    DependencyOverwriteBehavior::Overwrite,
                    location,
                )?;
            }
        }

        Ok(implicit_constraints)
    }
}

impl Drop for WorkspaceMut {
    fn drop(&mut self) {
        if let (Some(workspace), Some(original)) = (self.workspace.take(), self.original.take())
            && self.modified
        {
            let path = workspace.workspace.provenance.path;
            if let Err(err) = pixi_utils::atomic_write::atomic_write_sync(&path, &original.source) {
                tracing::error!(
                    "Failed to revert manifest changes to {}: {}",
                    path.display(),
                    err
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reverting changes that were never saved must not write the manifest.
    #[tokio::test]
    async fn revert_without_save_leaves_manifest_alone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("pixi.toml");
        fs_err::write(
            &path,
            "[workspace]\nname = \"test\"\nchannels = []\nplatforms = []\n",
        )
        .unwrap();
        let workspace = Workspace::from_path(&path).unwrap().modify().unwrap();

        fs_err::remove_file(&path).unwrap();
        workspace.revert().await.unwrap();
        assert!(!path.exists());
    }
}
