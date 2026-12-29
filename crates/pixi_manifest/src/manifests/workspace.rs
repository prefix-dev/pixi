use rattler_conda_types::ParseStrictness;
use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    hash::Hash,
    path::Path,
    str::FromStr,
};

use chrono::{DateTime, Utc};
use indexmap::{Equivalent, IndexMap, IndexSet};
use itertools::Itertools;
use miette::SourceCode;
use pixi_pypi_spec::{PixiPypiSpec, PypiPackageName};
use pixi_spec::PixiSpec;
use rattler_conda_types::{
    NamedChannelOrUrl, PackageName, ParseStrictness::Strict, ParseVersionError,
    ParseVersionSpecError, VersionSpec, VersionWithSource,
};
use toml_edit::Value;

use crate::{
    Activation, AddChannelOutcome, AddDependencyOutcome, CondaConstraints,
    DependencyOverwriteBehavior, ExcludeNewerConfig, ExcludeNewerEditError, ExcludeNewerExemption,
    GetFeatureError, KnownPreviewFlag, PixiPlatform, PixiPlatformError, PixiPlatformName,
    PlatformEdit, PlatformMove, Preview, PrioritizedChannel, PyPiConstraints,
    PypiDependencyLocation, SpecType, TargetSelector, Task, TaskName, TomlError, WorkspaceTarget,
    channel::channel_identity,
    consts,
    environment::{Environment, EnvironmentName, NewEnvironment},
    environments::Environments,
    error::{DependencyError, GenericError, UnknownFeature},
    feature::{Feature, FeatureName},
    manifests::document::ManifestDocument,
    solve_group::SolveGroups,
    to_options, to_target_options,
    toml::{
        ExternalWorkspaceProperties, FromTomlStr, PackageDefaults, TomlManifest,
        WorkspacePackageProperties,
    },
    utils::WithSourceCode,
    workspace::Workspace,
};

/// Holds the parsed content of the workspace part of a pixi manifest. This
/// describes the part related to the workspace only.
#[derive(Debug, Clone)]
pub struct WorkspaceManifest {
    /// Information about the project
    pub workspace: Workspace,

    /// All the features defined in the project, including the implicit
    /// features synthesized for environments with inline content. Access
    /// from outside the crate goes through [`Self::all_features`] or
    /// [`Self::user_features`] so call sites choose a view deliberately.
    pub(crate) features: IndexMap<FeatureName, Feature>,

    /// All the environments defined in the project.
    pub environments: Environments,

    /// The solve groups that are part of the project.
    pub solve_groups: SolveGroups,

    /// The time relative `exclude-newer` cutoffs are resolved against, fixed
    /// at load so that every environment resolves them to the same time.
    pub loaded_at: DateTime<Utc>,

    /// In-memory conda constraints for all environments, including those with
    /// `no-default-feature = true`. Never written to the manifest.
    pub extra_constraints: CondaConstraints,

    /// In-memory PyPI constraints for all environments, including those with
    /// `no-default-feature = true`. Never written to the manifest.
    pub extra_pypi_constraints: PyPiConstraints,
}

impl Default for WorkspaceManifest {
    fn default() -> Self {
        Self {
            workspace: Workspace::default(),
            features: IndexMap::default(),
            environments: Environments::default(),
            solve_groups: SolveGroups::default(),
            loaded_at: Utc::now(),
            extra_constraints: CondaConstraints::default(),
            extra_pypi_constraints: PyPiConstraints::default(),
        }
    }
}

impl WorkspaceManifest {
    /// Parses a TOML string into a [`WorkspaceManifest`].
    pub fn from_toml_str_with_base_dir<S: AsRef<str> + SourceCode>(
        source: S,
        root_directory: &Path,
    ) -> Result<Self, WithSourceCode<TomlError, S>> {
        TomlManifest::from_toml_str(source.as_ref())
            .and_then(|manifest| {
                manifest.into_workspace_manifest(
                    ExternalWorkspaceProperties::default(),
                    PackageDefaults::default(),
                    root_directory,
                )
            })
            .map(|manifests| manifests.0)
            .map_err(|e| WithSourceCode { source, error: e })
    }

    /// Register the per-subdir platforms each environment and solve group
    /// composes from the platforms its features reference, so the composed
    /// names resolve for name-based consumers (lock keying, platform lookup).
    ///
    /// Only runs on the subdir-only `[system-requirements]` path; workspaces
    /// declaring inline-table platform entries match by name and need no composition.
    pub(crate) fn register_composed_platforms(&mut self) -> Result<(), TomlError> {
        if !self.workspace.use_platform_composition {
            return Ok(());
        }
        let declared = self.workspace.platforms.clone();
        let mut composed: IndexSet<PixiPlatform> = IndexSet::new();
        for environment in self.environments.iter() {
            let features = self.environment_features(environment);
            composed.extend(crate::platform_composition::combined_platforms(
                &features, &declared,
            )?);
        }
        for solve_group in self.solve_groups.iter() {
            let features = self.solve_group_features(solve_group);
            composed.extend(crate::platform_composition::combined_platforms(
                &features, &declared,
            )?);
        }
        self.workspace.platforms.extend(composed);
        Ok(())
    }

    /// The features that make up `environment`, including the default feature
    /// unless the environment opts out.
    fn environment_features(&self, environment: &Environment) -> Vec<&Feature> {
        let mut features: Vec<&Feature> = environment
            .features
            .iter()
            .filter_map(|name| self.features.get(name))
            .collect();
        if !environment.no_default_feature {
            features.push(self.default_feature());
        }
        features
    }

    /// The deduplicated features across every environment in `solve_group`.
    fn solve_group_features(&self, solve_group: &crate::solve_group::SolveGroup) -> Vec<&Feature> {
        let mut seen: HashSet<FeatureName> = HashSet::new();
        let mut features = Vec::new();
        for &index in &solve_group.environments {
            for feature in self.environment_features(&self.environments[index]) {
                if seen.insert(feature.name.clone()) {
                    features.push(feature);
                }
            }
        }
        features
    }

    /// Returns every feature, including the default feature, in manifest order.
    pub fn features(&self) -> &IndexMap<FeatureName, Feature> {
        &self.features
    }

    /// Returns the default feature.
    ///
    /// This is the feature that is added implicitly by the tables at the root
    /// of the project manifest.
    pub fn default_feature(&self) -> &Feature {
        self.features
            .get(&FeatureName::Default)
            .expect("default feature should always exist")
    }

    /// Returns a mutable reference to the default feature.
    pub(crate) fn default_feature_mut(&mut self) -> &mut Feature {
        self.features
            .get_mut(&FeatureName::Default)
            .expect("default feature should always exist")
    }

    /// Returns the mutable feature with the given name or `Err` if it does not
    /// exist.
    pub fn feature_mut(
        &mut self,
        name: &FeatureName,
    ) -> Result<&mut Feature, FeatureNotFoundError> {
        self.features
            .get_mut(name)
            .ok_or_else(|| FeatureNotFoundError(name.clone()))
    }

    /// Returns the mutable feature with the given name
    pub fn get_or_insert_feature_mut(&mut self, name: &FeatureName) -> &mut Feature {
        self.features
            .entry(name.clone())
            .or_insert_with(|| Feature::new(name.clone()))
    }

    /// Returns the default environment
    ///
    /// This is the environment that is added implicitly as the environment with
    /// only the default feature. The default environment can be overwritten
    /// by a environment named `default`.
    pub fn default_environment(&self) -> &Environment {
        let envs = &self.environments;
        envs.find(&EnvironmentName::Named(String::from(
            consts::DEFAULT_ENVIRONMENT_NAME,
        )))
        .or_else(|| envs.find(&EnvironmentName::Default))
        .expect("default environment should always exist")
    }

    /// Returns the environment with the given name or `None` if it does not
    /// exist.
    pub fn environment<Q>(&self, name: &Q) -> Option<&Environment>
    where
        Q: ?Sized + Hash + Equivalent<EnvironmentName>,
    {
        self.environments.find(name)
    }

    /// Returns a hashmap of the tasks that should run only the given platform.
    /// If the platform is `None`, only the default targets tasks are
    /// returned.
    pub fn tasks<'a>(
        &'a self,
        platform: Option<&'a PixiPlatform>,
        feature_name: &FeatureName,
    ) -> Result<HashMap<TaskName, &'a Task>, GetFeatureError> {
        Ok(self
            .features
            .get(feature_name)
            // Return error if feature does not exist
            .ok_or(GetFeatureError::FeatureDoesNotExist(feature_name.clone()))?
            .targets
            .resolve(platform)
            .rev()
            .flat_map(|target| target.tasks.iter())
            .map(|(name, task)| (name.clone(), task))
            .collect())
    }

    /// Returns whether the task `name` is declared in the target for
    /// `platform` itself. Unlike [`Self::tasks`], this ignores the tasks
    /// inherited from the default target.
    pub fn declares_task(
        &self,
        name: &TaskName,
        platform: Option<&PixiPlatform>,
        feature_name: &FeatureName,
    ) -> Result<bool, GetFeatureError> {
        Ok(self
            .features
            .get(feature_name)
            .ok_or(GetFeatureError::FeatureDoesNotExist(feature_name.clone()))?
            .targets
            .for_opt_target(platform.map(PixiPlatform::as_target_selector).as_ref())
            .is_some_and(|target| target.tasks.contains_key(name)))
    }

    /// Returns a mutable reference to a [`WorkspaceTarget`], creating it if
    /// needed.
    pub fn get_or_insert_target_mut(
        &mut self,
        target: Option<&TargetSelector>,
        name: Option<&FeatureName>,
    ) -> &mut WorkspaceTarget {
        let feature = match name {
            Some(feature) => self.get_or_insert_feature_mut(feature),
            None => self.default_feature_mut(),
        };
        feature.targets.for_opt_target_or_default_mut(target)
    }

    /// Returns a mutable reference to a [`WorkspaceTarget`]. Returns `None` if
    /// the target doesn't exist.
    pub fn target_mut(
        &mut self,
        target: Option<&TargetSelector>,
        name: &FeatureName,
    ) -> Option<&mut WorkspaceTarget> {
        self.feature_mut(name)
            .unwrap()
            .targets
            .for_opt_target_mut(target)
    }

    /// Returns the feature with the given name or `None` if it does not exist.
    pub fn feature<Q>(&self, name: &Q) -> Option<&Feature>
    where
        Q: ?Sized + Hash + Equivalent<FeatureName>,
    {
        self.features.get(name)
    }

    /// Every feature in the manifest, including the implicit features
    /// synthesized for environments with inline content. This is the view
    /// for resolution and other machinery that must see all feature content;
    /// use [`Self::user_features`] when feature names are shown to the user.
    pub fn all_features(&self) -> impl Iterator<Item = (&FeatureName, &Feature)> {
        self.features.iter()
    }

    /// The features the user declared in the manifest: every feature except
    /// the implicit ones synthesized for environments with inline content.
    /// Inline content belongs to its environment, so this is the view for
    /// anything that presents features to the user.
    pub fn user_features(&self) -> impl Iterator<Item = (&FeatureName, &Feature)> {
        self.features
            .iter()
            .filter(|(name, _)| !name.is_environment())
    }

    /// Returns the preview field of the project
    pub fn preview(&self) -> &Preview {
        &self.workspace.preview
    }

    /// Returns true if any of the features has pypi dependencies defined.
    ///
    /// This also returns true if the `pypi-dependencies` key is defined but
    /// empty.
    pub fn has_pypi_dependencies(&self) -> bool {
        self.features
            .values()
            .flat_map(|f| f.targets.targets())
            .any(|f| f.pypi_dependencies.is_some())
    }

    /// Returns default values for the external package properties.
    pub(crate) fn workspace_package_properties(&self) -> WorkspacePackageProperties {
        WorkspacePackageProperties {
            name: self.workspace.name.clone(),
            version: self.workspace.version.clone(),
            description: self.workspace.description.clone(),
            repository: self.workspace.repository.clone(),
            license: self.workspace.license.clone(),
            license_file: self.workspace.license_file.clone(),
            readme: self.workspace.readme.clone(),
            authors: self.workspace.authors.clone(),
            documentation: self.workspace.documentation.clone(),
            homepage: self.workspace.homepage.clone(),
            dependencies: self.workspace.dependencies.clone(),
            workspace_root: Some(self.workspace.root_directory.clone()),
        }
    }
}

/// The outcome of adding activation scripts to the manifest, used to report
/// what actually changed.
#[derive(Debug, Clone)]
pub struct ActivationScriptsChange {
    /// Scripts that were newly added.
    pub added: Vec<String>,
    /// Scripts that were already present. When appending these were left in
    /// place; when prepending they were moved to the front.
    pub already_present: Vec<String>,
}

/// The error for an activation removal whose feature does not exist, phrased
/// in terms of what the user passed: a missing environment, an environment
/// without inline activation, or a missing feature -- never the synthesized
/// environment feature, which is an implementation detail.
fn missing_activation_feature_error(
    workspace: &WorkspaceManifest,
    feature_name: &FeatureName,
    what: &'static str,
) -> ActivationEditError {
    match feature_name.environment_name() {
        Some(environment) if workspace.environments.find(environment).is_none() => {
            ActivationEditError::EnvironmentNotFound(environment.clone())
        }
        Some(_) => ActivationEditError::NoneDefined {
            what,
            location: ActivationLocation::new(None, feature_name),
        },
        None => ActivationEditError::FeatureNotFound(feature_name.clone()),
    }
}

/// The feature/target an activation edit applies to. Its [`Display`] is the
/// human-readable description used in error messages.
#[derive(Debug, Clone)]
pub struct ActivationLocation {
    pub feature_name: FeatureName,
    pub target: Option<TargetSelector>,
}

impl ActivationLocation {
    fn new(target: Option<&TargetSelector>, feature_name: &FeatureName) -> Self {
        Self {
            feature_name: feature_name.clone(),
            target: target.cloned(),
        }
    }
}

impl Display for ActivationLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.feature_name.is_default() {
            write!(f, "the default feature")?;
        } else {
            write!(f, "{}", self.feature_name.user_facing())?;
        }
        if let Some(target) = &self.target {
            write!(f, " and target '{target}'")?;
        }
        Ok(())
    }
}

/// Which ignore rules [`WorkspaceManifestMut::add_audit_ignore_rules`]
/// recorded and which were already listed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AuditIgnoreOutcome {
    pub added: Vec<crate::AuditIgnoreRule>,
    pub existing: Vec<crate::AuditIgnoreRule>,
}

/// An error while recording audit ignore rules.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum AuditIgnoreEditError {
    #[error(transparent)]
    InvalidRule(#[from] crate::InvalidAuditIgnoreRule),
    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// A mutable context that allows modifying the workspace manifest both in
/// memory and on disk.
pub struct WorkspaceManifestMut<'a> {
    pub workspace: &'a mut WorkspaceManifest,
    pub document: &'a mut ManifestDocument,
}

impl WorkspaceManifestMut<'_> {
    /// Add a task to the project.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn add_task(
        &mut self,
        name: TaskName,
        task: Task,
        platform: Option<&PixiPlatform>,
        feature_name: &FeatureName,
    ) -> Result<(), TaskEditError> {
        // A task inherited from the default target may be overridden for a
        // platform. A missing feature is created below.
        if self
            .workspace
            .declares_task(&name, platform, feature_name)
            .unwrap_or(false)
        {
            return Err(TaskEditError::AlreadyExists(name));
        }

        self.ensure_inline_environment(feature_name)?;

        // Refuse to write a task that refers to an environment that does not
        // exist, the manifest would fail to parse afterwards.
        for environment in task.referenced_environments() {
            if self.workspace.environments.find(environment).is_none() {
                return Err(TaskEditError::UnknownEnvironment(environment.clone()));
            }
        }

        // Add the task to the Toml manifest
        self.document
            .add_task(name.as_str(), task.clone(), platform, feature_name)?;

        // Add the task to the manifest
        self.workspace
            .get_or_insert_target_mut(
                platform.map(PixiPlatform::as_target_selector).as_ref(),
                Some(feature_name),
            )
            .tasks
            .insert(name, task);

        Ok(())
    }

    /// Remove a task from the project.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn remove_task(
        &mut self,
        name: TaskName,
        platform: Option<&PixiPlatform>,
        feature_name: &FeatureName,
    ) -> Result<(), TaskEditError> {
        if !self
            .workspace
            .declares_task(&name, platform, feature_name)?
        {
            return Err(TaskEditError::NotFound(name));
        }

        // Remove the task from the Toml manifest
        self.document
            .remove_task(name.as_str(), platform, feature_name)?;

        // Remove the task from the internal manifest. The lookup above already
        // established that the feature exists.
        self.workspace
            .feature_mut(feature_name)
            .expect("feature existence checked above")
            .targets
            .for_opt_target_mut(platform.map(PixiPlatform::as_target_selector).as_ref())
            .map(|target| target.tasks.remove(&name));

        Ok(())
    }

    /// Adds activation scripts to the manifest. Scripts that are already
    /// present are reported back instead of duplicated; with `prepend` they
    /// are moved to the front instead.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn add_activation_scripts(
        &mut self,
        scripts: Vec<String>,
        prepend: bool,
        target: Option<&TargetSelector>,
        feature_name: &FeatureName,
    ) -> Result<ActivationScriptsChange, TomlError> {
        self.ensure_inline_environment(feature_name)?;

        // Dedup the requested scripts, keeping the first occurrence.
        let scripts: Vec<String> = scripts.into_iter().unique().collect();

        let target_data = self
            .workspace
            .get_or_insert_target_mut(target, Some(feature_name));
        let existing = target_data
            .activation
            .as_ref()
            .and_then(|activation| activation.scripts.clone())
            .unwrap_or_default();

        let (already_present, added): (Vec<String>, Vec<String>) = scripts
            .iter()
            .cloned()
            .partition(|script| existing.contains(script));

        // Update the in-memory manifest.
        let list = target_data
            .activation
            .get_or_insert_with(Activation::default)
            .scripts
            .get_or_insert_with(Vec::new);
        if prepend {
            list.retain(|script| !scripts.contains(script));
            for (index, script) in scripts.iter().enumerate() {
                list.insert(index, script.clone());
            }
        } else {
            list.extend(added.iter().cloned());
        }

        // Update the TOML document.
        self.document
            .add_activation_scripts(&scripts, prepend, target, feature_name)?;

        Ok(ActivationScriptsChange {
            added,
            already_present,
        })
    }

    /// Removes activation scripts from the manifest. Errors when a script is
    /// not present in the given feature/target.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn remove_activation_scripts(
        &mut self,
        scripts: Vec<String>,
        target: Option<&TargetSelector>,
        feature_name: &FeatureName,
    ) -> Result<(), ActivationEditError> {
        const WHAT: &str = "activation scripts";
        let location = ActivationLocation::new(target, feature_name);
        if self.workspace.features.get(feature_name).is_none() {
            return Err(missing_activation_feature_error(
                self.workspace,
                feature_name,
                WHAT,
            ));
        }
        let target_data = self
            .workspace
            .feature_mut(feature_name)
            .expect("feature existence checked above")
            .targets
            .for_opt_target_mut(target)
            .ok_or_else(|| ActivationEditError::NoneDefined {
                what: WHAT,
                location: location.clone(),
            })?;

        let existing = target_data
            .activation
            .as_ref()
            .and_then(|activation| activation.scripts.as_ref());
        if let Some(missing) = scripts
            .iter()
            .find(|script| !existing.is_some_and(|existing| existing.contains(script)))
        {
            return Err(ActivationEditError::ScriptNotFound {
                script: missing.clone(),
                location,
            });
        }

        // Update the in-memory manifest, dropping emptied containers.
        if let Some(activation) = target_data.activation.as_mut()
            && let Some(list) = activation.scripts.as_mut()
        {
            list.retain(|script| !scripts.contains(script));
            if list.is_empty() {
                activation.scripts = None;
            }
        }
        if target_data
            .activation
            .as_ref()
            .is_some_and(|activation| activation.scripts.is_none() && activation.env.is_none())
        {
            target_data.activation = None;
        }

        // Update the TOML document.
        self.document
            .remove_activation_scripts(&scripts, target, feature_name)?;
        self.repair_activation_anchor(feature_name)?;

        Ok(())
    }

    /// Sets (inserts or overwrites) activation environment variables in the
    /// manifest.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn set_activation_env(
        &mut self,
        variables: Vec<(String, String)>,
        target: Option<&TargetSelector>,
        feature_name: &FeatureName,
    ) -> Result<(), TomlError> {
        self.ensure_inline_environment(feature_name)?;

        // Update the in-memory manifest.
        let env = self
            .workspace
            .get_or_insert_target_mut(target, Some(feature_name))
            .activation
            .get_or_insert_with(Activation::default)
            .env
            .get_or_insert_with(IndexMap::new);
        for (key, value) in &variables {
            env.insert(key.clone(), value.clone());
        }

        // Update the TOML document.
        for (key, value) in &variables {
            self.document
                .set_activation_env(key, value, target, feature_name)?;
        }

        Ok(())
    }

    /// Removes activation environment variables from the manifest. Errors when
    /// a variable is not present in the given feature/target.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn remove_activation_env(
        &mut self,
        keys: Vec<String>,
        target: Option<&TargetSelector>,
        feature_name: &FeatureName,
    ) -> Result<(), ActivationEditError> {
        const WHAT: &str = "activation environment variables";
        let location = ActivationLocation::new(target, feature_name);
        if self.workspace.features.get(feature_name).is_none() {
            return Err(missing_activation_feature_error(
                self.workspace,
                feature_name,
                WHAT,
            ));
        }
        let target_data = self
            .workspace
            .feature_mut(feature_name)
            .expect("feature existence checked above")
            .targets
            .for_opt_target_mut(target)
            .ok_or_else(|| ActivationEditError::NoneDefined {
                what: WHAT,
                location: location.clone(),
            })?;

        let existing = target_data
            .activation
            .as_ref()
            .and_then(|activation| activation.env.as_ref());
        if let Some(missing) = keys
            .iter()
            .find(|key| !existing.is_some_and(|existing| existing.contains_key(*key)))
        {
            return Err(ActivationEditError::EnvVarNotFound {
                key: missing.clone(),
                location,
            });
        }

        // Update the in-memory manifest, dropping emptied containers.
        if let Some(activation) = target_data.activation.as_mut()
            && let Some(env) = activation.env.as_mut()
        {
            env.retain(|key, _| !keys.contains(key));
            if env.is_empty() {
                activation.env = None;
            }
        }
        if target_data
            .activation
            .as_ref()
            .is_some_and(|activation| activation.scripts.is_none() && activation.env.is_none())
        {
            target_data.activation = None;
        }

        // Update the TOML document.
        for key in &keys {
            self.document
                .remove_activation_env(key, target, feature_name)?;
        }
        self.repair_activation_anchor(feature_name)?;

        Ok(())
    }

    /// After a removal, makes sure the emptied-table cleanup didn't take the
    /// feature or environment declaration with it: an environment entry must
    /// stay parseable, and a feature that is still referenced by an
    /// environment must stay declared. An unreferenced feature whose manifest
    /// table is now empty is dropped from the in-memory manifest as well, so
    /// an add-then-remove round trip leaves no stub behind.
    fn repair_activation_anchor(&mut self, feature_name: &FeatureName) -> Result<(), TomlError> {
        match feature_name {
            FeatureName::Default => {}
            FeatureName::Environment(name) => {
                self.document
                    .ensure_environment_has_features(name.as_str())?;
            }
            FeatureName::Named(_) => {
                if !self.document.feature_table_is_empty(feature_name) {
                    return Ok(());
                }
                let referenced = self
                    .workspace
                    .environments
                    .iter()
                    .any(|environment| environment.features.contains(feature_name));
                if referenced {
                    self.document.ensure_feature_table(feature_name)?;
                } else {
                    self.workspace.features.shift_remove(feature_name);
                    self.document.remove_feature(feature_name)?;
                }
            }
        }
        Ok(())
    }

    /// Adds an environment to the workspace. Overwrites the entry if it already
    /// exists.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn add_environment(
        &mut self,
        environment: NewEnvironment,
    ) -> Result<(), EnvironmentEditError> {
        // Make sure the features exist and can be referenced
        for feature in environment.features.iter().flatten() {
            if self
                .workspace
                .features
                .get(&FeatureName::from(feature.as_str()))
                .is_none()
            {
                return Err(UnknownFeature::new(feature.to_string(), &*self.workspace).into());
            }
        }

        self.document.add_environment(environment.clone())?;

        let NewEnvironment {
            name,
            features,
            solve_group,
            no_default_feature,
        } = environment;

        let environment_idx = self.workspace.environments.add(Environment {
            name: EnvironmentName::Named(name),
            features: features
                .unwrap_or_default()
                .into_iter()
                .map(FeatureName::from)
                .collect(),
            solve_group: None,
            no_default_feature,
        });

        if let Some(solve_group) = solve_group {
            self.workspace
                .solve_groups
                .add(solve_group, environment_idx);
        }

        Ok(())
    }

    /// Replaces the features of an existing environment while preserving all
    /// other content of its manifest entry, in particular content defined
    /// inline on the environment. The feature synthesized for inline content
    /// is kept in memory but never written to the manifest.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn update_environment_features(
        &mut self,
        name: &EnvironmentName,
        features: Vec<FeatureName>,
    ) -> Result<(), EnvironmentEditError> {
        // Make sure the referenced features exist
        for feature in &features {
            if !feature.is_environment() && self.workspace.features.get(feature).is_none() {
                return Err(UnknownFeature::new(feature.to_string(), &*self.workspace).into());
            }
        }

        let Some(environment) = self.workspace.environments.find(name) else {
            return Err(EnvironmentEditError::NotFound(name.clone()));
        };
        let solve_group = environment
            .solve_group
            .map(|idx| self.workspace.solve_groups[idx].name.clone());
        let no_default_feature = environment.no_default_feature;

        self.document.update_environment_features(
            name.as_str(),
            features
                .iter()
                .filter(|feature| !feature.is_environment())
                .map(|feature| feature.as_str().to_owned())
                .collect(),
        )?;

        let environment_idx = self.workspace.environments.add(Environment {
            name: name.clone(),
            features,
            solve_group: None,
            no_default_feature,
        });

        if let Some(solve_group) = solve_group {
            self.workspace
                .solve_groups
                .add(solve_group, environment_idx);
        }

        Ok(())
    }

    /// Removes an environment from the project.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn remove_environment(&mut self, name: &str) -> Result<bool, TomlError> {
        // Refuse to remove an environment that tasks still refer to, the
        // manifest would fail to parse afterwards. Tasks defined inline on the
        // environment are removed along with it.
        let referencing_tasks = self
            .workspace
            .features
            .values()
            .filter(|feature| feature.name.environment_name().map(|n| n.as_str()) != Some(name))
            .flat_map(|feature| feature.targets.targets())
            .flat_map(|target| &target.tasks)
            .filter(|(_, task)| task.referenced_environments().any(|e| e.as_str() == name))
            .map(|(task_name, _)| format!("'{}'", task_name.as_str()))
            .sorted()
            .dedup()
            .collect_vec();
        if !referencing_tasks.is_empty() {
            let referencing_tasks = referencing_tasks.join(", ");
            return Err(GenericError::new(format!(
                "cannot remove environment '{name}' because tasks refer to it: {referencing_tasks}"
            ))
            .with_help("remove these references first")
            .into());
        }

        // Remove the environment from the TOML document
        if !self.document.remove_environment(name)? {
            return Ok(false);
        }

        // Remove the environment from the internal manifest
        let environment_idx = self
            .workspace
            .environments
            .by_name
            .shift_remove(name)
            .expect("environment should exist");

        // Remove the environment from the solve groups
        self.workspace
            .solve_groups
            .iter_mut()
            .for_each(|group| group.environments.retain(|&idx| idx != environment_idx));

        Ok(true)
    }

    /// Removes a feature from the project. The feature is automatically
    /// removed from all environments that use it.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    ///
    /// Returns the list of environments that were modified. Errors when the
    /// feature does not exist.
    pub fn remove_feature(
        &mut self,
        feature_name: &FeatureName,
    ) -> Result<Vec<EnvironmentName>, EnvironmentEditError> {
        if feature_name.is_default() {
            return Err(EnvironmentEditError::RemoveDefaultFeature);
        }

        if self.workspace.features.get(feature_name).is_none() {
            return Err(GetFeatureError::FeatureDoesNotExist(feature_name.clone()).into());
        }

        self.workspace.features.shift_remove(feature_name);

        // Find all environments that use this feature and update them
        let environments_using_feature: Vec<_> = self
            .workspace
            .environments
            .iter()
            .filter(|env| env.features.contains(feature_name))
            .cloned()
            .collect();

        for env in &environments_using_feature {
            let updated_features: Vec<FeatureName> = env
                .features
                .iter()
                .filter(|f| *f != feature_name)
                .cloned()
                .collect();

            let solve_group = env
                .solve_group
                .map(|idx| self.workspace.solve_groups[idx].name.clone());

            // Update the environment's feature list, minus the removed
            // feature, without touching the rest of the entry. The feature
            // synthesized for inline content is implicit and never written.
            self.document.update_environment_features(
                env.name.as_str(),
                updated_features
                    .iter()
                    .filter(|f| !f.is_environment())
                    .map(|f| f.as_str().to_owned())
                    .collect(),
            )?;

            let environment_idx = self.workspace.environments.add(Environment {
                name: env.name.clone(),
                features: updated_features,
                solve_group: None,
                no_default_feature: env.no_default_feature,
            });

            if let Some(solve_group) = solve_group {
                self.workspace
                    .solve_groups
                    .add(solve_group, environment_idx);
            }
        }

        // Remove the feature from the TOML document
        self.document.remove_feature(feature_name)?;

        let modified_environments = environments_using_feature
            .iter()
            .map(|env| env.name.clone())
            .collect();

        Ok(modified_environments)
    }

    fn known_platform_names(&self) -> HashSet<PixiPlatformName> {
        self.workspace
            .workspace
            .platforms
            .iter()
            .map(|p| p.name().clone())
            .collect()
    }

    /// Declare or replace workspace platforms, returning an outcome for every
    /// requested platform. Replacements keep their declaration position.
    pub fn add_workspace_platforms(
        &mut self,
        platforms: &IndexSet<PixiPlatform>,
    ) -> Result<IndexMap<PixiPlatform, PlatformAddOutcome>, PlatformEditError> {
        for incoming in platforms {
            if let Some(existing) = self.workspace.workspace.platforms.get(incoming)
                && (existing.is_subdir_platform() || incoming.is_subdir_platform())
                && !existing.has_same_definition(incoming)
            {
                return Err(PixiPlatformError::IsSubdirPlatform.into());
            }
        }
        let legacy_subdirs = self.workspace.workspace.must_migrate.then(|| {
            self.workspace
                .workspace
                .platforms
                .iter()
                .map(PixiPlatform::subdir)
                .collect::<HashSet<_>>()
        });

        let mut outcomes = IndexMap::with_capacity(platforms.len());
        for incoming in platforms {
            // Pending legacy migrations synthesize names and virtual packages.
            // Re-adding the original bare subdir must not undo that migration.
            let legacy_reference = incoming.is_subdir_platform()
                && legacy_subdirs
                    .as_ref()
                    .is_some_and(|subdirs| subdirs.contains(&incoming.subdir()));
            let outcome = if legacy_reference {
                PlatformAddOutcome::Unchanged
            } else if let Some(existing) = self.workspace.workspace.platforms.get(incoming) {
                if existing.has_same_definition(incoming) {
                    PlatformAddOutcome::Unchanged
                } else {
                    let previous = self
                        .workspace
                        .workspace
                        .platforms
                        .replace(incoming.clone())
                        .expect("platform was just located");
                    PlatformAddOutcome::Replaced { previous }
                }
            } else {
                self.workspace.workspace.platforms.insert(incoming.clone());
                PlatformAddOutcome::Added
            };
            outcomes.insert(incoming.clone(), outcome);
        }

        if outcomes
            .values()
            .all(|outcome| matches!(outcome, PlatformAddOutcome::Unchanged))
        {
            return Ok(outcomes);
        }

        let changed_non_subdir = outcomes.iter().any(|(platform, outcome)| {
            !platform.is_subdir_platform() && !matches!(outcome, PlatformAddOutcome::Unchanged)
        });
        if changed_non_subdir {
            self.workspace.workspace.use_platform_composition = false;
        }
        let was_migrating = self.workspace.workspace.must_migrate;
        migrate_system_requirements::commit_if_needed(self, changed_non_subdir)?;

        let added = outcomes.iter().filter_map(|(platform, outcome)| {
            matches!(outcome, PlatformAddOutcome::Added).then_some(platform)
        });
        if self.workspace.workspace.must_migrate {
            // Keep the legacy on-disk system requirements authoritative.
            self.append_subdir_platforms_toml(added)?;
        } else if was_migrating {
            self.rewrite_workspace_platforms_toml()?;
        } else {
            for (platform, outcome) in &outcomes {
                if matches!(outcome, PlatformAddOutcome::Replaced { .. }) {
                    let index = self
                        .workspace
                        .workspace
                        .platforms
                        .get_index_of(platform)
                        .expect("replacement remains declared");
                    self.replace_workspace_platform_value(index, platform)?;
                }
            }
            self.append_workspace_platforms_toml(added)?;
        }

        Ok(outcomes)
    }

    /// Append `new_platforms` to the `platforms` array as bare subdir strings,
    /// leaving the existing entries untouched. Used while the legacy
    /// `[system-requirements]` migration is still pending, where every added
    /// platform is a subdir-platform.
    fn append_subdir_platforms_toml<'a>(
        &mut self,
        new_platforms: impl IntoIterator<Item = &'a PixiPlatform>,
    ) -> Result<(), TomlError> {
        let array = self
            .document
            .get_array_mut("platforms", &Default::default())?;
        for platform in new_platforms {
            pixi_toml_edit::push_array_element(array, platform.subdir().to_string().into());
        }
        Ok(())
    }

    /// Append `new_platforms` to the `platforms` array in their existing
    /// in-memory shape (string entries for subdir platforms, inline-table entries
    /// otherwise), leaving the entries already in the document untouched so their
    /// order, formatting, and comments are preserved. Used for steady-state
    /// `add` once any legacy migration has settled.
    fn append_workspace_platforms_toml<'a>(
        &mut self,
        new_platforms: impl IntoIterator<Item = &'a PixiPlatform>,
    ) -> Result<(), TomlError> {
        let array = self
            .document
            .get_array_mut("platforms", &Default::default())?;
        for platform in new_platforms {
            pixi_toml_edit::push_array_element(
                array,
                crate::toml::platform::pixi_platform_to_toml_value(platform),
            );
        }
        Ok(())
    }

    /// Rewrite the `platforms` array in the TOML document from the current
    /// in-memory workspace state, preserving declaration order. Each entry is
    /// emitted as a string entry for subdir platforms and as an inline-table entry
    /// otherwise (custom name and/or declared virtual packages). Reserved
    /// for the legacy migration commit, where every entry changes shape;
    /// steady-state edits use the in-place helpers so they don't reflow the
    /// whole array.
    fn rewrite_workspace_platforms_toml(&mut self) -> Result<(), TomlError> {
        let entries: Vec<toml_edit::Value> = self
            .workspace
            .workspace
            .platforms
            .iter()
            .map(crate::toml::platform::pixi_platform_to_toml_value)
            .collect();

        let array = self
            .document
            .get_array_mut("platforms", &Default::default())?;
        array.clear();
        array.extend(entries);
        Ok(())
    }

    /// Add platforms (by name) to a feature, skipping any the feature already
    /// lists. Returns the names that were actually added.
    fn add_feature_platforms(
        &mut self,
        mut platforms: IndexSet<PixiPlatformName>,
        feature_name: &FeatureName,
    ) -> Result<IndexSet<PixiPlatformName>, TomlError> {
        if feature_name.is_default() {
            return Ok(IndexSet::new());
        }

        let known_platform_names: HashSet<PixiPlatformName> = self.known_platform_names();
        platforms.retain(|pn| known_platform_names.contains(pn));

        let feature_platforms = self
            .workspace
            .get_or_insert_feature_mut(feature_name)
            .platforms_mut();
        let added: IndexSet<PixiPlatformName> = platforms
            .into_iter()
            .filter(|pn| !feature_platforms.contains(pn))
            .collect();
        feature_platforms.extend(added.iter().cloned());

        // Update TOML document feature platforms
        let array = self.document.get_array_mut("platforms", feature_name)?;
        for platform_name in &added {
            pixi_toml_edit::push_array_element(array, platform_name.as_str().into());
        }

        Ok(added)
    }

    /// Apply a [`PlatformEdit`] to the workspace platform identified by
    /// `name`. Fails if the platform is unknown, or if the edit would violate
    /// the subdir-platform invariant (see [`PixiPlatform::apply_edit`]). An
    /// edit that renames the platform (collapsing to a bare subdir or
    /// recomputing the synthesised name) is propagated to every feature that
    /// references it.
    pub fn edit_workspace_platform(
        &mut self,
        name: &PixiPlatformName,
        edit: PlatformEdit,
    ) -> Result<(), PlatformEditError> {
        let (index, original) = self
            .workspace
            .workspace
            .platforms
            .iter()
            .enumerate()
            .find(|(_, p)| p.name() == name)
            .ok_or_else(|| PlatformEditError::NotFound(name.clone()))?;
        let mut updated = original.clone();

        // The edit only matters if it actually changes the platform; a no-op
        // edit (e.g. removing an absent VP) must leave the document untouched.
        // `PixiPlatform`'s `Eq` is by name alone, so compare the fields an edit
        // can change explicitly. The name only changes as a consequence of a
        // VP/subdir change, so it needs no separate comparison here.
        let before = updated.clone();
        updated.apply_edit(edit)?;
        if updated.subdir() == before.subdir()
            && updated.manifest_virtual_package_records()
                == before.manifest_virtual_package_records()
        {
            return Ok(());
        }

        // A rename onto another declared platform would leave two entries with
        // one name in the document, which no longer loads.
        let renamed = updated.name();
        if renamed != name
            && self
                .workspace
                .workspace
                .platforms
                .iter()
                .any(|platform| platform.name() == renamed)
        {
            return Err(PlatformEditError::EditRenamesOntoExisting {
                name: name.clone(),
                renamed: renamed.clone(),
            });
        }

        // A pending legacy migration re-renders the whole array (every subdir
        // entry becomes an inline-table entry and `[system-requirements]` drops out),
        // so the in-memory set and the document diverge. Capture this before
        // `commit_if_needed` clears the flag.
        let was_migrating = self.workspace.workspace.must_migrate;

        // An edit that yields a non-subdir platform leaves the workspace no
        // longer subdir-only: match platforms by name instead of composing.
        if !updated.is_subdir_platform() {
            self.workspace.workspace.use_platform_composition = false;
        }

        // The edit may rename the platform (collapsing to a bare subdir or
        // recomputing the synthesised name), and the set is keyed by name, so
        // replace the entry at its existing index to keep the set order.
        let new_name = updated.name().clone();

        self.workspace.workspace.platforms.shift_remove_index(index);
        self.workspace
            .workspace
            .platforms
            .shift_insert(index, updated.clone());

        if &new_name != name {
            self.rename_feature_platform_references(name, &new_name)?;
        }

        // A real edit of a platform with custom virtual packages commits a pending
        // legacy migration: the on-disk subdir entry becomes an inline-table entry
        // and the `[system-requirements]` tables drop out.
        migrate_system_requirements::commit_if_needed(self, true)?;

        if was_migrating {
            // The migration rebuilt the whole platform set; re-render it.
            self.rewrite_workspace_platforms_toml()?;
        } else {
            // Otherwise only this one entry changed: rewrite it in place so the
            // array keeps its order and on-disk formatting.
            self.replace_workspace_platform_value(index, &updated)?;
        }
        Ok(())
    }

    /// Move the workspace platform `name` to a new position relative to the
    /// others, as described by `target`. Order is selection priority, so this
    /// is how a user promotes or demotes a platform. A move that wouldn't change
    /// the order leaves the document untouched. Errors if `name`, or a
    /// `Before`/`After` anchor, isn't a declared workspace platform.
    pub fn move_workspace_platform(
        &mut self,
        name: &PixiPlatformName,
        target: &PlatformMove,
    ) -> Result<(), PlatformEditError> {
        let platforms = &self.workspace.workspace.platforms;
        let from = platforms
            .iter()
            .position(|p| p.name() == name)
            .ok_or_else(|| PlatformEditError::NotFound(name.clone()))?;

        if let PlatformMove::Before(anchor) | PlatformMove::After(anchor) = target {
            if anchor == name {
                return Err(PlatformEditError::MoveRelativeToItself(name.clone()));
            }
            if !platforms.iter().any(|p| p.name() == anchor) {
                return Err(PlatformEditError::NotFound(anchor.clone()));
            }
        }

        // Remove first, then resolve the destination against the reduced set so
        // `Before`/`After` land relative to the anchor's post-removal index.
        let platform = self
            .workspace
            .workspace
            .platforms
            .shift_remove_index(from)
            .expect("index was just located");
        let reduced = &self.workspace.workspace.platforms;
        let to = match target {
            PlatformMove::ToTop => 0,
            PlatformMove::ToBottom => reduced.len(),
            PlatformMove::Before(anchor) => anchor_index(reduced, anchor),
            PlatformMove::After(anchor) => anchor_index(reduced, anchor) + 1,
        };
        self.workspace
            .workspace
            .platforms
            .shift_insert(to, platform);

        if from == to {
            return Ok(());
        }

        if self.workspace.workspace.must_migrate {
            return Ok(self.rewrite_workspace_platforms_toml()?);
        }
        let array = self
            .document
            .get_array_mut("platforms", &Default::default())?;
        pixi_toml_edit::move_array_element(array, from, to);
        Ok(())
    }

    /// Rewrite the `index`th entry of the workspace `platforms` array from
    /// `platform`, preserving that entry's surrounding whitespace so the
    /// array's layout and the other entries stay untouched.
    fn replace_workspace_platform_value(
        &mut self,
        index: usize,
        platform: &PixiPlatform,
    ) -> Result<(), TomlError> {
        let value = crate::toml::platform::pixi_platform_to_toml_value(platform);
        let array = self
            .document
            .get_array_mut("platforms", &Default::default())?;
        if index < array.len() {
            // `Array::replace` keeps the decor of the replaced element.
            array.replace(index, value);
        }
        Ok(())
    }

    /// Rename every feature's `platforms` reference from `old` to `new`, in the
    /// in-memory model and the TOML document. The default feature is skipped:
    /// its platforms are the workspace-level definitions, re-rendered elsewhere.
    fn rename_feature_platform_references(
        &mut self,
        old: &PixiPlatformName,
        new: &PixiPlatformName,
    ) -> Result<(), TomlError> {
        let affected: Vec<FeatureName> = self
            .workspace
            .features
            .iter()
            .filter(|(feature_name, feature)| {
                !feature_name.is_default()
                    && feature
                        .platforms
                        .as_ref()
                        .is_some_and(|platforms| platforms.contains(old))
            })
            .map(|(feature_name, _)| feature_name.clone())
            .collect();

        for feature_name in affected {
            if let Some(platforms) = self
                .workspace
                .features
                .get_mut(&feature_name)
                .and_then(|feature| feature.platforms.as_mut())
            {
                *platforms = platforms
                    .iter()
                    .map(|name| {
                        if name == old {
                            new.clone()
                        } else {
                            name.clone()
                        }
                    })
                    .collect();
            }

            let array = self.document.get_array_mut("platforms", &feature_name)?;
            for item in array.iter_mut() {
                if item.as_str() == Some(old.as_str()) {
                    // Keep the decor so spacing and comments around the
                    // renamed entry survive.
                    let decor = item.decor().clone();
                    *item = toml_edit::Value::from(new.as_str());
                    *item.decor_mut() = decor;
                }
            }
        }
        Ok(())
    }

    /// Add or replace workspace platforms and add them to a non-default feature.
    /// Returns an outcome for every request; adding feature membership upgrades
    /// an unchanged workspace definition to [`PlatformAddOutcome::Added`].
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn add_platforms<'a>(
        &mut self,
        platforms: impl IntoIterator<Item = &'a PixiPlatform>,
        feature_name: &FeatureName,
    ) -> Result<IndexMap<PixiPlatform, PlatformAddOutcome>, PlatformEditError> {
        let pixi_platforms: IndexSet<PixiPlatform> = platforms.into_iter().cloned().collect();
        // Nothing to add (e.g. `pixi add <dep>` with no `--platform`): leave the
        // document untouched. Rewriting it here would flush the in-memory
        // `[system-requirements]` migration into `platforms` while leaving the
        // legacy table behind, yielding a manifest that no longer parses.
        if pixi_platforms.is_empty() {
            return Ok(IndexMap::new());
        }
        let mut outcomes = self.add_workspace_platforms(&pixi_platforms)?;
        self.ensure_inline_environment(feature_name)?;
        let platform_names: IndexSet<PixiPlatformName> =
            pixi_platforms.iter().map(|p| p.name().clone()).collect();
        let added_to_feature = self.add_feature_platforms(platform_names, feature_name)?;
        for (platform, outcome) in &mut outcomes {
            if matches!(outcome, PlatformAddOutcome::Unchanged)
                && added_to_feature.contains(platform.name())
            {
                *outcome = PlatformAddOutcome::Added;
            }
        }
        Ok(outcomes)
    }

    /// Remove platforms from the workspace and, optionally, from a non-default
    /// feature.
    pub fn remove_platforms<'a>(
        &mut self,
        platforms: impl IntoIterator<Item = &'a PixiPlatform>,
        feature_name: &FeatureName,
    ) -> Result<(), PlatformEditError> {
        let platform_names: IndexSet<PixiPlatformName> =
            platforms.into_iter().map(|p| p.name().clone()).collect();
        if feature_name.is_default() {
            self.remove_workspace_platforms(&platform_names)?;
        } else {
            self.remove_feature_platforms(platform_names, feature_name)?;
        }
        Ok(())
    }

    pub fn remove_workspace_platforms(
        &mut self,
        platforms: &IndexSet<PixiPlatformName>,
    ) -> Result<(), TomlError> {
        // Update Manifest platforms. Features keep their own platform lists
        // even if entries are no longer in the workspace default: a feature
        // explicitly listing `platforms = [...]` is an opt-in to that exact
        // set, not a derivation from the workspace.
        self.workspace
            .workspace
            .platforms
            .retain(|existing| !platforms.contains(existing.name()));

        // Update TOML document platforms. Retain-and-filter (rather than
        // clear-and-rebuild) so we preserve the user's quoting and spacing
        // for the entries that survive.
        let array = self
            .document
            .get_array_mut("platforms", &FeatureName::Default)?;
        pixi_toml_edit::retain_array_elements(array, |item| {
            let entry_name = if let Some(s) = item.as_str() {
                Some(s)
            } else if let Some(table) = item.as_inline_table() {
                table.get("name").and_then(|v| v.as_str())
            } else {
                None
            };
            match entry_name {
                Some(name) => !platforms.iter().any(|pn| pn.as_str() == name),
                None => true, // unexpected shape -- leave it alone
            }
        });

        Ok(())
    }

    pub fn remove_feature_platforms(
        &mut self,
        platforms: IndexSet<PixiPlatformName>,
        feature_name: &FeatureName,
    ) -> Result<(), PlatformEditError> {
        if feature_name.is_default() {
            return Ok(());
        }

        // Error early if the user asked to remove a platform the feature does
        // not declare. We check against the feature's own platform list rather
        // than the workspace because features may opt in to platforms that the
        // workspace default does not include.
        let feature_platforms: HashSet<PixiPlatformName> = self
            .workspace
            .feature(feature_name)
            .and_then(|f| f.platforms.as_ref())
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        let missing: Vec<&PixiPlatformName> = platforms
            .iter()
            .filter(|pn| !feature_platforms.contains(*pn))
            .collect();
        if !missing.is_empty() {
            return Err(PlatformEditError::NotDeclaredByFeature {
                feature_name: feature_name.clone(),
                missing: missing.into_iter().cloned().collect(),
            });
        }

        // Update the feature platforms:
        self.workspace
            .get_or_insert_feature_mut(feature_name)
            .platforms_mut()
            .retain(|p| !platforms.contains(p));

        // Update TOML document feature platforms
        let array = self.document.get_array_mut("platforms", feature_name)?;
        pixi_toml_edit::retain_array_elements(array, |item| {
            item.as_str()
                .map(|s| !platforms.iter().any(|pn| pn.as_str() == s))
                .unwrap_or(true)
        });

        Ok(())
    }

    /// Ensures that the environment backing a synthesized environment feature
    /// exists so that inline content can be written to it. A missing
    /// environment is created on the fly, including the default feature; the
    /// shorthand manifest forms are converted to an explicit table first.
    fn ensure_inline_environment(&mut self, feature_name: &FeatureName) -> Result<(), TomlError> {
        let Some(name) = feature_name.environment_name() else {
            return Ok(());
        };

        self.document.ensure_environment_is_table(name.as_str())?;

        match self.workspace.environments.find(name) {
            None => {
                self.workspace.environments.add(Environment {
                    name: name.clone(),
                    features: vec![feature_name.clone()],
                    solve_group: None,
                    no_default_feature: false,
                });
            }
            Some(environment) if !environment.features.contains(feature_name) => {
                let mut environment = environment.clone();
                environment.features.insert(0, feature_name.clone());
                self.workspace.environments.add(environment);
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// Add a pixi spec to the manifest
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn add_dependency(
        &mut self,
        name: &rattler_conda_types::PackageName,
        spec: &PixiSpec,
        spec_type: SpecType,
        targets: &[TargetSelector],
        feature_name: &FeatureName,
        overwrite_behavior: DependencyOverwriteBehavior,
    ) -> Result<AddDependencyOutcome, AddDependencyError> {
        self.ensure_inline_environment(feature_name)?;
        let mut any_added = false;
        let mut any_inherited = false;
        for target in to_target_options(targets) {
            // An entry that inherits from `[workspace.dependencies]` stays as
            // it is unless the new spec pins something down explicitly:
            // rewriting the marker with a concrete spec would silently
            // disconnect the entry from the workspace pool. This keeps
            // `pixi upgrade` and bare `pixi add` from clobbering inherited
            // entries.
            if !spec.has_version_spec()
                && !spec.is_source()
                && self.document.dependency_inherits_workspace(
                    name,
                    spec_type,
                    target.as_ref(),
                    feature_name,
                )
            {
                any_inherited = true;
                continue;
            }
            match self
                .workspace
                .get_or_insert_target_mut(target.as_ref(), Some(feature_name))
                .try_add_dependency(name, spec, spec_type, overwrite_behavior)
            {
                Ok(true) => {
                    self.document.add_dependency(
                        name,
                        spec,
                        spec_type,
                        target.as_ref(),
                        feature_name,
                    )?;
                    any_added = true;
                }
                Ok(false) => {}
                Err(e) => return Err(e.into()),
            };
        }
        Ok(if any_added {
            AddDependencyOutcome::Added
        } else if any_inherited {
            AddDependencyOutcome::InheritsWorkspace
        } else {
            AddDependencyOutcome::AlreadyExists
        })
    }

    /// Convert a (possibly absent) workspace platform name into the
    /// [`TargetSelector`] used to key target tables. For platforms whose name
    /// matches the conda subdir and that declare no virtual packages we use
    /// `Subdir(...)` so the in-memory key matches the natural `target.linux-64`
    /// TOML form; other platforms key under `Platform(name)`.
    fn platform_target_selector(
        &self,
        platform_name: Option<&PixiPlatformName>,
    ) -> Option<TargetSelector> {
        platform_name.map(|name| self.workspace.workspace.target_selector_for_platform(name))
    }

    /// Removes a dependency based on `SpecType`.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    ///
    /// Returns [`DependencyError::NoDependency`] if the dependency was not
    /// found on any of the requested platforms. Per-platform misses are
    /// tolerated as long as at least one platform contained the dependency.
    pub fn remove_dependency(
        &mut self,
        dep: &rattler_conda_types::PackageName,
        spec_type: SpecType,
        platforms: &[PixiPlatformName],
        feature_name: &FeatureName,
    ) -> Result<(), RemoveDependencyError> {
        if self.workspace.features.get(feature_name).is_none() {
            return Err(MissingTargetError::new(None, feature_name, consts::DEPENDENCIES).into());
        }
        let mut any_removed = false;
        for platform_name in to_options(platforms) {
            let selector = self.platform_target_selector(platform_name.as_ref());
            match self
                .workspace
                .target_mut(selector.as_ref(), feature_name)
                .ok_or_else(|| {
                    MissingTargetError::new(
                        platform_name.as_ref(),
                        feature_name,
                        consts::DEPENDENCIES,
                    )
                })?
                .remove_dependency(dep, spec_type)
            {
                Ok(_) => {
                    any_removed = true;
                }
                Err(DependencyError::NoDependency(_)) => {
                    // Tolerate per-platform misses; we only fail if no platform
                    // had the dependency.
                }
                Err(e) => return Err(e.into()),
            };
            self.document
                .remove_dependency(dep, spec_type, platform_name, feature_name)?;
        }
        if !any_removed {
            return Err(DependencyError::NoDependency(dep.as_normalized().into()).into());
        }
        Ok(())
    }

    /// Add a pypi requirement to the manifest.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn add_pep508_dependency(
        &mut self,
        (requirement, pixi_req): (&pep508_rs::Requirement, Option<&PixiPypiSpec>),
        targets: &[TargetSelector],
        feature_name: &FeatureName,
        editable: Option<bool>,
        overwrite_behavior: DependencyOverwriteBehavior,
        location: Option<PypiDependencyLocation>,
    ) -> Result<bool, AddDependencyError> {
        self.ensure_inline_environment(feature_name)?;
        let mut any_added = false;
        for target in to_target_options(targets) {
            match self
                .workspace
                .get_or_insert_target_mut(target.as_ref(), Some(feature_name))
                .try_add_pep508_dependency(requirement, pixi_req, editable, overwrite_behavior)
            {
                Ok(true) => {
                    self.document.add_pypi_dependency(
                        requirement,
                        pixi_req,
                        target.as_ref(),
                        feature_name,
                        editable,
                        location,
                    )?;
                    any_added = true;
                }
                Ok(false) => {}
                Err(e) => return Err(e.into()),
            };
        }
        Ok(any_added)
    }

    /// Removes a pypi dependency.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    ///
    /// Returns [`DependencyError::NoDependency`] if the dependency was not
    /// found on any of the requested platforms. Per-platform misses are
    /// tolerated as long as at least one platform contained the dependency.
    pub fn remove_pypi_dependency(
        &mut self,
        dep: &PypiPackageName,
        platforms: &[PixiPlatformName],
        feature_name: &FeatureName,
    ) -> Result<(), RemoveDependencyError> {
        if self.workspace.features.get(feature_name).is_none() {
            return Err(
                MissingTargetError::new(None, feature_name, consts::PYPI_DEPENDENCIES).into(),
            );
        }
        let mut any_removed = false;
        for platform_name in to_options(platforms) {
            let selector = self.platform_target_selector(platform_name.as_ref());
            match self
                .workspace
                .target_mut(selector.as_ref(), feature_name)
                .ok_or_else(|| {
                    MissingTargetError::new(
                        platform_name.as_ref(),
                        feature_name,
                        consts::PYPI_DEPENDENCIES,
                    )
                })?
                .remove_pypi_dependency(dep)
            {
                Ok(_) => {
                    any_removed = true;
                }
                Err(DependencyError::NoDependency(_) | DependencyError::NoPyPiDependencies) => {
                    // Tolerate per-platform misses; we only fail if no platform
                    // had the dependency.
                }
                Err(e) => return Err(e.into()),
            };
            self.document
                .remove_pypi_dependency(dep, platform_name, feature_name)?;
        }
        if !any_removed {
            return Err(DependencyError::NoDependency(dep.as_source().into()).into());
        }
        Ok(())
    }

    /// Adds the specified channels to the manifest.
    ///
    /// Channels are identified by their name, path or normalized URL, so a channel
    /// that is already listed is never added a second time. Metadata given
    /// for an existing channel overwrites its existing metadata, omitted
    /// metadata is kept. A channel repeated in `channels` counts at its first
    /// occurrence.
    ///
    /// Without `prepend`, new channels are appended in the given order and
    /// existing channels keep their position. With `prepend`, the given
    /// channels are placed at the front of the list in the given order,
    /// moving the existing ones, while the other channels keep their relative
    /// order.
    ///
    /// Returns what happened to each requested channel, in the given order
    /// without repetitions.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn add_channels(
        &mut self,
        channels: impl IntoIterator<Item = PrioritizedChannel>,
        feature_name: &FeatureName,
        prepend: bool,
    ) -> Result<Vec<(NamedChannelOrUrl, AddChannelOutcome)>, TomlError> {
        self.ensure_inline_environment(feature_name)?;

        let mut requested: IndexMap<NamedChannelOrUrl, PrioritizedChannel> = IndexMap::new();
        for channel in channels {
            requested
                .entry(channel_identity(&channel.channel))
                .or_insert(channel);
        }

        let current = if feature_name.is_default() {
            &mut self.workspace.workspace.channels
        } else {
            self.workspace
                .get_or_insert_feature_mut(feature_name)
                .channels_mut()
        };

        let entries: Vec<(NamedChannelOrUrl, PrioritizedChannel)> = current
            .iter()
            .map(|channel| {
                let key = channel_identity(&channel.channel);
                let channel = match requested.get(&key) {
                    Some(requested) => channel.merge_metadata(requested),
                    None => channel.clone(),
                };
                (key, channel)
            })
            .collect();
        let existing: HashSet<&NamedChannelOrUrl> = entries.iter().map(|(key, _)| key).collect();
        let new_channels: IndexSet<PrioritizedChannel> = if prepend {
            let mut block = IndexSet::new();
            for (key, channel) in &requested {
                if existing.contains(key) {
                    block.extend(
                        entries
                            .iter()
                            .filter(|(entry_key, _)| entry_key == key)
                            .map(|(_, entry)| entry.clone()),
                    );
                } else {
                    block.insert(channel.clone());
                }
            }
            block.extend(
                entries
                    .iter()
                    .filter(|(key, _)| !requested.contains_key(key))
                    .map(|(_, entry)| entry.clone()),
            );
            block
        } else {
            entries
                .iter()
                .map(|(_, entry)| entry.clone())
                .chain(
                    requested
                        .iter()
                        .filter(|(key, _)| !existing.contains(key))
                        .map(|(_, channel)| channel.clone()),
                )
                .collect()
        };
        let outcomes = requested
            .iter()
            .map(|(key, channel)| {
                let Some(old_index) = entries.iter().position(|(entry_key, _)| entry_key == key)
                else {
                    return (channel.channel.clone(), AddChannelOutcome::Added);
                };
                let updated = current.get_index(old_index) != Some(&entries[old_index].1);
                let moved = prepend
                    && new_channels
                        .iter()
                        .position(|entry| channel_identity(&entry.channel) == *key)
                        != Some(old_index);
                let outcome = match (moved, updated) {
                    (false, false) => AddChannelOutcome::Unchanged,
                    (true, false) => AddChannelOutcome::Moved,
                    (false, true) => AddChannelOutcome::Updated,
                    (true, true) => AddChannelOutcome::MovedAndUpdated,
                };
                (channel.channel.clone(), outcome)
            })
            .collect();
        *current = new_channels;

        // Mirror the edit in the TOML document. Existing entries are updated
        // and moved rather than rebuilt so they keep their formatting and
        // comments.
        let array = self.document.get_array_mut("channels", feature_name)?;
        let mut keys: Vec<Option<NamedChannelOrUrl>> = array
            .iter()
            .map(|item| {
                channel_array_element_name(item)
                    .and_then(|name| NamedChannelOrUrl::from_str(name).ok())
                    .map(|channel| channel_identity(&channel))
            })
            .collect();
        for (item, key) in array.iter_mut().zip(&keys) {
            if let Some(requested) = key.as_ref().and_then(|key| requested.get(key)) {
                update_channel_metadata(item, requested);
            }
        }
        if prepend {
            let mut position = 0;
            for (key, channel) in &requested {
                let mut found = false;
                while let Some(index) = keys[position..]
                    .iter()
                    .position(|item_key| item_key.as_ref() == Some(key))
                    .map(|offset| position + offset)
                {
                    pixi_toml_edit::move_array_element(array, index, position);
                    let moved = keys.remove(index);
                    keys.insert(position, moved);
                    position += 1;
                    found = true;
                }
                if !found {
                    pixi_toml_edit::insert_array_element(
                        array,
                        position,
                        Value::from(channel.clone()),
                    );
                    keys.insert(position, Some(key.clone()));
                    position += 1;
                }
            }
        } else {
            for (key, channel) in &requested {
                if !keys.iter().any(|item_key| item_key.as_ref() == Some(key)) {
                    pixi_toml_edit::push_array_element(array, Value::from(channel.clone()));
                }
            }
        }

        Ok(outcomes)
    }

    /// Remove the specified channels to the manifest.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn remove_channels(
        &mut self,
        channels: impl IntoIterator<Item = PrioritizedChannel>,
        feature_name: &FeatureName,
    ) -> Result<(), RemoveChannelsError> {
        // Get current channels and channels to remove for the feature
        let current = if feature_name.is_default() {
            &mut self.workspace.workspace.channels
        } else {
            self.workspace.feature_mut(feature_name)?.channels_mut()
        };
        // Get the channels to remove, while checking if they exist
        let to_remove: IndexSet<NamedChannelOrUrl> = channels
            .into_iter()
            .map(|c| {
                let key = channel_identity(&c.channel);
                current
                    .iter()
                    .any(|x| channel_identity(&x.channel) == key)
                    .then_some(key)
                    .ok_or_else(|| RemoveChannelsError::NotFound(c.channel.clone()))
            })
            .collect::<Result<_, _>>()?;

        // Remove channels from the manifest
        current.retain(|c| !to_remove.contains(&channel_identity(&c.channel)));

        // And from the TOML document. Retain-and-filter (rather than
        // clear-and-rebuild) so the remaining entries keep their formatting.
        let channels = self.document.get_array_mut("channels", feature_name)?;
        pixi_toml_edit::retain_array_elements(channels, |item| {
            channel_array_element_name(item)
                .and_then(|name| NamedChannelOrUrl::from_str(name).ok())
                .is_none_or(|channel| !to_remove.contains(&channel_identity(&channel)))
        });

        Ok(())
    }

    /// Sets / replaces all channels of a manifest.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn set_channels(
        &mut self,
        channels: impl IntoIterator<Item = PrioritizedChannel>,
        feature_name: &FeatureName,
    ) -> Result<(), TomlError> {
        let channels: Vec<_> = channels.into_iter().collect();

        // Get the current channels
        let current = if feature_name.is_default() {
            &mut self.workspace.workspace.channels
        } else {
            self.workspace
                .get_or_insert_feature_mut(feature_name)
                .channels_mut()
        };

        // Replace with the new channels
        current.clear();
        current.extend(channels.iter().cloned());

        // Update the TOML document
        let toml_channels = self.document.get_array_mut("channels", feature_name)?;
        toml_channels.clear();
        for channel in &channels {
            toml_channels.push(Value::from(channel.clone()));
        }

        Ok(())
    }

    /// Enables a preview flag in both the parsed workspace and the TOML document.
    /// Returns false if the flag was already enabled.
    pub fn add_preview_flag(&mut self, flag: KnownPreviewFlag) -> Result<bool, TomlError> {
        let added = self.document.add_preview_flag(flag.into())?;
        match &mut self.workspace.workspace.preview {
            Preview::Flags(flags) => {
                if !flags.contains(&flag) {
                    flags.push(flag);
                }
            }
            preview @ Preview::AllEnabled(false) => *preview = Preview::Flags(vec![flag]),
            Preview::AllEnabled(true) => {}
        }
        Ok(added)
    }

    /// Set the workspace name.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn set_name(&mut self, name: &str) {
        self.workspace.workspace.name = Some(name.to_string());
        self.document.set_name(name);
    }

    /// Set the project description
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn set_description(&mut self, description: &str) {
        // Update in both the manifest and the toml
        self.workspace.workspace.description = Some(description.to_string());
        self.document.set_description(description);
    }

    /// Set the project version
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn set_version(&mut self, version: &str) -> Result<(), InvalidVersionError> {
        // Update in both the manifest and the toml
        self.workspace.workspace.version = Some(
            VersionWithSource::from_str(version, ParseStrictness::Lenient)
                .map_err(InvalidVersionError)?,
        );
        self.document.set_version(version);
        Ok(())
    }

    /// Set/Unset the pixi version requirements
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn set_requires_pixi(&mut self, version: Option<&str>) -> Result<(), SetRequiresPixiError> {
        // Update in both the manifest and the toml
        self.workspace.workspace.requires_pixi = match version {
            Some(version) => Some(
                VersionSpec::from_str(version, Strict)
                    .map_err(SetRequiresPixiError::InvalidVersionSpec)?,
            ),
            None => None,
        };
        Ok(self.document.set_requires_pixi(version)?)
    }

    /// Sets or removes the `exclude-newer` cutoff of the workspace.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn set_exclude_newer_cutoff(
        &mut self,
        cutoff: Option<&str>,
    ) -> Result<(), ExcludeNewerEditError> {
        self.workspace
            .workspace
            .exclude_newer
            .set_cutoff(self.document.workspace_table_mut()?, cutoff)
    }

    /// Replaces the `exclude-newer` of the workspace with `config`, written
    /// as `value`, the TOML that `config` was parsed from.
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn set_exclude_newer(
        &mut self,
        value: &str,
        config: ExcludeNewerConfig,
    ) -> Result<(), ExcludeNewerEditError> {
        self.workspace.workspace.exclude_newer.replace(
            self.document.workspace_table_mut()?,
            value,
            config,
        )
    }

    /// Appends `rules` to the `list` of `[workspace.audit]`, creating the
    /// table and list as needed. A rule that ignores the same thing as a
    /// listed one is left alone, even when its reason or expiry differs, and
    /// is returned in [`AuditIgnoreOutcome::existing`].
    ///
    /// This function modifies both the workspace and the TOML document. Use
    /// `ManifestProvenance::save` to persist the changes to disk.
    pub fn add_audit_ignore_rules(
        &mut self,
        list: crate::AuditIgnoreList,
        rules: Vec<crate::AuditIgnoreRule>,
    ) -> Result<AuditIgnoreOutcome, AuditIgnoreEditError> {
        for rule in &rules {
            rule.validate(list)?;
        }
        let mut outcome = AuditIgnoreOutcome::default();
        let listed = self.workspace.workspace.audit.rules_mut(list);
        let mut new_rules = Vec::new();
        for rule in rules {
            if listed
                .iter()
                .chain(&new_rules)
                .any(|existing: &crate::AuditIgnoreRule| existing.same_target(&rule))
            {
                outcome.existing.push(rule);
            } else {
                new_rules.push(rule);
            }
        }
        if new_rules.is_empty() {
            return Ok(outcome);
        }

        let audit = self
            .document
            .workspace_table_mut()?
            .entry("audit")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| TomlError::table_error("audit", "workspace"))?;
        let array = audit
            .entry(list.key())
            .or_insert(toml_edit::Item::Value(
                Value::Array(toml_edit::Array::new()),
            ))
            .as_array_mut()
            .ok_or_else(|| TomlError::table_error(list.key(), "workspace.audit"))?;
        for rule in &new_rules {
            array.push(rule.to_toml_value());
        }
        self.workspace
            .workspace
            .audit
            .rules_mut(list)
            .extend(new_rules.iter().cloned());
        outcome.added = new_rules;
        Ok(outcome)
    }

    /// Exempts the releases of `name` that match the spec of `exemption`
    /// from the `exclude-newer` cutoff, replacing an existing exemption of the
    /// package.
    pub fn add_exclude_newer_exemption(
        &mut self,
        name: PackageName,
        exemption: ExcludeNewerExemption,
    ) -> Result<(), ExcludeNewerEditError> {
        self.workspace.workspace.exclude_newer.add_exemption(
            self.document.workspace_table_mut()?,
            name,
            exemption,
        )
    }

    /// Removes the `exclude-newer` exemption of `name`. Returns false if the
    /// package was not exempt.
    pub fn remove_exclude_newer_exemption(
        &mut self,
        name: &PackageName,
    ) -> Result<bool, ExcludeNewerEditError> {
        self.workspace
            .workspace
            .exclude_newer
            .remove_exemption(self.document.workspace_table_mut()?, name)
    }

    /// Sets or removes the `pypi-exclude-newer` cutoff of the workspace.
    pub fn set_pypi_exclude_newer_cutoff(
        &mut self,
        cutoff: Option<&str>,
    ) -> Result<(), ExcludeNewerEditError> {
        self.workspace
            .workspace
            .pypi_exclude_newer
            .set_cutoff(self.document.workspace_table_mut()?, cutoff)
    }

    /// Exempts every release of the PyPI package `name` from the
    /// `pypi-exclude-newer` cutoff.
    pub fn add_pypi_exclude_newer_exemption(
        &mut self,
        name: PypiPackageName,
    ) -> Result<(), ExcludeNewerEditError> {
        self.workspace
            .workspace
            .pypi_exclude_newer
            .add_exemption(self.document.workspace_table_mut()?, name)
    }

    /// Removes the `pypi-exclude-newer` exemption of `name`. Returns false if
    /// the package was not exempt.
    pub fn remove_pypi_exclude_newer_exemption(
        &mut self,
        name: &PypiPackageName,
    ) -> Result<bool, ExcludeNewerEditError> {
        self.workspace
            .workspace
            .pypi_exclude_newer
            .remove_exemption(self.document.workspace_table_mut()?, name)
    }
}

/// The channel a `channels` array element refers to: either a bare string or
/// the `channel` key of an inline table entry like
/// `{ channel = "nvidia", priority = 1 }`.
fn channel_array_element_name(item: &Value) -> Option<&str> {
    if let Some(name) = item.as_str() {
        Some(name)
    } else if let Some(table) = item.as_inline_table() {
        table.get("channel").and_then(|value| value.as_str())
    } else {
        None
    }
}

/// Writes the metadata that `requested` specifies into an existing `channels`
/// array element, turning a bare string into an inline table if needed. The
/// element keeps its spelling, decor and other keys.
fn update_channel_metadata(item: &mut Value, requested: &PrioritizedChannel) {
    if requested.priority.is_none() && requested.exclude_newer.is_none() {
        return;
    }
    if item.is_str() {
        let decor = item.decor().clone();
        let mut channel = item.clone();
        channel.decor_mut().clear();
        let mut table = toml_edit::InlineTable::new();
        table.insert("channel", channel);
        *item = Value::InlineTable(table);
        *item.decor_mut() = decor;
    }
    let Some(table) = item.as_inline_table_mut() else {
        return;
    };
    if let Some(priority) = requested.priority {
        pixi_toml_edit::upsert_inline_table_entry(table, "priority", i64::from(priority).into());
    }
    if let Some(exclude_newer) = requested.exclude_newer {
        pixi_toml_edit::upsert_inline_table_entry(
            table,
            "exclude-newer",
            exclude_newer.to_string().into(),
        );
    }
}

/// Format a platform's subdir and customized virtual packages for diagnostics.
pub fn format_platform_definition(platform: &PixiPlatform) -> String {
    let customised = platform.customised_virtual_packages();
    if customised.is_empty() {
        format!("subdir '{}'", platform.subdir())
    } else {
        let vps = customised
            .iter()
            .map(crate::platform::format_virtual_package)
            .join(", ");
        format!("subdir '{}' with virtual packages {vps}", platform.subdir())
    }
}

/// Position of the platform named `anchor`. The caller must have verified the
/// anchor is present.
fn anchor_index(platforms: &IndexSet<PixiPlatform>, anchor: &PixiPlatformName) -> usize {
    platforms
        .iter()
        .position(|p| p.name() == anchor)
        .expect("anchor presence validated by the caller")
}

/// Raised when [`WorkspaceManifestMut::remove_dependency`] or
/// [`WorkspaceManifestMut::remove_pypi_dependency`] cannot find the
/// `[<feature>.target.<platform>.<section>]` table they need to mutate.
#[derive(Debug)]
pub struct MissingTargetError {
    /// The platform whose target table is missing, or `None` for the default
    /// (no target selector) entry.
    pub platform: Option<PixiPlatformName>,
    pub feature_name: FeatureName,
    pub section: &'static str,
}

impl MissingTargetError {
    fn new(
        platform: Option<&PixiPlatformName>,
        feature_name: &FeatureName,
        section: &'static str,
    ) -> Self {
        Self {
            platform: platform.cloned(),
            feature_name: feature_name.clone(),
            section,
        }
    }
}

impl std::fmt::Display for MissingTargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.platform {
            Some(platform) => write!(
                f,
                "No target for {} found on platform `{platform}`",
                self.feature_name.user_facing()
            ),
            None => write!(
                f,
                "No default target for {}",
                self.feature_name.user_facing()
            ),
        }
    }
}

impl std::error::Error for MissingTargetError {}

impl miette::Diagnostic for MissingTargetError {
    fn help<'a>(&'a self) -> Option<Box<dyn std::fmt::Display + 'a>> {
        let target_path = match &self.platform {
            Some(platform) => format!("target.{platform}."),
            None => String::new(),
        };
        let help = if self.feature_name.is_default() {
            format!(
                "Expected target for `{name}`, e.g.: `[{target_path}{section}]`",
                name = self.feature_name,
                section = self.section,
            )
        } else if let Some(environment) = self.feature_name.environment_name() {
            format!(
                "Expected target for environment '{environment}', e.g.: `[environments.{environment}.{target_path}{section}]`",
                section = self.section,
            )
        } else {
            format!(
                "Expected target for `{name}`, e.g.: `[feature.{name}.{target_path}{section}]`",
                name = self.feature_name,
                section = self.section,
            )
        };
        Some(Box::new(help))
    }
}

/// Errors that may arise while mutating a manifest to remove a dependency.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum RemoveDependencyError {
    /// The dependency was missing, or had the wrong kind, in the in-memory
    /// representation of the manifest.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Dependency(#[from] DependencyError),

    /// The target the user asked to mutate (a feature/platform combination)
    /// does not exist in the manifest.
    #[error(transparent)]
    #[diagnostic(transparent)]
    MissingTarget(#[from] MissingTargetError),

    /// Editing the underlying TOML document failed.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// Raised by [`WorkspaceManifest::feature_mut`] when the feature does not
/// exist.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("Feature {} does not exist", consts::FEATURE_STYLE.apply_to(.0))]
pub struct FeatureNotFoundError(pub FeatureName);

/// Errors from [`WorkspaceManifestMut::add_task`] and
/// [`WorkspaceManifestMut::remove_task`].
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum TaskEditError {
    #[error("task '{0}' already exists")]
    AlreadyExists(TaskName),

    #[error("task '{0}' does not exist")]
    NotFound(TaskName),

    #[error("the environment '{0}' does not exist")]
    UnknownEnvironment(EnvironmentName),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Feature(#[from] GetFeatureError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// Errors from removing activation scripts or environment variables.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum ActivationEditError {
    #[error("the environment '{0}' does not exist")]
    EnvironmentNotFound(EnvironmentName),

    #[error("the feature '{}' does not exist", .0.as_str())]
    FeatureNotFound(FeatureName),

    /// `what` names the kind of entry, e.g. "activation scripts".
    #[error("no {what} are defined for {location}")]
    NoneDefined {
        what: &'static str,
        location: ActivationLocation,
    },

    #[error("the activation script '{script}' was not found for {location}")]
    ScriptNotFound {
        script: String,
        location: ActivationLocation,
    },

    #[error("the activation environment variable '{key}' was not found for {location}")]
    EnvVarNotFound {
        key: String,
        location: ActivationLocation,
    },

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// Errors from adding or editing environments and removing features.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum EnvironmentEditError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    UnknownFeature(#[from] UnknownFeature),

    #[error("the environment '{0}' does not exist")]
    NotFound(EnvironmentName),

    #[error("Cannot remove the default feature")]
    RemoveDefaultFeature,

    #[error(transparent)]
    #[diagnostic(transparent)]
    Feature(#[from] GetFeatureError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// Outcome of adding a platform to a workspace or feature.
#[derive(Debug, Clone)]
pub enum PlatformAddOutcome {
    /// The platform or its feature membership was added.
    Added,
    /// The same name's definition was fully replaced.
    Replaced { previous: PixiPlatform },
    /// Neither the definition nor feature membership changed.
    Unchanged,
}

/// Errors from adding, editing, moving or removing platforms.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum PlatformEditError {
    #[error("workspace does not define a platform named '{0}'")]
    NotFound(PixiPlatformName),

    #[error("cannot move platform '{0}' relative to itself")]
    MoveRelativeToItself(PixiPlatformName),

    #[error("editing platform '{name}' would rename it to '{renamed}', which is already declared")]
    #[diagnostic(help(
        "remove '{renamed}' first, or edit '{name}' so its definition differs from '{renamed}'"
    ))]
    EditRenamesOntoExisting {
        name: PixiPlatformName,
        renamed: PixiPlatformName,
    },

    #[error(
        "{} does not declare platform(s): {}",
        .feature_name.user_facing(),
        .missing.iter().join(", ")
    )]
    NotDeclaredByFeature {
        feature_name: FeatureName,
        missing: Vec<PixiPlatformName>,
    },

    #[error(transparent)]
    InvalidEdit(#[from] PixiPlatformError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// Errors from [`WorkspaceManifestMut::add_dependency`] and
/// [`WorkspaceManifestMut::add_pep508_dependency`].
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum AddDependencyError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Dependency(#[from] DependencyError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// Errors from [`WorkspaceManifestMut::remove_channels`].
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum RemoveChannelsError {
    #[error("channel {} does not exist", .0.as_str())]
    NotFound(NamedChannelOrUrl),

    #[error(transparent)]
    #[diagnostic(transparent)]
    FeatureNotFound(#[from] FeatureNotFoundError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// Raised by [`WorkspaceManifestMut::set_version`].
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("could not convert version to a valid project version")]
pub struct InvalidVersionError(#[source] pub ParseVersionError);

/// Errors from [`WorkspaceManifestMut::set_requires_pixi`].
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum SetRequiresPixiError {
    #[error("could not convert to a valid version spec")]
    InvalidVersionSpec(#[source] ParseVersionSpecError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),
}

/// One-shot migration from the legacy `[system-requirements]` shape to the
/// per-platform-VPs shape. Lives in its own module so it's easy to delete
/// once the legacy syntax is fully retired: drop the module, drop the
/// `must_migrate` field on `Workspace`, drop the two call sites in
/// `add_workspace_platforms` and `edit_workspace_platform`.
mod migrate_system_requirements {
    use super::WorkspaceManifestMut;
    use crate::{FeatureName, TomlError};

    /// Persist the in-memory migration when `must_migrate` is set and the
    /// edit produces a non-subdir platform: drop every `[system-requirements]`
    /// table and rewrite each non-default feature's `platforms` array to the
    /// synthesised names. Clears `must_migrate` afterwards.
    pub(super) fn commit_if_needed(
        manifest: &mut WorkspaceManifestMut<'_>,
        edit_produces_non_subdir: bool,
    ) -> Result<(), TomlError> {
        if !manifest.workspace.workspace.must_migrate || !edit_produces_non_subdir {
            return Ok(());
        }

        manifest.document.remove_system_requirements_section(None)?;

        let named_features: Vec<FeatureName> = manifest
            .workspace
            .features
            .keys()
            .filter(|name| !name.is_default())
            .cloned()
            .collect();
        for feature_name in &named_features {
            manifest
                .document
                .remove_system_requirements_section(Some(feature_name))?;

            let Some(in_memory) = manifest
                .workspace
                .features
                .get(feature_name)
                .and_then(|f| f.platforms.clone())
            else {
                continue;
            };
            let array = manifest.document.get_array_mut("platforms", feature_name)?;
            array.clear();
            for platform_name in &in_memory {
                array.push(platform_name.as_str());
            }
        }

        manifest.workspace.workspace.must_migrate = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        str::FromStr,
    };

    use indexmap::{IndexMap, IndexSet};
    use insta::{assert_debug_snapshot, assert_snapshot, assert_yaml_snapshot};
    use itertools::Itertools;
    use miette::NarratableReportHandler;
    use pixi_spec::PixiSpec;
    use pixi_test_utils::{format_diagnostic, format_parse_error};
    use rattler_conda_types::{
        MatchSpec, NamedChannelOrUrl, PackageName, ParseStrictness,
        ParseStrictness::{Lenient, Strict},
        Subdir, Version, VersionSpec,
        package::BuildString,
    };
    use rstest::rstest;
    use toml_edit::DocumentMut;

    use super::*;
    use crate::{
        ChannelPriority, DependencyOverwriteBehavior, EnvironmentName, Feature, FeatureName,
        FeaturesExt, HasFeaturesIter, HasWorkspaceManifest, PrioritizedChannel, SpecType,
        TargetSelector, Task, TomlError, WorkspaceManifest,
        manifests::document::ManifestDocument,
        pyproject::PyProjectManifest,
        task::TaskRenderContext,
        toml::{FromTomlStr, TomlDocument},
        utils::{
            WithSourceCode,
            test_utils::{expect_parse_failure, expect_parse_warnings},
        },
        workspace::BuildVariantSource,
    };

    const PROJECT_BOILERPLATE: &str = r#"
[project]
name = "foo"
version = "0.1.0"
channels = []
platforms = ['win-64', 'osx-64', 'linux-64']
"#;

    const PYPROJECT_BOILERPLATE: &str = r#"
[project]
name = "flask-hello-world-pyproject"
version = "0.1.0"
description = "Example how to get started with flask in a pixi environment."
license = "MIT OR Apache-2.0"
readme = "README.md"
requires-python = ">=3.11"
dependencies = ["flask==2.*"]

[tool.pixi.project]
channels = ["https://prefix.dev/conda-forge"]
platforms = ["linux-64"]

[tool.pixi.tasks]
start = "python -m flask run --port=5050"
"#;

    pub struct Workspace {
        manifest: WorkspaceManifest,
        document: ManifestDocument,
    }

    impl Workspace {
        pub fn editable(&mut self) -> WorkspaceManifestMut<'_> {
            WorkspaceManifestMut {
                workspace: &mut self.manifest,
                document: &mut self.document,
            }
        }
    }

    fn parse_pixi_toml(source: &str) -> Workspace {
        let editable_document = DocumentMut::from_str(source)
            .map(TomlDocument::new)
            .unwrap_or_else(|error| {
                panic!("{}", format_parse_error(source, TomlError::from(error)))
            });

        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(source, Path::new(""))
            .unwrap_or_else(|WithSourceCode { error, source }| {
                panic!("{}", format_parse_error(source, error))
            });

        Workspace {
            manifest,
            document: ManifestDocument::PixiToml(editable_document),
        }
    }

    fn parse_pyproject_toml(source: &str) -> Workspace {
        let editable_document = DocumentMut::from_str(source)
            .map(TomlDocument::new)
            .unwrap_or_else(|error| {
                panic!("{}", format_parse_error(source, TomlError::from(error)))
            });

        let manifest = PyProjectManifest::from_toml_str(source)
            .unwrap_or_else(|error| panic!("{}", format_parse_error(source, error)))
            .into_workspace_manifest(Path::new(""))
            .unwrap_or_else(|error| panic!("{}", format_parse_error(source, error)))
            .0;

        Workspace {
            manifest,
            document: ManifestDocument::PyProjectToml(editable_document),
        }
    }

    fn default_channel_config() -> rattler_conda_types::ChannelConfig {
        rattler_conda_types::ChannelConfig::default_with_root_dir(
            std::env::current_dir().expect("Could not retrieve the current directory"),
        )
    }

    #[rstest]
    #[case("", true)]
    #[case("preview = false", true)]
    #[case("preview = true", false)]
    #[case("preview = [\"pixi-build\"]", false)]
    #[case("preview = [\"existing-flag\"]", true)]
    fn test_add_preview_flag_keeps_parsed_and_document_in_sync(
        #[case] preview: &str,
        #[case] expected_added: bool,
    ) {
        let source = format!("{PROJECT_BOILERPLATE}\n{preview}\n");
        let mut workspace = parse_pixi_toml(&source);

        assert_eq!(
            workspace
                .editable()
                .add_preview_flag(KnownPreviewFlag::PixiBuild)
                .unwrap(),
            expected_added
        );
        assert!(
            !workspace
                .editable()
                .add_preview_flag(KnownPreviewFlag::PixiBuild)
                .unwrap()
        );

        let rendered = workspace.document.render().unwrap();
        let reparsed = parse_pixi_toml(&rendered);
        assert_eq!(
            workspace.manifest.workspace.preview,
            reparsed.manifest.workspace.preview
        );
        assert!(
            workspace
                .manifest
                .workspace
                .preview
                .is_enabled(KnownPreviewFlag::PixiBuild)
        );
        if preview.contains("existing-flag") {
            let document = DocumentMut::from_str(&rendered).unwrap();
            let flags = document["project"]["preview"].as_array().unwrap();
            assert_eq!(
                flags.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
                ["existing-flag", "pixi-build"]
            );
        }
    }

    #[test]
    fn test_add_pep508_dependency() {
        let mut manifest = parse_pyproject_toml(PYPROJECT_BOILERPLATE);
        let mut manifest = manifest.editable();

        // Add numpy to pyproject
        let requirement = pep508_rs::Requirement::from_str("numpy>=3.12").unwrap();
        manifest
            .add_pep508_dependency(
                (&requirement, None),
                &[],
                &FeatureName::Default,
                None,
                DependencyOverwriteBehavior::Overwrite,
                None,
            )
            .unwrap();

        assert!(
            manifest
                .workspace
                .default_feature_mut()
                .targets
                .for_opt_target(None)
                .unwrap()
                .pypi_dependencies
                .as_ref()
                .unwrap()
                .get(&PypiPackageName::from_normalized(requirement.name.clone()))
                .is_some()
        );

        // Add numpy to feature in pyproject
        let requirement = pep508_rs::Requirement::from_str("pytest>=3.12").unwrap();
        manifest
            .add_pep508_dependency(
                (&requirement, None),
                &[],
                &FeatureName::from("test"),
                None,
                DependencyOverwriteBehavior::Overwrite,
                None,
            )
            .unwrap();
        assert!(
            manifest
                .workspace
                .feature(&FeatureName::from("test"))
                .unwrap()
                .targets
                .for_opt_target(None)
                .unwrap()
                .pypi_dependencies
                .as_ref()
                .unwrap()
                .get(&PypiPackageName::from_normalized(requirement.name.clone()))
                .is_some()
        );

        assert_snapshot!(manifest.document.to_string());
    }

    #[test]
    fn test_remove_pypi_dependency() {
        let mut manifest = parse_pyproject_toml(PYPROJECT_BOILERPLATE);
        let mut manifest = manifest.editable();

        // Remove flask from pyproject
        let name = PypiPackageName::from_str("flask").unwrap();
        manifest
            .remove_pypi_dependency(&name, &[], &FeatureName::Default)
            .unwrap();

        assert!(
            manifest
                .workspace
                .default_feature_mut()
                .targets
                .for_opt_target(None)
                .unwrap()
                .pypi_dependencies
                .as_ref()
                .unwrap()
                .get(&name)
                .is_none()
        );

        assert_snapshot!(manifest.document.to_string());
    }

    #[test]
    fn test_target_specific() {
        let contents = format!(
            r#"
        {PROJECT_BOILERPLATE}

        [target.win-64.dependencies]
        foo = "==3.4.5"

        [target.osx-64.dependencies]
        foo = "==1.2.3"
        "#
        );

        let manifest = parse_pixi_toml(&contents).manifest;

        let targets = &manifest.default_feature().targets;
        assert_eq!(
            targets.user_defined_selectors().cloned().collect_vec(),
            vec![
                TargetSelector::Subdir(Subdir::Win64),
                TargetSelector::Subdir(Subdir::Osx64),
            ]
        );

        let win64_target = targets
            .for_target(&TargetSelector::Subdir(Subdir::Win64))
            .unwrap();
        let osx64_target = targets
            .for_target(&TargetSelector::Subdir(Subdir::Osx64))
            .unwrap();
        assert_eq!(
            win64_target
                .run_dependencies()
                .unwrap()
                .get("foo")
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec()
                .unwrap()
                .to_string(),
            "==3.4.5"
        );
        assert_eq!(
            osx64_target
                .run_dependencies()
                .unwrap()
                .get("foo")
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec()
                .unwrap()
                .to_string(),
            "==1.2.3"
        );
    }

    #[test]
    fn test_mapped_dependencies() {
        let contents = format!(
            r#"
            {PROJECT_BOILERPLATE}
            [dependencies]
            test_map = {{ version = ">=1.2.3", channel="conda-forge", build="py34_0" }}
            test_build = {{ build = "bla" }}
            test_channel = {{ channel = "conda-forge" }}
            test_version = {{ version = ">=1.2.3" }}
            test_version_channel = {{ version = ">=1.2.3", channel = "conda-forge" }}
            test_version_build = {{ version = ">=1.2.3", build = "py34_0" }}
            "#
        );

        let manifest = parse_pixi_toml(&contents).manifest;
        let deps = manifest
            .default_feature()
            .targets
            .default()
            .run_dependencies()
            .unwrap();
        let test_map_spec = deps
            .get("test_map")
            .and_then(|s| s.iter().next())
            .unwrap()
            .as_detailed()
            .unwrap();

        assert_eq!(
            test_map_spec.version.as_ref().unwrap().to_string(),
            ">=1.2.3"
        );
        assert_eq!(test_map_spec.build.as_ref().unwrap().to_string(), "py34_0");
        assert_eq!(
            test_map_spec.channel,
            Some(NamedChannelOrUrl::Name("conda-forge".to_string()))
        );

        assert_eq!(
            deps.get("test_build")
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_detailed()
                .unwrap()
                .build
                .as_ref()
                .unwrap()
                .to_string(),
            "bla"
        );

        let test_channel = deps
            .get("test_channel")
            .and_then(|s| s.iter().next())
            .unwrap()
            .as_detailed()
            .unwrap();
        assert_eq!(
            test_channel.channel,
            Some(NamedChannelOrUrl::Name("conda-forge".to_string()))
        );

        let test_version = deps
            .get("test_version")
            .and_then(|s| s.iter().next())
            .unwrap()
            .as_detailed()
            .unwrap();
        assert_eq!(
            test_version.version.as_ref().unwrap().to_string(),
            ">=1.2.3"
        );

        let test_version_channel = deps
            .get("test_version_channel")
            .and_then(|s| s.iter().next())
            .unwrap()
            .as_detailed()
            .unwrap();
        assert_eq!(
            test_version_channel.version.as_ref().unwrap().to_string(),
            ">=1.2.3"
        );
        assert_eq!(
            test_version_channel.channel,
            Some(NamedChannelOrUrl::Name("conda-forge".to_string()))
        );

        let test_version_build = deps
            .get("test_version_build")
            .and_then(|s| s.iter().next())
            .unwrap()
            .as_detailed()
            .unwrap();
        assert_eq!(
            test_version_build.version.as_ref().unwrap().to_string(),
            ">=1.2.3"
        );
        assert_eq!(
            test_version_build.build.as_ref().unwrap().to_string(),
            "py34_0"
        );
    }

    #[test]
    fn test_dependency_types() {
        let contents = format!(
            r#"
            {PROJECT_BOILERPLATE}
            [dependencies]
            my-game = "1.0.0"

            [build-dependencies]
            cmake = "*"

            [host-dependencies]
            sdl2 = "*"
            "#
        );

        let manifest = parse_pixi_toml(&contents).manifest;
        let default_target = manifest.default_feature().targets.default();
        let run_dependencies = default_target.run_dependencies().unwrap();
        let build_dependencies = default_target.build_dependencies().unwrap();
        let host_dependencies = default_target.host_dependencies().unwrap();

        assert_eq!(
            run_dependencies
                .get("my-game")
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec()
                .unwrap()
                .to_string(),
            "==1.0.0"
        );
        assert_eq!(
            build_dependencies
                .get("cmake")
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec()
                .unwrap()
                .to_string(),
            "*"
        );
        assert_eq!(
            host_dependencies
                .get("sdl2")
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec()
                .unwrap()
                .to_string(),
            "*"
        );
    }

    #[test]
    fn test_invalid_target_specific() {
        // Unknown platform names parse with a warning rather than an error so
        // workspaces can roll forward through manifest tweaks. The test pins
        // both the structural shape (parse succeeds) and the warning text.
        let examples = [r#"[target.foobar.dependencies]
            invalid_platform = "henk""#];

        assert_snapshot!(expect_parse_warnings(&format!(
            "{PROJECT_BOILERPLATE}\n{}",
            examples[0]
        )));
    }

    #[test]
    fn test_glob_target_no_match_warns() {
        // A wildcard target selector that matches no declared platform parses
        // with a glob-aware warning that does not suggest `platform add cuda-*`.
        // Use a `[workspace]` manifest so the `[project]` deprecation warning
        // doesn't pollute the snapshot.
        assert_snapshot!(expect_parse_warnings(
            r#"
[workspace]
name = "foo"
version = "0.1.0"
channels = []
platforms = ['win-64', 'osx-64', 'linux-64']

[target."cuda-*".dependencies]
foo = "1.0"
"#
        ));
    }

    #[test]
    fn test_invalid_key() {
        insta::with_settings!({snapshot_suffix => "foobar"}, {
            assert_snapshot!(expect_parse_failure(&format!("{PROJECT_BOILERPLATE}\n[foobar]")))
        });

        insta::with_settings!({snapshot_suffix => "hostdependencies"}, {
            assert_snapshot!(expect_parse_failure(&format!("{PROJECT_BOILERPLATE}\n[target.win-64.hostdependencies]")))
        });

        insta::with_settings!({snapshot_suffix => "environment"}, {
            assert_snapshot!(expect_parse_failure(&format!("{PROJECT_BOILERPLATE}\n[environments.INVALID]")))
        });
    }

    #[test]
    fn test_target_specific_tasks() {
        let contents = format!(
            r#"
            {PROJECT_BOILERPLATE}
            [tasks]
            test = "test multi"

            [target.win-64.tasks]
            test = "test win"

            [target.linux-64.tasks]
            test = "test linux"
            "#
        );

        let manifest = parse_pixi_toml(&contents).manifest;

        assert_snapshot!(
            manifest
                .default_feature()
                .targets
                .iter()
                .flat_map(|(target, selector)| {
                    let selector_name =
                        selector.map_or_else(|| String::from("default"), ToString::to_string);
                    target.tasks.iter().map(move |(name, task)| {
                        format!(
                            "{}/{} = {:?}",
                            selector_name,
                            name.as_str(),
                            task.as_single_command(&TaskRenderContext::default())
                                .ok()
                                .flatten()
                                .map(|c| c.to_string())
                        )
                    })
                })
                .join("\n")
        );
    }

    #[test]
    fn test_invalid_task_list() {
        let contents = format!(
            r#"
            {PROJECT_BOILERPLATE}
            [tasks]
            test = ["invalid", "task"]
            "#
        );

        let WithSourceCode { error, source } =
            WorkspaceManifest::from_toml_str_with_base_dir(contents, Path::new("")).unwrap_err();
        assert_snapshot!(format_parse_error(&source, error));
    }

    #[test]
    fn test_python_dependencies() {
        let contents = format!(
            r#"
            {PROJECT_BOILERPLATE}
            [pypi-dependencies]
            foo = ">=3.12"
            bar = {{ version=">=3.12", extras=["baz"] }}
            "#
        );

        let manifest = parse_pixi_toml(&contents).manifest;
        assert_snapshot!(
            manifest
                .default_feature()
                .targets
                .default()
                .pypi_dependencies
                .clone()
                .into_iter()
                .flat_map(|d| d.into_iter())
                .map(|(name, specs)| format!(
                    "{} = {}",
                    name.as_source(),
                    toml_edit::Value::from(
                        specs.iter().next().expect("spec should be present").clone()
                    )
                ))
                .join("\n")
        );
    }

    #[test]
    fn test_pypi_options_default_feature() {
        let contents = format!(
            r#"
            {PROJECT_BOILERPLATE}
            [project.pypi-options]
            index-url = "https://pypi.org/simple"
            extra-index-urls = ["https://pypi.org/simple2"]
            [[project.pypi-options.find-links]]
            path = "../foo"
            [[project.pypi-options.find-links]]
            url = "https://example.com/bar"
            "#
        );

        let manifest = parse_pixi_toml(&contents).manifest;
        assert_yaml_snapshot!(manifest.workspace.pypi_options.clone().unwrap());
    }

    #[test]
    fn test_pypy_options_project_and_default_feature() {
        let contents = format!(
            r#"
            {PROJECT_BOILERPLATE}
            [project.pypi-options]
            extra-index-urls = ["https://pypi.org/simple2"]

            [pypi-options]
            extra-index-urls = ["https://pypi.org/simple3"]
            "#
        );

        let manifest = parse_pixi_toml(&contents).manifest;
        assert_yaml_snapshot!(manifest.workspace.pypi_options.clone().unwrap());
    }

    #[test]
    fn test_tool_deserialization() {
        let contents = r#"
        [project]
        name = "foo"
        channels = []
        platforms = []
        [tool.ruff]
        test = "test"
        test1 = ["test"]
        test2 = { test = "test" }

        [tool.ruff.test3]
        test = "test"

        [tool.poetry]
        test = "test"
        "#;
        let _ = parse_pixi_toml(contents);
    }

    #[test]
    fn test_build_variants() {
        let contents = r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [workspace.build-variants]
        python = ["3.10.*", "3.11.*"]

        [workspace.target.win-64.build-variants]
        python = ["1.0.*"]
        "#;
        let manifest = parse_pixi_toml(contents).manifest;
        println!("{:?}", manifest.workspace.build_variants);
        let linux64 = PixiPlatform::from_subdir(Subdir::Linux64);
        let win64 = PixiPlatform::from_subdir(Subdir::Win64);
        let resolved_linux = manifest
            .workspace
            .build_variants
            .resolve(Some(&linux64))
            .collect::<Vec<_>>();
        assert_debug_snapshot!(resolved_linux);

        let resolved_win = manifest
            .workspace
            .build_variants
            .resolve(Some(&win64))
            .collect::<Vec<_>>();
        assert_debug_snapshot!(resolved_win);
    }

    #[test]
    fn test_build_variant_files() {
        let contents = r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []
        build-variants-files = [
            "variants/a.yaml",
            "variants/b.yaml",
        ]

        "#;

        let manifest = parse_pixi_toml(contents).manifest;

        assert_eq!(
            manifest.workspace.build_variant_files,
            vec![
                BuildVariantSource::File(PathBuf::from("variants/a.yaml")),
                BuildVariantSource::File(PathBuf::from("variants/b.yaml")),
            ]
        );
    }

    #[test]
    fn test_target_build_variant_files_disallowed() {
        let contents = r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [workspace.target.win-64]
        build-variants-files = ["windows.yaml"]
        "#;

        let error = expect_parse_failure(contents);
        assert!(
            error.contains("build-variants-files"),
            "unexpected error message {error}"
        );
    }

    #[test]
    fn test_activation_env() {
        let contents = r#"
            [project]
            name = "foo"
            channels = []
            platforms = ["win-64", "linux-64"]

            [activation.env]
            FOO = "main"

            [target.win-64.activation]
            env = { FOO = "win-64" }

            [target.linux-64.activation.env]
            FOO = "linux-64"

            [feature.bar.activation]
            env = { FOO = "bar" }

            [feature.bar.target.win-64.activation]
            env = { FOO = "bar-win-64" }

            [feature.bar.target.linux-64.activation]
            env = { FOO = "bar-linux-64" }
            "#;

        let manifest = parse_pixi_toml(contents).manifest;
        let default_targets = &manifest.default_feature().targets;
        let default_activation_env = default_targets
            .default()
            .activation
            .as_ref()
            .and_then(|a| a.env.as_ref());
        let win64_activation_env = default_targets
            .for_target(&TargetSelector::Subdir(Subdir::Win64))
            .unwrap()
            .activation
            .as_ref()
            .and_then(|a| a.env.as_ref());
        let linux64_activation_env = default_targets
            .for_target(&TargetSelector::Subdir(Subdir::Linux64))
            .unwrap()
            .activation
            .as_ref()
            .and_then(|a| a.env.as_ref());

        assert_eq!(
            default_activation_env,
            Some(&IndexMap::from([(
                String::from("FOO"),
                String::from("main")
            )]))
        );
        assert_eq!(
            win64_activation_env,
            Some(&IndexMap::from([(
                String::from("FOO"),
                String::from("win-64")
            )]))
        );
        assert_eq!(
            linux64_activation_env,
            Some(&IndexMap::from([(
                String::from("FOO"),
                String::from("linux-64")
            )]))
        );

        // Check that the feature activation env is set correctly
        let feature_targets = &manifest.feature(&FeatureName::from("bar")).unwrap().targets;
        let feature_activation_env = feature_targets
            .default()
            .activation
            .as_ref()
            .and_then(|a| a.env.as_ref());
        let feature_win64_activation_env = feature_targets
            .for_target(&TargetSelector::Subdir(Subdir::Win64))
            .unwrap()
            .activation
            .as_ref()
            .and_then(|a| a.env.as_ref());
        let feature_linux64_activation_env = feature_targets
            .for_target(&TargetSelector::Subdir(Subdir::Linux64))
            .unwrap()
            .activation
            .as_ref()
            .and_then(|a| a.env.as_ref());

        assert_eq!(
            feature_activation_env,
            Some(&IndexMap::from([(
                String::from("FOO"),
                String::from("bar")
            )]))
        );
        assert_eq!(
            feature_win64_activation_env,
            Some(&IndexMap::from([(
                String::from("FOO"),
                String::from("bar-win-64")
            )]))
        );
        assert_eq!(
            feature_linux64_activation_env,
            Some(&IndexMap::from([(
                String::from("FOO"),
                String::from("bar-linux-64")
            )]))
        );
    }

    fn test_remove(
        file_contents: &str,
        name: &str,
        kind: SpecType,
        platforms: &[Subdir],
        feature_name: &FeatureName,
    ) {
        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();
        let platform_names: Vec<PixiPlatformName> = platforms
            .iter()
            .copied()
            .map(PixiPlatformName::from)
            .collect();
        let subdir_options: Vec<Option<Subdir>> = if platforms.is_empty() {
            vec![None]
        } else {
            platforms.iter().copied().map(Some).collect()
        };

        // Initially the dependency should exist
        for platform in &subdir_options {
            assert!(
                manifest
                    .workspace
                    .feature_mut(feature_name)
                    .unwrap()
                    .targets
                    .for_opt_target(platform.map(TargetSelector::Subdir).as_ref())
                    .unwrap()
                    .dependencies
                    .get(&kind)
                    .unwrap()
                    .get(name)
                    .is_some()
            );
        }

        // Remove the dependency from the manifest
        manifest
            .remove_dependency(
                &PackageName::new_unchecked(name),
                kind,
                &platform_names,
                feature_name,
            )
            .unwrap();

        // The dependency should no longer exist
        for platform in &subdir_options {
            assert!(
                manifest
                    .workspace
                    .feature_mut(feature_name)
                    .unwrap()
                    .targets
                    .for_opt_target(platform.map(TargetSelector::Subdir).as_ref())
                    .unwrap()
                    .dependencies
                    .get(&kind)
                    .unwrap()
                    .get(name)
                    .is_none()
            );
        }

        // Write the toml to string and verify the content
        assert_snapshot!(
            format!("test_remove_{}", name),
            manifest.document.to_string()
        );
    }

    #[test]
    fn test_remove_target_dependencies() {
        // Using known files in the project so the test succeed including the file
        // check.
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            channels = []
            platforms = ["linux-64", "win-64"]

            [dependencies]
            fooz = "*"

            [target.win-64.dependencies]
            bar = "*"

            [target.linux-64.build-dependencies]
            baz = "*"
        "#;

        test_remove(
            file_contents,
            "baz",
            SpecType::Build,
            &[Subdir::Linux64],
            &FeatureName::Default,
        );
        test_remove(
            file_contents,
            "bar",
            SpecType::Run,
            &[Subdir::Win64],
            &FeatureName::Default,
        );
        test_remove(
            file_contents,
            "fooz",
            SpecType::Run,
            &[],
            &FeatureName::Default,
        );
    }

    #[test]
    fn test_remove_dependencies() {
        // Using known files in the project so the test succeed including the file
        // check.
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            channels = []
            platforms = ["linux-64", "win-64"]

            [dependencies]
            fooz = "*"

            [target.win-64.dependencies]
            fooz = "*"

            [target.linux-64.build-dependencies]
            fooz = "*"
        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        manifest
            .remove_dependency(
                &PackageName::new_unchecked("fooz"),
                SpecType::Run,
                &[],
                &FeatureName::Default,
            )
            .unwrap();

        // The dependency should be removed from the default feature
        assert!(
            manifest
                .workspace
                .default_feature()
                .targets
                .default()
                .run_dependencies()
                .map(|d| d.is_empty())
                .unwrap_or(true)
        );

        // Should still contain the fooz dependency for the different platforms
        for (platform, kind) in [
            (Subdir::Linux64, SpecType::Build),
            (Subdir::Win64, SpecType::Run),
        ] {
            assert!(
                manifest
                    .workspace
                    .default_feature()
                    .targets
                    .for_target(&TargetSelector::Subdir(platform))
                    .unwrap()
                    .dependencies
                    .get(&kind)
                    .into_iter()
                    .flat_map(|x| x.iter().map(|(k, _)| k))
                    .any(|x| x.as_normalized() == "fooz")
            );
        }
    }

    fn test_remove_pypi(
        file_contents: &str,
        name: &str,
        platforms: &[Subdir],
        feature_name: &FeatureName,
    ) {
        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        let package_name = PypiPackageName::from_str(name).unwrap();
        let platform_names: Vec<PixiPlatformName> = platforms
            .iter()
            .copied()
            .map(PixiPlatformName::from)
            .collect();
        let subdir_options: Vec<Option<Subdir>> = if platforms.is_empty() {
            vec![None]
        } else {
            platforms.iter().copied().map(Some).collect()
        };

        // Initially the dependency should exist
        for platform in &subdir_options {
            assert!(
                manifest
                    .workspace
                    .feature_mut(feature_name)
                    .unwrap()
                    .targets
                    .for_opt_target(platform.map(TargetSelector::Subdir).as_ref())
                    .unwrap()
                    .pypi_dependencies
                    .as_ref()
                    .unwrap()
                    .get(&package_name)
                    .is_some()
            );
        }

        // Remove the dependency from the manifest
        manifest
            .remove_pypi_dependency(&package_name, &platform_names, feature_name)
            .unwrap();

        // The dependency should no longer exist
        for platform in &subdir_options {
            assert!(
                manifest
                    .workspace
                    .feature_mut(feature_name)
                    .unwrap()
                    .targets
                    .for_opt_target(platform.map(TargetSelector::Subdir).as_ref())
                    .unwrap()
                    .pypi_dependencies
                    .as_ref()
                    .unwrap()
                    .get(&package_name)
                    .is_none()
            );
        }

        // Write the toml to string and verify the content
        assert_snapshot!(
            format!("test_remove_pypi_{}", name),
            manifest.document.to_string()
        );
    }

    #[rstest]
    #[case::xpackage("xpackage", & [Subdir::Linux64], FeatureName::default())]
    #[case::jax("jax", & [Subdir::Win64], FeatureName::default())]
    #[case::requests("requests", & [], FeatureName::default())]
    #[case::feature_dep("feature_dep", & [], FeatureName::from("test"))]
    #[case::feature_target_dep(
        "feature_target_dep", & [Subdir::Linux64], FeatureName::from("test")
    )]
    fn test_remove_pypi_dependencies(
        #[case] package_name: &str,
        #[case] platforms: &[Subdir],
        #[case] feature_name: FeatureName,
    ) {
        let pixi_cfg = r#"[project]
name = "pixi_fun"
version = "0.1.0"
channels = []
platforms = ["linux-64", "win-64"]

[dependencies]
python = ">=3.12.1,<3.13"

[pypi-dependencies]
requests = "*"

[target.win-64.pypi-dependencies]
jax = { version = "*", extras = ["cpu"] }
requests = "*"

[target.linux-64.pypi-dependencies]
xpackage = "==1.2.3"
ypackage = {version = ">=1.2.3"}

[feature.test.pypi-dependencies]
feature_dep = "*"

[feature.test.target.linux-64.pypi-dependencies]
feature_target_dep = "*"
"#;
        test_remove_pypi(pixi_cfg, package_name, platforms, &feature_name);
    }

    #[test]
    fn test_set_version() {
        // Using known files in the project so the test succeed including the file
        // check.
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            channels = []
            platforms = ["linux-64", "win-64"]
        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        assert_eq!(
            manifest
                .workspace
                .workspace
                .version
                .as_ref()
                .unwrap()
                .clone(),
            Version::from_str("0.1.0", ParseStrictness::Strict).unwrap()
        );

        manifest.set_version(&String::from("1.2.3")).unwrap();

        assert_eq!(
            manifest
                .workspace
                .workspace
                .version
                .as_ref()
                .unwrap()
                .clone(),
            Version::from_str("1.2.3", ParseStrictness::Strict).unwrap()
        );

        // A `-` reads as `_`, both when set and when read from the manifest.
        manifest.set_version("1.2.3-rc.1").unwrap();
        let version = manifest.workspace.workspace.version.as_ref().unwrap();
        assert_eq!(version.as_str(), "1.2.3_rc.1");

        let manifest = parse_pixi_toml(&file_contents.replace("0.1.0", "0.11.0-dev.19"));
        let version = manifest.manifest.workspace.version.as_ref().unwrap();
        assert_eq!(version.as_str(), "0.11.0_dev.19");
    }

    #[test]
    fn test_set_description() {
        // Using known files in the project so the test succeed including the file
        // check.
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            description = "foo description"
            channels = []
            platforms = ["linux-64", "win-64"]
        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        assert_eq!(
            manifest
                .workspace
                .workspace
                .description
                .as_ref()
                .unwrap()
                .clone(),
            String::from("foo description")
        );

        manifest.set_description("my new description");

        assert_eq!(
            manifest
                .workspace
                .workspace
                .description
                .as_ref()
                .unwrap()
                .clone(),
            String::from("my new description")
        );
    }

    #[test]
    fn test_add_platforms() {
        // Using known files in the project so the test succeed including the file
        // check.
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            description = "foo description"
            channels = []
            platforms = ["linux-64", "win-64"]
        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        fn pp(p: Subdir) -> PixiPlatform {
            PixiPlatform::from_subdir(p)
        }
        fn pn(p: Subdir) -> PixiPlatformName {
            p.into()
        }

        assert_eq!(
            manifest.workspace.workspace.platforms,
            [pp(Subdir::Linux64), pp(Subdir::Win64)]
                .into_iter()
                .collect::<IndexSet<_>>()
        );

        manifest
            .add_platforms([pp(Subdir::OsxArm64)].iter(), &FeatureName::Default)
            .unwrap();

        assert_eq!(
            manifest.workspace.workspace.platforms,
            [pp(Subdir::Linux64), pp(Subdir::Win64), pp(Subdir::OsxArm64),]
                .into_iter()
                .collect::<IndexSet<_>>()
        );

        manifest
            .add_platforms(
                [pp(Subdir::LinuxAarch64), pp(Subdir::Osx64)].iter(),
                &FeatureName::from("test"),
            )
            .unwrap();

        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("test"))
                .unwrap()
                .platforms
                .clone()
                .unwrap(),
            [pn(Subdir::LinuxAarch64), pn(Subdir::Osx64)]
                .into_iter()
                .collect::<IndexSet<_>>()
        );

        manifest
            .add_platforms(
                [pp(Subdir::LinuxAarch64), pp(Subdir::Win64)].iter(),
                &FeatureName::from("test"),
            )
            .unwrap();

        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("test"))
                .unwrap()
                .platforms
                .clone()
                .unwrap(),
            [
                pn(Subdir::LinuxAarch64),
                pn(Subdir::Osx64),
                pn(Subdir::Win64),
            ]
            .into_iter()
            .collect::<IndexSet<_>>()
        );
    }

    #[test]
    fn test_add_platform_preserves_order_and_formatting() {
        // A steady-state manifest (no `[system-requirements]`, so no pending
        // migration) with a deliberately non-alphabetical `platforms` array and
        // a user comment on one entry. Adding a platform must append in place:
        // the declaration order survives (it is not re-sorted), the new entry
        // lands last, and the existing comment is preserved.
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    "win-64", # windows first on purpose
    "linux-64",
]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(
            !workspace.manifest.workspace.must_migrate,
            "no [system-requirements] means no pending migration"
        );

        let mut editable = workspace.editable();
        editable
            .add_platforms(
                [PixiPlatform::from_subdir(Subdir::OsxArm64)].iter(),
                &FeatureName::Default,
            )
            .unwrap();

        let after = editable.document.to_string();
        let win = after.find("\"win-64\"").expect("win-64 entry present");
        let linux = after.find("\"linux-64\"").expect("linux-64 entry present");
        let osx = after
            .find("\"osx-arm64\"")
            .expect("osx-arm64 entry appended");
        assert!(
            win < linux && linux < osx,
            "declaration order must be preserved and the new entry appended last:\n{after}"
        );
        assert!(
            after.contains("# windows first on purpose"),
            "the existing entry's comment must survive the add:\n{after}"
        );
    }

    fn platform_order(manifest: &WorkspaceManifestMut<'_>) -> Vec<String> {
        manifest
            .workspace
            .workspace
            .platforms
            .iter()
            .map(|p| p.name().to_string())
            .collect()
    }

    #[test]
    fn test_move_workspace_platform_reorders() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64", "osx-64", "win-64"]
"#;
        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        let pn = |s: &str| PixiPlatformName::try_from(s).unwrap();

        editable
            .move_workspace_platform(&pn("win-64"), &PlatformMove::ToTop)
            .unwrap();
        assert_eq!(platform_order(&editable), ["win-64", "linux-64", "osx-64"]);

        editable
            .move_workspace_platform(&pn("win-64"), &PlatformMove::Before(pn("osx-64")))
            .unwrap();
        assert_eq!(platform_order(&editable), ["linux-64", "win-64", "osx-64"]);

        editable
            .move_workspace_platform(&pn("win-64"), &PlatformMove::After(pn("osx-64")))
            .unwrap();
        assert_eq!(platform_order(&editable), ["linux-64", "osx-64", "win-64"]);

        editable
            .move_workspace_platform(&pn("linux-64"), &PlatformMove::ToBottom)
            .unwrap();
        assert_eq!(platform_order(&editable), ["osx-64", "win-64", "linux-64"]);

        // The document array reflects the final in-memory order.
        let doc = editable.document.to_string();
        let osx = doc.find("\"osx-64\"").unwrap();
        let win = doc.find("\"win-64\"").unwrap();
        let linux = doc.find("\"linux-64\"").unwrap();
        assert!(osx < win && win < linux, "{doc}");
    }

    #[test]
    fn test_move_workspace_platform_noop_leaves_document_untouched() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    "linux-64", # keep me
    "osx-64",
]
"#;
        let mut workspace = parse_pixi_toml(file_contents);
        let before = workspace.editable().document.to_string();

        let mut editable = workspace.editable();
        // osx-64 is already last, so moving it to the bottom changes nothing.
        editable
            .move_workspace_platform(
                &PixiPlatformName::try_from("osx-64").unwrap(),
                &PlatformMove::ToBottom,
            )
            .unwrap();

        assert_eq!(
            editable.document.to_string(),
            before,
            "a no-op move must not rewrite the array (would drop the comment)"
        );
    }

    #[test]
    fn test_move_workspace_platform_errors() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64", "osx-64"]
"#;
        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        let pn = |s: &str| PixiPlatformName::try_from(s).unwrap();

        let err = editable
            .move_workspace_platform(&pn("win-64"), &PlatformMove::ToTop)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not define a platform named 'win-64'"),
            "{err}"
        );

        let err = editable
            .move_workspace_platform(&pn("linux-64"), &PlatformMove::Before(pn("win-64")))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not define a platform named 'win-64'"),
            "{err}"
        );

        let err = editable
            .move_workspace_platform(&pn("linux-64"), &PlatformMove::Before(pn("linux-64")))
            .unwrap_err();
        assert!(err.to_string().contains("relative to itself"), "{err}");
    }

    #[test]
    fn test_auto_detected_definition_survives_toml_round_trip() {
        fn gvp(
            name: &str,
            version: &str,
            build: &str,
        ) -> rattler_conda_types::GenericVirtualPackage {
            rattler_conda_types::GenericVirtualPackage {
                name: PackageName::try_from(name).unwrap(),
                version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
                build_string: BuildString::new_unchecked(build),
            }
        }
        // `"0"` build strings mirror what rattler's detection emits for
        // version-only virtual packages; the manifest's friendly form drops
        // them, so the round trip must still compare equal.
        let customised = vec![
            gvp("__glibc", "2.42", "0"),
            gvp("__linux", "7.0.8", "0"),
            gvp("__archspec", "1", "zen5"),
        ];
        let candidate = PixiPlatform::from_detection(None, Subdir::Linux64, customised).unwrap();

        let mut workspace =
            parse_pixi_toml("[workspace]\nname = \"x\"\nchannels = []\nplatforms = [\"win-64\"]\n");
        workspace
            .editable()
            .add_platforms(std::iter::once(&candidate), &FeatureName::Default)
            .unwrap();
        let doc = workspace.document.to_string();

        // Re-parse, mimicking a second `add auto-detected` invocation reading the
        // manifest the first one wrote.
        let reparsed = parse_pixi_toml(&doc);
        let stored = reparsed
            .manifest
            .workspace
            .platforms
            .iter()
            .find(|p| p.name() == candidate.name())
            .expect("written platform parses back");

        assert!(
            stored.has_same_definition(&candidate),
            "definition must survive the round trip:\n stored:    {:?}\n candidate: {:?}",
            stored.customised_virtual_packages(),
            candidate.customised_virtual_packages(),
        );
    }

    #[test]
    fn test_add_allows_duplicate_definition_under_different_name() {
        fn cuda_platform(name: &str) -> PixiPlatform {
            PixiPlatform::new_with_defaults(
                PixiPlatformName::try_from(name).unwrap(),
                Subdir::Linux64,
                vec![gvp("__cuda", "12")],
            )
            .unwrap()
        }
        let first = cuda_platform("gpu-a");
        let second = cuda_platform("gpu-b");

        let mut workspace =
            parse_pixi_toml("[workspace]\nname = \"x\"\nchannels = []\nplatforms = [\"win-64\"]\n");
        let outcomes = workspace
            .editable()
            .add_platforms(std::iter::once(&first), &FeatureName::Default)
            .unwrap();

        assert_matches::assert_matches!(&outcomes[&first], PlatformAddOutcome::Added);

        // Same subdir + virtual packages under a different name is allowed.
        let outcomes = workspace
            .editable()
            .add_platforms(std::iter::once(&second), &FeatureName::Default)
            .unwrap();

        assert_matches::assert_matches!(&outcomes[&second], PlatformAddOutcome::Added);

        // Re-adding the identical platform (same name + definition) is a no-op.
        let outcomes = workspace
            .editable()
            .add_platforms(std::iter::once(&first), &FeatureName::Default)
            .unwrap();

        assert_matches::assert_matches!(&outcomes[&first], PlatformAddOutcome::Unchanged);

        let editable = workspace.editable();
        assert_eq!(platform_order(&editable), ["win-64", "gpu-a", "gpu-b"]);
        assert!(editable.workspace.workspace.platforms[1].has_same_definition(&first));
        assert!(editable.workspace.workspace.platforms[2].has_same_definition(&second));
        assert!(
            editable.workspace.workspace.platforms[1]
                .has_same_definition(&editable.workspace.workspace.platforms[2])
        );
        assert_snapshot!(editable.document.to_string(), @r#"
[workspace]
name = "x"
channels = []
platforms = ["win-64", { name = "gpu-a", subdir = "linux-64", cuda = "12" }, { name = "gpu-b", subdir = "linux-64", cuda = "12" }]
"#);
    }

    #[test]
    fn test_edit_existing_into_duplicate_definition() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { name = "gpu-a", subdir = "linux-64", cuda = "12.0" },
    { name = "gpu-b", subdir = "linux-64", cuda = "13.0" },
]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        editable
            .edit_workspace_platform(
                &PixiPlatformName::try_from("gpu-b").unwrap(),
                PlatformEdit {
                    insert_or_update_virtual_packages: vec![gvp("__cuda", "12.0")],
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(platform_order(&editable), ["gpu-a", "gpu-b"]);
        assert!(
            editable.workspace.workspace.platforms[0]
                .has_same_definition(&editable.workspace.workspace.platforms[1])
        );
        assert_snapshot!(editable.document.to_string(), @r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { name = "gpu-a", subdir = "linux-64", cuda = "12.0" },
    { name = "gpu-b", subdir = "linux-64", cuda = "12.0" },
]
"#);
    }

    #[test]
    fn test_edit_auto_named_into_another_auto_named_rejected() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { subdir = "linux-64", cuda = "12.0" },
    { subdir = "linux-64", cuda = "13.0" },
]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        let err = editable
            .edit_workspace_platform(
                &PixiPlatformName::try_from("linux-64-cuda-13-0").unwrap(),
                PlatformEdit {
                    insert_or_update_virtual_packages: vec![gvp("__cuda", "12.0")],
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert_matches::assert_matches!(&err, PlatformEditError::EditRenamesOntoExisting{name, renamed} if name.as_str() == "linux-64-cuda-13-0" && renamed.as_str() == "linux-64-cuda-12-0");

        assert_eq!(
            platform_order(&editable),
            ["linux-64-cuda-12-0", "linux-64-cuda-13-0"]
        );
        assert_eq!(editable.document.to_string(), file_contents);
    }

    #[test]
    fn test_identical_auto_named_duplicates_rejected() {
        let toml = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { subdir = "linux-64", cuda = "12.0" },
    { subdir = "linux-64", cuda = "12.0" },
]
"#;
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(toml, Path::new(""));
        let err = manifest.unwrap_err();
        insta::assert_snapshot!(format_parse_error(toml, err.error), @r#"
         × duplicate key: `linux-64-cuda-12-0`
          ╭─[pixi.toml:7:5]
        5 │ platforms = [
        6 │     { subdir = "linux-64", cuda = "12.0" },
          ·     ───────────────────┬──────────────────
          ·                        ╰── first defined here
        7 │     { subdir = "linux-64", cuda = "12.0" },
          ·     ───────────────────┬──────────────────
          ·                        ╰── duplicate defined here
        8 │ ]
          ╰────
        "#);
    }

    #[test]
    fn test_identical_named_duplicates_accepted() {
        let toml = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { name = "gpu-a", subdir = "linux-64", cuda = "12.0" },
    { name = "gpu-b", subdir = "linux-64", cuda = "12.0" },
]
"#;
        let mut workspace = parse_pixi_toml(toml);

        assert_eq!(platform_order(&workspace.editable()), ["gpu-a", "gpu-b"]);
        let platforms = &workspace.manifest.workspace.platforms;
        assert!(platforms[0].has_same_definition(&platforms[1]));

        let expected = PixiPlatform::new_with_defaults(
            PixiPlatformName::try_from("gpu-a").unwrap(),
            Subdir::Linux64,
            vec![gvp("__cuda", "12.0")],
        )
        .unwrap();
        assert!(platforms[0].has_same_definition(&expected));
    }

    #[test]
    fn test_add_replaces_definition_preserving_position_and_decor() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    "win-64", # first
    # keep this platform's comment
    { name = "gpu", platform = "linux-64", cuda = "12.0", glibc = "2.28" }, # gpu
    "osx-arm64", # last
]
"#;
        for subdir in [Subdir::Linux64, Subdir::LinuxAarch64] {
            let mut workspace = parse_pixi_toml(file_contents);
            let mut editable = workspace.editable();
            let original = editable.workspace.workspace.platforms[1].clone();
            let replacement = PixiPlatform::new_with_defaults(
                original.name().clone(),
                subdir,
                vec![gvp("__cuda", "13.0")],
            )
            .unwrap();

            let outcomes = editable
                .add_platforms([&replacement], &FeatureName::Default)
                .unwrap();

            assert_eq!(outcomes.len(), 1);
            assert_matches::assert_matches!(
                &outcomes[&replacement],
                PlatformAddOutcome::Replaced { previous }
                    if previous.has_same_definition(&original)
            );
            assert_eq!(platform_order(&editable), ["win-64", "gpu", "osx-arm64"]);
            assert!(
                editable.workspace.workspace.platforms[1].has_same_definition(&replacement),
                "replacement must drop the old glibc override and allow a subdir change"
            );
            let after = editable.document.to_string();
            let rendered = crate::toml::platform::pixi_platform_to_toml_value(&replacement);
            assert_eq!(
                after,
                file_contents.replace(
                    r#"{ name = "gpu", platform = "linux-64", cuda = "12.0", glibc = "2.28" }"#,
                    &rendered.to_string(),
                )
            );
            let reparsed = parse_pixi_toml(&after);
            assert!(reparsed.manifest.workspace.platforms[1].has_same_definition(&replacement));
        }
    }

    #[test]
    fn test_add_identical_definition_leaves_document_untouched() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { name = 'gpu', platform = 'linux-64', cuda = '12.0' }, # keep spelling
]
"#;
        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        let platform = editable.workspace.workspace.platforms[0].clone();
        let outcomes = editable
            .add_platforms([&platform], &FeatureName::Default)
            .unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_matches::assert_matches!(&outcomes[&platform], PlatformAddOutcome::Unchanged);
        assert_eq!(editable.document.to_string(), file_contents);
    }

    #[test]
    fn test_add_replacement_allows_duplicate_definition() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { name = "gpu", subdir = "linux-64", cuda = "12.0" },
    { name = "other", subdir = "linux-64", cuda = "13.0" },
]
"#;
        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        let original = editable.workspace.workspace.platforms[0].clone();
        let replacement = PixiPlatform::new_with_defaults(
            original.name().clone(),
            Subdir::Linux64,
            vec![gvp("__cuda", "13.0")],
        )
        .unwrap();
        let added = PixiPlatform::from_subdir(Subdir::OsxArm64);
        let outcomes = editable
            .add_platforms([&added, &replacement], &FeatureName::Default)
            .unwrap();

        assert_eq!(outcomes.len(), 2);
        assert_matches::assert_matches!(&outcomes[&added], PlatformAddOutcome::Added);
        assert_matches::assert_matches!(
            &outcomes[&replacement],
            PlatformAddOutcome::Replaced { previous }
                if previous.has_same_definition(&original)
        );
        assert!(editable.workspace.workspace.platforms[0].has_same_definition(&replacement));
        assert!(
            editable.workspace.workspace.platforms[0]
                .has_same_definition(&editable.workspace.workspace.platforms[1])
        );
        assert_eq!(platform_order(&editable), vec!["gpu", "other", "osx-arm64"]);
        assert_snapshot!(editable.document.to_string(), @r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { name = "gpu", subdir = "linux-64", cuda = "13.0" },
    { name = "other", subdir = "linux-64", cuda = "13.0" },
    "osx-arm64",
]
"#);
    }

    #[test]
    fn test_add_allows_duplicate_definitions_in_incoming_batch() {
        let file_contents = "[workspace]\nname = \"foo\"\nchannels = []\nplatforms = []\n";
        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        let platforms: Vec<_> = ["gpu-a", "gpu-b"]
            .into_iter()
            .map(|name| {
                PixiPlatform::new_with_defaults(
                    PixiPlatformName::try_from(name).unwrap(),
                    Subdir::Linux64,
                    vec![gvp("__cuda", "13.0")],
                )
                .unwrap()
            })
            .collect();
        let outcomes = editable
            .add_platforms(&platforms, &FeatureName::Default)
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_matches::assert_matches!(&outcomes[&platforms[0]], PlatformAddOutcome::Added);
        assert_matches::assert_matches!(&outcomes[&platforms[1]], PlatformAddOutcome::Added);
        assert_eq!(platform_order(&editable), vec!["gpu-a", "gpu-b"]);
        assert!(editable.workspace.workspace.platforms[0].has_same_definition(&platforms[0]));
        assert!(editable.workspace.workspace.platforms[1].has_same_definition(&platforms[1]));
        assert!(
            editable.workspace.workspace.platforms[1]
                .has_same_definition(&editable.workspace.workspace.platforms[0])
        );
        assert_snapshot!(editable.document.to_string(), @r#"
[workspace]
name = "foo"
channels = []
platforms = [{ name = "gpu-a", subdir = "linux-64", cuda = "13.0" }, { name = "gpu-b", subdir = "linux-64", cuda = "13.0" }]
"#);
    }

    #[test]
    fn test_add_platform_outcomes_include_feature_membership_and_replacements() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    "win-64",
    { name = "gpu", subdir = "linux-64", cuda = "12.0" },
]
"#;
        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        let feature = FeatureName::from("cuda");
        let windows = PixiPlatform::from_subdir(Subdir::Win64);
        let added = PixiPlatform::from_subdir(Subdir::OsxArm64);
        let original = editable.workspace.workspace.platforms[1].clone();
        let replacement = PixiPlatform::new_with_defaults(
            original.name().clone(),
            Subdir::Linux64,
            vec![gvp("__cuda", "13.0")],
        )
        .unwrap();
        let outcomes = editable
            .add_platforms([&windows, &replacement, &added], &feature)
            .unwrap();
        assert_eq!(outcomes.len(), 3);
        assert_matches::assert_matches!(&outcomes[&windows], PlatformAddOutcome::Added);
        assert_matches::assert_matches!(&outcomes[&added], PlatformAddOutcome::Added);
        assert_matches::assert_matches!(
            &outcomes[&replacement],
            PlatformAddOutcome::Replaced { previous }
                if previous.has_same_definition(&original)
        );
        let feature_platforms = editable
            .workspace
            .feature(&feature)
            .unwrap()
            .platforms
            .as_ref()
            .unwrap();
        assert_eq!(
            feature_platforms
                .iter()
                .map(|name| name.as_str())
                .collect::<Vec<_>>(),
            ["win-64", "gpu", "osx-arm64"]
        );
        let before = editable.document.to_string();
        let outcomes = editable
            .add_platforms([&windows, &replacement, &added], &feature)
            .unwrap();
        assert_eq!(outcomes.len(), 3);
        assert!(
            outcomes
                .values()
                .all(|outcome| matches!(outcome, PlatformAddOutcome::Unchanged))
        );
        assert_eq!(editable.document.to_string(), before);
    }

    #[test]
    fn test_add_replacement_commits_pending_legacy_migration() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[system-requirements]
cuda = "12.0"

[feature.gpu]
platforms = ["linux-64"]
system-requirements = { cuda = "12.0" }
"#;
        let mut workspace = parse_pixi_toml(file_contents);
        let mut editable = workspace.editable();
        assert!(editable.workspace.workspace.must_migrate);
        let original = editable.workspace.workspace.platforms[0].clone();
        let replacement = PixiPlatform::new_with_defaults(
            original.name().clone(),
            Subdir::Linux64,
            vec![gvp("__cuda", "13.0")],
        )
        .unwrap();
        let outcomes = editable
            .add_platforms([&replacement], &FeatureName::Default)
            .unwrap();
        assert_matches::assert_matches!(
            &outcomes[&replacement],
            PlatformAddOutcome::Replaced { previous }
                if previous.has_same_definition(&original)
        );
        assert!(!editable.workspace.workspace.must_migrate);
        assert!(!editable.workspace.workspace.use_platform_composition);
        let after = editable.document.to_string();
        assert!(!after.contains("system-requirements"), "{after}");
        let reparsed = parse_pixi_toml(&after);
        assert_eq!(reparsed.manifest.workspace.platforms.len(), 1);
        assert!(reparsed.manifest.workspace.platforms[0].has_same_definition(&replacement));
        assert!(
            reparsed
                .manifest
                .feature(&FeatureName::from("gpu"))
                .unwrap()
                .platforms
                .as_ref()
                .unwrap()
                .contains(replacement.name())
        );
    }

    #[test]
    fn test_platform_with_virtual_packages_and_feature_reference_are_all_listed() {
        let file_contents = r#"
[workspace]
channels = ["https://prefix.dev/conda-forge"]
platforms = [
  "linux-64",
  { subdir = "linux-64", cuda = "12.9" },
]

[feature.cuda-backends]
platforms = ["linux-64-cuda-12-9"]
"#;
        let workspace = parse_pixi_toml(file_contents);

        // The workspace must list both the bare subdir and the
        // cuda-tagged platform, with the latter synthesised to a stable
        // name. The feature reference resolves to the existing entry without
        // adding a duplicate.
        let names: Vec<String> = workspace
            .manifest
            .workspace
            .platforms
            .iter()
            .map(|p| p.name().to_string())
            .collect();
        assert_eq!(names, ["linux-64", "linux-64-cuda-12-9"]);

        // The feature's declared platform points at the synthesised name.
        let feature = &workspace.manifest.features[&FeatureName::from("cuda-backends")];
        let feature_platforms: Vec<String> = feature
            .platforms
            .as_ref()
            .expect("feature declares platforms")
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(feature_platforms, ["linux-64-cuda-12-9"]);
    }

    #[test]
    fn test_remove_platforms() {
        // Using known files in the project so the test succeed including the file
        // check.
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            description = "foo description"
            channels = []
            platforms = ["linux-64", "win-64"]

            [feature.test]
            platforms = ["linux-64", "win-64", "osx-64"]

            [environments]
            test = ["test"]
        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        fn pp(p: Subdir) -> PixiPlatform {
            PixiPlatform::from_subdir(p)
        }
        fn pn(p: Subdir) -> PixiPlatformName {
            p.into()
        }

        // `osx-64` lands in workspace.platforms via the [system-requirements]
        // migration's pre-scan: feature.test references it, it parses as a
        // conda subdir, so the migration appends it to the workspace's
        // platform set as a bare subdir-platform.
        assert_eq!(
            manifest.workspace.workspace.platforms,
            [pp(Subdir::Linux64), pp(Subdir::Win64), pp(Subdir::Osx64),]
                .into_iter()
                .collect::<IndexSet<_>>()
        );

        manifest
            .remove_platforms([pp(Subdir::Linux64)].iter(), &FeatureName::Default)
            .unwrap();

        assert_eq!(
            manifest.workspace.workspace.platforms,
            [pp(Subdir::Win64), pp(Subdir::Osx64)]
                .into_iter()
                .collect::<IndexSet<_>>()
        );

        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("test"))
                .unwrap()
                .platforms
                .clone()
                .unwrap(),
            [pn(Subdir::Linux64), pn(Subdir::Win64), pn(Subdir::Osx64),]
                .into_iter()
                .collect::<IndexSet<_>>()
        );

        manifest
            .remove_platforms(
                [pp(Subdir::Linux64), pp(Subdir::Osx64)].iter(),
                &FeatureName::from("test"),
            )
            .unwrap();

        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("test"))
                .unwrap()
                .platforms
                .clone()
                .unwrap(),
            [pn(Subdir::Win64)].into_iter().collect::<IndexSet<_>>()
        );

        // Test removing non-existing platforms
        assert!(
            manifest
                .remove_platforms(
                    [pp(Subdir::Linux64), pp(Subdir::Osx64)].iter(),
                    &FeatureName::from("test"),
                )
                .is_err()
        );
    }

    /// `remove_workspace_platforms` intentionally leaves feature platform
    /// lists alone -- a feature that explicitly enumerates its platforms is
    /// an opt-in to that exact set, not a derivation from the workspace.
    /// The resulting "dangling" reference (a feature listing a platform
    /// the workspace no longer declares) is the documented post-state and
    /// must not break manifest construction or feature lookup.
    #[test]
    fn test_workspace_remove_leaves_feature_reference() {
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            channels = []
            platforms = ["linux-64", "osx-arm64"]

            [feature.gpu]
            platforms = ["osx-arm64"]

            [environments]
            gpu = ["gpu"]
        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        fn pp(p: Subdir) -> PixiPlatform {
            PixiPlatform::from_subdir(p)
        }
        fn pn(p: Subdir) -> PixiPlatformName {
            p.into()
        }

        // Workspace-level remove of OsxArm64.
        manifest
            .remove_platforms([pp(Subdir::OsxArm64)].iter(), &FeatureName::Default)
            .unwrap();

        assert_eq!(
            manifest.workspace.workspace.platforms,
            [pp(Subdir::Linux64)].into_iter().collect::<IndexSet<_>>(),
        );

        // The feature still references OsxArm64 -- this is the dangling
        // reference. Reading it back must still work.
        let dangling = manifest
            .workspace
            .feature(&FeatureName::from("gpu"))
            .unwrap()
            .platforms
            .clone()
            .unwrap();
        assert_eq!(
            dangling,
            [pn(Subdir::OsxArm64)].into_iter().collect::<IndexSet<_>>(),
        );
    }

    /// `add --feature` and `remove --feature` are intentionally asymmetric:
    /// add extends both the workspace and the named feature (a feature can
    /// only reference workspace-declared platforms, so the workspace has to
    /// grow), while remove only shrinks the feature (other features or
    /// environments may still depend on the workspace-level entry).
    #[test]
    fn test_add_remove_feature_scoped_is_asymmetric() {
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            channels = []
            platforms = ["linux-64"]

            [feature.gpu]
            platforms = []

            [environments]
            gpu = ["gpu"]
        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        fn pp(p: Subdir) -> PixiPlatform {
            PixiPlatform::from_subdir(p)
        }
        fn pn(p: Subdir) -> PixiPlatformName {
            p.into()
        }

        // `add ... --feature gpu` extends both sides.
        manifest
            .add_platforms([pp(Subdir::OsxArm64)].iter(), &FeatureName::from("gpu"))
            .unwrap();
        assert_eq!(
            manifest.workspace.workspace.platforms,
            [pp(Subdir::Linux64), pp(Subdir::OsxArm64)]
                .into_iter()
                .collect::<IndexSet<_>>(),
        );
        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("gpu"))
                .unwrap()
                .platforms
                .clone()
                .unwrap(),
            [pn(Subdir::OsxArm64)].into_iter().collect::<IndexSet<_>>(),
        );

        // `remove ... --feature gpu` shrinks only the feature.
        manifest
            .remove_platforms([pp(Subdir::OsxArm64)].iter(), &FeatureName::from("gpu"))
            .unwrap();
        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("gpu"))
                .unwrap()
                .platforms
                .clone()
                .unwrap(),
            IndexSet::<PixiPlatformName>::new(),
        );
        // Workspace still lists OsxArm64 -- another feature or environment
        // might still reference it.
        assert_eq!(
            manifest.workspace.workspace.platforms,
            [pp(Subdir::Linux64), pp(Subdir::OsxArm64)]
                .into_iter()
                .collect::<IndexSet<_>>(),
        );
    }

    #[test]
    fn test_add_channels() {
        // Using known files in the project so the test succeed including the file
        // check.
        let file_contents = r#"
[project]
name = "foo"
channels = []
platforms = ["linux-64", "win-64"]

[dependencies]

[feature.test.dependencies]
    "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        assert_eq!(manifest.workspace.workspace.channels, IndexSet::new());

        let conda_forge =
            PrioritizedChannel::from(NamedChannelOrUrl::Name(String::from("conda-forge")));
        manifest
            .add_channels([conda_forge.clone()], &FeatureName::Default, false)
            .unwrap();

        let cuda_feature = FeatureName::from("cuda");
        let nvidia = PrioritizedChannel::from(NamedChannelOrUrl::Name(String::from("nvidia")));
        manifest
            .add_channels([nvidia.clone()], &cuda_feature, false)
            .unwrap();

        let test_feature = FeatureName::from("test");
        manifest
            .add_channels(
                [
                    PrioritizedChannel::from(NamedChannelOrUrl::Name(String::from("test"))),
                    PrioritizedChannel::from(NamedChannelOrUrl::Name(String::from("test2"))),
                ],
                &test_feature,
                false,
            )
            .unwrap();

        assert_eq!(
            manifest.workspace.workspace.channels,
            vec![PrioritizedChannel {
                channel: NamedChannelOrUrl::Name(String::from("conda-forge")),
                priority: None,
                exclude_newer: None,
            }]
            .into_iter()
            .collect::<IndexSet<_>>()
        );

        // Try to add again, should not add more channels
        manifest
            .add_channels([conda_forge.clone()], &FeatureName::Default, false)
            .unwrap();

        assert_eq!(
            manifest.workspace.workspace.channels,
            vec![PrioritizedChannel {
                channel: NamedChannelOrUrl::Name(String::from("conda-forge")),
                priority: None,
                exclude_newer: None,
            }]
            .into_iter()
            .collect::<IndexSet<_>>()
        );

        assert_eq!(
            manifest
                .workspace
                .features
                .get(&cuda_feature)
                .unwrap()
                .channels
                .clone()
                .unwrap(),
            vec![PrioritizedChannel {
                channel: NamedChannelOrUrl::Name(String::from("nvidia")),
                priority: None,
                exclude_newer: None,
            }]
            .into_iter()
            .collect::<IndexSet<_>>()
        );

        // Try to add again, should not add more channels
        manifest
            .add_channels([nvidia.clone()], &cuda_feature, false)
            .unwrap();

        assert_eq!(
            manifest
                .workspace
                .features
                .get(&cuda_feature)
                .unwrap()
                .channels
                .clone()
                .unwrap(),
            vec![PrioritizedChannel {
                channel: NamedChannelOrUrl::Name(String::from("nvidia")),
                priority: None,
                exclude_newer: None,
            }]
            .into_iter()
            .collect::<IndexSet<_>>()
        );

        assert_eq!(
            manifest
                .workspace
                .features
                .get(&test_feature)
                .unwrap()
                .channels
                .clone()
                .unwrap(),
            vec![
                PrioritizedChannel {
                    channel: NamedChannelOrUrl::Name(String::from("test")),
                    priority: None,
                    exclude_newer: None,
                },
                PrioritizedChannel {
                    channel: NamedChannelOrUrl::Name(String::from("test2")),
                    priority: None,
                    exclude_newer: None,
                },
            ]
            .into_iter()
            .collect::<IndexSet<_>>()
        );

        // Test custom channel urls
        let custom_channel = PrioritizedChannel {
            channel: NamedChannelOrUrl::Url("https://custom.com/channel".parse().unwrap()),
            priority: None,
            exclude_newer: None,
        };
        manifest
            .add_channels([custom_channel.clone()], &FeatureName::Default, false)
            .unwrap();

        assert!(
            manifest
                .workspace
                .workspace
                .channels
                .iter()
                .any(|c| c.channel == custom_channel.channel)
        );

        // Test adding priority
        let prioritized_channel1 = PrioritizedChannel {
            channel: NamedChannelOrUrl::Name(String::from("prioritized")),
            priority: Some(12i32),
            exclude_newer: None,
        };
        manifest
            .add_channels([prioritized_channel1.clone()], &FeatureName::Default, false)
            .unwrap();

        assert!(
            manifest
                .workspace
                .workspace
                .channels
                .iter()
                .any(|c| c.channel == prioritized_channel1.channel && c.priority == Some(12i32))
        );

        let prioritized_channel2 = PrioritizedChannel {
            channel: NamedChannelOrUrl::Name(String::from("prioritized2")),
            priority: Some(-12i32),
            exclude_newer: None,
        };
        manifest
            .add_channels([prioritized_channel2.clone()], &FeatureName::Default, false)
            .unwrap();

        assert!(
            manifest
                .workspace
                .workspace
                .channels
                .iter()
                .any(|c| c.channel == prioritized_channel2.channel && c.priority == Some(-12i32))
        );

        assert_snapshot!(manifest.document.to_string());
    }

    #[test]
    fn test_remove_channels() {
        // Using known files in the project so the test succeed including the file
        // check.
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            description = "foo description"
            channels = ["conda-forge"]
            platforms = ["linux-64", "win-64"]

            [feature.test]
            channels = ["test_channel"]
        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        assert_eq!(
            manifest.workspace.workspace.channels,
            vec![PrioritizedChannel::from(NamedChannelOrUrl::Name(
                String::from("conda-forge")
            ))]
            .into_iter()
            .collect::<IndexSet<_>>()
        );

        manifest
            .remove_channels(
                [PrioritizedChannel {
                    channel: NamedChannelOrUrl::Name(String::from("conda-forge")),
                    priority: None,
                    exclude_newer: None,
                }],
                &FeatureName::Default,
            )
            .unwrap();

        assert_eq!(manifest.workspace.workspace.channels, IndexSet::new());

        manifest
            .remove_channels(
                [PrioritizedChannel {
                    channel: NamedChannelOrUrl::Name(String::from("test_channel")),
                    priority: None,
                    exclude_newer: None,
                }],
                &FeatureName::from("test"),
            )
            .unwrap();

        let feature_channels = manifest
            .workspace
            .feature(&FeatureName::from("test"))
            .unwrap()
            .channels
            .clone()
            .unwrap();
        assert_eq!(feature_channels, IndexSet::new());

        // Test failing to remove a channel that does not exist
        assert!(
            manifest
                .remove_channels(
                    [PrioritizedChannel {
                        channel: NamedChannelOrUrl::Name(String::from("conda-forge")),
                        priority: None,
                        exclude_newer: None,
                    }],
                    &FeatureName::Default,
                )
                .is_err()
        );
    }

    /// Adding a channel appends in place: the untouched entries keep their
    /// multiline layout and comments instead of being rewritten.
    #[test]
    fn test_add_channels_preserves_formatting() {
        let file_contents = r#"[workspace]
name = "foo"
channels = [
    # the community mainstay
    "conda-forge", # default
    "bioconda",
]
platforms = ["linux-64"]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .add_channels(
                [PrioritizedChannel::from(NamedChannelOrUrl::Name(
                    String::from("nvidia"),
                ))],
                &FeatureName::Default,
                false,
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = [
            # the community mainstay
            "conda-forge", # default
            "bioconda",
            "nvidia",
        ]
        platforms = ["linux-64"]
        "#);
    }

    /// Re-adding a URL channel that the document spells with a trailing
    /// slash replaces the entry: the parsed channels must not keep a stale
    /// duplicate next to the entry that is written to the document.
    #[test]
    fn test_add_channel_url_trailing_slash_variant_replaces_entry() {
        let file_contents = r#"[workspace]
name = "foo"
channels = ["https://repo.example.com/ch/"]
platforms = ["linux-64"]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .add_channels(
                [PrioritizedChannel {
                    channel: NamedChannelOrUrl::from_str("https://repo.example.com/ch").unwrap(),
                    priority: Some(10),
                    exclude_newer: None,
                }],
                &FeatureName::Default,
                false,
            )
            .unwrap();

        let document = manifest.document.to_string();
        assert_eq!(
            document.matches("repo.example.com").count(),
            1,
            "document lists the channel more than once:\n{document}"
        );
        assert_eq!(
            manifest.workspace.workspace.channels.len(),
            1,
            "parsed channels diverge from the document: {:?}",
            manifest.workspace.workspace.channels
        );
    }

    /// Prepending a channel inserts it in front while the existing entries
    /// keep their formatting.
    #[test]
    fn test_prepend_channel_preserves_formatting() {
        let file_contents = r#"[workspace]
name = "foo"
channels = [
    "conda-forge", # default
    "bioconda",
]
platforms = ["linux-64"]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .add_channels(
                [PrioritizedChannel::from(NamedChannelOrUrl::Name(
                    String::from("nvidia"),
                ))],
                &FeatureName::Default,
                true,
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = [
            "nvidia",
            "conda-forge", # default
            "bioconda",
        ]
        platforms = ["linux-64"]
        "#);
    }

    /// Removing a channel removes only its line: the surviving entries keep
    /// their multiline layout and comments.
    #[test]
    fn test_remove_channels_preserves_formatting() {
        let file_contents = r#"[workspace]
name = "foo"
channels = [
    # the community mainstay
    "conda-forge", # default
    "bioconda", # remove me
]
platforms = ["linux-64"]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .remove_channels(
                [PrioritizedChannel::from(NamedChannelOrUrl::Name(
                    String::from("bioconda"),
                ))],
                &FeatureName::Default,
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = [
            # the community mainstay
            "conda-forge", # default
        ]
        platforms = ["linux-64"]
        "#);
    }

    /// Removing a URL channel that is written with a trailing slash in the
    /// manifest must remove it from the TOML document as well:
    /// `NamedChannelOrUrl` normalizes the trailing slash away while the raw
    /// file contents keep it.
    #[test]
    fn test_remove_url_channel_with_trailing_slash() {
        let file_contents = r#"[workspace]
name = "foo"
channels = ["https://repo.example.com/ch/"]
platforms = ["linux-64"]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .remove_channels(
                [PrioritizedChannel::from(
                    "https://repo.example.com/ch/"
                        .parse::<NamedChannelOrUrl>()
                        .unwrap(),
                )],
                &FeatureName::Default,
            )
            .unwrap();

        assert_eq!(manifest.workspace.workspace.channels, IndexSet::new());
        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]
        "#);
    }

    /// Removing a channel matches it the same way adding does, so a path
    /// with a trailing slash and a URL with a query string are found even
    /// when the manifest spells them differently.
    #[test]
    fn test_remove_channel_matches_add_identity() {
        let file_contents = r#"[workspace]
name = "foo"
channels = ["z", "./local", "https://repo.example.com/ch?t=1"]
platforms = []
"#;
        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .remove_channels(
                named_channels(&["./local/", "https://repo.example.com/ch/?t=1"]),
                &FeatureName::Default,
            )
            .unwrap();

        assert_eq!(channel_names(&manifest), ["z"]);
        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = ["z"]
        platforms = []
        "#);
    }

    /// Removing a dependency must remove it from the TOML document even when
    /// the document spells the name differently than the user typed it:
    /// conda package names compare case-insensitively, so reporting success
    /// while leaving the entry in the file silently diverges.
    #[test]
    fn test_remove_dependency_with_non_normalized_name_in_document() {
        let file_contents = r#"[workspace]
name = "foo"
channels = ["conda-forge"]
platforms = ["linux-64"]

[dependencies]
hTTPx = "*"
numpy = "*"
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .remove_dependency(
                &rattler_conda_types::PackageName::from_str("httpx").unwrap(),
                SpecType::Run,
                &[],
                &FeatureName::Default,
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = ["conda-forge"]
        platforms = ["linux-64"]

        [dependencies]
        numpy = "*"
        "#);
    }

    /// Re-adding a URL channel with a different priority updates the
    /// existing entry in place even when the manifest writes the URL with a
    /// trailing slash, instead of leaving a duplicate behind.
    #[test]
    fn test_readd_url_channel_with_trailing_slash() {
        let file_contents = r#"[workspace]
name = "foo"
channels = ["https://repo.example.com/ch/"]
platforms = ["linux-64"]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .add_channels(
                [PrioritizedChannel {
                    channel: "https://repo.example.com/ch/"
                        .parse::<NamedChannelOrUrl>()
                        .unwrap(),
                    priority: Some(10),
                    exclude_newer: None,
                }],
                &FeatureName::Default,
                false,
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = [{ channel = "https://repo.example.com/ch/", priority = 10 }]
        platforms = ["linux-64"]
        "#);
    }

    /// Removing a channel that is written as an inline table with a trailing
    /// slash in its URL removes the whole entry from the TOML document.
    #[test]
    fn test_remove_inline_table_channel_with_trailing_slash() {
        let file_contents = r#"[workspace]
name = "foo"
channels = [{ channel = "https://repo.example.com/ch/", priority = 10 }]
platforms = ["linux-64"]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .remove_channels(
                [PrioritizedChannel::from(
                    "https://repo.example.com/ch/"
                        .parse::<NamedChannelOrUrl>()
                        .unwrap(),
                )],
                &FeatureName::Default,
            )
            .unwrap();

        assert_eq!(manifest.workspace.workspace.channels, IndexSet::new());
        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]
        "#);
    }

    /// Removing a channel from a feature keeps the comment of the surviving
    /// entry even when the array has no trailing comma.
    #[test]
    fn test_remove_feature_channel_preserves_formatting() {
        let file_contents = r#"[workspace]
name = "foo"
channels = ["conda-forge"]
platforms = ["linux-64"]

[feature.test]
channels = [
  "bioconda", # keep me
  "test_channel"
]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        let mut manifest = workspace.editable();
        manifest
            .remove_channels(
                [PrioritizedChannel::from(NamedChannelOrUrl::Name(
                    String::from("test_channel"),
                ))],
                &FeatureName::from("test"),
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = ["conda-forge"]
        platforms = ["linux-64"]

        [feature.test]
        channels = [
          "bioconda" # keep me
        ]
        "#);
    }

    #[test]
    fn test_environments_definition() {
        let file_contents = r#"
            [project]
            name = "foo"
            version = "0.1.0"
            channels = ["conda-forge"]
            platforms = ["linux-64", "win-64"]

            [feature.py39.dependencies]
            python = "~=3.9.0"

            [feature.py310.dependencies]
            python = "~=3.10.0"

            [feature.cuda.dependencies]
            cudatoolkit = ">=11.0,<12.0"

            [feature.test.dependencies]
            pytest = "*"

            [environments]
            default = ["py39"]
            standard = { solve-group = "test" }
            cuda = ["cuda", "py310"]
            test1 = {features = ["test", "py310"], solve-group = "test"}
            test2 = {features = ["py39"], solve-group = "test"}
        "#;
        let manifest = parse_pixi_toml(file_contents).manifest;
        let default_env = manifest.default_environment();
        assert_eq!(default_env.name, EnvironmentName::Default);
        assert_eq!(default_env.features, vec!["py39"]);

        let cuda_env = manifest
            .environment(&EnvironmentName::Named("cuda".to_string()))
            .unwrap();
        assert_eq!(cuda_env.features, vec!["cuda", "py310"]);
        assert_eq!(cuda_env.solve_group, None);

        let test1_env = manifest
            .environment(&EnvironmentName::Named("test1".to_string()))
            .unwrap();
        assert_eq!(test1_env.features, vec!["test", "py310"]);
        assert_eq!(
            test1_env
                .solve_group
                .map(|idx| manifest.solve_groups[idx].name.as_str()),
            Some("test")
        );

        let test2_env = manifest
            .environment(&EnvironmentName::Named("test2".to_string()))
            .unwrap();
        assert_eq!(test2_env.features, vec!["py39"]);
        assert_eq!(
            test2_env
                .solve_group
                .map(|idx| manifest.solve_groups[idx].name.as_str()),
            Some("test")
        );

        assert_eq!(
            test1_env.solve_group, test2_env.solve_group,
            "both environments should share the same solve group"
        );
    }

    #[test]
    fn test_feature_definition() {
        let file_contents = r#"
            [project]
            name = "foo"
            channels = []
            platforms = []

            [feature.cuda]
            dependencies = {cuda = "x.y.z", cudnn = "12.0"}
            pypi-dependencies = {torch = "~=1.9.0"}
            build-dependencies = {cmake = "*"}
            platforms = ["linux-64", "osx-arm64"]
            activation = {scripts = ["cuda_activation.sh"]}
            system-requirements = {cuda = "12"}
            channels = ["pytorch", {channel = "nvidia", priority = -1}]
            tasks = { warmup = "python warmup.py" }
            target.osx-arm64 = {dependencies = {mlx = "x.y.z"}}

        "#;
        let manifest = parse_pixi_toml(file_contents).manifest;

        let cuda_feature = manifest.features.get(&FeatureName::from("cuda")).unwrap();
        assert_eq!(cuda_feature.name, FeatureName::from("cuda"));
        assert_eq!(
            cuda_feature
                .targets
                .default()
                .dependencies
                .get(&SpecType::Run)
                .unwrap()
                .get(&PackageName::from_str("cuda").unwrap())
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec(),
            Some(&VersionSpec::from_str("x.y.z", Lenient).unwrap())
        );
        assert_eq!(
            cuda_feature
                .targets
                .default()
                .dependencies
                .get(&SpecType::Run)
                .unwrap()
                .get(&PackageName::from_str("cudnn").unwrap())
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec(),
            Some(&VersionSpec::from_str("12", Lenient).unwrap())
        );
        assert_eq!(
            cuda_feature
                .targets
                .default()
                .pypi_dependencies
                .as_ref()
                .unwrap()
                .get(&PypiPackageName::from_str("torch").expect("torch should be a valid name"))
                .and_then(|s| s.iter().next())
                .expect("pypi requirement should be available")
                .clone()
                .to_string(),
            "\"~=1.9.0\""
        );
        assert_eq!(
            cuda_feature
                .targets
                .default()
                .dependencies
                .get(&SpecType::Build)
                .unwrap()
                .get(&PackageName::from_str("cmake").unwrap())
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec(),
            Some(&VersionSpec::Any)
        );
        assert_eq!(
            cuda_feature
                .targets
                .default()
                .activation
                .as_ref()
                .unwrap()
                .scripts
                .as_ref()
                .unwrap(),
            &vec![String::from("cuda_activation.sh")]
        );
        assert_eq!(
            cuda_feature
                .channels
                .as_ref()
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            vec![
                &PrioritizedChannel {
                    channel: NamedChannelOrUrl::Name(String::from("pytorch")),
                    priority: None,
                    exclude_newer: None,
                },
                &PrioritizedChannel {
                    channel: NamedChannelOrUrl::Name(String::from("nvidia")),
                    priority: Some(-1),
                    exclude_newer: None,
                },
            ]
        );
        assert_eq!(
            cuda_feature
                .targets
                .for_target(&TargetSelector::Subdir(Subdir::OsxArm64))
                .unwrap()
                .dependencies
                .get(&SpecType::Run)
                .unwrap()
                .get(&PackageName::from_str("mlx").unwrap())
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec(),
            Some(&VersionSpec::from_str("x.y.z", Lenient).unwrap())
        );
        assert_eq!(
            cuda_feature
                .targets
                .default()
                .tasks
                .get(&"warmup".into())
                .unwrap()
                .as_single_command(&TaskRenderContext::default())
                .unwrap()
                .unwrap(),
            "python warmup.py"
        );
    }

    #[rstest]
    #[case::empty("", false)]
    #[case::just_dependencies("[dependencies]", false)]
    #[case::with_pypi_dependencies("[pypi-dependencies]\nfoo=\"*\"", true)]
    #[case::empty_pypi_dependencies("[pypi-dependencies]", true)]
    #[case::nested_in_feature_and_target("[feature.foo.target.linux-64.pypi-dependencies]", true)]
    fn test_has_pypi_dependencies(
        #[case] file_contents: &str,
        #[case] should_have_pypi_dependencies: bool,
    ) {
        let manifest =
            parse_pixi_toml(format!("{PROJECT_BOILERPLATE}\n{file_contents}").as_str()).manifest;

        assert_eq!(
            manifest.has_pypi_dependencies(),
            should_have_pypi_dependencies,
        );
    }

    #[test]
    fn test_add_task() {
        let file_contents = r#"
[project]
name = "foo"
version = "0.1.0"
description = "foo description"
channels = []
platforms = ["linux-64", "win-64"]

[tasks]
test = "test initial"

        "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        manifest
            .add_task(
                "default".into(),
                Task::Plain("echo default".into()),
                None,
                &FeatureName::Default,
            )
            .unwrap();
        let linux64 = PixiPlatform::from_subdir(Subdir::Linux64);
        manifest
            .add_task(
                "target_linux".into(),
                Task::Plain("echo target_linux".into()),
                Some(&linux64),
                &FeatureName::Default,
            )
            .unwrap();
        manifest
            .add_task(
                "feature_test".into(),
                Task::Plain("echo feature_test".into()),
                None,
                &FeatureName::from("test"),
            )
            .unwrap();
        manifest
            .add_task(
                "feature_test_target_linux".into(),
                Task::Plain("echo feature_test_target_linux".into()),
                Some(&linux64),
                &FeatureName::from("test"),
            )
            .unwrap();
        assert_snapshot!(manifest.document.to_string());
    }

    #[test]
    fn test_add_dependency() {
        let file_contents = r#"
[project]
name = "foo"
channels = []
platforms = ["linux-64", "win-64"]

[dependencies]
foo = "*"

[feature.test.dependencies]
bar = "*"
            "#;
        let channel_config = default_channel_config();
        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        // Determine the name of the package to add
        let spec = &MatchSpec::from_str("baz >=1.2.3", Strict).unwrap();

        let (name, spec) = spec.clone().into_nameless();
        let name = name.as_exact().unwrap().clone();

        let spec = PixiSpec::from_nameless_matchspec(spec, &channel_config);

        manifest
            .add_dependency(
                &name,
                &spec,
                SpecType::Run,
                &[],
                &FeatureName::Default,
                DependencyOverwriteBehavior::Overwrite,
            )
            .unwrap();
        assert_eq!(
            manifest
                .workspace
                .default_feature()
                .targets
                .default()
                .dependencies
                .get(&SpecType::Run)
                .unwrap()
                .get(&PackageName::from_str("baz").unwrap())
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec(),
            Some(&VersionSpec::from_str(">=1.2.3", Strict).unwrap())
        );

        let (name, spec) = MatchSpec::from_str("bal >=2.3", Strict)
            .unwrap()
            .into_nameless();
        let pixi_spec = PixiSpec::from_nameless_matchspec(spec, &channel_config);

        manifest
            .add_dependency(
                name.as_exact().unwrap(),
                &pixi_spec,
                SpecType::Run,
                &[],
                &FeatureName::from("test"),
                DependencyOverwriteBehavior::Overwrite,
            )
            .unwrap();

        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("test"))
                .unwrap()
                .targets
                .default()
                .dependencies
                .get(&SpecType::Run)
                .unwrap()
                .get(&PackageName::from_str("bal").unwrap())
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec()
                .unwrap()
                .to_string(),
            ">=2.3".to_string()
        );

        let (package_name, nameless) = MatchSpec::from_str(" boef >=2.3", Strict)
            .unwrap()
            .into_nameless();
        let pixi_spec = PixiSpec::from_nameless_matchspec(nameless, &channel_config);

        manifest
            .add_dependency(
                package_name.as_exact().unwrap(),
                &pixi_spec,
                SpecType::Run,
                &[Subdir::Linux64.into()],
                &FeatureName::from("extra"),
                DependencyOverwriteBehavior::Overwrite,
            )
            .unwrap();

        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("extra"))
                .unwrap()
                .targets
                .for_target(&TargetSelector::Subdir(Subdir::Linux64))
                .unwrap()
                .dependencies
                .get(&SpecType::Run)
                .unwrap()
                .get(&PackageName::from_str("boef").unwrap())
                .and_then(|s| s.iter().next())
                .unwrap()
                .as_version_spec()
                .unwrap()
                .to_string(),
            ">=2.3".to_string()
        );

        let matchspec = MatchSpec::from_str(" cmake >=2.3", ParseStrictness::Strict).unwrap();
        let (package_name, nameless) = matchspec.into_nameless();

        let pixi_spec = PixiSpec::from_nameless_matchspec(nameless, &channel_config);

        manifest
            .add_dependency(
                package_name.as_exact().unwrap(),
                &pixi_spec,
                SpecType::Build,
                &[Subdir::Linux64.into()],
                &FeatureName::from("build"),
                DependencyOverwriteBehavior::Overwrite,
            )
            .unwrap();

        assert_eq!(
            manifest
                .workspace
                .feature(&FeatureName::from("build"))
                .map(|f| &f.targets)
                .and_then(|t| t.for_target(&TargetSelector::Subdir(Subdir::Linux64)))
                .and_then(|t| t.dependencies.get(&SpecType::Build))
                .and_then(|deps| deps.get(&PackageName::from_str("cmake").unwrap()))
                .and_then(|specs| specs.iter().next())
                .and_then(|spec| spec.as_version_spec())
                .map(|spec| spec.to_string())
                .unwrap(),
            ">=2.3".to_string()
        );

        assert_snapshot!(manifest.document.to_string());
    }

    #[test]
    fn test_add_dependency_preserves_workspace_inherited_entry() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[workspace.dependencies]
numpy = "1.*"
boltons = ">=24"

[dependencies]
numpy = { workspace = true }
boltons = { workspace = true }
"#;
        let channel_config = default_channel_config();
        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        // An unconstrained spec, as written by `pixi upgrade` and a bare
        // `pixi add`, leaves the inherited entry untouched.
        let (name, nameless) = MatchSpec::from_str("numpy", Strict)
            .unwrap()
            .into_nameless();
        let spec = PixiSpec::from_nameless_matchspec(nameless, &channel_config);
        let outcome = manifest
            .add_dependency(
                name.as_exact().unwrap(),
                &spec,
                SpecType::Run,
                &[],
                &FeatureName::Default,
                DependencyOverwriteBehavior::Overwrite,
            )
            .unwrap();
        assert_eq!(
            outcome,
            AddDependencyOutcome::InheritsWorkspace,
            "inherited entry must be skipped"
        );
        assert!(
            manifest
                .document
                .to_string()
                .contains("numpy = { workspace = true }"),
            "the workspace marker must remain in the document"
        );

        // An explicit version constraint replaces the marker.
        let (name, nameless) = MatchSpec::from_str("boltons ==25.0", Strict)
            .unwrap()
            .into_nameless();
        let spec = PixiSpec::from_nameless_matchspec(nameless, &channel_config);
        let outcome = manifest
            .add_dependency(
                name.as_exact().unwrap(),
                &spec,
                SpecType::Run,
                &[],
                &FeatureName::Default,
                DependencyOverwriteBehavior::Overwrite,
            )
            .unwrap();
        assert_eq!(
            outcome,
            AddDependencyOutcome::Added,
            "an explicit spec must overwrite the marker"
        );
        assert!(
            manifest
                .document
                .to_string()
                .contains(r#"boltons = "==25.0""#),
            "the marker must be replaced by the concrete spec"
        );
    }

    #[test]
    fn test_add_environment() {
        let contents = r#"
        [project]
        name = "foo"
        channels = []
        platforms = []

        [environments]
        "#;
        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        manifest
            .add_environment(NewEnvironment::new("test").with_features(Vec::new()))
            .unwrap();
        assert!(manifest.workspace.environment("test").is_some());
    }

    #[test]
    fn test_add_environment_with_feature() {
        let contents = r#"
        [project]
        name = "foo"
        channels = []
        platforms = []

        [feature.foobar]

        [environments]
        "#;
        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        manifest
            .add_environment(
                NewEnvironment::new("test").with_features(vec![String::from("foobar")]),
            )
            .unwrap();
        assert!(manifest.workspace.environment("test").is_some());
    }

    #[test]
    fn test_add_environment_non_existing_feature() {
        let contents = r#"
        [project]
        name = "foo"
        channels = []
        platforms = []

        [feature.existing]

        [environments]
        "#;
        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let err = manifest
            .add_environment(
                NewEnvironment::new("test").with_features(vec![String::from("non-existing")]),
            )
            .unwrap_err();

        // Disable colors in tests
        let mut s = String::new();
        let report_handler = NarratableReportHandler::new().with_cause_chain();
        report_handler.render_report(&mut s, &err).unwrap();

        assert_snapshot!(s, @r###"
        the feature 'non-existing' is not defined in the project manifest
            Diagnostic severity: error
        diagnostic help: Did you mean 'existing'?
        "###);
    }

    #[test]
    fn test_remove_environment() {
        let contents = r#"
        [project]
        name = "foo"
        channels = []
        platforms = []

        [environments]
        foo = []
        "#;
        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        assert!(manifest.remove_environment("foo").unwrap());
        assert!(!manifest.remove_environment("default").unwrap());
    }

    #[test]
    fn test_remove_environment_referenced_by_task() {
        let contents = r#"
        [workspace]
        channels = []
        platforms = []

        [environments]
        foo = []
        bar = []

        [environments.baz.tasks]
        own = { cmd = "echo", default-environment = "baz" }

        [tasks]
        a = "echo"
        b = [{ task = "a", environment = "foo" }]
        c = { cmd = "echo", default-environment = "foo" }
        "#;
        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let err = manifest.remove_environment("foo").unwrap_err();
        assert_snapshot!(format_diagnostic(&err), @r"
        × cannot remove environment 'foo' because tasks refer to it: 'b', 'c'
        help: remove these references first
        ");
        assert!(manifest.workspace.environment("foo").is_some());

        // Only the environment's own inline tasks refer to it.
        assert!(manifest.remove_environment("baz").unwrap());
        assert!(manifest.remove_environment("bar").unwrap());
    }

    #[test]
    fn test_remove_feature() {
        let contents = r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [feature.test]
        channels = ["test-channel"]

        [feature.test.dependencies]
        some-package = "*"

        [feature.used]
        channels = ["used-channel"]

        [feature.also-used]
        channels = ["also-used-channel"]

        [environments]
        test-env = ["used", "also-used"]
        "#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        // Remove unused feature should succeed and return empty list
        let modified = manifest
            .remove_feature(&FeatureName::from_str("test").unwrap())
            .unwrap();
        assert!(modified.is_empty());

        // Check the feature was removed from the manifest
        assert!(
            manifest
                .workspace
                .feature(&FeatureName::from("test"))
                .is_none()
        );

        // Remove non-existent feature should fail
        let err = manifest
            .remove_feature(&FeatureName::from_str("nonexistent").unwrap())
            .unwrap_err();
        assert_eq!(err.to_string(), "feature 'nonexistent' does not exist");

        // Remove feature used by environment should succeed and update environments
        let modified = manifest
            .remove_feature(&FeatureName::from_str("used").unwrap())
            .unwrap();
        assert_eq!(
            modified,
            vec![EnvironmentName::from_str("test-env").unwrap()]
        );

        // Check the feature was removed from the manifest
        assert!(
            manifest
                .workspace
                .feature(&FeatureName::from("used"))
                .is_none()
        );

        // Check the environment was updated (feature removed)
        let env = manifest.workspace.environment("test-env").unwrap();
        assert!(!env.features.contains(&FeatureName::from("used")));
        assert!(env.features.contains(&FeatureName::from("also-used")));

        // Cannot remove default feature
        let result = manifest.remove_feature(&FeatureName::from_str("default").unwrap());
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Cannot remove the default feature")
        );

        // Verify TOML was updated
        let toml = manifest.document.to_string();
        assert!(!toml.contains("[feature.test]"));
        assert!(!toml.contains("[feature.used]"));
        assert!(toml.contains("[feature.also-used]"));
    }

    #[test]
    fn test_remove_feature_keeps_inline_environment_content() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[feature.shared.dependencies]
some-package = "*"

[environments.dev]
features = ["shared"]
dependencies = { other-package = "*" }
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let modified = manifest
            .remove_feature(&FeatureName::from_str("shared").unwrap())
            .unwrap();
        assert_eq!(modified, vec![EnvironmentName::from_str("dev").unwrap()]);

        // The content defined inline on the environment survives and the
        // synthesized feature is not written to the feature list.
        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev]
        dependencies = { other-package = "*" }
        "###);

        // The resulting document must still be a valid manifest.
        parse_pixi_toml(&manifest.document.to_string());
    }

    #[test]
    fn test_update_environment_features_preserves_inline_content() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[feature.extra.dependencies]
some-package = "*"

[environments.dev]
dependencies = { other-package = "*" }
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let environment_name = EnvironmentName::from_str("dev").unwrap();
        manifest
            .update_environment_features(
                &environment_name,
                vec![
                    FeatureName::environment(&environment_name),
                    FeatureName::from("extra"),
                ],
            )
            .unwrap();

        // The synthesized feature stays implicit while the named feature is
        // written next to the inline content.
        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [feature.extra.dependencies]
        some-package = "*"

        [environments.dev]
        dependencies = { other-package = "*" }
        features = ["extra"]
        "###);

        let env = manifest.workspace.environment("dev").unwrap();
        assert_eq!(
            env.features,
            vec![
                FeatureName::environment(&environment_name),
                FeatureName::from("extra"),
            ]
        );

        parse_pixi_toml(&manifest.document.to_string());
    }

    /// Adds a conda spec to an inline environment via its synthesized
    /// feature. Both the parsed workspace and the argument are given so the
    /// helper works for existing and freshly created environments.
    fn add_dependency_to_environment(
        manifest: &mut WorkspaceManifestMut<'_>,
        spec: &str,
        environment_name: &EnvironmentName,
    ) -> Result<AddDependencyOutcome, AddDependencyError> {
        let (name, spec) = MatchSpec::from_str(spec, Strict).unwrap().into_nameless();
        let spec = PixiSpec::from_nameless_matchspec(spec, &default_channel_config());
        manifest.add_dependency(
            name.as_exact().unwrap(),
            &spec,
            SpecType::Run,
            &[],
            &FeatureName::environment(environment_name),
            DependencyOverwriteBehavior::Overwrite,
        )
    }

    #[test]
    fn test_add_dependency_to_inline_environment() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[environments.dev]
dependencies = { other-package = "*" }
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let environment_name = EnvironmentName::from_str("dev").unwrap();
        add_dependency_to_environment(&mut manifest, "numpy >=1.21", &environment_name).unwrap();

        assert_snapshot!(manifest.document.to_string(), @r#"

        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev]
        dependencies = { other-package = "*", numpy = ">=1.21" }
        "#);

        parse_pixi_toml(&manifest.document.to_string());
    }

    #[test]
    fn test_add_dependency_creates_inline_environment() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let environment_name = EnvironmentName::from_str("dev").unwrap();
        add_dependency_to_environment(&mut manifest, "numpy >=1.21", &environment_name).unwrap();

        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev.dependencies]
        numpy = ">=1.21"
        "###);

        // The created environment carries the synthesized feature and still
        // includes the default feature.
        let environment = manifest.workspace.environment("dev").unwrap();
        assert_eq!(
            environment.features,
            vec![FeatureName::environment(&environment_name)]
        );
        assert!(!environment.no_default_feature);

        parse_pixi_toml(&manifest.document.to_string());
    }

    #[test]
    fn test_add_dependency_converts_environment_list_form() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[feature.lint.dependencies]
ruff = "*"

[environments]
dev = ["lint"]
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let environment_name = EnvironmentName::from_str("dev").unwrap();
        add_dependency_to_environment(&mut manifest, "numpy >=1.21", &environment_name).unwrap();

        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [feature.lint.dependencies]
        ruff = "*"

        [environments.dev]
        features = ["lint"]

        [environments.dev.dependencies]
        numpy = ">=1.21"
        "###);

        let environment = manifest.workspace.environment("dev").unwrap();
        assert_eq!(
            environment.features,
            vec![
                FeatureName::environment(&environment_name),
                FeatureName::from("lint"),
            ]
        );

        parse_pixi_toml(&manifest.document.to_string());
    }

    #[test]
    fn test_add_dependency_converts_environment_inline_table_form() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[feature.lint.dependencies]
ruff = "*"

[environments]
dev = { features = ["lint"], no-default-feature = true }
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let environment_name = EnvironmentName::from_str("dev").unwrap();
        add_dependency_to_environment(&mut manifest, "numpy >=1.21", &environment_name).unwrap();

        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [feature.lint.dependencies]
        ruff = "*"

        [environments.dev]
        features = ["lint"]
        no-default-feature = true

        [environments.dev.dependencies]
        numpy = ">=1.21"
        "###);

        let environment = manifest.workspace.environment("dev").unwrap();
        assert!(environment.no_default_feature);

        parse_pixi_toml(&manifest.document.to_string());
    }

    #[test]
    fn test_add_dependency_to_default_environment_inline() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        add_dependency_to_environment(&mut manifest, "numpy >=1.21", &EnvironmentName::Default)
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.default.dependencies]
        numpy = ">=1.21"
        "###);

        let environment = manifest.workspace.environment("default").unwrap();
        assert_eq!(
            environment.features,
            vec![FeatureName::environment(&EnvironmentName::Default)]
        );

        parse_pixi_toml(&manifest.document.to_string());
    }

    #[test]
    fn test_remove_dependency_from_inline_environment() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[environments.dev.dependencies]
numpy = ">=1.21"
other-package = "*"
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let environment_name = EnvironmentName::from_str("dev").unwrap();
        manifest
            .remove_dependency(
                &PackageName::from_str("numpy").unwrap(),
                SpecType::Run,
                &[],
                &FeatureName::environment(&environment_name),
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev.dependencies]
        other-package = "*"
        "###);

        parse_pixi_toml(&manifest.document.to_string());
    }

    #[test]
    fn test_remove_dependency_from_environment_without_inline_content_errors() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[feature.lint.dependencies]
ruff = "*"

[environments]
dev = ["lint"]
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let environment_name = EnvironmentName::from_str("dev").unwrap();
        let error = manifest
            .remove_dependency(
                &PackageName::from_str("ruff").unwrap(),
                SpecType::Run,
                &[],
                &FeatureName::environment(&environment_name),
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "No default target for environment 'dev'");
    }

    #[test]
    fn test_add_pypi_dependency_to_inline_environment() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64"]

[environments.dev]
dependencies = { python = "*" }
"#;

        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        let environment_name = EnvironmentName::from_str("dev").unwrap();
        let requirement = pep508_rs::Requirement::from_str("numpy>=1.21").unwrap();
        manifest
            .add_pep508_dependency(
                (&requirement, None),
                &[],
                &FeatureName::environment(&environment_name),
                None,
                DependencyOverwriteBehavior::Overwrite,
                None,
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev]
        dependencies = { python = "*" }

        [environments.dev.pypi-dependencies]
        numpy = ">=1.21"
        "###);

        parse_pixi_toml(&manifest.document.to_string());
    }

    #[test]
    pub fn test_channel_priority_manifest() {
        let contents = r#"
        [project]
        name = "foo"
        platforms = []
        channels = []

        [feature.strict]
        channel-priority = "strict"

        [feature.disabled]
        channel-priority = "disabled"

        [environments]
        test-strict = ["strict"]
        test-disabled = ["disabled"]
        "#;

        let manifest = parse_pixi_toml(contents).manifest;

        assert!(manifest.default_feature().channel_priority.is_none());
        assert_eq!(
            manifest
                .feature(&FeatureName::from("strict"))
                .unwrap()
                .channel_priority
                .unwrap(),
            ChannelPriority::Strict
        );
        assert_eq!(
            manifest
                .feature(&FeatureName::from("disabled"))
                .unwrap()
                .channel_priority
                .unwrap(),
            ChannelPriority::Disabled
        );

        let contents = r#"
        [project]
        name = "foo"
        platforms = []
        channels = []
        channel-priority = "disabled"
        "#;

        let manifest = parse_pixi_toml(contents).manifest;

        assert_eq!(
            manifest.default_feature().channel_priority.unwrap(),
            ChannelPriority::Disabled
        );
    }

    #[test]
    fn test_prepend_channels() {
        let contents = r#"
            [project]
            name = "foo"
            channels = ["conda-forge"]
            platforms = []
        "#;
        let mut manifest = parse_pixi_toml(contents);
        let mut manifest = manifest.editable();

        // Add pytorch channel with prepend=true
        let pytorch = PrioritizedChannel::from(NamedChannelOrUrl::Name(String::from("pytorch")));
        manifest
            .add_channels([pytorch.clone()], &FeatureName::Default, true)
            .unwrap();

        // Verify pytorch is first in the list
        assert_eq!(
            manifest
                .workspace
                .workspace
                .channels
                .iter()
                .next()
                .unwrap()
                .channel,
            pytorch.channel
        );

        // Add another channel without prepend
        let bioconda = PrioritizedChannel::from(NamedChannelOrUrl::Name(String::from("bioconda")));
        manifest
            .add_channels([bioconda.clone()], &FeatureName::Default, false)
            .unwrap();

        // Verify order is still pytorch, conda-forge, bioconda
        let channels: Vec<_> = manifest
            .workspace
            .workspace
            .channels
            .iter()
            .map(|c| c.channel.to_string())
            .collect();
        assert_eq!(channels, vec!["pytorch", "conda-forge", "bioconda"]);
    }

    fn channel_names(manifest: &WorkspaceManifestMut<'_>) -> Vec<String> {
        manifest
            .workspace
            .workspace
            .channels
            .iter()
            .map(|c| c.channel.to_string())
            .collect()
    }

    fn named_channels(names: &[&str]) -> Vec<PrioritizedChannel> {
        names
            .iter()
            .map(|name| PrioritizedChannel::from(NamedChannelOrUrl::from_str(name).unwrap()))
            .collect()
    }

    /// The parsed channels must match what the serialized document parses to.
    fn assert_document_matches_model(manifest: &WorkspaceManifestMut<'_>) {
        let reparsed = parse_pixi_toml(&manifest.document.to_string());
        assert_eq!(
            reparsed.manifest.workspace.channels,
            manifest.workspace.workspace.channels
        );
    }

    #[test]
    fn test_add_and_prepend_channel_order() {
        let contents = r#"
            [workspace]
            name = "foo"
            channels = ["a", "b", "c"]
            platforms = []
        "#;
        let cases: [(&[&str], bool, &[&str]); 4] = [
            (&["b", "d"], false, &["a", "b", "c", "d"]),
            (&["b", "d"], true, &["b", "d", "a", "c"]),
            (&["c", "a", "c"], true, &["c", "a", "b"]),
            (&["d", "a", "d"], false, &["a", "b", "c", "d"]),
        ];
        for (requested, prepend, expected) in cases {
            let mut workspace = parse_pixi_toml(contents);
            let mut manifest = workspace.editable();
            for _ in 0..2 {
                manifest
                    .add_channels(named_channels(requested), &FeatureName::Default, prepend)
                    .unwrap();
                assert_eq!(
                    channel_names(&manifest),
                    expected,
                    "requested {requested:?} with prepend={prepend}"
                );
                assert_document_matches_model(&manifest);
            }
        }
    }

    /// Adding or prepending an existing channel keeps its metadata unless it
    /// is given explicitly, and never duplicates the entry.
    #[test]
    fn test_add_and_prepend_existing_channel_metadata() {
        let contents = r#"[workspace]
name = "foo"
channels = [
    "a",
    # the mirror
    { channel = "https://repo.example.com/b/", priority = 5, exclude-newer = "7d" }, # pinned
    "c",
]
platforms = []
"#;
        let mut workspace = parse_pixi_toml(contents);
        let mut manifest = workspace.editable();

        let b = PrioritizedChannel::from(
            NamedChannelOrUrl::from_str("https://repo.example.com/b").unwrap(),
        );
        manifest
            .add_channels([b.clone()], &FeatureName::Default, false)
            .unwrap();
        assert_eq!(manifest.document.to_string(), contents);

        manifest
            .add_channels([b.clone()], &FeatureName::Default, true)
            .unwrap();
        assert_document_matches_model(&manifest);
        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = [
            # the mirror
            { channel = "https://repo.example.com/b/", priority = 5, exclude-newer = "7d" }, # pinned
            "a",
            "c",
        ]
        platforms = []
        "#);

        manifest
            .add_channels(
                [
                    PrioritizedChannel {
                        priority: Some(10),
                        ..b
                    },
                    PrioritizedChannel {
                        channel: NamedChannelOrUrl::Name("c".to_string()),
                        priority: Some(-1),
                        exclude_newer: None,
                    },
                ],
                &FeatureName::Default,
                false,
            )
            .unwrap();
        assert_document_matches_model(&manifest);
        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = [
            # the mirror
            { channel = "https://repo.example.com/b/", priority = 10, exclude-newer = "7d" }, # pinned
            "a",
            { channel = "c", priority = -1 },
        ]
        platforms = []
        "#);

        manifest
            .add_channels(
                [PrioritizedChannel {
                    channel: NamedChannelOrUrl::Name("c".to_string()),
                    priority: Some(3),
                    exclude_newer: None,
                }],
                &FeatureName::Default,
                true,
            )
            .unwrap();
        assert_document_matches_model(&manifest);
        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = [
            { channel = "c", priority = 3 },
            # the mirror
            { channel = "https://repo.example.com/b/", priority = 10, exclude-newer = "7d" }, # pinned
            "a",
        ]
        platforms = []
        "#);
    }

    #[test]
    fn test_add_channels_outcomes() {
        let contents = r#"
            [workspace]
            name = "foo"
            channels = ["a", "b", "c"]
            platforms = []
        "#;
        let mut workspace = parse_pixi_toml(contents);
        let mut manifest = workspace.editable();
        let with_priority = |name: &str| PrioritizedChannel {
            channel: NamedChannelOrUrl::Name(name.to_string()),
            priority: Some(10),
            exclude_newer: None,
        };
        let mut edit = |channels: Vec<PrioritizedChannel>, prepend: bool| {
            manifest
                .add_channels(channels, &FeatureName::Default, prepend)
                .unwrap()
                .into_iter()
                .map(|(channel, outcome)| format!("{channel}: {outcome:?}"))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            edit(named_channels(&["b", "d", "b"]), false),
            ["b: Unchanged", "d: Added"]
        );
        assert_eq!(
            edit(named_channels(&["c", "a"]), true),
            ["c: Moved", "a: Moved"]
        );
        assert_eq!(edit(named_channels(&["c"]), true), ["c: Unchanged"]);
        assert_eq!(edit(vec![with_priority("b")], false), ["b: Updated"]);
        assert_eq!(edit(vec![with_priority("b")], true), ["b: Moved"]);
        assert_eq!(edit(vec![with_priority("d")], true), ["d: MovedAndUpdated"]);
    }

    /// Path channels spelled with a trailing slash are the same channel.
    #[test]
    fn test_add_and_prepend_path_channel_spelling() {
        let contents = r#"[workspace]
name = "foo"
channels = ["z", "./local"]
platforms = []
"#;
        let mut workspace = parse_pixi_toml(contents);
        let mut manifest = workspace.editable();
        manifest
            .add_channels(named_channels(&["./local/"]), &FeatureName::Default, false)
            .unwrap();
        assert_eq!(manifest.document.to_string(), contents);

        manifest
            .add_channels(named_channels(&["./local/"]), &FeatureName::Default, true)
            .unwrap();
        assert_document_matches_model(&manifest);
        assert_snapshot!(manifest.document.to_string(), @r#"
        [workspace]
        name = "foo"
        channels = ["./local", "z"]
        platforms = []
        "#);
    }

    /// Prepending writes to the selected feature's channel list only.
    #[test]
    fn test_prepend_feature_channels() {
        let contents = r#"
            [workspace]
            name = "foo"
            channels = ["a", "b"]
            platforms = []

            [feature.extra]
            channels = ["b", "c"]
        "#;
        let mut workspace = parse_pixi_toml(contents);
        let mut manifest = workspace.editable();
        let feature = FeatureName::from("extra");
        manifest
            .add_channels(named_channels(&["c", "a"]), &feature, true)
            .unwrap();

        assert_eq!(channel_names(&manifest), ["a", "b"]);
        let feature_channels: Vec<String> = manifest
            .workspace
            .feature(&feature)
            .unwrap()
            .channels
            .iter()
            .flatten()
            .map(|c| c.channel.to_string())
            .collect();
        assert_eq!(feature_channels, ["c", "a", "b"]);
        assert_document_matches_model(&manifest);
    }

    #[test]
    fn test_set_channels() {
        let file_contents = r#"
[workspace]
name = "foo"
channels = ["conda-forge", "nvidia"]
platforms = ["linux-64", "win-64"]

[feature.cuda]
channels = ["nvidia", "pytorch"]
    "#;

        let mut manifest = parse_pixi_toml(file_contents);
        let mut manifest = manifest.editable();

        // Verify initial state
        let initial_channels: Vec<_> = manifest
            .workspace
            .workspace
            .channels
            .iter()
            .map(|c| c.channel.to_string())
            .collect();
        assert_eq!(initial_channels, vec!["conda-forge", "nvidia"]);

        // Set channels for default feature (replacing all existing channels)
        let new_channels = vec![
            PrioritizedChannel::from(NamedChannelOrUrl::Name(String::from("bioconda"))),
            PrioritizedChannel::from(NamedChannelOrUrl::Name(String::from("conda-forge"))),
        ];
        manifest
            .set_channels(new_channels, &FeatureName::Default)
            .unwrap();

        // Verify channels were replaced
        let channels: Vec<_> = manifest
            .workspace
            .workspace
            .channels
            .iter()
            .map(|c| c.channel.to_string())
            .collect();
        assert_eq!(channels, vec!["bioconda", "conda-forge"]);

        // Set channels for cuda feature
        let cuda_feature = FeatureName::from("cuda");
        let cuda_channels = vec![PrioritizedChannel::from(NamedChannelOrUrl::Name(
            String::from("cudachannel"),
        ))];
        manifest.set_channels(cuda_channels, &cuda_feature).unwrap();

        // Verify cuda feature channels were replaced
        let cuda_channels: Vec<_> = manifest
            .workspace
            .features
            .get(&cuda_feature)
            .unwrap()
            .channels
            .clone()
            .unwrap()
            .iter()
            .map(|c| c.channel.to_string())
            .collect();
        assert_eq!(cuda_channels, vec!["cudachannel"]);

        // Set empty channels
        manifest
            .set_channels(Vec::<PrioritizedChannel>::new(), &cuda_feature)
            .unwrap();

        // Verify cuda feature has empty channels
        let cuda_channels = manifest
            .workspace
            .features
            .get(&cuda_feature)
            .unwrap()
            .channels
            .clone()
            .unwrap();
        assert!(cuda_channels.is_empty());

        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "foo"
        channels = ["bioconda", "conda-forge"]
        platforms = ["linux-64", "win-64"]

        [feature.cuda]
        channels = []
        "###);
    }

    #[test]
    fn test_validation_failure_source_dependency() {
        let toml = r#"
        [project]
        name = "test"
        channels = ['conda-forge']
        platforms = ['linux-64']

        [dependencies]
        foo = { path = "./foo" }
        "#;

        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(toml, Path::new(""));
        let err = manifest.unwrap_err();
        insta::assert_snapshot!(format_parse_error(toml, err.error), @r###"
         × conda source dependencies are not allowed without enabling the 'pixi-build' preview flag
          ╭─[pixi.toml:8:15]
        7 │         [dependencies]
        8 │         foo = { path = "./foo" }
          ·               ─────────┬────────
          ·                        ╰── source dependency specified here
        9 │
          ╰────
         help: Run `pixi workspace preview add pixi-build` to enable the preview flag
        "###);
    }

    #[test]
    fn test_platform_remove() {
        let toml = r#"
        [workspace]
        name = "test"
        channels = ['conda-forge']
        platforms = ['linux-64', 'win-64']
        "#;

        let mut manifest = parse_pixi_toml(toml);
        let mut manifest = manifest.editable();

        manifest
            .remove_platforms(
                [PixiPlatform::from_subdir(Subdir::Linux64)].iter(),
                &FeatureName::Default,
            )
            .unwrap();

        assert_snapshot!(manifest.document.to_string(), @r###"
        [workspace]
        name = "test"
        channels = ['conda-forge']
        platforms = [ 'win-64']
        "###);
    }

    #[test]
    fn test_requires_pixi() {
        let contents = r#"
        [project]
        name = "foo"
        channels = []
        platforms = []
        requires-pixi = "==0.1"
        "#;
        let manifest = parse_pixi_toml(contents).manifest;

        assert_eq!(
            manifest.workspace.requires_pixi,
            VersionSpec::from_str("==0.1.0", Lenient).ok()
        );

        let contents_no = r#"
        [project]
        name = "foo"
        channels = []
        platforms = []
        "#;
        let manifest_no = parse_pixi_toml(contents_no).manifest;
        assert_eq!(manifest_no.workspace.requires_pixi, None);
    }

    #[test]
    fn test_constraints_in_default_feature() {
        let contents = r#"
[project]
name = "foo"
channels = []
platforms = []

[dependencies]
python = ">=3.9"

[constraints]
openssl = "<3"
zlib = ">=1.2"
"#;
        use rattler_conda_types::PackageName;
        use std::str::FromStr;

        let manifest = parse_pixi_toml(contents).manifest;
        let constraints = manifest.default_feature().constraints(None);

        assert!(
            constraints.is_some(),
            "Default feature should have constraints"
        );
        let constraints = constraints.unwrap();

        let openssl = PackageName::from_str("openssl").unwrap();
        assert!(
            constraints.get(&openssl).is_some(),
            "Should have openssl constraint"
        );
    }

    #[test]
    fn test_combined_constraints_across_features() {
        let contents = r#"
[project]
name = "foo"
channels = []
platforms = []

[constraints]
openssl = "<3"

[feature.extra.constraints]
zlib = ">=1.2"

[environments]
full = ["extra"]
"#;
        use rattler_conda_types::PackageName;
        use std::str::FromStr;

        let workspace =
            crate::WorkspaceManifest::from_toml_str_with_base_dir(contents, Path::new("")).unwrap();

        let openssl = PackageName::from_str("openssl").unwrap();
        let zlib = PackageName::from_str("zlib").unwrap();

        // Check default feature constraints
        let default_constraints = workspace.default_feature().constraints(None);
        assert!(default_constraints.is_some());
        assert!(default_constraints.unwrap().get(&openssl).is_some());

        // Check extra feature constraints
        let extra = workspace
            .features
            .get(&FeatureName::from("extra"))
            .expect("Should have extra feature");
        let extra_constraints = extra.constraints(None);
        assert!(extra_constraints.is_some());
        assert!(extra_constraints.unwrap().get(&zlib).is_some());
    }

    #[test]
    fn test_constraints_in_platform_target() {
        let contents = r#"
[project]
name = "foo"
channels = []
platforms = ["linux-64", "win-64"]

[constraints]
openssl = "<3"

[target.linux-64.constraints]
openssl = "<2"
"#;
        use rattler_conda_types::{PackageName, Subdir};
        use std::str::FromStr;

        let manifest = parse_pixi_toml(contents).manifest;
        let default_feature = manifest.default_feature();

        let openssl = PackageName::from_str("openssl").unwrap();

        // Subdir-independent constraint
        let base_constraints = default_feature.constraints(None);
        assert!(base_constraints.is_some());
        let base_spec = base_constraints
            .unwrap()
            .get(&openssl)
            .expect("Should have openssl")
            .iter()
            .next()
            .unwrap()
            .as_version_spec()
            .unwrap()
            .to_string();
        assert_eq!(base_spec, "<3");

        // Subdir-specific constraint overrides
        let linux64 = PixiPlatform::from_subdir(Subdir::Linux64);
        let linux_constraints = default_feature.constraints(Some(&linux64));
        assert!(linux_constraints.is_some());
        let linux_spec = linux_constraints
            .unwrap()
            .get(&openssl)
            .expect("Should have openssl on linux")
            .iter()
            .next()
            .unwrap()
            .as_version_spec()
            .unwrap()
            .to_string();
        assert_eq!(linux_spec, "<2");
    }

    #[test]
    fn test_pypi_constraints() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = ["linux-64", "win-64"]

[pypi-constraints]
urllib3 = ">=2.2.2"
requests = { version = "<3", env-markers = "python_version >= '3.10'" }

[target.linux-64.pypi-constraints]
urllib3 = ">=2.5"

[feature.extra.pypi-constraints]
urllib3 = "<3"

[environments]
full = ["extra"]
"#;
        use pixi_pypi_spec::PypiPackageName;
        use rattler_conda_types::Subdir;
        use std::str::FromStr;

        let workspace =
            crate::WorkspaceManifest::from_toml_str_with_base_dir(contents, Path::new("")).unwrap();
        let urllib3 = PypiPackageName::from_str("urllib3").unwrap();
        let specs = |constraints: &crate::PyPiConstraints| {
            constraints
                .get(&urllib3)
                .unwrap()
                .iter()
                .map(|spec| spec.to_string())
                .collect_vec()
        };

        let default_feature = workspace.default_feature();
        assert_eq!(
            specs(&default_feature.pypi_constraints(None).unwrap()),
            [r#"">=2.2.2""#]
        );
        assert_eq!(
            default_feature
                .pypi_constraints(None)
                .unwrap()
                .names()
                .map(|name| name.as_source())
                .collect_vec(),
            ["urllib3", "requests"]
        );

        // A platform specific constraint overrides the generic one.
        let linux64 = PixiPlatform::from_subdir(Subdir::Linux64);
        assert_eq!(
            specs(&default_feature.pypi_constraints(Some(&linux64)).unwrap()),
            [r#"">=2.5""#]
        );

        let extra = workspace
            .features
            .get(&FeatureName::from("extra"))
            .expect("should have the extra feature");
        assert_eq!(specs(&extra.pypi_constraints(None).unwrap()), [r#""<3""#]);
    }

    /// The default feature of a manifest, to call [`FeaturesExt`] methods on.
    struct DefaultFeature<'a>(&'a WorkspaceManifest);

    impl<'a> HasWorkspaceManifest<'a> for DefaultFeature<'a> {
        fn workspace_manifest(&self) -> &'a WorkspaceManifest {
            self.0
        }
    }

    impl<'a> HasFeaturesIter<'a> for DefaultFeature<'a> {
        fn features(&self) -> impl DoubleEndedIterator<Item = &'a Feature> + 'a {
            std::iter::once(self.0.default_feature())
        }
    }

    #[test]
    fn test_add_audit_ignore_rules() {
        use crate::{AuditEcosystem, AuditIgnoreList, AuditIgnoreRule};

        let mut pixi = parse_pixi_toml(
            r#"
            [workspace]
            channels = []
            platforms = []

            [workspace.audit]
            accept-even-if-fixed = ["CVE-1"]
            "#,
        );
        let scoped = AuditIgnoreRule {
            id: Some("CVE-2".to_string()),
            package: Some("openssl".to_string()),
            ecosystem: Some(AuditEcosystem::CondaForge),
            reason: Some("not reachable".to_string()),
            ..AuditIgnoreRule::default()
        };
        let outcome = pixi
            .editable()
            .add_audit_ignore_rules(
                AuditIgnoreList::Ignore,
                vec![
                    AuditIgnoreRule {
                        reason: Some("a new reason does not replace the rule".to_string()),
                        ..AuditIgnoreRule::from_id("cve-1")
                    },
                    scoped.clone(),
                    scoped.clone(),
                ],
            )
            .unwrap();
        assert_eq!(outcome.added, vec![scoped]);
        assert_eq!(outcome.existing.len(), 2);
        assert_eq!(pixi.manifest.workspace.audit.ignore.len(), 2);
        assert_snapshot!(pixi.document.to_string(), @r#"

        [workspace]
        channels = []
        platforms = []

        [workspace.audit]
        accept-even-if-fixed = ["CVE-1", { id = "CVE-2", package = "openssl", ecosystem = "conda-forge", reason = "not reachable" }]
        "#);

        let err = pixi
            .editable()
            .add_audit_ignore_rules(
                AuditIgnoreList::IgnoreUntilFixed,
                vec![AuditIgnoreRule {
                    package: Some("openssl".to_string()),
                    ..AuditIgnoreRule::default()
                }],
            )
            .unwrap_err();
        assert_snapshot!(err, @"an `accept-until-fixed` rule needs an advisory `id`");

        let mut pyproject = parse_pyproject_toml(PYPROJECT_BOILERPLATE);
        pyproject
            .editable()
            .add_audit_ignore_rules(
                AuditIgnoreList::IgnoreUntilFixed,
                vec![AuditIgnoreRule::from_id("CVE-3")],
            )
            .unwrap();
        assert_snapshot!(pyproject.document.to_string(), @r#"

        [project]
        name = "flask-hello-world-pyproject"
        version = "0.1.0"
        description = "Example how to get started with flask in a pixi environment."
        license = "MIT OR Apache-2.0"
        readme = "README.md"
        requires-python = ">=3.11"
        dependencies = ["flask==2.*"]

        [tool.pixi.project]
        channels = ["https://prefix.dev/conda-forge"]
        platforms = ["linux-64"]

        [tool.pixi.project.audit]
        accept-until-fixed = ["CVE-3"]

        [tool.pixi.tasks]
        start = "python -m flask run --port=5050"
        "#);
    }

    #[test]
    fn test_package_exclude_newer_tables_are_parsed() {
        let contents = r#"
[project]
name = "foo"
channels = []
platforms = []

[exclude-newer]
polars = "0d"

[pypi-exclude-newer]
boltons = "0d"
"#;
        use pixi_pypi_spec::PypiPackageName;
        use rattler_conda_types::PackageName;
        use std::str::FromStr;

        let manifest = parse_pixi_toml(contents).manifest;
        let polars = PackageName::from_str("polars").unwrap();
        assert_eq!(
            manifest
                .workspace
                .exclude_newer_package_overrides
                .get(&polars)
                .map(|value| value.to_string()),
            Some("0s".to_string())
        );

        let boltons = PypiPackageName::from_str("boltons").unwrap();
        assert_eq!(
            manifest
                .workspace
                .pypi_exclude_newer_package_overrides
                .get(&boltons)
                .map(|value| value.to_string()),
            Some("0s".to_string())
        );
    }

    #[test]
    fn test_exclude_newer_table_syntax_is_parsed() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = []

[workspace.exclude-newer]
cutoff = "7d"

[workspace.exclude-newer.exemptions]
polars = "1.43.1"
py-rattler = "*"
numpy = { version = "2.*", channel = "conda-forge" }

[workspace.pypi-exclude-newer]
cutoff = "2025-01-01"
exemptions = { torch = "*" }
"#;
        use pixi_pypi_spec::PypiPackageName;
        use rattler_conda_types::PackageName;
        use std::str::FromStr;

        let workspace = parse_pixi_toml(contents).manifest.workspace;
        assert_eq!(workspace.exclude_newer.cutoff.unwrap().to_string(), "7days");
        assert_eq!(
            workspace
                .exclude_newer
                .exemptions
                .keys()
                .map(PackageName::as_source)
                .sorted()
                .collect::<Vec<_>>(),
            ["numpy", "polars", "py-rattler"]
        );
        assert_eq!(
            workspace.pypi_exclude_newer.cutoff.unwrap().to_string(),
            "2025-01-02 00:00:00 UTC"
        );
        assert!(
            workspace
                .pypi_exclude_newer
                .exemptions
                .contains_key(&PypiPackageName::from_str("torch").unwrap())
        );
        assert!(workspace.exclude_newer_package_overrides.is_empty());
        assert!(workspace.pypi_exclude_newer_package_overrides.is_empty());
    }

    #[test]
    fn test_deprecated_exclude_newer_tables_warn() {
        assert_snapshot!(expect_parse_warnings(
            r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = "7d"

[exclude-newer]
polars = "0d"
openssl = "2025-01-01"

[pypi-exclude-newer]
boltons = "0d"
"#
        ));
    }

    #[test]
    fn test_deprecated_exclude_newer_tables_without_replacement_warn() {
        assert_snapshot!(expect_parse_warnings(
            r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = "7d"

[exclude-newer]
openssl = "30d"

[pypi-exclude-newer]
boltons = "2025-01-01"
"#
        ));
    }

    #[test]
    fn test_deprecated_exclude_newer_table_with_date_cutoff_warns() {
        assert_snapshot!(expect_parse_warnings(
            r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = "2025-01-01"

[exclude-newer]
polars = "0d"
"#
        ));
    }

    #[test]
    fn test_deprecated_exclude_newer_tables_with_dotted_names_warn() {
        assert_snapshot!(expect_parse_warnings(
            r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = "7d"

[exclude-newer]
"ruamel.yaml" = "0d"

[pypi-exclude-newer]
"zope.interface" = "0d"
"#
        ));
    }

    #[test]
    fn test_deprecated_exclude_newer_tables_keep_existing_exemptions() {
        assert_snapshot!(expect_parse_warnings(
            r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = { cutoff = "7d", exemptions = { zlib = "1.3.1", polars = "1.0" } }
pypi-exclude-newer = { exemptions = { requests = "*" } }

[exclude-newer]
polars = "0d"
openssl = "0d"

[pypi-exclude-newer]
boltons = "0d"
"#
        ));
    }

    #[test]
    fn test_deprecated_exclude_newer_tables_without_any_cutoff_warn() {
        assert_snapshot!(expect_parse_warnings(
            r#"
[workspace]
name = "foo"
channels = []
platforms = []

[exclude-newer]
polars = "0d"
openssl = "30d"

[pypi-exclude-newer]
boltons = "0d"
"#
        ));
    }

    #[test]
    fn test_deprecated_exclude_newer_table_without_cutoff_warns() {
        assert_snapshot!(expect_parse_warnings(
            r#"
[workspace]
name = "foo"
channels = [{ channel = "conda-forge", exclude-newer = "7d" }]
platforms = []

[exclude-newer]
polars = "0d"

[pypi-exclude-newer]
boltons = "0d"
"#
        ));
    }

    #[test]
    fn test_exclude_newer_config_applies_exemptions() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = { cutoff = "2015-12-02T02:07:43Z", exemptions = { polars = "1.43.1", numpy = "*" } }
"#;

        let manifest = parse_pixi_toml(contents).manifest;
        let features = DefaultFeature(&manifest);
        let resolved = features
            .exclude_newer_config_resolved(&default_channel_config())
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved
                .exemptions()
                .iter()
                .map(|exemption| exemption.spec.to_string())
                .sorted()
                .collect::<Vec<_>>(),
            ["numpy *", "polars ==1.43.1"]
        );

        use pixi_test_utils::uploaded_record;

        let config: rattler_solve::ExcludeNewer = resolved.into();
        assert!(!config.is_excluded(&uploaded_record("polars", "1.43.1", None)));
        assert!(config.is_excluded(&uploaded_record("polars", "1.43.2", None)));
        assert!(!config.is_excluded(&uploaded_record("numpy", "2.0.0", None)));
        assert!(config.is_excluded(&uploaded_record("pandas", "2.0.0", None)));
    }

    /// Regression test. Every solve resolved a relative cutoff against its
    /// own `Utc::now()`, so the compute keys carrying the resolved cutoff,
    /// such as the build backend environment, were never deduplicated.
    #[test]
    fn test_relative_exclude_newer_resolves_against_load_time() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = "14d"
"#;
        let manifest = parse_pixi_toml(contents).manifest;
        let features = DefaultFeature(&manifest);
        let expected = manifest.loaded_at - chrono::Duration::days(14);

        let resolve = || {
            features
                .exclude_newer_config_resolved(&default_channel_config())
                .unwrap()
                .unwrap()
        };
        let first = resolve();
        assert_eq!(first.cutoff, expected);
        assert_eq!(first, resolve());

        let pypi = features.pypi_exclude_newer_config_resolved();
        assert_eq!(pypi.cutoff, Some(expected));
        assert_eq!(pypi, features.pypi_exclude_newer_config_resolved());
    }

    #[test]
    fn test_pypi_exclude_newer_config_falls_back_to_conda_cutoff() {
        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = "2015-12-02T02:07:43Z"
pypi-exclude-newer = { exemptions = { torch = "*" } }
"#;
        let manifest = parse_pixi_toml(contents).manifest;
        let features = DefaultFeature(&manifest);
        let resolved = features.pypi_exclude_newer_config_resolved();
        assert_eq!(
            resolved.cutoff.unwrap(),
            "2015-12-02T02:07:43Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
        assert_eq!(
            resolved
                .exempt_packages
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["torch"]
        );

        let contents = r#"
[workspace]
name = "foo"
channels = []
platforms = []
exclude-newer = "2015-12-02T02:07:43Z"
pypi-exclude-newer = "2016-12-02T02:07:43Z"
"#;
        let manifest = parse_pixi_toml(contents).manifest;
        let features = DefaultFeature(&manifest);
        assert_eq!(
            features
                .pypi_exclude_newer_config_resolved()
                .cutoff
                .unwrap(),
            "2016-12-02T02:07:43Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
    }

    #[test]
    fn test_exclude_newer_config_applies_package_overrides() {
        let contents = r#"
[project]
name = "foo"
channels = []
platforms = []
exclude-newer = "2015-12-02T02:07:43Z"

[exclude-newer]
polars = "0d"
"#;

        let before = jiff::Timestamp::now();
        let manifest = parse_pixi_toml(contents).manifest;
        let features = DefaultFeature(&manifest);
        let config: rattler_solve::ExcludeNewer = features
            .exclude_newer_config_resolved(&default_channel_config())
            .unwrap()
            .unwrap()
            .into();
        let after = jiff::Timestamp::now();
        let package = PackageName::from_str("polars").unwrap();
        let package_cutoff = config.cutoff_for_package(&package, None);

        assert!(package_cutoff >= before);
        assert!(package_cutoff <= after + jiff::SignedDuration::from_secs(1));
    }

    #[test]
    fn test_exclude_newer_config_applies_channel_overrides() {
        let contents = r#"
[project]
name = "foo"
channels = ["conda-forge", { channel = "bioconda", exclude-newer = "0d" }]
platforms = []
exclude-newer = "2015-12-02T02:07:43Z"
"#;

        let before = jiff::Timestamp::now();
        let manifest = parse_pixi_toml(contents).manifest;
        let features = DefaultFeature(&manifest);
        let channel_config = default_channel_config();
        let config: rattler_solve::ExcludeNewer = features
            .exclude_newer_config_resolved(&channel_config)
            .unwrap()
            .unwrap()
            .into();
        let after = jiff::Timestamp::now();

        let bioconda = NamedChannelOrUrl::Name(String::from("bioconda"))
            .into_base_url(&channel_config)
            .unwrap();

        let package = PackageName::from_str("polars").unwrap();
        let bioconda_cutoff = config.cutoff_for_package(&package, Some(bioconda.as_str()));
        assert!(bioconda_cutoff >= before);
        assert!(bioconda_cutoff <= after + jiff::SignedDuration::from_secs(1));

        assert_eq!(
            config.cutoff_for_package(&package, Some("conda-forge")),
            "2015-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
    }

    #[test]
    fn test_legacy_sysreqs_migration_commits_on_virtual_package_add() {
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = ["linux-64"]

            [system-requirements]
            cuda = "12.0"

            [feature.gpu]
            platforms = ["linux-64"]
            system-requirements = { cuda = "13.0" }
            [environments]
            gpu = ["gpu"]
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        // Initial in-memory state: migration ran in parse, must_migrate is set,
        // document still has the legacy `[system-requirements]` tables.
        assert!(workspace.manifest.workspace.must_migrate);
        let initial = workspace.document.to_string();
        assert!(initial.contains("[system-requirements]"));
        // Inline form on the feature: `system-requirements = { ... }`.
        assert!(initial.contains("system-requirements ="));

        let mut editable = workspace.editable();
        let platform = PixiPlatform::new(
            PixiPlatformName::try_from("gpu-12-4").unwrap(),
            Subdir::Linux64,
            vec![rattler_conda_types::GenericVirtualPackage {
                name: rattler_conda_types::PackageName::try_from("__cuda").unwrap(),
                version: Version::from_str("12.4", ParseStrictness::Strict).unwrap(),
                build_string: BuildString::new_unchecked("0"),
            }],
        )
        .expect("platform with name != subdir");
        editable
            .add_platforms([&platform], &FeatureName::Default)
            .unwrap();

        // Flag clears, legacy tables are gone, feature platforms point at the
        // synthesised names instead of the bare subdir.
        assert!(!editable.workspace.workspace.must_migrate);
        let after = editable.document.to_string();
        assert!(
            !after.contains("[system-requirements]"),
            "workspace-level sysreqs should be gone:\n{after}",
        );
        assert!(
            !after.contains("system-requirements"),
            "feature-level sysreqs should be gone too:\n{after}",
        );
        let gpu_platforms = editable
            .workspace
            .feature(&FeatureName::from("gpu"))
            .unwrap()
            .platforms
            .clone()
            .unwrap();
        assert!(
            gpu_platforms
                .iter()
                .all(|p| p.as_str().starts_with("linux-64-cuda")),
            "feature.gpu's platforms should be the synthesised names, got: {gpu_platforms:?}",
        );
    }

    #[test]
    fn test_legacy_sysreqs_migration_skipped_for_subdir_only_add() {
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = ["linux-64"]

            [system-requirements]
            cuda = "12.0"
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(workspace.manifest.workspace.must_migrate);

        let mut editable = workspace.editable();
        editable
            .add_platforms(
                [PixiPlatform::from_subdir(Subdir::Osx64)].iter(),
                &FeatureName::Default,
            )
            .unwrap();

        // Subdir-only add: legacy syntax stays put, flag still set so a later
        // add with custom virtual packages will trigger the migration.
        assert!(editable.workspace.workspace.must_migrate);
        let after = editable.document.to_string();
        assert!(after.contains("[system-requirements]"));
        // The new subdir is appended in bare form; the existing entry must not
        // leak the in-memory migration into the `platforms` array.
        assert!(
            after.contains(r#"platforms = ["linux-64", "osx-64"]"#),
            "platforms should stay bare after a subdir-only add:\n{after}",
        );
    }

    #[test]
    fn test_legacy_sysreqs_readd_existing_subdir_is_noop() {
        // Reproduces the `pixi add <dep> --platform linux-64` path: the subdir
        // is already declared (the parse-time shim extended it with the
        // synthesised VPs), so re-adding it must touch neither the `platforms`
        // array nor the `[system-requirements]` table -- otherwise the file
        // ends up with an inline-table platform entry alongside the legacy table
        // and no longer parses.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = ["linux-64"]

            [system-requirements]
            libc = { family = "glibc", version = "2.31" }
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(workspace.manifest.workspace.must_migrate);
        let before = workspace.editable().document.to_string();

        let mut editable = workspace.editable();
        let platform = PixiPlatform::from_subdir(Subdir::Linux64);
        let outcomes = editable
            .add_platforms([&platform], &FeatureName::Default)
            .unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_matches::assert_matches!(&outcomes[&platform], PlatformAddOutcome::Unchanged);

        assert!(editable.workspace.workspace.must_migrate);
        assert_eq!(
            editable.document.to_string(),
            before,
            "re-adding an already-declared subdir must leave the manifest untouched",
        );
    }

    fn gvp(name: &str, version: &str) -> rattler_conda_types::GenericVirtualPackage {
        rattler_conda_types::GenericVirtualPackage {
            name: rattler_conda_types::PackageName::try_from(name).unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    /// The migration invariant: any document upgrade drops `[system-requirements]`.
    fn assert_no_sysreqs(document: &str) {
        assert!(
            !document.contains("system-requirements"),
            "an upgraded manifest must not keep any `system-requirements`:\n{document}",
        );
    }

    fn assert_has_sysreqs(document: &str) {
        assert!(
            document.contains("system-requirements"),
            "a non-upgraded legacy manifest must keep `[system-requirements]`:\n{document}",
        );
    }

    #[test]
    fn test_legacy_sysreqs_migration_commits_on_virtual_package_edit() {
        // Editing the virtual packages of the platform the parse-time shim
        // synthesised from `[system-requirements]` upgrades the manifest: the
        // on-disk subdir entry becomes an inline-table entry and the legacy table drops out.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = ["linux-64"]

            [system-requirements]
            cuda = "12.0"
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(workspace.manifest.workspace.must_migrate);
        let synthesised = workspace
            .manifest
            .workspace
            .platforms
            .iter()
            .find(|p| !p.is_subdir_platform())
            .expect("legacy sysreqs should have produced a synthesised platform")
            .name()
            .clone();

        let mut editable = workspace.editable();
        editable
            .edit_workspace_platform(
                &synthesised,
                PlatformEdit {
                    insert_or_update_virtual_packages: vec![gvp("__cuda", "12.5")],
                    ..Default::default()
                },
            )
            .unwrap();

        // The migration committed: flag cleared, legacy table gone, the edited
        // VP version landed in the inline-table entry.
        assert!(!editable.workspace.workspace.must_migrate);
        let after = editable.document.to_string();
        assert_no_sysreqs(&after);
        assert!(
            after.contains("cuda = \"12.5\""),
            "edited cuda version should be in the platform entry:\n{after}",
        );
    }

    #[test]
    fn test_edit_noop_leaves_toml_unchanged() {
        // Removing a virtual package the platform doesn't have changes nothing,
        // so the document must be byte-identical afterwards.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = [{ name = "gpu", subdir = "linux-64", cuda = "12.0" }]
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(!workspace.manifest.workspace.must_migrate);
        let before = workspace.editable().document.to_string();

        let mut editable = workspace.editable();
        editable
            .edit_workspace_platform(
                &PixiPlatformName::try_from("gpu").unwrap(),
                PlatformEdit {
                    remove_virtual_packages: vec![
                        rattler_conda_types::PackageName::try_from("__glibc").unwrap(),
                    ],
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(
            editable.document.to_string(),
            before,
            "a no-op edit must leave the manifest untouched",
        );
    }

    #[test]
    fn test_edit_rejects_rename_onto_declared_platform() {
        // `macos = "13"` is the osx default, so moving `mac` to win-64 leaves it
        // without custom virtual packages and names it `win-64`, which is taken.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = [{ name = "mac", subdir = "osx-64", macos = "13" }, "win-64"]
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        let before = workspace.editable().document.to_string();

        let mut editable = workspace.editable();
        let error = editable
            .edit_workspace_platform(
                &PixiPlatformName::try_from("mac").unwrap(),
                PlatformEdit {
                    set_subdir: Some(Subdir::Win64),
                    ..Default::default()
                },
            )
            .unwrap_err();

        assert!(
            matches!(
                &error,
                PlatformEditError::EditRenamesOntoExisting { name, renamed }
                    if name.as_str() == "mac" && renamed.as_str() == "win-64"
            ),
            "{error:?}"
        );
        assert_eq!(editable.document.to_string(), before);
        assert_eq!(editable.workspace.workspace.platforms.len(), 2);
    }

    #[test]
    fn test_edit_virtual_package_change_rewrites_toml() {
        // Editing the VPs of a platform with no legacy migration in play
        // rewrites just that entry.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = [{ name = "gpu", subdir = "linux-64", cuda = "12.0" }]
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(!workspace.manifest.workspace.must_migrate);

        let mut editable = workspace.editable();
        editable
            .edit_workspace_platform(
                &PixiPlatformName::try_from("gpu").unwrap(),
                PlatformEdit {
                    insert_or_update_virtual_packages: vec![gvp("__cuda", "12.5")],
                    ..Default::default()
                },
            )
            .unwrap();

        let after = editable.document.to_string();
        assert!(
            after.contains("cuda = \"12.5\""),
            "edited cuda version should land in the document:\n{after}",
        );
    }

    #[test]
    fn test_edit_preserves_array_order_and_formatting() {
        // Editing one entry must touch only that entry: the multi-line layout
        // and the order of the other entries stay byte-for-byte intact.
        let file_contents = r#"[workspace]
name = "named-variants"
channels = ["conda-forge"]
platforms = [
    { name = "modern", subdir = "linux-64" },
    "linux-64",
]
"#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(!workspace.manifest.workspace.must_migrate);

        let mut editable = workspace.editable();
        editable
            .edit_workspace_platform(
                &PixiPlatformName::try_from("modern").unwrap(),
                PlatformEdit {
                    insert_or_update_virtual_packages: vec![
                        rattler_conda_types::GenericVirtualPackage {
                            name: rattler_conda_types::PackageName::try_from("__archspec").unwrap(),
                            version: Version::major(0),
                            build_string: BuildString::new_unchecked("x86_64_v3"),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();

        assert_eq!(
            editable.document.to_string(),
            r#"[workspace]
name = "named-variants"
channels = ["conda-forge"]
platforms = [
    { name = "modern", subdir = "linux-64", archspec = "x86_64_v3" },
    "linux-64",
]
"#,
        );
    }

    #[test]
    fn test_add_existing_platform_noop_no_migrate() {
        // Re-adding an already-declared platform in a non-legacy workspace must
        // not touch the document.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = ["linux-64", "win-64"]
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(!workspace.manifest.workspace.must_migrate);
        let before = workspace.editable().document.to_string();

        let mut editable = workspace.editable();
        editable
            .add_platforms(
                [PixiPlatform::from_subdir(Subdir::Linux64)].iter(),
                &FeatureName::Default,
            )
            .unwrap();

        assert_eq!(
            editable.document.to_string(),
            before,
            "re-adding an already-declared platform must leave the manifest untouched",
        );
    }

    #[test]
    fn test_remove_platform_modifies_toml_without_upgrade() {
        // Removal must edit the array but never change the surviving entries or
        // commit a pending migration.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = ["linux-64", "osx-64"]

            [system-requirements]
            libc = { family = "glibc", version = "2.31" }
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(workspace.manifest.workspace.must_migrate);

        let mut editable = workspace.editable();
        editable
            .remove_platforms(
                [PixiPlatform::from_subdir(Subdir::Osx64)].iter(),
                &FeatureName::Default,
            )
            .unwrap();

        // Still legacy: the table stays, the flag stays, and the surviving
        // entry keeps its bare on-disk form.
        assert!(editable.workspace.workspace.must_migrate);
        let after = editable.document.to_string();
        assert_has_sysreqs(&after);
        assert!(!after.contains("osx-64"), "osx-64 should be gone:\n{after}");
        assert!(
            after.contains(r#""linux-64""#),
            "linux-64 should survive in bare form:\n{after}",
        );
    }

    #[test]
    fn test_platform_rename_propagates_to_features() {
        // Editing the VPs of an auto-named platform recomputes its name; every
        // feature that referenced the old name must follow, in memory and on
        // disk.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = [{ subdir = "linux-64", cuda = "12.0" }]

            [feature.gpu]
            platforms = ["linux-64-cuda-12-0"]

            [environments]
            gpu = ["gpu"]
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(!workspace.manifest.workspace.must_migrate);

        let mut editable = workspace.editable();
        editable
            .edit_workspace_platform(
                &PixiPlatformName::try_from("linux-64-cuda-12-0").unwrap(),
                PlatformEdit {
                    insert_or_update_virtual_packages: vec![gvp("__cuda", "12.5")],
                    ..Default::default()
                },
            )
            .unwrap();

        let gpu_platforms = editable
            .workspace
            .feature(&FeatureName::from("gpu"))
            .unwrap()
            .platforms
            .clone()
            .unwrap();
        assert!(
            gpu_platforms
                .iter()
                .all(|p| p.as_str() == "linux-64-cuda-12-5"),
            "feature platforms should track the rename, got {gpu_platforms:?}",
        );

        let after = editable.document.to_string();
        assert!(after.contains("linux-64-cuda-12-5"), "{after}");
        assert!(!after.contains("linux-64-cuda-12-0"), "{after}");
    }

    #[test]
    fn test_edit_adds_vp_to_subdir_platform_and_renames_references() {
        // Adding a VP to a bare subdir-platform renames it; the feature that
        // pointed at the bare name must be updated to the new platform name.
        let file_contents = r#"
            [workspace]
            name = "foo"
            channels = []
            platforms = ["linux-64"]

            [feature.gpu]
            platforms = ["linux-64"]

            [environments]
            gpu = ["gpu"]
        "#;

        let mut workspace = parse_pixi_toml(file_contents);
        assert!(!workspace.manifest.workspace.must_migrate);

        let mut editable = workspace.editable();
        editable
            .edit_workspace_platform(
                &PixiPlatformName::try_from("linux-64").unwrap(),
                PlatformEdit {
                    insert_or_update_virtual_packages: vec![gvp("__cuda", "12.0")],
                    ..Default::default()
                },
            )
            .unwrap();

        let gpu_platforms = editable
            .workspace
            .feature(&FeatureName::from("gpu"))
            .unwrap()
            .platforms
            .clone()
            .unwrap();
        assert!(
            gpu_platforms
                .iter()
                .all(|p| p.as_str() == "linux-64-cuda-12-0"),
            "feature should reference the renamed platform, got {gpu_platforms:?}",
        );
    }

    /// Each error path of [`WorkspaceManifestMut`] yields the expected typed
    /// variant with an unchanged message, and `wrap_err` contexts that became
    /// variant messages keep the underlying parse error as their source.
    #[test]
    fn test_typed_edit_errors() {
        let mut workspace = parse_pixi_toml(
            r#"
            [workspace]
            name = "t"
            channels = ["conda-forge"]
            platforms = ["linux-64", "osx-arm64"]

            [tasks]
            hello = "echo hello"

            [target.linux-64.tasks]
            lin = "echo lin"

            [feature.f1.activation]
            scripts = ["a.sh"]
            env = { FOO = "1" }

            [environments]
            e1 = ["f1"]
            "#,
        );
        let mut manifest = workspace.editable();

        let hello = TaskName::from("hello");
        let err = manifest
            .add_task(
                hello.clone(),
                Task::Plain("echo x".into()),
                None,
                &FeatureName::Default,
            )
            .unwrap_err();
        assert_matches::assert_matches!(&err, TaskEditError::AlreadyExists(name) if *name == hello);
        assert_eq!(err.to_string(), "task 'hello' already exists");
        let err = manifest
            .remove_task(TaskName::from("nope"), None, &FeatureName::Default)
            .unwrap_err();
        assert_matches::assert_matches!(err, TaskEditError::NotFound(_));
        // A task inherited from the default target is not declared for a
        // platform.
        let linux = PixiPlatform::from_subdir(Subdir::Linux64);
        let err = manifest
            .remove_task(hello.clone(), Some(&linux), &FeatureName::Default)
            .unwrap_err();
        assert_matches::assert_matches!(err, TaskEditError::NotFound(_));
        let lin = TaskName::from("lin");
        manifest
            .remove_task(lin.clone(), Some(&linux), &FeatureName::Default)
            .unwrap();
        assert!(
            !manifest
                .workspace
                .declares_task(&lin, Some(&linux), &FeatureName::Default)
                .unwrap()
        );
        manifest
            .add_task(
                lin.clone(),
                Task::Plain("echo lin".into()),
                Some(&linux),
                &FeatureName::Default,
            )
            .unwrap();
        assert!(
            manifest
                .workspace
                .declares_task(&lin, Some(&linux), &FeatureName::Default)
                .unwrap()
        );
        // A task from the default target can be overridden for a platform,
        // but only once.
        manifest
            .add_task(
                hello.clone(),
                Task::Plain("echo linux".into()),
                Some(&linux),
                &FeatureName::Default,
            )
            .unwrap();
        let err = manifest
            .add_task(
                hello.clone(),
                Task::Plain("echo linux".into()),
                Some(&linux),
                &FeatureName::Default,
            )
            .unwrap_err();
        assert_matches::assert_matches!(err, TaskEditError::AlreadyExists(_));
        let err = manifest
            .remove_task(hello, None, &FeatureName::from("nosuch"))
            .unwrap_err();
        assert_matches::assert_matches!(err, TaskEditError::Feature(_));

        let f1 = FeatureName::from("f1");
        let err = manifest
            .remove_activation_scripts(vec!["zz.sh".into()], None, &f1)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the activation script 'zz.sh' was not found for feature 'f1'"
        );
        let err = manifest
            .remove_activation_env(
                vec!["FOO".into()],
                Some(&TargetSelector::Subdir(Subdir::Win64)),
                &f1,
            )
            .unwrap_err();
        assert_matches::assert_matches!(
            err,
            ActivationEditError::NoneDefined {
                what: "activation environment variables",
                ..
            }
        );

        let err = manifest.remove_feature(&FeatureName::Default).unwrap_err();
        assert_matches::assert_matches!(err, EnvironmentEditError::RemoveDefaultFeature);

        let channel = |name: &str| PrioritizedChannel::from(NamedChannelOrUrl::Name(name.into()));
        let err = manifest
            .remove_channels([channel("conda-forge")], &FeatureName::from("nosuch"))
            .unwrap_err();
        assert_matches::assert_matches!(err, RemoveChannelsError::FeatureNotFound(_));
        let err = manifest
            .remove_channels([channel("bioconda")], &FeatureName::Default)
            .unwrap_err();
        assert_eq!(err.to_string(), "channel bioconda does not exist");

        let linux = PixiPlatformName::try_from("linux-64").unwrap();
        let err = manifest
            .move_workspace_platform(&linux, &PlatformMove::Before(linux.clone()))
            .unwrap_err();
        assert_matches::assert_matches!(err, PlatformEditError::MoveRelativeToItself(_));
        let nope = PixiPlatformName::try_from("nope").unwrap();
        let err = manifest
            .move_workspace_platform(&nope, &PlatformMove::ToTop)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "workspace does not define a platform named 'nope'"
        );

        let err = manifest.set_version("not a version").unwrap_err();
        assert_eq!(
            err.to_string(),
            "could not convert version to a valid project version"
        );
        assert!(std::error::Error::source(&err).is_some());
        let err = manifest.set_requires_pixi(Some("<<<")).unwrap_err();
        assert_matches::assert_matches!(err, SetRequiresPixiError::InvalidVersionSpec(_));
        assert!(std::error::Error::source(&err).is_some());
    }
}
