use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    str::FromStr,
};

use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use miette::LabeledSpan;
use pixi_pypi_spec::{PixiPypiSpec, PypiPackageName};
use pixi_spec::ExcludeNewer;
use pixi_toml::{Same, TomlFromStr, TomlHashMap, TomlIndexMap, TomlWith};
use rattler_conda_types::{PackageName, Subdir, VersionWithSource};
use toml_span::{
    DeserError, Spanned, Value,
    de_helpers::{TableHelper, expected},
    value::ValueInner,
};
use url::Url;

use crate::{
    Activation, Environment, EnvironmentName, Environments, ExcludeNewerTableMigration, Feature,
    FeatureName, KnownPreviewFlag, PixiPlatform, PixiPlatformName, SolveGroups, SystemRequirements,
    TargetSelector, Targets, Task, TaskName, TomlError, Warning, WithWarnings, WorkspaceManifest,
    environment::EnvironmentIdx,
    error::{FeatureNotEnabled, GenericError},
    manifests::PackageManifest,
    pypi::pypi_options::PypiOptions,
    system_requirements::virtual_packages_for_subdir,
    toml::{
        PackageDefaults, PlatformSpan, TomlFeature, TomlPackage, TomlTarget, TomlWorkspace,
        WorkspacePackageProperties, create_unsupported_selector_warning,
        environment::{TomlEnvironment, TomlEnvironmentList},
        platform::{synthesize_name_string, system_requirements_as_platforms},
        task::TomlTask,
    },
    utils::{
        PixiSpanned, inheritable_package_map::InheritablePackageMap, package_map::DependencyTable,
    },
    warning::Deprecation,
};

/// Raw representation of a pixi manifest. This is the deserialized form of the
/// manifest without any validation logic applied.
#[derive(Debug)]
pub struct TomlManifest {
    pub workspace: Option<PixiSpanned<TomlWorkspace>>,
    pub package: Option<PixiSpanned<TomlPackage>>,

    pub system_requirements: Option<PixiSpanned<SystemRequirements>>,
    pub target: Option<PixiSpanned<IndexMap<PixiSpanned<TargetSelector>, TomlTarget>>>,
    pub dependencies: Option<PixiSpanned<DependencyTable>>,
    pub host_dependencies: Option<PixiSpanned<DependencyTable>>,
    pub build_dependencies: Option<PixiSpanned<DependencyTable>>,

    /// Version constraints - limit versions of packages that can be installed
    /// without explicitly requiring them.
    pub constraints: Option<PixiSpanned<InheritablePackageMap>>,

    /// PyPI version constraints - limit versions of PyPI packages that can be
    /// installed without explicitly requiring them.
    pub pypi_constraints: Option<PixiSpanned<IndexMap<PypiPackageName, PixiPypiSpec>>>,
    pub exclude_newer: Option<PixiSpanned<IndexMap<PackageName, ExcludeNewer>>>,

    pub pypi_dependencies: Option<PixiSpanned<IndexMap<PypiPackageName, PixiPypiSpec>>>,
    pub pypi_exclude_newer: Option<PixiSpanned<IndexMap<PypiPackageName, ExcludeNewer>>>,
    pub dev_dependencies: Option<
        PixiSpanned<IndexMap<rattler_conda_types::PackageName, pixi_spec::TomlLocationSpec>>,
    >,

    /// Additional information to activate an environment.
    pub activation: Option<PixiSpanned<Activation>>,

    /// Target specific tasks to run in the environment
    pub tasks: Option<PixiSpanned<HashMap<TaskName, Task>>>,

    /// The features defined in the project.
    pub feature: Option<PixiSpanned<IndexMap<PixiSpanned<FeatureName>, TomlFeature>>>,

    /// The environments the project can create.
    pub environments: Option<PixiSpanned<IndexMap<EnvironmentName, TomlEnvironmentList>>>,

    /// pypi-options
    pub pypi_options: Option<PixiSpanned<PypiOptions>>,

    /// Any warnings we encountered while parsing the manifest
    pub warnings: Vec<Warning>,
}

impl TomlManifest {
    /// Returns true if the manifest contains a workspace.
    pub fn has_workspace(&self) -> bool {
        self.workspace.is_some()
    }

    /// Returns true if the manifest contains a package.
    pub fn has_package(&self) -> bool {
        self.package.is_some()
    }

    /// Assume that the manifest is a workspace manifest and convert it as such.
    ///
    /// If the manifest also contains a package section that will be converted
    /// as well.
    ///
    /// The `root_directory` is used to resolve relative paths, if it is `None`,
    /// paths are not checked.
    pub fn into_package_manifest(
        self,
        external: WorkspacePackageProperties,
        package_defaults: PackageDefaults,
        workspace: &WorkspaceManifest,
        root_directory: &Path,
    ) -> Result<(PackageManifest, Vec<Warning>), TomlError> {
        let Some(PixiSpanned {
            value: package,
            span: package_span,
        }) = self.package
        else {
            return Err(TomlError::MissingField("package".into(), None));
        };

        if !workspace
            .workspace
            .preview
            .is_enabled(KnownPreviewFlag::PixiBuild)
        {
            return Err(FeatureNotEnabled::new(
                format!(
                    "[package] section is only allowed when the `{}` preview flag is enabled",
                    KnownPreviewFlag::PixiBuild
                ),
                KnownPreviewFlag::PixiBuild,
            )
            .with_opt_span(package_span)
            .into());
        }

        let WithWarnings {
            value: package,
            warnings,
        } = package.into_manifest(
            external,
            package_defaults,
            workspace.preview(),
            root_directory,
        )?;
        Ok((package, warnings))
    }

    /// Assume that the manifest is a workspace manifest and convert it as such.
    ///
    /// If the manifest also contains a package section that will be converted
    /// as well.
    ///
    /// The `root_directory` is used to resolve relative paths, if it is `None`,
    /// paths are not checked.
    pub fn into_workspace_manifest(
        self,
        mut external: ExternalWorkspaceProperties,
        package_defaults: PackageDefaults,
        root_directory: &Path,
    ) -> Result<(WorkspaceManifest, Option<PackageManifest>, Vec<Warning>), TomlError> {
        let workspace = self
            .workspace
            .ok_or_else(|| TomlError::MissingField("project/workspace".into(), None))?;

        let preview = &workspace.value.preview;
        let pixi_build_enabled = preview.is_enabled(KnownPreviewFlag::PixiBuild);

        // Inline package definitions declared on dependencies are converted into
        // full package manifests while building the targets below, so they must
        // inherit the same workspace package properties an on-disk `[package]`
        // would. Assemble those properties from the workspace's external
        // properties up front; the workspace manifest itself is not built yet.
        //
        // The `[workspace.dependencies]` pool backs `{ workspace = true }`
        // inheritance in inline definitions. At build time an inline manifest
        // is anchored at its source checkout, where a workspace-root-relative
        // path would point at the wrong location, so relative path specs are
        // made absolute here.
        let inline_dependency_pool = workspace
            .value
            .dependency_pool()
            .iter()
            .map(|(name, spec)| {
                let mut spec = spec.clone();
                spec.absolutize_path(root_directory);
                (name.clone(), spec)
            })
            .collect();
        let inline_workspace_properties = WorkspacePackageProperties {
            name: external.name.clone(),
            version: external.version.clone(),
            description: external.description.clone(),
            authors: external.authors.clone(),
            license: external.license.clone(),
            license_file: external.license_file.clone(),
            readme: external.readme.clone(),
            homepage: external.homepage.clone(),
            repository: external.repository.clone(),
            documentation: external.documentation.clone(),
            dependencies: inline_dependency_pool,
            workspace_root: Some(root_directory.to_path_buf()),
        };

        // The `[workspace.dependencies]` pool that `{ workspace = true }`
        // entries in the root-level dependency tables resolve against.
        let workspace_dependencies = workspace.value.dependency_pool();

        let WithWarnings {
            value: default_workspace_target,
            mut warnings,
        } = TomlTarget {
            dependencies: self.dependencies,
            host_dependencies: self.host_dependencies,
            build_dependencies: self.build_dependencies,
            constraints: self.constraints,
            pypi_constraints: self.pypi_constraints,
            pypi_dependencies: self.pypi_dependencies.map(PixiSpanned::into_inner),
            dev_dependencies: self.dev_dependencies.map(PixiSpanned::into_inner),
            activation: self.activation.map(PixiSpanned::into_inner),
            tasks: self.tasks.map(PixiSpanned::into_inner).unwrap_or_default(),
            warnings: self.warnings,
        }
        .into_workspace_target(
            None,
            preview,
            &inline_workspace_properties,
            workspace_dependencies,
            root_directory,
        )?;

        let known_platforms = &workspace.value.platforms.value;

        let mut workspace_targets = IndexMap::new();
        for (selector, target) in self.target.map(|t| t.value).unwrap_or_default() {
            // Verify that the target selector matches at least one of the platforms of the
            // workspace.
            let matching_platforms = known_platforms
                .iter()
                .filter(|p| selector.value.matches(p))
                .collect::<Vec<_>>();

            if matching_platforms.is_empty() {
                let warning = create_unsupported_selector_warning(
                    PlatformSpan::Workspace(workspace.value.platforms.span),
                    &selector,
                    &matching_platforms,
                );
                warnings.push(warning.into());
            }

            let WithWarnings {
                value: workspace_target,
                warnings: mut target_warnings,
            } = target.into_workspace_target(
                Some(selector.value.clone()),
                preview,
                &inline_workspace_properties,
                workspace_dependencies,
                root_directory,
            )?;
            workspace_targets.insert(selector, workspace_target);
            warnings.append(&mut target_warnings);
        }

        // Sysreqs flow through this local map for the per-feature compatibility
        // check and the `[system-requirements]` migration; nothing else keeps
        // hold of them.
        if let Some(system_requirements) = &self.system_requirements
            && !system_requirements.value.is_empty()
        {
            let subdirs: Vec<Subdir> = workspace
                .value
                .platforms
                .value
                .iter()
                .map(PixiPlatform::subdir)
                .collect();
            warnings.push(
                Deprecation::system_requirements(
                    system_requirements_as_platforms(&system_requirements.value, &subdirs),
                    system_requirements.span.clone(),
                )
                .into(),
            );
        }
        let default_sysreqs = self
            .system_requirements
            .map(PixiSpanned::into_inner)
            .unwrap_or_default();
        let mut feature_sysreqs: HashMap<FeatureName, SystemRequirements> =
            HashMap::from([(FeatureName::default(), default_sysreqs)]);

        // Construct a default feature
        let default_feature = Feature {
            name: FeatureName::default(),

            // The default feature does not overwrite the platforms or channels from the project
            // metadata.
            platforms: None,
            channels: None,

            channel_priority: workspace.value.channel_priority,
            solve_strategy: workspace.value.solve_strategy,

            // Use the pypi-options from the manifest for
            // the default feature
            pypi_options: self.pypi_options.map(PixiSpanned::into_inner),

            // Combine the default target with all user specified targets
            targets: Targets::from_default_and_user_defined(
                default_workspace_target,
                workspace_targets,
            ),
        };

        // Construct the features including the default feature
        let mut feature_name_to_span = IndexMap::new();
        let features: IndexMap<FeatureName, Feature> =
            IndexMap::from_iter([(FeatureName::default(), default_feature)]);
        let named_features = self
            .feature
            .map(PixiSpanned::into_inner)
            .unwrap_or_default()
            .into_iter()
            .map(|(name, feature)| {
                if name.value.is_default() {
                    return Err(TomlError::from(
                        GenericError::new("The feature 'default' is reserved and cannot be redefined")
                            .with_opt_span(name.span)
                            .with_help("All tables at the root of the document are implicitly added to the 'default' feature, use those instead."),
                    ));
                }
                let WithWarnings {
                    value: (feature, sysreqs),
                    warnings: mut feature_warnings,
                } = feature.into_feature(
                    name.value.clone(),
                    preview,
                    &workspace.value,
                    &inline_workspace_properties,
                    root_directory,
                )?;
                warnings.append(&mut feature_warnings);
                feature_sysreqs.insert(name.value.clone(), sysreqs);
                feature_name_to_span
                    .entry(name.value.clone())
                    .or_insert(name.span);
                Ok((name.value, feature))
            })
            .collect::<Result<IndexMap<FeatureName, Feature>, TomlError>>()?;
        let mut features = features
            .into_iter()
            .chain(named_features)
            .collect::<IndexMap<_, _>>();

        // Add external features if they are not overwritten
        let external_features = std::mem::take(&mut external.features);
        for (feature_name, feature) in external_features {
            if !features.contains_key(&feature_name) {
                features.insert(feature_name, feature);
            }
        }

        // Construct the environments including the default environment
        let mut environments = Environments::default();
        let mut solve_groups = SolveGroups::default();

        // Add the default environment first if it was not redefined.
        let toml_environments = self
            .environments
            .map(PixiSpanned::into_inner)
            .unwrap_or_default();
        let check_pypi_options = |used_features: &[&Feature]| {
            let feature_options = used_features
                .iter()
                .filter_map(|feature| feature.pypi_options())
                .try_fold(PypiOptions::default(), |acc, opts| acc.union(opts))?;
            workspace
                .value
                .pypi_options
                .clone()
                .unwrap_or_default()
                .overlay(&feature_options)
        };
        if !toml_environments.contains_key(&EnvironmentName::Default) {
            if let Err(err) = check_pypi_options(&[features
                .get(&FeatureName::Default)
                .expect("default feature must exist")])
            {
                return Err(TomlError::from(GenericError::new(err.to_string())));
            }
            environments.environments.push(Some(Environment::default()));
            environments
                .by_name
                .insert(EnvironmentName::Default, EnvironmentIdx(0));
        }

        // Add all named environments
        let mut features_used_by_environments = HashSet::new();
        for (name, env) in toml_environments {
            // Decompose the TOML
            let (inline, included_features, features_span, solve_group, no_default_feature) =
                match env {
                    TomlEnvironmentList::Map(env) => {
                        let TomlEnvironment {
                            features,
                            solve_group,
                            no_default_feature,
                            inline,
                        } = *env;
                        let (features, features_span) = features.map_or_else(
                            || (Vec::new(), None),
                            |Spanned { value, span }| (value, Some(span)),
                        );
                        (
                            Some(inline),
                            features,
                            features_span,
                            solve_group,
                            no_default_feature,
                        )
                    }
                    TomlEnvironmentList::Seq(features) => {
                        (None, features.value, Some(features.span), None, false)
                    }
                };

            // Synthesize the implicit feature that carries the environment's
            // inline content and prepend it to the environment's features.
            let inline_feature_name = match inline {
                Some(inline) if !inline.is_empty() => {
                    let feature_name = FeatureName::environment(&name);
                    let WithWarnings {
                        value: feature,
                        warnings: mut feature_warnings,
                    } = inline.into_feature(
                        feature_name.clone(),
                        preview,
                        &workspace.value,
                        &inline_workspace_properties,
                        root_directory,
                    )?;
                    warnings.append(&mut feature_warnings);
                    features.insert(feature_name.clone(), feature);
                    Some(feature_name)
                }
                _ => None,
            };
            let included_features: Vec<Spanned<FeatureName>> = included_features
                .into_iter()
                .map(|Spanned { value, span }| Spanned {
                    value: FeatureName::from(value),
                    span,
                })
                .collect();

            features_used_by_environments
                .extend(included_features.iter().map(|span| span.value.clone()));

            // Verify that the features of the environment actually exist and that they are
            // not defined twice.
            let mut features_seen_where = HashMap::new();
            let mut used_features = Vec::with_capacity(included_features.len() + 1);
            if let Some(feature_name) = &inline_feature_name {
                used_features.push(
                    features
                        .get(feature_name)
                        .expect("the inline feature was just inserted"),
                );
            }
            for Spanned {
                value: feature_name,
                span,
            } in &included_features
            {
                let Some(feature) = features.get(feature_name) else {
                    return Err(TomlError::from(
                        GenericError::new(format!(
                            "The feature '{feature_name}' is not defined in the manifest",
                        ))
                        .with_span((*span).into())
                        .with_help("Add the feature to the manifest"),
                    ));
                };

                if let Some(previous_span) = features_seen_where.insert(feature_name, *span) {
                    return Err(TomlError::from(
                        GenericError::new(format!("The feature '{}' is included more than once.", feature.name))
                            .with_span((*span).into())
                            .with_span_label("the feature is included here")
                            .with_help("Since the order of the features matters, a duplicate feature is ambiguous")
                            .with_label(LabeledSpan::new_with_span(Some(String::from("the feature was previously included here")),
                                                                   Range::<usize>::from(previous_span)))));
                }

                used_features.push(feature);
            }

            // Choose whether to include the default
            if !no_default_feature {
                used_features.push(
                    features
                        .get(&FeatureName::Default)
                        .expect("default feature must exist"),
                );
            };

            // Ensure that the system requirements of all the features are compatible
            if let Err(e) = used_features
                .iter()
                .filter_map(|feature| feature_sysreqs.get(&feature.name))
                .try_fold(SystemRequirements::default(), |acc, req| acc.union(req))
            {
                return Err(TomlError::from(
                    GenericError::new(e.to_string())
                        .with_opt_span(features_span.map(Into::into))
                        .with_span_label(
                            "while resolving system requirements of features defined here",
                        ),
                ));
            }

            // Check that there are no conflicts in pypi options between features.
            // The workspace-level pypi-options act as an always-applied base
            // and are intentionally allowed to be overridden by feature-level
            // options on single-assignment fields, but not on the cutoff of
            // an extra index.
            if let Err(err) = check_pypi_options(&used_features) {
                return Err(TomlError::from(
                    GenericError::new(err.to_string())
                        .with_opt_span(features_span.map(Into::into))
                        .with_span_label("while resolving pypi options of features defined here"),
                ));
            }

            let mut feature_names: Vec<FeatureName> =
                included_features.into_iter().map(Spanned::take).collect();
            if let Some(feature_name) = inline_feature_name {
                feature_names.insert(0, feature_name);
            }

            let environment_idx = EnvironmentIdx(environments.environments.len());
            environments.by_name.insert(name.clone(), environment_idx);
            environments.environments.push(Some(Environment {
                name,
                features: feature_names,
                solve_group: solve_group.map(|sg| solve_groups.add(sg, environment_idx)),
                no_default_feature,
            }));
        }

        // Verify that all features are used in at least one environment
        for (feature_name, span) in feature_name_to_span {
            if features_used_by_environments.contains(&feature_name) {
                continue;
            }

            warnings.push(Warning::unused_feature(
                GenericError::new(format!(
                    "The feature '{feature_name}' is defined but not used in any environment. Dependencies of unused features are not resolved or checked, and use wildcard (*) version specifiers by default, disregarding any set `pinning-strategy`"
                ))
                .with_opt_span(span)
                .with_help("Remove the feature from the manifest or add it to an environment"),
            ));
        }

        // Get the name from the [package] section if it's missing from the workspace.
        let project_name = self
            .package
            .as_ref()
            .and_then(|p| p.value.name.as_ref())
            .and_then(|field| field.clone().value());

        let table_prefix = external.table_prefix;
        let WithWarnings {
            warnings: mut workspace_warnings,
            value: mut workspace,
        } = workspace.value.into_workspace(
            ExternalWorkspaceProperties {
                name: project_name.or(external.name),
                ..external
            },
            root_directory,
        )?;
        warnings.append(&mut workspace_warnings);
        if let Some(exclude_newer) = self.exclude_newer {
            warnings.push(
                Deprecation::exclude_newer_table(
                    table_prefix,
                    "exclude-newer",
                    ExcludeNewerTableMigration::new(
                        table_prefix,
                        "exclude-newer",
                        workspace.exclude_newer.cutoff,
                        workspace
                            .exclude_newer
                            .exemptions
                            .iter()
                            .map(|(name, exemption)| (name.as_source(), exemption.to_toml_value())),
                        workspace
                            .channels
                            .iter()
                            .chain(features.values().flat_map(|f| f.channels.iter().flatten()))
                            .any(|channel| channel.exclude_newer.is_some()),
                        exclude_newer
                            .value
                            .iter()
                            .map(|(name, cutoff)| (name.as_source(), cutoff)),
                    ),
                    exclude_newer.span.clone(),
                )
                .into(),
            );
            workspace.exclude_newer_package_overrides = exclude_newer.value;
        }
        if let Some(pypi_exclude_newer) = self.pypi_exclude_newer {
            warnings.push(
                Deprecation::exclude_newer_table(
                    table_prefix,
                    "pypi-exclude-newer",
                    ExcludeNewerTableMigration::new(
                        table_prefix,
                        "pypi-exclude-newer",
                        workspace.pypi_exclude_newer.cutoff,
                        workspace
                            .pypi_exclude_newer
                            .exemptions
                            .iter()
                            .map(|(name, version)| (name.as_source(), version.to_string().into())),
                        workspace.exclude_newer.cutoff.is_some(),
                        pypi_exclude_newer
                            .value
                            .iter()
                            .map(|(name, cutoff)| (name.as_source(), cutoff)),
                    ),
                    pypi_exclude_newer.span.clone(),
                )
                .into(),
            );
            workspace.pypi_exclude_newer_package_overrides = pypi_exclude_newer.value;
        }

        migrate_system_requirements_to_platforms(&mut workspace, &mut features, &feature_sysreqs)?;
        validate_task_environments(&features, &environments)?;

        let mut workspace_manifest = WorkspaceManifest {
            workspace,
            features,
            environments,
            solve_groups,
            loaded_at: chrono::Utc::now(),
            extra_constraints: Default::default(),
            extra_pypi_constraints: Default::default(),
        };
        workspace_manifest.register_composed_platforms()?;

        let package_manifest = if let Some(PixiSpanned {
            value: package,
            span: package_span,
        }) = self.package
        {
            if !pixi_build_enabled {
                return Err(FeatureNotEnabled::new(
                    format!(
                        "[package] section is only allowed when the `{}` preview flag is enabled",
                        KnownPreviewFlag::PixiBuild
                    ),
                    KnownPreviewFlag::PixiBuild,
                )
                .with_opt_span(package_span)
                .into());
            }

            let WithWarnings {
                value: package_manifest,
                warnings: mut package_warnings,
            } = package.into_manifest(
                workspace_manifest.workspace_package_properties(),
                package_defaults,
                &workspace_manifest.workspace.preview,
                root_directory,
            )?;
            warnings.append(&mut package_warnings);

            Some(package_manifest)
        } else {
            None
        };

        Ok((workspace_manifest, package_manifest, warnings))
    }
}

/// Error if a task refers to an environment that is not defined, either
/// through `default-environment` or the `environment` of a `depends-on` entry.
fn validate_task_environments(
    features: &IndexMap<FeatureName, Feature>,
    environments: &Environments,
) -> Result<(), TomlError> {
    let unknown_environment = |message: String| {
        let names = environments.by_name.keys().map(EnvironmentName::as_str);
        TomlError::from(
            GenericError::new(message)
                .with_help(format!("defined environments: {}", names.format(", "))),
        )
    };
    for feature in features.values() {
        let in_feature = match feature.name {
            FeatureName::Default => String::new(),
            _ => format!(" in {}", feature.name.user_facing()),
        };
        for (target, selector) in feature.targets.iter() {
            let in_feature = match selector {
                Some(selector) => format!("{in_feature} for target '{selector}'"),
                None => in_feature.clone(),
            };
            // Sort for a deterministic error when several tasks are invalid.
            for (task_name, task) in target.tasks.iter().sorted_by_key(|(name, _)| *name) {
                if let Some(env) = task.default_environment()
                    && !environments.by_name.contains_key(env)
                {
                    return Err(unknown_environment(format!(
                        "task '{}'{in_feature} has default-environment '{env}', which is not defined",
                        task_name.as_str(),
                    )));
                }
                for dependency in task.depends_on() {
                    if let Some(env) = &dependency.environment
                        && !environments.by_name.contains_key(env)
                    {
                        return Err(unknown_environment(format!(
                            "task '{}'{in_feature} depends on task '{}' in environment '{env}', which is not defined",
                            task_name.as_str(),
                            dependency.task_name.as_str(),
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Rebuild `workspace.platforms` so it owns one `PixiPlatform` per
/// `(subdir, virtual_packages)` shape any feature actually references, and
/// rewrite each feature's platforms list to name those entries instead of the
/// originals + `[system-requirements]`. The original manifest list is kept in
/// a local for the duration of this call and is what the serializer round-trips
/// back to pixi.toml.
fn migrate_system_requirements_to_platforms(
    workspace: &mut crate::Workspace,
    features: &mut IndexMap<FeatureName, Feature>,
    feature_sysreqs: &HashMap<FeatureName, SystemRequirements>,
) -> Result<(), TomlError> {
    // A workspace that already declares custom names or per-platform virtual
    // packages can't accept the legacy `[system-requirements]` shim -- it
    // would be ambiguous which set of declarations wins.
    let all_simple_subdir = workspace
        .platforms
        .iter()
        .all(PixiPlatform::is_subdir_platform);

    let has_any_sysreqs = feature_sysreqs.values().any(|s| !s.is_empty());
    // Any feature (incl. default) carries `[system-requirements]` and the
    // workspace is still in legacy subdir-only shape: a follow-up add/edit
    // of a non-subdir platform will commit the migration to pixi.toml.
    workspace.must_migrate = all_simple_subdir && has_any_sysreqs;

    // Subdir-only declarations let environments combine the per-feature
    // platforms by subdir; inline-table platform entries are matched by name.
    workspace.use_platform_composition = all_simple_subdir;

    if all_simple_subdir {
        extend_originals_with_referenced_subdirs(&mut workspace.platforms, features)?;
    }

    // Without `[system-requirements]` there is nothing to migrate: keep every
    // declared platform exactly as written -- including two distinct platforms
    // that share a subdir, e.g. `linux-64` plus `linux-64-cuda-12-9` -- and
    // only check that each feature reference resolves.
    if !has_any_sysreqs {
        for feature in features.values() {
            validate_referenced_platforms(&workspace.platforms, feature)?;
        }
        return Ok(());
    }

    // Legacy migration: rebuild the platform list so each bare subdir is
    // replaced by the virtual-package-bearing variant its system requirements
    // imply, and rewrite each feature's platforms to name those entries.
    let originals: IndexSet<PixiPlatform> = std::mem::take(&mut workspace.platforms);
    for feature in features.values_mut() {
        let sysreqs = feature_sysreqs.get(&feature.name);
        if sysreqs.is_none_or(SystemRequirements::is_empty) {
            register_referenced_originals(&originals, feature, &mut workspace.platforms)?;
            continue;
        }
        if !all_simple_subdir {
            return Err(TomlError::from(GenericError::new(format!(
                "{} uses `[system-requirements]` but the workspace declares per-platform virtual packages; remove the system-requirements table and declare the constraints on the platforms instead",
                feature.name.user_facing(),
            ))));
        }
        let sysreqs = sysreqs.expect("checked just above");
        synthesise_for_feature(&originals, feature, sysreqs, &mut workspace.platforms)?;
    }

    append_uncovered_subdirs(&originals, &mut workspace.platforms);
    Ok(())
}

/// Pre-scan pass for the simple-subdir-only workspace case: every name in
/// any feature's platforms list that isn't already declared in the workspace
/// is appended to `originals` as a bare subdir-platform, provided the name
/// parses as a conda subdir. Names that don't parse are a hard error.
fn extend_originals_with_referenced_subdirs(
    originals: &mut IndexSet<PixiPlatform>,
    features: &IndexMap<FeatureName, Feature>,
) -> Result<(), TomlError> {
    for feature in features.values() {
        let Some(names) = feature.platforms.as_ref() else {
            continue;
        };
        for name in names {
            if originals.iter().any(|p| p.name() == name) {
                continue;
            }
            let subdir = Subdir::from_str(name.as_str()).map_err(|e| {
                TomlError::from(GenericError::new(format!(
                    "{} references platform '{}' which is neither declared in the workspace nor a valid conda subdir: {e}",
                    feature.name.user_facing(), name,
                )))
            })?;
            originals.insert(PixiPlatform::from_subdir(subdir));
        }
    }
    Ok(())
}

/// The error for a feature that references an undeclared platform name.
fn undeclared_platform_error(
    declared: &IndexSet<PixiPlatform>,
    feature: &Feature,
    name: &PixiPlatformName,
) -> TomlError {
    let help = if declared.is_empty() {
        "the workspace does not declare any platforms".to_string()
    } else {
        let names = declared.iter().map(PixiPlatform::name).format(", ");
        // Only mention naming when no platform entry is explicitly named.
        let suggestion = if declared.iter().all(PixiPlatform::has_derived_name) {
            ". no platform entry sets a `name`, so those names were derived for you; \
             add `name = \"...\"` to an entry to choose your own"
        } else {
            ""
        };
        format!("the workspace declares: {names}{suggestion}")
    };
    TomlError::from(
        GenericError::new(format!(
            "{} references platform '{}' which is not declared in the workspace",
            feature.name.user_facing(),
            name,
        ))
        .with_help(help),
    )
}

/// Error if any name in `feature.platforms` does not resolve to a platform
/// declared in the workspace.
fn validate_referenced_platforms(
    platforms: &IndexSet<PixiPlatform>,
    feature: &Feature,
) -> Result<(), TomlError> {
    let Some(names) = feature.platforms.as_ref() else {
        return Ok(());
    };
    for name in names {
        if !platforms.iter().any(|p| p.name() == name) {
            return Err(undeclared_platform_error(platforms, feature, name));
        }
    }
    Ok(())
}

/// Resolve every name in `feature.platforms` to an original `PixiPlatform`
/// and copy it into `workspace.platforms`. Error if a name is missing.
fn register_referenced_originals(
    originals: &IndexSet<PixiPlatform>,
    feature: &Feature,
    target: &mut IndexSet<PixiPlatform>,
) -> Result<(), TomlError> {
    let Some(names) = feature.platforms.as_ref() else {
        return Ok(());
    };
    for name in names {
        let original = originals
            .iter()
            .find(|p| p.name() == name)
            .ok_or_else(|| undeclared_platform_error(originals, feature, name))?;
        target.insert(original.clone());
    }
    Ok(())
}

/// For a feature that carries `[system-requirements]`, synthesise one
/// `PixiPlatform` per subdir the feature targets, register it in
/// `workspace.platforms`, and rewrite the feature's platforms list to those
/// synthetic names (the default feature included).
fn synthesise_for_feature(
    originals: &IndexSet<PixiPlatform>,
    feature: &mut Feature,
    sysreqs: &SystemRequirements,
    target: &mut IndexSet<PixiPlatform>,
) -> Result<(), TomlError> {
    let subdirs: Vec<Subdir> = match feature.platforms.as_ref() {
        Some(names) => names
            .iter()
            .map(|name| {
                Subdir::from_str(name.as_str()).map_err(|e| {
                    TomlError::from(GenericError::new(format!(
                        "{} references platform '{}' which is not a conda subdir: {e}",
                        feature.name.user_facing(),
                        name,
                    )))
                })
            })
            .collect::<Result<_, _>>()?,
        None => originals.iter().map(PixiPlatform::subdir).collect(),
    };

    let candidates = sysreqs.to_declared_virtual_packages();
    let mut synthesised_names: IndexSet<PixiPlatformName> = IndexSet::new();
    for subdir in subdirs {
        let declared = virtual_packages_for_subdir(&candidates, subdir);
        let name_str = synthesize_name_string(subdir, &declared);
        // A sysreq that matches the subdir defaults collapses the name to the
        // bare subdir. Such a platform would be indistinguishable from the
        // bare subdir platform for solving and for lock-file identity
        // matching, so register the bare platform instead of minting a
        // distinctly named twin the lock-file rename passes cannot tell apart
        // from it.
        if name_str == subdir.as_str() {
            let platform = PixiPlatform::from_subdir(subdir);
            let name = platform.name().clone();
            target.insert(platform);
            synthesised_names.insert(name);
            continue;
        }
        let name = PixiPlatformName::try_from(name_str.as_str()).map_err(|e| {
            TomlError::from(GenericError::new(format!(
                "synthesised platform name '{name_str}' is not a valid pixi platform name: {e}",
            )))
        })?;
        target.insert(
            PixiPlatform::new_with_defaults(name.clone(), subdir, declared).map_err(|e| {
                TomlError::from(GenericError::new(format!(
                    "synthesised platform '{name}' is invalid: {e}",
                )))
            })?,
        );
        synthesised_names.insert(name);
    }

    // Point every feature, the default included, at its synthesised platforms
    // so environments can read the virtual packages back off them when composing.
    feature.platforms = Some(synthesised_names);
    Ok(())
}

/// Append any original platform whose subdir isn't already represented in
/// `target`. Subdir coverage is snapshotted before the walk -- entries
/// appended during the walk do not affect later iterations.
fn append_uncovered_subdirs(
    originals: &IndexSet<PixiPlatform>,
    target: &mut IndexSet<PixiPlatform>,
) {
    let covered: HashSet<Subdir> = target.iter().map(PixiPlatform::subdir).collect();
    for original in originals {
        if !covered.contains(&original.subdir()) {
            target.insert(original.clone());
        }
    }
}

impl<'de> toml_span::Deserialize<'de> for TomlManifest {
    fn deserialize(value: &mut Value<'de>) -> Result<Self, DeserError> {
        let mut th = TableHelper::new(value)?;
        let mut warnings = Vec::new();

        let workspace = if th.contains("workspace") {
            Some(th.required_s("workspace")?.into())
        } else {
            let project: Option<Spanned<TomlWorkspace>> = th.optional("project");
            if let Some(project) = &project {
                warnings
                    .push(Deprecation::renamed_field("project", "workspace", project.span).into());
            }
            project.map(From::from)
        };
        let package = th.optional("package");

        let target = th
            .optional::<TomlWith<_, PixiSpanned<TomlIndexMap<PixiSpanned<TargetSelector>, Same>>>>(
                "target",
            )
            .map(TomlWith::into_inner);

        let dependencies = th.optional("dependencies");

        let host_dependencies: Option<Spanned<DependencyTable>> = th.optional("host-dependencies");
        if let Some(host_dependencies) = &host_dependencies {
            warnings.push(
                Deprecation::renamed_field(
                    "host-dependencies",
                    "dependencies",
                    host_dependencies.span,
                )
                .into(),
            );
        }
        let host_dependencies = host_dependencies.map(From::from);

        let build_dependencies: Option<Spanned<DependencyTable>> =
            th.optional("build-dependencies");
        if let Some(build_dependencies) = &build_dependencies {
            warnings.push(
                Deprecation::renamed_field(
                    "build-dependencies",
                    "dependencies",
                    build_dependencies.span,
                )
                .into(),
            );
        }
        let build_dependencies = build_dependencies.map(From::from);

        let constraints = th.optional("constraints");
        let pypi_constraints = th
            .optional::<TomlWith<_, PixiSpanned<TomlIndexMap<_, Same>>>>("pypi-constraints")
            .map(TomlWith::into_inner);
        let exclude_newer = th
            .optional::<PixiSpanned<TomlIndexMap<PackageName, TomlFromStr<ExcludeNewer>>>>(
                "exclude-newer",
            )
            .map(|map| PixiSpanned {
                span: map.span,
                value: map
                    .value
                    .into_inner()
                    .into_iter()
                    .map(|(name, cutoff): (PackageName, TomlFromStr<ExcludeNewer>)| {
                        (name, cutoff.into_inner())
                    })
                    .collect::<IndexMap<_, _>>(),
            });

        let pypi_dependencies = th
            .optional::<TomlWith<_, PixiSpanned<TomlIndexMap<_, Same>>>>("pypi-dependencies")
            .map(TomlWith::into_inner);
        let pypi_exclude_newer = th
            .optional::<PixiSpanned<TomlIndexMap<PypiPackageName, TomlFromStr<ExcludeNewer>>>>(
                "pypi-exclude-newer",
            )
            .map(|map| PixiSpanned {
                span: map.span,
                value: map
                    .value
                    .into_inner()
                    .into_iter()
                    .map(
                        |(name, cutoff): (PypiPackageName, TomlFromStr<ExcludeNewer>)| {
                            (name, cutoff.into_inner())
                        },
                    )
                    .collect::<IndexMap<_, _>>(),
            });
        let dev = th
            .optional::<TomlWith<_, PixiSpanned<TomlIndexMap<_, Same>>>>("dev")
            .map(TomlWith::into_inner);
        let activation = th.optional("activation");
        let tasks = th
            .optional::<TomlWith<_, PixiSpanned<TomlHashMap<_, Same>>>>("tasks")
            .map(|with| {
                let inner: PixiSpanned<HashMap<String, TomlTask>> = with.into_inner();
                PixiSpanned {
                    value: inner
                        .value
                        .into_iter()
                        .map(|(key, value)| {
                            let WithWarnings {
                                value: task,
                                warnings: mut task_warnings,
                            } = value;
                            warnings.append(&mut task_warnings);
                            (key.into(), task)
                        })
                        .collect(),
                    span: inner.span,
                }
            });
        let feature = th
            .optional::<TomlWith<_, PixiSpanned<TomlIndexMap<_, Same>>>>("feature")
            .map(TomlWith::into_inner);
        let environments = th
            .optional::<TomlWith<_, PixiSpanned<TomlIndexMap<_, Same>>>>("environments")
            .map(TomlWith::into_inner);
        let pypi_options = th.optional("pypi-options");
        let system_requirements = th.optional("system-requirements");

        // Parse the tool section by ignoring it.
        if let Some(mut tool) = th.table.remove("tool") {
            match tool.take() {
                ValueInner::Table(_) => {}
                other => {
                    return Err(expected("a table", other, tool.span).into());
                }
            }
        }

        // Parse the $schema section by ignoring it.
        if let Some(mut schema) = th.table.remove("$schema") {
            match schema.take() {
                ValueInner::String(_) => {}
                other => {
                    return Err(expected("a string", other, schema.span).into());
                }
            }
        }

        th.finalize(None)?;

        Ok(TomlManifest {
            workspace,
            package,
            system_requirements,
            target,
            dependencies,
            host_dependencies,
            build_dependencies,
            constraints,
            pypi_constraints,
            exclude_newer,
            pypi_dependencies,
            pypi_exclude_newer,
            dev_dependencies: dev,
            activation,
            tasks,
            feature,
            environments,
            pypi_options,
            warnings,
        })
    }
}

/// Defines some of the properties that might be defined in other parts of the
/// manifest but we do require to be set in the workspace section.
///
/// This can be used to inject these properties.
#[derive(Debug, Clone, Default)]
pub struct ExternalWorkspaceProperties {
    pub name: Option<String>,
    pub version: Option<VersionWithSource>,
    pub description: Option<String>,
    pub authors: Option<Vec<String>>,
    pub license: Option<String>,
    pub license_file: Option<PathBuf>,
    pub readme: Option<PathBuf>,
    pub homepage: Option<Url>,
    pub repository: Option<Url>,
    pub documentation: Option<Url>,
    pub features: IndexMap<FeatureName, Feature>,
    /// The prefix of the pixi tables in the manifest, `tool.pixi` for a
    /// `pyproject.toml`, used to name tables in warnings.
    pub table_prefix: Option<&'static str>,
}

#[cfg(test)]
mod test {
    use insta::assert_snapshot;
    use pixi_spec::PixiSpec;
    use pixi_test_utils::format_parse_error;
    use rattler_conda_types::Subdir;

    use super::*;
    use crate::{
        InlineContentHash, PixiPlatform, toml::FromTomlStr,
        utils::test_utils::expect_parse_warnings,
    };

    /// A helper function that generates a snapshot of the error message when
    /// parsing a manifest TOML. The error is returned.
    #[must_use]
    pub(crate) fn expect_parse_failure(pixi_toml: &str) -> String {
        let parse_error = <TomlManifest as FromTomlStr>::from_toml_str(pixi_toml)
            .and_then(|manifest| {
                manifest.into_workspace_manifest(
                    ExternalWorkspaceProperties::default(),
                    PackageDefaults::default(),
                    Path::new(""),
                )
            })
            .expect_err("parsing should fail");

        format_parse_error(pixi_toml, parse_error)
    }

    #[test]
    fn test_workspace_platform_key_deprecation_warning() {
        assert_snapshot!(
            expect_parse_warnings(
                r#"[workspace]
name = "test"
channels = []
platforms = [{ platform = "linux-64", cuda = "12" }]
"#,
            ),
            @r#"
         ⚠ the `platform` field is deprecated; use `subdir` instead
          ╭─[pixi.toml:4:16]
        3 │ channels = []
        4 │ platforms = [{ platform = "linux-64", cuda = "12" }]
          ·                ────┬───
          ·                    ╰── replace this with 'subdir'
          ╰────
        "#
        );
    }

    #[test]
    fn test_pin_in_workspace_dependencies_is_rejected() {
        // Pins only make sense while building a package; the workspace
        // dependency tables reject them at parse time.
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [dependencies]
        boltons = { pin-compatible = true }
        "#,
        ), @"
         × `pin-compatible` is not allowed in `[dependencies]`
          ╭─[pixi.toml:8:19]
        7 │         [dependencies]
        8 │         boltons = { pin-compatible = true }
          ·                   ────────────┬────────────
          ·                               ╰── pin-compatible used here
        9 │
          ╰────
         help: Pins are only supported in package dependency tables
        ");
    }

    #[test]
    fn test_package_without_build_section() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [package]

        [package.build]
        backend = { name = "foobar", version = "*" }
        "#,
        ));
    }

    #[test]
    fn test_system_requirements_migration_replaces_originals_with_synthetics() {
        let workspace_manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
            [workspace]
            name = "test"
            channels = []
            platforms = ["linux-64", "osx-64", "win-64"]

            [system-requirements]
            linux = "5.10"
            libc = "2.28"
            cuda = "12.0"
            "#,
            Path::new(""),
        )
        .unwrap();

        let names: Vec<&str> = workspace_manifest
            .workspace
            .platforms
            .iter()
            .map(|p| p.name().as_str())
            .collect();
        assert_eq!(names.len(), 3, "got {names:?}");
        // linux/libc are linux-only and __cuda is filtered off osx, so the
        // osx-64 entry stays bare while linux-64 / win-64 get cuda-bearing names.
        for synthetic in ["linux-64", "win-64"] {
            assert!(
                names
                    .iter()
                    .any(|n| n.starts_with(synthetic) && n.contains("cuda-12-0")),
                "expected a cuda-bearing synthetic for {synthetic}, got {names:?}",
            );
            assert!(
                !names.contains(&synthetic),
                "bare {synthetic} should be gone after migration, got {names:?}",
            );
        }
        assert!(
            names.contains(&"osx-64"),
            "osx-64 must stay bare since no sysreqs apply there, got {names:?}",
        );
        // The default feature carries the workspace `[system-requirements]`, so
        // it now points at the synthesised platforms rather than `None`.
        let default = workspace_manifest
            .features
            .get(&FeatureName::Default)
            .unwrap();
        let mut default_platforms: Vec<&str> = default
            .platforms
            .as_ref()
            .expect("default feature carries the migrated platforms")
            .iter()
            .map(|name| name.as_str())
            .collect();
        let mut sorted_names = names.clone();
        default_platforms.sort_unstable();
        sorted_names.sort_unstable();
        assert_eq!(default_platforms, sorted_names);
    }

    /// A legacy sysreq that exactly matches the subdir defaults (glibc on
    /// linux-64) collapses the synthesised name to the bare subdir. The
    /// migration must register the bare subdir platform itself rather than
    /// failing with `IsSubdirPlatform` or minting a twin whose identity the
    /// lock-file rename passes cannot distinguish from the bare platform.
    #[test]
    fn test_system_requirements_migration_default_matching_sysreq_uses_bare_subdir() {
        let glibc = rattler_virtual_packages::defaults::default_glibc_version(Subdir::Linux64);
        let workspace_manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            format!(
                r#"
            [workspace]
            name = "test"
            channels = []
            platforms = ["linux-64"]

            [system-requirements]
            libc = "{glibc}"
            "#
            ),
            Path::new(""),
        )
        .unwrap();

        let names: Vec<&str> = workspace_manifest
            .workspace
            .platforms
            .iter()
            .map(|p| p.name().as_str())
            .collect();
        assert_eq!(names, vec!["linux-64"], "got {names:?}");
        // The default feature points at the bare platform.
        let default = workspace_manifest
            .features
            .get(&FeatureName::Default)
            .unwrap();
        let default_platforms: Vec<&str> = default
            .platforms
            .as_ref()
            .expect("default feature carries the migrated platforms")
            .iter()
            .map(|name| name.as_str())
            .collect();
        assert_eq!(default_platforms, vec!["linux-64"]);
    }

    /// The default collapse is not specific to glibc: a linux or macos sysreq
    /// that restates the subdir default migrates to the bare subdir platform
    /// the same way.
    #[test]
    fn test_system_requirements_migration_linux_and_macos_defaults_use_bare_subdir() {
        let linux = rattler_virtual_packages::defaults::default_linux_version();
        let macos = rattler_virtual_packages::defaults::default_mac_os_version(Subdir::OsxArm64)
            .expect("osx-arm64 has a default macos version");
        for (subdir, requirement) in [
            ("linux-64", format!("linux = \"{linux}\"")),
            ("osx-arm64", format!("macos = \"{macos}\"")),
        ] {
            let workspace_manifest = WorkspaceManifest::from_toml_str_with_base_dir(
                format!(
                    r#"
                [workspace]
                name = "test"
                channels = []
                platforms = ["{subdir}"]

                [system-requirements]
                {requirement}
                "#
                ),
                Path::new(""),
            )
            .unwrap();

            let names: Vec<&str> = workspace_manifest
                .workspace
                .platforms
                .iter()
                .map(|p| p.name().as_str())
                .collect();
            assert_eq!(names, vec![subdir], "got {names:?}");
        }
    }

    #[test]
    fn test_system_requirements_migration_named_feature_rewrites_platforms() {
        let workspace_manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
            [workspace]
            name = "test"
            channels = []
            platforms = ["linux-64", "osx-64"]

            [feature.cuda]
            platforms = ["linux-64"]
            system-requirements = { cuda = "12.0" }

            [environments]
            cuda = ["cuda"]
            "#,
            Path::new(""),
        )
        .unwrap();

        let names: HashSet<&str> = workspace_manifest
            .workspace
            .platforms
            .iter()
            .map(|p| p.name().as_str())
            .collect();
        // `linux-64-cuda-12-0` from feature.cuda, the bare `osx-64` appended
        // because no feature covers its subdir, and a bare `linux-64` the
        // cuda-free default environment composes for that subdir.
        assert_eq!(
            names,
            HashSet::from(["linux-64-cuda-12-0", "osx-64", "linux-64"]),
        );

        let cuda = workspace_manifest
            .features
            .get(&FeatureName::from("cuda"))
            .unwrap();
        assert_eq!(
            cuda.platforms
                .as_ref()
                .unwrap()
                .iter()
                .next()
                .unwrap()
                .as_str(),
            "linux-64-cuda-12-0",
        );
    }

    #[test]
    fn test_system_requirements_migration_rejects_inline_table_workspace_platform() {
        let result = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
            [workspace]
            name = "test"
            channels = []
            platforms = [
              "linux-64",
              { name = "gpu", subdir = "linux-64", cuda = "12.0" },
            ]

            [system-requirements]
            cuda = "11.0"
            "#,
            Path::new(""),
        );
        let err = result.expect_err("inline-table platform entry + sysreqs must error");
        assert!(
            err.error
                .to_string()
                .contains("per-platform virtual packages"),
            "unexpected error: {err:?}",
        );
    }

    #[test]
    fn test_system_requirements_migration_rejects_inline_table_workspace_platform_same_name() {
        // Regression: inline-table `name == platform` entries used to be silently
        // demoted to bare subdirs and lose their VPs to [system-requirements].
        let result = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
            [workspace]
            name = "test"
            channels = []
            platforms = [{ name = "osx-arm64", subdir = "osx-arm64", macos = "14" }]

            [system-requirements]
            macos = "13.3"
            "#,
            Path::new(""),
        );
        let err = result.expect_err("inline-table platform entry + sysreqs must error");
        let msg = err.error.to_string();
        assert!(
            msg.contains(
                "cannot assign custom virtual packages to a platform named after a subdir"
            ),
            "unexpected error: {err:?}",
        );
    }

    #[test]
    fn test_system_requirements_migration_no_sysreqs_passes_through() {
        let workspace_manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
            [workspace]
            name = "test"
            channels = []
            platforms = ["linux-64", "osx-64"]

            [feature.dev]
            platforms = ["linux-64"]
            "#,
            Path::new(""),
        )
        .unwrap();

        let names: Vec<&str> = workspace_manifest
            .workspace
            .platforms
            .iter()
            .map(|p| p.name().as_str())
            .collect();
        // No sysreqs anywhere: workspace.platforms ends up matching originals.
        assert_eq!(names, vec!["linux-64", "osx-64"]);

        let dev = workspace_manifest
            .features
            .get(&FeatureName::from("dev"))
            .unwrap();
        assert_eq!(
            dev.platforms
                .as_ref()
                .unwrap()
                .iter()
                .next()
                .unwrap()
                .as_str(),
            "linux-64",
        );
    }

    #[test]
    fn test_workspace_name_from_package() {
        let workspace_manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        channels = []
        platforms = []
        preview = ["pixi-build"]

        [package]
        name = "foo"
        version = "0.1.0"

        [package.build]
        backend = { name = "foobar", version = "*" }
        "#,
            Path::new(""),
        )
        .unwrap();

        assert_eq!(workspace_manifest.workspace.name.as_deref(), Some("foo"));
    }

    #[test]
    fn test_run_dependencies_in_feature() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [feature.foobar.run-dependencies]
        "#,
        ));
    }

    #[test]
    fn test_extra_index_with_conflicting_cutoffs() {
        // Between features of an environment.
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [pypi-options]
        extra-index-urls = ["https://internal/simple"]

        [feature.f.pypi-options]
        extra-index-urls = [{ url = "https://internal/simple", exclude-newer = "0d" }]

        [environments]
        f = ["f"]
        "#,
        ));

        // Between the workspace and the default environment.
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []
        pypi-options = { extra-index-urls = ["https://internal/simple"] }

        [pypi-options]
        extra-index-urls = [{ url = "https://internal/simple", exclude-newer = "0d" }]
        "#,
        ));
    }

    #[test]
    fn test_invalid_pypi_constraints() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [pypi-constraints]
        my-package = { path = "../my-package" }
        "#,
        ), @r#"
         × `[pypi-constraints]` only supports version requirements, but the constraint for 'my-package' specifies a path source
          ╭─[pixi.toml:6:9]
        5 │
        6 │ ╭─▶         [pypi-constraints]
        7 │ ├─▶         my-package = { path = "../my-package" }
          · ╰──── pypi constraint specified here
        8 │
          ╰────
         help: constraints only restrict the allowed versions, use `[pypi-dependencies]` to choose where a package comes from
        "#);

        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [feature.gpu.pypi-constraints]
        torch = { version = "<3", index = "https://download.pytorch.org/whl/cu128" }
        "#,
        ), @r#"
         × `[pypi-constraints]` only supports version requirements, but the constraint for 'torch' specifies an index
          ╭─[pixi.toml:6:9]
        5 │
        6 │ ╭─▶         [feature.gpu.pypi-constraints]
        7 │ ├─▶         torch = { version = "<3", index = "https://download.pytorch.org/whl/cu128" }
          · ╰──── pypi constraint specified here
        8 │
          ╰────
         help: constraints only restrict the allowed versions, use `[pypi-dependencies]` to choose where a package comes from
        "#);

        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [target.linux-64.pypi-constraints]
        requests = { version = "<3", extras = ["socks"] }
        "#,
        ), @r#"
         × `[pypi-constraints]` only supports version requirements, but the constraint for 'requests' specifies extras
          ╭─[pixi.toml:6:9]
        5 │
        6 │ ╭─▶         [target.linux-64.pypi-constraints]
        7 │ ├─▶         requests = { version = "<3", extras = ["socks"] }
          · ╰──── pypi constraint specified here
        8 │
          ╰────
         help: constraints only restrict the allowed versions, use `[pypi-dependencies]` to choose where a package comes from
        "#);
    }

    #[test]
    fn test_source_spec_in_constraints() {
        // Path source specs are not allowed in [constraints]
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [constraints]
        my-package = { path = "../my-package" }
        "#,
        ));

        // Git source specs are not allowed in [constraints] either
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [feature.gpu.constraints]
        my-lib = { git = "https://github.com/example/my-lib" }
        "#,
        ));
    }

    #[test]
    fn test_host_dependencies_in_feature_with_pixi_build() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []
        preview = ["pixi-build"]

        [package]

        [package.build]
        backend = { name = "foobar", version = "*" }

        [feature.foobar.host-dependencies]
        "#,
        ));
    }

    #[test]
    fn test_build_dependencies_in_feature_with_pixi_build() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []
        preview = ["pixi-build"]

        [package]

        [package.build]
        backend = { name = "foobar", version = "*" }

        [feature.foobar.build-dependencies]
        "#,
        ));
    }

    #[test]
    fn test_invalid_non_package_sections() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []
        preview = ["pixi-build"]

        [build-dependencies]

        [host-dependencies]

        [target.win.host-dependencies]
        "#,
        ));
    }

    #[test]
    fn test_tool_must_be_table() {
        assert_snapshot!(expect_parse_failure(
            r#"
        tool = false

        [workspace]
        channels = []
        platforms = []
        "#,
        ));
    }

    #[test]
    fn test_schema_must_be_string() {
        assert_snapshot!(expect_parse_failure(
            r#"
        schema = false

        [workspace]
        channels = []
        platforms = []
        "#,
        ));
    }

    #[test]
    fn test_task_depends_on_unknown_environment() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [tasks]
        foo = "bar"
        baz = [{ task = "foo", environment = "oops" }]
        "#,
        ), @"
          × task 'baz' depends on task 'foo' in environment 'oops', which is not defined
          help: defined environments: default
        ");
    }

    #[test]
    fn test_alias_invalid_environment_name() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [tasks]
        foo = "bar"
        baz = [{ task = "foo", environment = "doesnt_exist" }]
        "#,
        ), @r#"
          × Failed to parse environment name 'doesnt_exist', please use only lowercase letters, numbers and dashes
           ╭─[pixi.toml:8:47]
         7 │         foo = "bar"
         8 │         baz = [{ task = "foo", environment = "doesnt_exist" }]
           ·                                               ────────────
         9 │
           ╰────
        "#);
    }

    // spellchecker:off
    #[test]
    fn test_alias_unknown_dependency_key() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [tasks]
        foo = "bar"
        baz = [{ task = "foo", enviroment = "default" }]
        "#,
        ), @r#"
          × Unexpected keys, expected only 'task', 'args', 'environment'
           ╭─[pixi.toml:8:32]
         7 │         foo = "bar"
         8 │         baz = [{ task = "foo", enviroment = "default" }]
           ·                                ─────┬────
           ·                                     ╰── 'enviroment' was not expected here
         9 │
           ╰────
          help: Did you mean 'environment'?
        "#);
    }

    #[test]
    fn test_deprecated_depends_on_unknown_dependency_key() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [tasks]
        foo = "bar"
        baz = { cmd = "qux", depends_on = [{ task = "foo", enviroment = "default" }] }
        "#,
        ), @r#"
          × Unexpected keys, expected only 'task', 'args', 'environment'
           ╭─[pixi.toml:8:60]
         7 │         foo = "bar"
         8 │         baz = { cmd = "qux", depends_on = [{ task = "foo", enviroment = "default" }] }
           ·                                                            ─────┬────
           ·                                                                 ╰── 'enviroment' was not expected here
         9 │
           ╰────
          help: Did you mean 'environment'?
        "#);
    }
    // spellchecker:on

    #[test]
    fn test_inline_environment_task_unknown_environment() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [tasks]
        foo = "bar"

        [environments.dev.tasks]
        baz = [{ task = "foo", environment = "oops" }]
        "#,
        ), @"
          × task 'baz' in environment 'dev' depends on task 'foo' in environment 'oops', which is not defined
          help: defined environments: default, dev
        ");
    }

    #[test]
    fn test_task_unknown_default_environment() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = []

        [feature.test.dependencies]

        [environments]
        test = ["test"]

        [feature.test.tasks]
        foo = { cmd = "bar", default-environment = "tset" }
        "#,
        ), @"
          × task 'foo' in feature 'test' has default-environment 'tset', which is not defined
          help: defined environments: default, test
        ");
    }

    #[test]
    fn test_target_task_depends_on_unknown_environment() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        channels = []
        platforms = ["linux-64"]

        [tasks]
        foo = "bar"

        [target.linux-64.tasks]
        baz = { cmd = "qux", depends-on = [{ task = "foo", environment = "oops" }] }
        "#,
        ), @"
          × task 'baz' for target 'linux-64' depends on task 'foo' in environment 'oops', which is not defined
          help: defined environments: default
        ");
    }

    #[test]
    fn test_task_known_environments() {
        let manifest = <TomlManifest as FromTomlStr>::from_toml_str(
            r#"
        [workspace]
        channels = []
        platforms = []

        [feature.test.dependencies]

        [environments]
        test = ["test"]

        [tasks]
        foo = { cmd = "bar", default-environment = "test" }
        baz = [{ task = "foo", environment = "test" }, { task = "foo", environment = "default" }]
        "#,
        )
        .expect("parse toml");
        manifest
            .into_workspace_manifest(
                ExternalWorkspaceProperties::default(),
                PackageDefaults::default(),
                Path::new(""),
            )
            .expect("known environments are accepted");
    }

    /// Parses a workspace manifest and returns both the workspace and (required)
    /// package manifests, so package-side inheritance can be inspected.
    fn parse_workspace_and_package(source: &str) -> (WorkspaceManifest, PackageManifest) {
        let manifest = <TomlManifest as FromTomlStr>::from_toml_str(source).expect("parse toml");
        let (ws, pkg, _) = manifest
            .into_workspace_manifest(
                ExternalWorkspaceProperties::default(),
                PackageDefaults::default(),
                Path::new(""),
            )
            .expect("convert to workspace manifest");
        (ws, pkg.expect("package manifest"))
    }

    #[test]
    fn test_workspace_dependencies_pool_populates_workspace() {
        let (ws, _pkg) = parse_workspace_and_package(
            r#"
            [workspace]
            name = "monorepo"
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            numpy = "1.*"

            [package]
            name = "lib"
            version = "0.1.0"

            [package.build]
            backend = { name = "foobar", version = "*" }
            "#,
        );
        let numpy = ws
            .workspace
            .dependencies
            .get(&rattler_conda_types::PackageName::new_unchecked("numpy"))
            .expect("numpy in workspace pool");
        assert_eq!(numpy.version.as_ref().unwrap().to_string(), "1.*");
    }

    #[test]
    fn test_inline_package_definition_in_dependencies() {
        // An inline package definition on a source dependency is captured on the
        // target while the source spec stays in the regular dependency map.
        let manifest = <TomlManifest as FromTomlStr>::from_toml_str(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [dependencies]
            rust-package = { git = "https://github.com/user/repo.git", package.build = { backend = { name = "pixi-build-rust", version = "*" } } }
            "#,
        )
        .expect("parse toml");
        let (ws, _pkg, _warnings) = manifest
            .into_workspace_manifest(
                ExternalWorkspaceProperties::default(),
                PackageDefaults::default(),
                Path::new(""),
            )
            .expect("convert to workspace manifest");

        let default_target = ws.default_feature().targets.default();
        let name = rattler_conda_types::PackageName::new_unchecked("rust-package");

        // The source spec is retained as a normal dependency.
        let spec = default_target
            .run_dependencies()
            .and_then(|deps| deps.get(&name))
            .expect("source spec retained");
        assert!(spec.iter().all(|s| s.is_source()));

        // The inline package definition is captured on the target.
        let inline = default_target
            .inline_packages
            .get(&name)
            .expect("inline package stored")
            .manifest
            .clone();
        assert_eq!(inline.build.backend.name.as_normalized(), "pixi-build-rust");
        // The build source is taken from the dependency spec, not the inline body.
        assert!(inline.build.source.is_none());
    }

    #[test]
    fn test_inline_package_name_defaults_to_dependency_key() {
        // An inline package that omits `package.name` takes the dependency key
        // as its name. This is the name pixi resolves the source by, so the
        // built package must carry it; without this the backend has no name to
        // put on the recipe (see #6633).
        let manifest = <TomlManifest as FromTomlStr>::from_toml_str(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [dependencies]
            typst = { git = "https://github.com/typst/typst.git", package.build.backend.name = "pixi-build-rust" }
            "#,
        )
        .expect("parse toml");
        let (ws, _pkg, _warnings) = manifest
            .into_workspace_manifest(
                ExternalWorkspaceProperties::default(),
                PackageDefaults::default(),
                Path::new(""),
            )
            .expect("convert to workspace manifest");

        let name = rattler_conda_types::PackageName::new_unchecked("typst");
        let inline = ws
            .default_feature()
            .targets
            .default()
            .inline_packages
            .get(&name)
            .expect("inline package stored")
            .manifest
            .clone();
        assert_eq!(inline.package.name.as_deref(), Some("typst"));
    }

    /// Parse a manifest and return the content hash of the named inline package.
    fn inline_content_hash(manifest: &str, package: &str) -> InlineContentHash {
        let manifest = <TomlManifest as FromTomlStr>::from_toml_str(manifest).expect("parse toml");
        let (ws, _pkg, _warnings) = manifest
            .into_workspace_manifest(
                ExternalWorkspaceProperties::default(),
                PackageDefaults::default(),
                Path::new(""),
            )
            .expect("convert to workspace manifest");
        let name = rattler_conda_types::PackageName::new_unchecked(package);
        ws.default_feature()
            .targets
            .default()
            .inline_packages
            .get(&name)
            .expect("inline package stored")
            .content_hash_for_channels(&ws.workspace.channels, &ws.workspace.multichannels)
    }

    // A workspace declaring a single inline package `pkg`. The helpers below
    // perturb one aspect at a time to pin down what the content hash reacts to.
    const INLINE_HASH_MANIFEST: &str = r#"
        [workspace]
        channels = []
        platforms = ['linux-64']
        preview = ["pixi-build"]

        [dependencies]
        pkg = { git = "https://github.com/user/repo.git", package = { build = { backend = { name = "pixi-build-rust", version = "*" } } } }
        "#;

    #[test]
    fn test_inline_content_hash_tracks_only_used_multichannels() {
        let grouped = INLINE_HASH_MANIFEST.replace("channels = []", "channels = ['tools']");
        let hash = |group, members| {
            inline_content_hash(
                &format!("{grouped}\n[workspace.multichannels]\n{group} = {members}"),
                "pkg",
            )
        };
        assert_eq!(
            hash("unused", "['a']"),
            inline_content_hash(&grouped, "pkg")
        );
        assert_ne!(hash("tools", "['a']"), hash("tools", "['b']"));
        assert_ne!(
            hash("tools", "['a', 'b']"),
            inline_content_hash(&grouped.replace("['tools']", "['a', 'b']"), "pkg")
        );
    }

    #[test]
    fn test_inline_content_hash_is_deterministic() {
        // Parsing the same definition twice yields the same hash; nothing
        // run-dependent leaks into it.
        assert_eq!(
            inline_content_hash(INLINE_HASH_MANIFEST, "pkg"),
            inline_content_hash(INLINE_HASH_MANIFEST, "pkg"),
        );
    }

    #[test]
    fn test_inline_content_hash_ignores_formatting() {
        // The hash is taken over the assembled manifest, not the source text.
        // Dotted keys and a different field order parse to the same manifest, so
        // they must hash equally.
        let reformatted = r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [dependencies]
            pkg = { git = "https://github.com/user/repo.git", package.build.backend = { version = "*", name = "pixi-build-rust" } }
            "#;
        assert_eq!(
            inline_content_hash(INLINE_HASH_MANIFEST, "pkg"),
            inline_content_hash(reformatted, "pkg"),
        );
    }

    #[test]
    fn test_inline_content_hash_changes_with_build_config() {
        // `build.config` is backend configuration that is not otherwise
        // represented in the build cache key, so editing it must change the
        // content hash. This is the property that makes hashing the whole
        // manifest (rather than just the dependencies) necessary.
        let with_config = r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [dependencies]
            pkg = { git = "https://github.com/user/repo.git", package = { build = { backend = { name = "pixi-build-rust", version = "*" }, config = { extra = "value" } } } }
            "#;
        assert_ne!(
            inline_content_hash(INLINE_HASH_MANIFEST, "pkg"),
            inline_content_hash(with_config, "pkg"),
        );
    }

    #[test]
    fn test_inline_content_hash_folds_in_dependency_name() {
        // Two identical inline tables declared under different dependency names
        // get distinct hashes, so they never collide in the cache.
        let other_name = r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [dependencies]
            other = { git = "https://github.com/user/repo.git", package = { build = { backend = { name = "pixi-build-rust", version = "*" } } } }
            "#;
        assert_ne!(
            inline_content_hash(INLINE_HASH_MANIFEST, "pkg"),
            inline_content_hash(other_name, "other"),
        );
    }

    /// Parse a `pyproject.toml` whose `[tool.pixi]` table declares an inline
    /// package and return that package's content hash.
    fn inline_content_hash_pyproject(manifest: &str, package: &str) -> InlineContentHash {
        let manifest =
            crate::pyproject::PyProjectManifest::from_toml_str(manifest).expect("parse pyproject");
        let (ws, _pkg, _warnings) = manifest
            .into_workspace_manifest(Path::new(""))
            .expect("convert pyproject to workspace manifest");
        let name = rattler_conda_types::PackageName::new_unchecked(package);
        ws.default_feature()
            .targets
            .default()
            .inline_packages
            .get(&name)
            .expect("inline package stored")
            .content_hash
    }

    #[test]
    fn test_inline_content_hash_is_consumer_format_independent() {
        // The same inline definition declared in a `pixi.toml` `[dependencies]`
        // entry and in a `pyproject.toml` `[tool.pixi.dependencies]` entry must
        // assemble to the same package manifest. The content hash folds in the
        // dependency name and package manifest but not the consuming workspace,
        // so the two formats must hash equally; otherwise the build cache key
        // would depend on which manifest format the consumer happened to use.
        let pixi_toml = r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [dependencies]
            pkg = { path = "pkg", package = { build = { backend = { name = "pixi-build-python", version = "*" } }, run-dependencies = { rich = ">=13.9.4,<14" } } }
            "#;
        let pyproject = r#"
            [project]
            name = "consumer"
            version = "0.1.0"
            requires-python = ">=3.11"

            [tool.pixi.workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [tool.pixi.dependencies]
            pkg = { path = "pkg", package = { build = { backend = { name = "pixi-build-python", version = "*" } }, run-dependencies = { rich = ">=13.9.4,<14" } } }
            "#;
        assert_eq!(
            inline_content_hash(pixi_toml, "pkg"),
            inline_content_hash_pyproject(pyproject, "pkg"),
        );
    }

    #[test]
    fn test_package_inherits_workspace_dependency() {
        // The host-dependencies entry uses { workspace = true } and the
        // workspace pool defines numpy. After parsing, the package's default
        // target must carry the inherited version spec.
        let (_ws, pkg) = parse_workspace_and_package(
            r#"
            [workspace]
            name = "monorepo"
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            numpy = "1.*"

            [package]
            name = "lib"
            version = "0.1.0"

            [package.build]
            backend = { name = "foobar", version = "*" }

            [package.host-dependencies]
            numpy = { workspace = true }
            "#,
        );
        let host_deps = pkg
            .dependencies
            .dependencies
            .get(&crate::SpecType::Host)
            .expect("host bucket");
        let numpy = host_deps
            .get(&rattler_conda_types::PackageName::new_unchecked("numpy"))
            .expect("numpy in host deps");
        let spec = numpy.iter().next().unwrap().as_spec().unwrap();
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "1.*");
    }

    #[test]
    fn test_inherited_backend_pulls_version_from_workspace() {
        // The build backend uses workspace inheritance; the version must come
        // from `[workspace.dependencies]`.
        let (_ws, pkg) = parse_workspace_and_package(
            r#"
            [workspace]
            name = "monorepo"
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            pixi-build-python = "==1.2.3"

            [package]
            name = "lib"
            version = "0.1.0"

            [package.build]
            backend = { name = "pixi-build-python", workspace = true }
            "#,
        );
        let spec = &pkg.build.backend.spec;
        // The resolved backend spec must carry the workspace-declared version.
        match spec {
            pixi_spec::PixiSpec::DetailedVersion(detailed) => {
                assert_eq!(detailed.version.as_ref().unwrap().to_string(), "==1.2.3")
            }
            other => panic!("unexpected backend spec: {other:?}"),
        }
    }

    /// Parses a workspace-only manifest rooted at `root` and returns the
    /// workspace manifest, so inline package definitions can be inspected.
    fn parse_workspace_at(source: &str, root: &Path) -> WorkspaceManifest {
        let manifest = <TomlManifest as FromTomlStr>::from_toml_str(source).expect("parse toml");
        let (ws, _pkg, _warnings) = manifest
            .into_workspace_manifest(
                ExternalWorkspaceProperties::default(),
                PackageDefaults::default(),
                root,
            )
            .expect("convert to workspace manifest");
        ws
    }

    /// Returns the host-dependency spec `dependency` of the inline package
    /// `package` declared in `feature` for `platform`.
    fn inline_host_dependency(
        ws: &WorkspaceManifest,
        feature: &FeatureName,
        platform: Subdir,
        package: &str,
        dependency: &str,
    ) -> PixiSpec {
        let platform = PixiPlatform::from_subdir(platform);
        let feature = ws.feature(feature).expect("feature exists");
        let inline = feature
            .inline_packages(Some(&platform))
            .get(&rattler_conda_types::PackageName::new_unchecked(package))
            .expect("inline package stored")
            .manifest
            .clone();
        let host_deps = inline
            .dependencies
            .dependencies
            .get(&crate::SpecType::Host)
            .expect("host bucket");
        host_deps
            .get(&rattler_conda_types::PackageName::new_unchecked(dependency))
            .expect("dependency in host deps")
            .iter()
            .next()
            .unwrap()
            .as_spec()
            .expect("expected a regular spec")
            .clone()
    }

    #[test]
    fn test_inline_package_pin_subpackage_wrong_name_is_rejected() {
        // The pin name rules apply to inline package definitions too: the
        // package name is the dependency key, so a `pin-subpackage` on any
        // other name must be rejected.
        let source = r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [dependencies.numpy]
            git = "https://github.com/numpy/numpy.git"
            package.build.backend = { name = "pixi-build-python", version = "*" }
            package.run-exports.weak = { otherpkg = { pin-subpackage = true } }
            "#;
        let manifest = <TomlManifest as FromTomlStr>::from_toml_str(source).expect("parse toml");
        let error = manifest
            .into_workspace_manifest(
                ExternalWorkspaceProperties::default(),
                PackageDefaults::default(),
                Path::new(""),
            )
            .expect_err("the wrong-name self-pin must be rejected");
        let message = error.to_string();
        assert!(
            message
                .contains("`pin-subpackage` can only reference the package's own name (`numpy`)"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn test_inline_package_inherits_workspace_dependency() {
        // The inline package's host-dependencies use { workspace = true } and
        // the workspace pool defines python. The inherited spec must land in
        // the inline package manifest.
        let ws = parse_workspace_at(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            python = "3.15.*"

            [dependencies.numpy]
            git = "https://github.com/numpy/numpy.git"
            package.build.backend = { name = "pixi-build-python", version = "*" }
            package.host-dependencies = { python.workspace = true }
            "#,
            Path::new(""),
        );
        let spec = inline_host_dependency(
            &ws,
            &FeatureName::default(),
            Subdir::Linux64,
            "numpy",
            "python",
        );
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "3.15.*");
    }

    #[test]
    fn test_inline_package_backend_inherits_workspace_dependency() {
        // The inline package's build backend uses workspace inheritance; the
        // version must come from `[workspace.dependencies]`.
        let ws = parse_workspace_at(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            pixi-build-python = "==1.2.3"

            [dependencies.numpy]
            git = "https://github.com/numpy/numpy.git"
            package.build.backend = { name = "pixi-build-python", workspace = true }
            "#,
            Path::new(""),
        );
        let inline = ws
            .default_feature()
            .targets
            .default()
            .inline_packages
            .get(&rattler_conda_types::PackageName::new_unchecked("numpy"))
            .expect("inline package stored")
            .manifest
            .clone();
        match &inline.build.backend.spec {
            pixi_spec::PixiSpec::DetailedVersion(detailed) => {
                assert_eq!(detailed.version.as_ref().unwrap().to_string(), "==1.2.3")
            }
            other => panic!("unexpected backend spec: {other:?}"),
        }
    }

    #[test]
    fn test_inline_package_in_feature_inherits_workspace_dependency() {
        // Inline packages declared on a feature's dependencies resolve
        // workspace inheritance against the same pool as the default feature.
        let ws = parse_workspace_at(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            python = "3.15.*"

            [feature.dev.dependencies.numpy]
            git = "https://github.com/numpy/numpy.git"
            package.build.backend = { name = "pixi-build-python", version = "*" }
            package.host-dependencies = { python.workspace = true }

            [environments]
            dev = ["dev"]
            "#,
            Path::new(""),
        );
        let spec = inline_host_dependency(
            &ws,
            &FeatureName::from("dev"),
            Subdir::Linux64,
            "numpy",
            "python",
        );
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "3.15.*");
    }

    #[test]
    fn test_inline_package_in_platform_target_inherits_workspace_dependency() {
        // Inline packages declared under `[target.PLATFORM.dependencies]`
        // resolve workspace inheritance as well.
        let ws = parse_workspace_at(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            python = "3.15.*"

            [target.linux-64.dependencies.numpy]
            git = "https://github.com/numpy/numpy.git"
            package.build.backend = { name = "pixi-build-python", version = "*" }
            package.host-dependencies = { python.workspace = true }
            "#,
            Path::new(""),
        );
        let spec = inline_host_dependency(
            &ws,
            &FeatureName::default(),
            Subdir::Linux64,
            "numpy",
            "python",
        );
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "3.15.*");
    }

    #[test]
    fn test_inline_package_inherited_path_dependency_is_absolutized() {
        // At build time an inline package manifest is anchored at the source
        // checkout, where a workspace-root-relative path would point at the
        // wrong location. Inherited path specs must therefore be absolute.
        // The `..` component checks that the joined path is also normalized.
        let ws = parse_workspace_at(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            mylib = { path = "vendored/../libs/mylib" }

            [dependencies.numpy]
            git = "https://github.com/numpy/numpy.git"
            package.build.backend = { name = "pixi-build-python", version = "*" }
            package.host-dependencies = { mylib.workspace = true }
            "#,
            Path::new("/ws"),
        );
        let spec = inline_host_dependency(
            &ws,
            &FeatureName::default(),
            Subdir::Linux64,
            "numpy",
            "mylib",
        );
        match &spec {
            pixi_spec::PixiSpec::PathSource(path_spec) => {
                assert_eq!(path_spec.path.to_string(), "/ws/libs/mylib");
            }
            other => panic!("unexpected spec: {other:?}"),
        }
    }

    #[test]
    fn test_inherited_entry_missing_workspace_definition_errors() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "monorepo"
        channels = []
        platforms = ['linux-64']
        preview = ["pixi-build"]

        [package]
        name = "lib"
        version = "0.1.0"

        [package.build]
        backend = { name = "foobar", version = "*" }

        [package.host-dependencies]
        ghost = { workspace = true }
        "#,
        ));
    }

    #[test]
    fn test_inherited_entry_cannot_restate_version() {
        // Restating `version` on a `{ workspace = true }` entry is rejected.
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "monorepo"
        channels = []
        platforms = ['linux-64']
        preview = ["pixi-build"]

        [workspace.dependencies]
        numpy = "1.*"

        [package]
        name = "lib"
        version = "0.1.0"

        [package.build]
        backend = { name = "foobar", version = "*" }

        [package.host-dependencies]
        numpy = { workspace = true, version = "2.0" }
        "#,
        ));
    }

    #[test]
    fn test_workspace_false_on_dependency_errors() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "monorepo"
        channels = []
        platforms = ['linux-64']
        preview = ["pixi-build"]

        [package]
        name = "lib"
        version = "0.1.0"

        [package.build]
        backend = { name = "foobar", version = "*" }

        [package.host-dependencies]
        numpy = { workspace = false }
        "#,
        ));
    }

    /// Parses a workspace-only manifest and returns the workspace manifest.
    fn parse_workspace(source: &str) -> WorkspaceManifest {
        let manifest = <TomlManifest as FromTomlStr>::from_toml_str(source).expect("parse toml");
        let (ws, _pkg, _warnings) = manifest
            .into_workspace_manifest(
                ExternalWorkspaceProperties::default(),
                PackageDefaults::default(),
                Path::new(""),
            )
            .expect("convert to workspace manifest");
        ws
    }

    /// Returns the single run-dependency spec `dependency` of `feature` for
    /// `platform`.
    fn feature_run_dependency(
        ws: &WorkspaceManifest,
        feature: &FeatureName,
        platform: Subdir,
        dependency: &str,
    ) -> pixi_spec::PixiSpec {
        let platform = PixiPlatform::from_subdir(platform);
        ws.feature(feature)
            .expect("feature exists")
            .dependencies(crate::SpecType::Run, Some(&platform))
            .expect("dependencies exist")
            .get(&rattler_conda_types::PackageName::new_unchecked(dependency))
            .expect("dependency exists")
            .iter()
            .next()
            .expect("spec exists")
            .clone()
    }

    #[test]
    fn test_dependencies_inherit_workspace_dependency() {
        // `{ workspace = true }` in `[dependencies]` resolves against the
        // `[workspace.dependencies]` pool without any preview flag.
        let ws = parse_workspace(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']

            [workspace.dependencies]
            numpy = "1.*"

            [dependencies]
            numpy = { workspace = true }
            "#,
        );
        let spec = feature_run_dependency(&ws, &FeatureName::default(), Subdir::Linux64, "numpy");
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "1.*");
    }

    #[test]
    fn test_feature_dependencies_inherit_workspace_dependency() {
        // The dotted-key shorthand works in feature dependency tables too.
        let ws = parse_workspace(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']

            [workspace.dependencies]
            numpy = "1.*"

            [feature.dev.dependencies]
            numpy.workspace = true

            [environments]
            dev = ["dev"]
            "#,
        );
        let spec = feature_run_dependency(&ws, &FeatureName::from("dev"), Subdir::Linux64, "numpy");
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "1.*");
    }

    #[test]
    fn test_target_dependencies_inherit_workspace_dependency() {
        let ws = parse_workspace(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']

            [workspace.dependencies]
            numpy = "1.*"

            [target.linux-64.dependencies]
            numpy = { workspace = true }
            "#,
        );
        let spec = feature_run_dependency(&ws, &FeatureName::default(), Subdir::Linux64, "numpy");
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "1.*");
    }

    #[test]
    fn test_dependencies_inherit_with_override() {
        // Non-version fields layer on top of the inherited workspace entry.
        let ws = parse_workspace(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']

            [workspace.dependencies]
            numpy = "1.*"

            [dependencies]
            numpy = { workspace = true, build = "py311*" }
            "#,
        );
        let spec = feature_run_dependency(&ws, &FeatureName::default(), Subdir::Linux64, "numpy");
        match spec {
            pixi_spec::PixiSpec::DetailedVersion(detailed) => {
                assert_eq!(detailed.version.as_ref().unwrap().to_string(), "1.*");
                assert!(detailed.build.is_some(), "build override applied");
            }
            other => panic!("expected DetailedVersion, got {other:?}"),
        }
    }

    #[test]
    fn test_constraints_inherit_workspace_dependency() {
        let ws = parse_workspace(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']

            [workspace.dependencies]
            numpy = "1.*"

            [constraints]
            numpy = { workspace = true }
            "#,
        );
        let spec = ws
            .default_feature()
            .targets
            .default()
            .constraints
            .as_ref()
            .expect("constraints exist")
            .get(&rattler_conda_types::PackageName::new_unchecked("numpy"))
            .expect("constraint exists")
            .iter()
            .next()
            .expect("spec exists")
            .clone();
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "1.*");
    }

    #[test]
    fn test_legacy_host_dependencies_inherit_workspace_dependency() {
        // The legacy workspace-level [host-dependencies] table (only valid
        // without pixi-build) participates in inheritance as well.
        let ws = parse_workspace(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']

            [workspace.dependencies]
            numpy = "1.*"

            [host-dependencies]
            numpy = { workspace = true }
            "#,
        );
        let spec = ws
            .default_feature()
            .targets
            .default()
            .dependencies
            .get(&crate::SpecType::Host)
            .expect("host bucket")
            .get(&rattler_conda_types::PackageName::new_unchecked("numpy"))
            .expect("dependency exists")
            .iter()
            .next()
            .expect("spec exists")
            .clone();
        assert_eq!(spec.as_version_spec().unwrap().to_string(), "1.*");
    }

    #[test]
    fn test_dependencies_inherited_entry_missing_pool_errors() {
        assert_snapshot!(
            expect_parse_failure(
                r#"
        [workspace]
        channels = []
        platforms = ['linux-64']

        [dependencies]
        ghost = { workspace = true }
        "#,
            ),
            @"
         × the workspace does not define `ghost` in `[workspace.dependencies]`
          ╭─[pixi.toml:7:31]
        6 │         [dependencies]
        7 │         ghost = { workspace = true }
          ·                               ────
        8 │
          ╰────
         help: Add the package to `[workspace.dependencies]` in the workspace `pixi.toml`.
        "
        );
    }

    #[test]
    fn test_dependencies_workspace_false_errors() {
        assert_snapshot!(
            expect_parse_failure(
                r#"
        [workspace]
        channels = []
        platforms = ['linux-64']

        [dependencies]
        numpy = { workspace = false }
        "#,
            ),
            @"
         × `workspace` cannot be false
          ╭─[pixi.toml:7:31]
        6 │         [dependencies]
        7 │         numpy = { workspace = false }
          ·                               ─────
        8 │
          ╰────
         help: Remove the `workspace = false` entry; inheritance from the workspace is opt-in.
        "
        );
    }

    #[test]
    fn test_dependencies_inherited_entry_cannot_restate_version() {
        assert_snapshot!(
            expect_parse_failure(
                r#"
        [workspace]
        channels = []
        platforms = ['linux-64']

        [workspace.dependencies]
        numpy = "1.*"

        [dependencies]
        numpy = { workspace = true, version = "2.*" }
        "#,
            ),
            @r#"
         × `version` is mutually exclusive with `workspace`
           ╭─[pixi.toml:10:37]
         9 │         [dependencies]
        10 │         numpy = { workspace = true, version = "2.*" }
           ·                                     ───────
        11 │
           ╰────
        "#
        );
    }

    #[test]
    fn test_dependencies_inherit_source_with_inline_package() {
        // The pool provides the source location while the consumer attaches an
        // inline package definition to the inherited entry.
        let ws = parse_workspace(
            r#"
            [workspace]
            channels = []
            platforms = ['linux-64']
            preview = ["pixi-build"]

            [workspace.dependencies]
            rust-package = { git = "https://github.com/user/repo.git" }

            [dependencies]
            rust-package = { workspace = true, package.build.backend = { name = "pixi-build-rust", version = "*" } }
            "#,
        );
        let default_target = ws.default_feature().targets.default();
        let name = rattler_conda_types::PackageName::new_unchecked("rust-package");

        let spec = default_target
            .run_dependencies()
            .and_then(|deps| deps.get(&name))
            .expect("source spec retained");
        assert!(spec.iter().all(|s| s.is_source()));

        let inline = default_target
            .inline_packages
            .get(&name)
            .expect("inline package stored")
            .manifest
            .clone();
        assert_eq!(inline.build.backend.name.as_normalized(), "pixi-build-rust");
    }

    #[test]
    fn test_inline_package_on_inherited_binary_spec_errors() {
        // An inline package definition needs a source location; a pool entry
        // that resolves to a binary spec cannot carry one.
        assert_snapshot!(
            expect_parse_failure(
                r#"
        [workspace]
        channels = []
        platforms = ['linux-64']
        preview = ["pixi-build"]

        [workspace.dependencies]
        numpy = "1.*"

        [dependencies]
        numpy = { workspace = true, package.build.backend = { name = "pixi-build-rust", version = "*" } }
        "#,
            ),
            @r#"
         × an inline package definition requires a `git`, `path` or `url` source location
           ╭─[pixi.toml:11:17]
        10 │         [dependencies]
        11 │         numpy = { workspace = true, package.build.backend = { name = "pixi-build-rust", version = "*" } }
           ·                 ─────────────────────────────────────────────────────────────────────────────────────────
        12 │
           ╰────
        "#
        );
    }

    #[test]
    fn test_dependencies_inherited_source_requires_pixi_build() {
        // A source entry in the pool requires the pixi-build preview, so it
        // cannot be smuggled into `[dependencies]` through inheritance.
        assert_snapshot!(
            expect_parse_failure(
                r#"
        [workspace]
        channels = []
        platforms = ['linux-64']

        [workspace.dependencies]
        mylib = { path = "libs/mylib" }

        [dependencies]
        mylib = { workspace = true }
        "#,
            ),
            @r#"
         × conda source dependencies are not allowed without enabling the 'pixi-build' preview flag
           ╭─[pixi.toml:10:17]
         9 │         [dependencies]
        10 │         mylib = { workspace = true }
           ·                 ──────────┬─────────
           ·                           ╰── source dependency specified here
        11 │
           ╰────
         help: Run `pixi workspace preview add pixi-build` to enable the preview flag
        "#
        );
    }

    #[test]
    fn test_target_workspace_dependencies() {
        assert_snapshot!(expect_parse_warnings(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['osx-64']
        preview = ["pixi-build"]

        [package]

        [package.build]
        backend = { name = "foobar", version = "*" }

        [target.osx-64.build-dependencies]
        "#,
        ));
    }

    #[test]
    fn test_mismatching_target_selector() {
        assert_snapshot!(expect_parse_warnings(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['win-64']

        [target.osx-64.dependencies]
        "#,
        ));
    }

    #[test]
    fn test_mismatching_multi_target_selector() {
        assert_snapshot!(expect_parse_warnings(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['win-64']

        [target.osx.dependencies]
        "#,
        ));
    }

    #[test]
    fn test_host_dependencies_deprecation_warning() {
        assert_snapshot!(
            expect_parse_warnings(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['linux-64']

        [host-dependencies]
        foo = "*"
        "#,
            ),
            @r#"
         ⚠ The `host-dependencies` field is deprecated. Use `dependencies` instead.
          ╭─[pixi.toml:7:9]
        6 │
        7 │ ╭─▶         [host-dependencies]
        8 │ ├─▶         foo = "*"
          · ╰──── replace this with 'dependencies'
        9 │
          ╰────
        "#
        );
    }

    #[test]
    fn test_build_dependencies_deprecation_warning() {
        assert_snapshot!(
            expect_parse_warnings(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['linux-64']

        [build-dependencies]
        bar = "*"
        "#,
            ),
            @r#"
         ⚠ The `build-dependencies` field is deprecated. Use `dependencies` instead.
          ╭─[pixi.toml:7:9]
        6 │
        7 │ ╭─▶         [build-dependencies]
        8 │ ├─▶         bar = "*"
          · ╰──── replace this with 'dependencies'
        9 │
          ╰────
        "#
        );
    }

    #[test]
    fn test_system_requirements_deprecation_warning() {
        assert_snapshot!(
            expect_parse_warnings(
                r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['linux-64']

        [system-requirements]
        cuda = "12"
        "#,
            ),
            @r#"
         ⚠ the `[system-requirements]` table is deprecated in favor of virtual packages on `platforms`
          ╭─[pixi.toml:7:9]
        6 │
        7 │ ╭─▶         [system-requirements]
        8 │ ├─▶         cuda = "12"
          · ╰──── declare these on the `platforms` entries instead
        9 │
          ╰────
         help: e.g. platforms = [{ name = "my-linux-64", subdir = "linux-64", cuda = "12" }]
        "#
        );
    }

    /// Each entry carries only the requirements that apply to its own subdir.
    /// `archspec` is not carried over.
    #[test]
    fn test_system_requirements_deprecation_warning_lists_all_requirements() {
        assert_snapshot!(expect_parse_warnings(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['osx-arm64', 'linux-64']

        [system-requirements]
        cuda = "12.9"
        macos = "13.0"
        libc = { family = "glibc", version = "2.28" }
        archspec = "x86_64_v3"
        "#,
        ));
    }

    /// A subdir nothing applies to stays a bare-string entry.
    #[test]
    fn test_system_requirements_deprecation_warning_skips_inapplicable_platforms() {
        assert_snapshot!(expect_parse_warnings(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['win-64', 'osx-64', 'linux-64']

        [system-requirements]
        libc = { family = "glibc", version = "2.28" }
        "#,
        ));
    }

    #[test]
    fn test_feature_system_requirements_deprecation_warning() {
        assert_snapshot!(
            expect_parse_warnings(
                r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['linux-64']

        [feature.cuda.system-requirements]
        cuda = "12"

        [environments]
        cuda = ["cuda"]
        "#,
            ),
            @r#"
         ⚠ the `[system-requirements]` table is deprecated in favor of virtual packages on `platforms`
          ╭─[pixi.toml:7:9]
        6 │
        7 │ ╭─▶         [feature.cuda.system-requirements]
        8 │ ├─▶         cuda = "12"
          · ╰──── declare these on the `platforms` entries instead
        9 │
          ╰────
         help: e.g. platforms = [{ name = "my-linux-64", subdir = "linux-64", cuda = "12" }]
        "#
        );
    }

    /// Covers the `validate_referenced_platforms` path.
    #[test]
    fn test_feature_references_undeclared_platform() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = [
            { name = "cpu-linux-64", subdir = "linux-64" },
            { name = "cuda-linux-64", subdir = "linux-64", cuda = "12" },
        ]

        [feature.gpu]
        platforms = ["linux-64-cuda"]

        [environments]
        gpu = ["gpu"]
        "#,
        ));
    }

    /// No entry is named, so the help suggests naming them.
    #[test]
    fn test_feature_references_undeclared_platform_suggests_naming() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", { subdir = "linux-64", cuda = "12.9" }]

        [feature.gpu]
        platforms = ["linux-64-cuda-13-0"]

        [environments]
        gpu = ["gpu"]
        "#,
        ));
    }

    /// Covers the `register_referenced_originals` path.
    #[test]
    fn test_feature_references_undeclared_platform_with_system_requirements() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = [
            { name = "cpu-linux-64", subdir = "linux-64" },
        ]

        [feature.gpu]
        platforms = ["linux-64-cuda"]

        [feature.legacy.system-requirements]
        cuda = "12"

        [environments]
        gpu = ["gpu"]
        legacy = ["legacy"]
        "#,
        ));
    }

    #[test]
    fn test_unused_features() {
        assert_snapshot!(expect_parse_warnings(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ['osx-64']

        [feature.foobar.dependencies]

        [feature.generic.target.osx.dependencies]
        "#,
        ));
    }

    #[test]
    fn test_expression_selector_rejected_in_workspace_target() {
        // `if(...)` expression selectors are only valid inside the `[package]`
        // dependency tables; in a workspace `[target.*]` they must be rejected
        // with a hint pointing users at the package dependency tables.
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ['linux-64']

        [target."if(host_platform == build_platform)".dependencies]
        foo = "*"
        "#,
        ), @r###"
          × `if(host_platform == build_platform)` is not a valid target selector. Expression selectors (`if(...)`) are only supported inside the `[package]` dependency tables (e.g. `[package.build-
          │ dependencies."if(host_platform == 'linux-64')"]`); `[target.*]` accepts platform names only
           ╭─[pixi.toml:7:18]
         6 │
         7 │         [target."if(host_platform == build_platform)".dependencies]
           ·                  ───────────────────────────────────
         8 │         foo = "*"
           ╰────
        "###);
    }

    #[test]
    fn test_unknown_feature() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [environments]
        foobar = ["unknown"]
        "#,
        ));
    }

    #[test]
    fn test_unknown_feature2() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [environments]
        foobar = { features = ["unknown"] }
        "#,
        ));
    }

    #[test]
    fn test_duplicate_feature() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [feature.foobar.dependencies]
        [feature.duplicate.dependencies]

        [environments]
        foobar = ["duplicate", "foobar", "duplicate"]
        "#,
        ));
    }

    #[test]
    fn test_conflicting_system_requirements() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [feature.foo.system-requirements]
        archspec = "foo"

        [feature.bar.system-requirements]
        archspec = "bar"

        [environments]
        foobar = ["foo", "bar"]
        "#,
        ));
    }

    #[test]
    fn test_conflicting_pypi_options() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [feature.foo.pypi-options]
        index-url = "https://google.com"

        [feature.bar.pypi-options]
        index-url = "https://prefix.dev"

        [environments]
        foobar = ["foo", "bar"]
        "#,
        ));
    }

    #[test]
    fn test_redefine_default_feature() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = []

        [feature.default.dependencies]
        "#,
        ));
    }

    #[test]
    fn test_environment_inline_dependencies() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev.dependencies]
        git = "*"
        "#,
            Path::new(""),
        )
        .unwrap();

        // Defining dependencies inline auto-declares the environment and
        // prepends the implicit environment feature to its feature list.
        let env_feature = FeatureName::environment(&EnvironmentName::Named("dev".to_string()));
        let dev = manifest.environment("dev").expect("dev environment exists");
        assert_eq!(dev.features, vec![env_feature.clone()]);

        // The implicit feature carries the inline dependency.
        let feature = manifest
            .feature(&env_feature)
            .expect("the inline feature exists");
        let deps = feature.dependencies(crate::SpecType::Run, None).unwrap();
        assert!(deps.contains_key("git"));
    }

    #[test]
    fn test_environment_inline_dependencies_with_features() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [feature.python.dependencies]
        python = "*"

        [environments.dev]
        features = ["python"]
        dependencies = { git = "*" }
        "#,
            Path::new(""),
        )
        .unwrap();

        // The implicit feature is prepended before the referenced features.
        let dev = manifest.environment("dev").expect("dev environment exists");
        assert_eq!(
            dev.features,
            vec![
                FeatureName::environment(&EnvironmentName::Named("dev".to_string())),
                FeatureName::from("python"),
            ]
        );
    }

    #[test]
    fn test_environment_without_inline_content_has_no_feature() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [feature.python.dependencies]
        python = "*"

        [environments]
        dev = { features = ["python"] }
        "#,
            Path::new(""),
        )
        .unwrap();

        // A purely compositional environment does not synthesize a feature.
        assert!(
            manifest
                .feature(&FeatureName::environment(&EnvironmentName::Named(
                    "dev".to_string()
                )))
                .is_none()
        );
        let dev = manifest.environment("dev").expect("dev environment exists");
        assert_eq!(dev.features, vec![FeatureName::from("python")]);
    }

    #[test]
    fn test_environment_default_inline_dependencies() {
        // Inline content on the default environment is private to the default
        // environment, unlike the top-level tables which belong to the default
        // feature and are inherited by every environment.
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [dependencies]
        python = "*"

        [environments.default.dependencies]
        git = "*"
        "#,
            Path::new(""),
        )
        .unwrap();

        let feature = manifest
            .feature(&FeatureName::environment(&EnvironmentName::Default))
            .expect("the inline feature exists");
        assert!(
            feature
                .dependencies(crate::SpecType::Run, None)
                .unwrap()
                .contains_key("git")
        );

        let default = manifest
            .environment("default")
            .expect("default environment exists");
        assert_eq!(
            default.features,
            vec![FeatureName::environment(&EnvironmentName::Default)]
        );
        assert!(!default.no_default_feature);
    }

    #[test]
    fn test_environment_inline_full_content() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "foo"
        channels = ["conda-forge"]
        platforms = ["linux-64", "osx-64"]

        [environments.dev]
        channels = ["bioconda"]
        platforms = ["linux-64"]
        dependencies = { git = "*" }
        pypi-dependencies = { requests = "*" }

        [environments.dev.tasks]
        greet = "echo hi"
        "#,
            Path::new(""),
        )
        .unwrap();

        let feature = manifest
            .feature(&FeatureName::environment(&EnvironmentName::Named(
                "dev".to_string(),
            )))
            .expect("the inline feature exists");

        assert!(
            feature
                .dependencies(crate::SpecType::Run, None)
                .unwrap()
                .contains_key("git")
        );
        assert!(!feature.pypi_dependencies(None).unwrap().is_empty());
        assert!(feature.channels.is_some());
        assert!(feature.platforms.is_some());
        assert_eq!(feature.targets.default().tasks.len(), 1);
    }

    #[test]
    fn test_environment_inline_host_dependencies_rejected() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev.host-dependencies]
        git = "*"
        "#,
        ), @r#"
         × Unexpected keys, expected only 'features', 'solve-group', 'no-default-feature', 'platforms', 'channels', 'channel-priority', 'solve-strategy', 'target', 'dependencies', 'pypi-dependencies',
         │ 'dev', 'constraints', 'pypi-constraints', 'activation', 'tasks', 'pypi-options'
          ╭─[pixi.toml:7:27]
        6 │
        7 │         [environments.dev.host-dependencies]
          ·                           ────────┬────────
          ·                                   ╰── 'host-dependencies' was not expected here
        8 │         git = "*"
          ╰────
         help: Did you mean 'dependencies'?
        "#);
    }

    #[test]
    fn test_inline_environment_content_is_not_a_feature() {
        // The implicit feature that carries an environment's inline content is
        // private to that environment; another environment cannot pull it in
        // by naming the environment in its feature list.
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev.dependencies]
        git = "*"

        [environments.test]
        features = ["dev"]
        "#,
        ), @r###"
          × The feature 'dev' is not defined in the manifest
            ╭─[pixi.toml:11:22]
         10 │         [environments.test]
         11 │         features = ["dev"]
            ·                      ───
         12 │
            ╰────
          help: Add the feature to the manifest
        "###);
    }

    #[test]
    fn test_environment_inline_system_requirements_rejected() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.dev.dependencies]
        git = "*"

        [environments.dev.system-requirements]
        cuda = "12"
        "#,
        ), @r#"
         × Unexpected keys, expected only 'features', 'solve-group', 'no-default-feature', 'platforms', 'channels', 'channel-priority', 'solve-strategy', 'target', 'dependencies', 'pypi-dependencies',
         │ 'dev', 'constraints', 'pypi-constraints', 'activation', 'tasks', 'pypi-options'
           ╭─[pixi.toml:10:27]
         9 │
        10 │         [environments.dev.system-requirements]
           ·                           ─────────┬─────────
           ·                                    ╰── 'system-requirements' was not expected here
        11 │         cuda = "12"
           ╰────
         help: Did you mean 'features'?
        "#);
    }

    #[test]
    fn test_environment_default_inline_tasks() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]

        [environments.default.tasks]
        greet = "echo hi"
        "#,
            Path::new(""),
        )
        .unwrap();

        let feature = manifest
            .feature(&FeatureName::environment(&EnvironmentName::Default))
            .expect("the inline feature exists");
        assert_eq!(feature.targets.default().tasks.len(), 1);
    }

    #[test]
    fn test_parse_dev_path() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64"]

        [dev]
        test-package = { path = "../test-package" }
        "#,
            Path::new(""),
        )
        .unwrap();

        let dev_deps = manifest
            .default_feature()
            .dev_dependencies(None)
            .expect("should have dev dependencies");

        assert_eq!(dev_deps.iter().count(), 1);
        assert!(dev_deps.contains_key("test-package"));
    }

    #[test]
    fn test_parse_dev_git() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64"]

        [dev]
        my-lib = { git = "https://github.com/example/my-lib.git", branch = "main" }
        "#,
            Path::new(""),
        )
        .unwrap();

        let dev_deps = manifest
            .default_feature()
            .dev_dependencies(None)
            .expect("should have dev dependencies");

        assert_eq!(dev_deps.iter().count(), 1);
        assert!(dev_deps.contains_key("my-lib"));
    }

    #[test]
    fn test_parse_dev_multiple() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64"]

        [dev]
        pkg-a = { path = "../pkg-a" }
        pkg-b = { git = "https://github.com/example/pkg-b.git" }
        pkg-c = { url = "https://example.com/pkg-c.tar.gz" }
        "#,
            Path::new(""),
        )
        .unwrap();

        let dev_deps = manifest
            .default_feature()
            .dev_dependencies(None)
            .expect("should have develop dependencies");

        assert_eq!(dev_deps.iter().count(), 3);
        assert!(dev_deps.contains_key("pkg-a"));
        assert!(dev_deps.contains_key("pkg-b"));
        assert!(dev_deps.contains_key("pkg-c"));
    }

    #[test]
    fn test_parse_feature_dev() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64"]

        [feature.extra.dev]
        feature-pkg = { path = "../feature-pkg" }

        [environments]
        default = []
        extra = ["extra"]
        "#,
            Path::new(""),
        )
        .unwrap();

        // Default feature should not have develop dependencies
        assert!(manifest.default_feature().dev_dependencies(None).is_none());

        // Extra feature should have develop dependencies
        let extra_feature = manifest
            .feature(&FeatureName::from("extra"))
            .expect("extra feature should exist");
        let dev_deps = extra_feature
            .dev_dependencies(None)
            .expect("should have develop dependencies");

        assert_eq!(dev_deps.iter().count(), 1);
        assert!(dev_deps.contains_key("feature-pkg"));
    }

    #[test]
    fn test_parse_target_dev() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", "win-64"]

        [target.linux-64.dev]
        linux-pkg = { path = "../linux-pkg" }

        [target.win-64.dev]
        windows-pkg = { path = "../windows-pkg" }
        "#,
            Path::new(""),
        )
        .unwrap();

        let linux64 = PixiPlatform::from_subdir(Subdir::Linux64);
        let linux_deps = manifest
            .default_feature()
            .dev_dependencies(Some(&linux64))
            .expect("should have linux dev dependencies");

        assert_eq!(linux_deps.iter().count(), 1);
        assert!(linux_deps.contains_key("linux-pkg"));

        let win64 = PixiPlatform::from_subdir(Subdir::Win64);
        let windows_deps = manifest
            .default_feature()
            .dev_dependencies(Some(&win64))
            .expect("should have windows dev dependencies");

        assert_eq!(windows_deps.iter().count(), 1);
        assert!(windows_deps.contains_key("windows-pkg"));
    }

    #[test]
    fn test_parse_dev_invalid_no_source_type() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64"]

        [dev]
        bad-pkg = { subdirectory = "subdir" }
        "#,
        ));
    }

    #[test]
    fn test_parse_dev_invalid_multiple_sources() {
        assert_snapshot!(expect_parse_failure(
            r#"
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64"]

        [dev]
        bad-pkg = { path = "../path", git = "https://github.com/example/repo.git" }
        "#,
        ));
    }

    #[test]
    fn test_parse_multiline_inline_table() {
        let manifest = WorkspaceManifest::from_toml_str_with_base_dir(
            r#"
            [workspace]
            name = "test"
            channels = ["conda-forge"]
            platforms = ["linux-64"]

            [dependencies]
            python = {
                version = ">=3.12",
                channel = "conda-forge",
            }
            numpy = { version = "*" }
            "#,
            Path::new(""),
        )
        .unwrap();

        let deps = manifest
            .default_feature()
            .dependencies(crate::SpecType::Run, None)
            .expect("should have dependencies");
        assert_eq!(deps.iter().count(), 2);
        assert!(deps.contains_key("python"));
        assert!(deps.contains_key("numpy"));
    }

    #[test]
    fn test_parse_error_span_in_multiline_inline_table() {
        assert_snapshot!(
            expect_parse_failure(
                r#"
        [workspace]
        name = "test"
        channels = ["conda-forge"]
        platforms = ["linux-64"]

        [dependencies]
        bad-pkg = {
            version = "!invalid!",
            channel = "conda-forge",
        }
        "#,
            ),
            @r#"
         × invalid operator '!'
           ╭─[pixi.toml:9:24]
         8 │         bad-pkg = {
         9 │             version = "!invalid!",
           ·                        ─────────
        10 │             channel = "conda-forge",
           ╰────
        "#
        );
    }

    #[test]
    fn test_project_deprecation_warning() {
        assert_snapshot!(
            expect_parse_warnings(
            r#"
        [project]
        name = "foo"
        channels = []
        "#,
            ),
            @r#"
         ⚠ The `project` field is deprecated. Use `workspace` instead.
          ╭─[pixi.toml:2:9]
        1 │
        2 │ ╭─▶         [project]
        3 │ │           name = "foo"
        4 │ ├─▶         channels = []
          · ╰──── replace this with 'workspace'
        5 │
          ╰────
        "#
        );
    }
}
