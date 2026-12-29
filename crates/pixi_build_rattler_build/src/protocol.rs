use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{config::RattlerBuildBackendConfig, rattler_build::RattlerBuildBackend};
use miette::{Context, IntoDiagnostic};
use pixi_build_backend::specs_conversion::{
    convert_variant_from_pixi_build_types, convert_variant_to_pixi_build_types,
    from_build_v1_args_to_finalized_dependencies,
};
use pixi_build_backend::v3::recipe_source_uses_v3;
use pixi_build_backend::{
    dependencies::{convert_constraint_dependencies, convert_dependencies},
    intermediate_backend::{conda_build_v1_directories, find_matching_output},
    protocol::{Protocol, ProtocolInstantiator},
    tools::LoadedVariantConfig,
};
use pixi_build_types::{
    BackendCapabilities, ExtraGroupName, PathSpec, SourcePackageSpec, Target,
    procedures::{
        conda_build_v1::{CondaBuildV1Params, CondaBuildV1Result},
        conda_outputs::{
            CondaOutput, CondaOutputDependencies, CondaOutputIgnoreRunExports, CondaOutputMetadata,
            CondaOutputRunExports, CondaOutputsParams, CondaOutputsResult,
        },
        initialize::{InitializeParams, InitializeResult},
        negotiate_capabilities::{NegotiateCapabilitiesParams, NegotiateCapabilitiesResult},
    },
};
use rattler_build_core::{
    DiscoveredOutput,
    build::{WorkingDirectoryBehavior, run_build},
    console_utils::LoggingOutputHandler,
    metadata::{BuildConfiguration, Output, PlatformWithVirtualPackages},
    tool_configuration::Configuration,
    types::{PackageIdentifier, PackagingSettings},
};
use rattler_build_recipe::{stage1::Source as RecipeSource, variant_render::RenderConfig};
use rattler_build_variant_config::VariantConfig;
use rattler_conda_types::NoArchType;
use rattler_conda_types::{
    RepodataRevision, Subdir,
    compression_level::CompressionLevel,
    package::{BuildString, CondaArchiveType},
};
use tracing::warn;
pub struct RattlerBuildBackendInstantiator {
    logging_output_handler: LoggingOutputHandler,
}

impl RattlerBuildBackendInstantiator {
    /// This type implements [`ProtocolInstantiator`] and can be used to
    /// initialize a new [`RattlerBuildBackend`].
    pub fn new(logging_output_handler: LoggingOutputHandler) -> RattlerBuildBackendInstantiator {
        RattlerBuildBackendInstantiator {
            logging_output_handler,
        }
    }
}

#[async_trait::async_trait]
impl Protocol for RattlerBuildBackend {
    async fn conda_outputs(
        &self,
        params: CondaOutputsParams,
    ) -> miette::Result<CondaOutputsResult> {
        let build_platform = params.host_platform;

        // Determine the variant configuration to use. This loads the variant
        // configuration from disk as well as including the variants from the input
        // parameters.
        let variant_config = LoadedVariantConfig::from_recipe_path(
            &self.source_dir,
            &self.recipe_source.path,
            params.host_platform,
            params.variant_files.iter().flatten().map(PathBuf::as_path),
        )?
        .extend_with_input_variants(params.variant_configuration.unwrap_or_default());

        // Create source for error reporting
        let source = rattler_build_recipe::source_code::Source::from_string(
            self.recipe_source.name.clone(),
            self.recipe_source.code.to_string(),
        );

        let repodata_revision = if recipe_source_uses_v3(&self.recipe_source.code) {
            RepodataRevision::V3
        } else {
            RepodataRevision::Legacy
        };

        // Parse the recipe into stage0
        let stage0_recipe = rattler_build_recipe::parse_recipe_with_config(
            &source,
            rattler_build_recipe::stage0::ParseConfig { repodata_revision },
        )?;

        // Build render config
        let mut render_config = RenderConfig::new()
            .with_target_platform(params.host_platform)
            .with_build_platform(build_platform)
            .with_host_platform(params.host_platform)
            .with_experimental(self.config.experimental.unwrap_or(false))
            .with_repodata_revision(repodata_revision)
            .with_recipe_path(&self.recipe_source.path);
        if let Some(prefix) = &self.build_string_prefix {
            render_config = render_config.with_build_string_prefix(prefix);
        }
        if let Some(bn) = self.build_number {
            render_config = render_config.with_build_number_override(bn);
        }

        // Render recipe with variant config
        let rendered_variants = rattler_build_recipe::render_recipe(
            &source,
            &stage0_recipe,
            &variant_config.variant_config,
            render_config,
        )?;

        // Convert to DiscoveredOutputs
        let discovered_outputs: indexmap::IndexSet<DiscoveredOutput> = rendered_variants
            .into_iter()
            .map(|rendered| {
                let recipe = rendered.recipe;
                let variant = rendered.variant;
                let effective_target_platform = if recipe.build().noarch.is_none() {
                    params.host_platform
                } else {
                    Subdir::NoArch
                };
                let build_string = recipe
                    .build()
                    .string
                    .as_resolved()
                    .expect("build string should be resolved")
                    .to_string();
                DiscoveredOutput {
                    name: recipe.package().name().as_normalized().to_string(),
                    version: recipe.package().version().to_string(),
                    build_string,
                    noarch_type: recipe.build().noarch.unwrap_or(NoArchType::none()),
                    target_platform: effective_target_platform,
                    used_vars: variant,
                    recipe,
                    hash: rendered.hash_info.expect("hash should be set"),
                    pin_subpackages: rendered.pin_subpackages,
                }
            })
            .collect();

        // Construct a mapping that for packages that we want from source.
        //
        // By default, this includes all the outputs in the recipe. These should all be
        // build from source, in particular from the current source.
        let mut local_source_packages: HashMap<String, SourcePackageSpec> = discovered_outputs
            .iter()
            .map(|output| (output.name.clone(), PathSpec { path: ".".into() }.into()))
            .collect();

        // Add workspace dependencies to the source packages mapping.
        // This allows the recipe to reference workspace packages by name (e.g., "my-lib")
        // and have them automatically resolved to source dependencies with the correct path.
        local_source_packages.extend(self.workspace_dependencies.clone());

        let mut subpackages = HashMap::new();
        let mut outputs = Vec::new();
        for discovered_output in discovered_outputs {
            let variant = discovered_output.used_vars;
            let _hash = discovered_output.hash;
            let recipe = discovered_output.recipe;

            // Skip this output if the recipe is marked as skipped
            if recipe.build().skip {
                continue;
            }

            subpackages.insert(
                recipe.package().name().clone(),
                PackageIdentifier {
                    name: recipe.package().name().clone(),
                    version: recipe.package().version().clone(),
                    build_string: discovered_output.build_string.clone(),
                },
            );

            let build = recipe.build();
            let build_number = build.number.unwrap_or(0);
            let noarch = build.noarch.unwrap_or(NoArchType::none());
            let python_site_packages_path = build.python.site_packages_path.clone();

            let build_string = discovered_output
                .build_string
                .parse::<BuildString>()
                .into_diagnostic()
                .with_context(|| {
                    format!(
                        "invalid build string '{}' for output '{}'",
                        discovered_output.build_string,
                        recipe.package().name().as_source()
                    )
                })?;

            outputs.push(CondaOutput {
                metadata: CondaOutputMetadata {
                    name: recipe.package().name().clone(),
                    version: recipe.package().version().clone(),
                    build: build_string,
                    build_number,
                    subdir: discovered_output.target_platform,
                    license: recipe.about.license.clone().map(|l| l.to_string()),
                    license_family: recipe.about.license_family.clone(),
                    flags: build.flags.clone(),
                    track_features: build
                        .variant
                        .down_prioritize_variant
                        .map(|priority| {
                            (0..priority.unsigned_abs())
                                .map(|index| {
                                    format!(
                                        "{}-p-{index}",
                                        recipe.package().name().as_normalized()
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    noarch,
                    purls: None,
                    python_site_packages_path,
                    variant: variant
                        .iter()
                        .map(|(key, value)| {
                            Ok((
                                key.0.clone(),
                                convert_variant_to_pixi_build_types(value.clone()).into_diagnostic()
                                    .with_context(|| {
                                        format!("the output {}/{}={}={} contains a variant for '{}' which cannot be converted to pixi types: {}",
                                            discovered_output.target_platform,
                                            discovered_output.name,
                                            discovered_output.version,
                                            discovered_output.build_string,
                                            key.0,
                                            value)
                                    })?
                            ))
                        })
                        .collect::<miette::Result<_>>()?,
                },
                build_dependencies: Some(CondaOutputDependencies {
                    depends: convert_dependencies(
                        recipe.requirements.build,
                        &variant,
                        &subpackages,
                        &local_source_packages,
                    )?,
                    constraints: Vec::new(),
                }),
                host_dependencies: Some(CondaOutputDependencies {
                    depends: convert_dependencies(
                        recipe.requirements.host,
                        &variant,
                        &subpackages,
                        &local_source_packages,
                    )?,
                    constraints: Vec::new(),
                }),
                run_dependencies: CondaOutputDependencies {
                    depends: convert_dependencies(
                        recipe.requirements.run,
                        &BTreeMap::default(), // Variants are not applied to run dependencies
                        &subpackages,
                        &local_source_packages,
                    )?,
                    constraints: convert_constraint_dependencies(
                        recipe.requirements.run_constraints,
                        &BTreeMap::default(), // Variants are not applied to run constraints
                        &subpackages,
                    )?,
                },
                extra_dependencies: {
                    // Route each extra group through
                    // `convert_dependencies` so source specs are preserved as
                    // source dependencies rather than stringified into a
                    // meaningless match spec.
                    let mut groups = BTreeMap::new();
                    for (group, deps) in recipe.requirements.extras {
                        let group = ExtraGroupName::new(group).map_err(|e| miette::miette!(e))?;
                        let specs = convert_dependencies(
                            deps,
                            &BTreeMap::default(), // Variants are not applied to extra dependencies
                            &subpackages,
                            &local_source_packages,
                        )?;
                        groups.insert(group, specs);
                    }
                    groups
                },
                ignore_run_exports: CondaOutputIgnoreRunExports {
                    by_name: recipe
                        .requirements
                        .ignore_run_exports
                        .by_name
                        .into_iter()
                        .collect(),
                    from_package: recipe
                        .requirements
                        .ignore_run_exports
                        .from_package
                        .into_iter()
                        .collect(),
                },
                run_exports: CondaOutputRunExports {
                    weak: convert_dependencies(
                        recipe.requirements.run_exports.weak,
                        &variant,
                        &subpackages,
                        &local_source_packages,
                    )?,
                    strong: convert_dependencies(
                        recipe.requirements.run_exports.strong,
                        &variant,
                        &subpackages,
                        &local_source_packages,
                    )?,
                    noarch: convert_dependencies(
                        recipe.requirements.run_exports.noarch,
                        &variant,
                        &subpackages,
                        &local_source_packages,
                    )?,
                    weak_constrains: convert_constraint_dependencies(
                        recipe.requirements.run_exports.weak_constraints,
                        &variant,
                        &subpackages,
                    )?,
                    strong_constrains: convert_constraint_dependencies(
                        recipe.requirements.run_exports.strong_constraints,
                        &variant,
                        &subpackages,
                    )?,
                },

                // The input globs are the same for all outputs
                input_globs: None,
                input_glob_sets: None,
                // TODO: Implement caching
            });
        }

        let mut input_globs = variant_config.input_globs;
        input_globs.extend(get_metadata_input_globs(
            &self.manifest_root,
            &self.recipe_source.path,
        )?);

        Ok(CondaOutputsResult {
            outputs,
            input_globs,
            input_glob_sets: None,
        })
    }

    async fn conda_build_v1(
        &self,
        params: CondaBuildV1Params,
    ) -> miette::Result<CondaBuildV1Result> {
        let host_platform = params.host_prefix.as_ref().map_or_else(
            || Subdir::current().unwrap_or(Subdir::NoArch),
            |prefix| prefix.platform,
        );
        let build_platform = params.build_prefix.as_ref().map_or_else(
            || Subdir::current().unwrap_or(Subdir::NoArch),
            |prefix| prefix.platform,
        );

        // Construct a `VariantConfig` based on the input parameters. We only
        // have a single variant here so we can just use the variant from the
        // parameters.
        let variant_config = VariantConfig {
            variants: params
                .output
                .variant
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().into(),
                        vec![convert_variant_from_pixi_build_types(v.clone())],
                    )
                })
                .collect(),
            zip_keys: None,
        };

        // Create source for error reporting
        let source = rattler_build_recipe::source_code::Source::from_string(
            self.recipe_source.name.clone(),
            self.recipe_source.code.to_string(),
        );

        // Parse the recipe into stage0
        let repodata_revision = if recipe_source_uses_v3(&self.recipe_source.code) {
            RepodataRevision::V3
        } else {
            RepodataRevision::Legacy
        };

        let stage0_recipe = rattler_build_recipe::parse_recipe_with_config(
            &source,
            rattler_build_recipe::stage0::ParseConfig { repodata_revision },
        )?;

        // Build render config
        let mut render_config = RenderConfig::new()
            .with_target_platform(host_platform)
            .with_build_platform(build_platform)
            .with_host_platform(host_platform)
            .with_experimental(self.config.experimental.unwrap_or(false))
            .with_repodata_revision(repodata_revision)
            .with_recipe_path(&self.recipe_source.path);
        if let Some(prefix) = &self.build_string_prefix {
            render_config = render_config.with_build_string_prefix(prefix);
        }
        if let Some(bn) = self.build_number {
            render_config = render_config.with_build_number_override(bn);
        }

        // Render recipe with variant config
        let rendered_variants = rattler_build_recipe::render_recipe(
            &source,
            &stage0_recipe,
            &variant_config,
            render_config,
        )?;

        // Convert to DiscoveredOutputs
        let discovered_outputs: indexmap::IndexSet<DiscoveredOutput> = rendered_variants
            .into_iter()
            .map(|rendered| {
                let recipe = rendered.recipe;
                let variant = rendered.variant;
                let effective_target_platform = if recipe.build().noarch.is_none() {
                    host_platform
                } else {
                    Subdir::NoArch
                };
                let build_string = recipe
                    .build()
                    .string
                    .as_resolved()
                    .expect("build string should be resolved")
                    .to_string();
                DiscoveredOutput {
                    name: recipe.package().name().as_normalized().to_string(),
                    version: recipe.package().version().to_string(),
                    build_string,
                    noarch_type: recipe.build().noarch.unwrap_or(NoArchType::none()),
                    target_platform: effective_target_platform,
                    used_vars: variant,
                    recipe,
                    hash: rendered.hash_info.expect("hash should be set"),
                    pin_subpackages: rendered.pin_subpackages,
                }
            })
            .collect();
        let discovered_output = find_matching_output(&params.output, discovered_outputs)?;

        // Set up the proper directories for the build.
        let directories = conda_build_v1_directories(
            params.host_prefix.as_ref().map(|p| p.prefix.as_path()),
            params.build_prefix.as_ref().map(|p| p.prefix.as_path()),
            params.work_directory,
            self.cache_dir.as_deref(),
            params.output_directory.as_deref(),
            self.recipe_source.path.clone(),
        );

        let tool_config = Configuration::builder()
            .with_opt_cache_dir(self.cache_dir.clone())
            .with_logging_output_handler(self.logging_output_handler.clone())
            .with_testing(false)
            // Pixi is incremental so keep the build
            .with_keep_build(true)
            // This indicates that the environments are externally managed, e.g. they are already
            // prepared.
            .with_environments_externally_managed(true)
            .finish();

        let output = Output {
            recipe: discovered_output.recipe,
            build_configuration: BuildConfiguration {
                target_platform: discovered_output.target_platform,
                host_platform: PlatformWithVirtualPackages {
                    platform: host_platform,
                    virtual_packages: vec![],
                },
                build_platform: PlatformWithVirtualPackages {
                    platform: build_platform,
                    virtual_packages: vec![],
                },
                hash: discovered_output.hash,
                variant: discovered_output.used_vars.clone(),
                directories,
                // TODO: pixi pre-solves the build and host prefixes of the
                // final outputs, but the environments of staging outputs are
                // still solved by rattler-build here, without pixi's virtual
                // packages, exclude-newer, or channel priority. Remove this
                // once pixi pre-solves and locks staging environments too.
                // See https://github.com/prefix-dev/pixi/issues/7553.
                channels: params.channels,
                multichannels: vec![],
                channel_priority: Default::default(),
                solve_strategy: Default::default(),
                timestamp: resolve_build_timestamp(),
                subpackages: BTreeMap::new(),
                packaging_settings: PackagingSettings::from_args(
                    params
                        .package_format
                        .map(|pf| pf.archive_type)
                        .unwrap_or(CondaArchiveType::Conda),
                    params
                        .package_format
                        .map(|pf| CompressionLevel::from(pf.compression_level))
                        .unwrap_or_default(),
                ),
                store_recipe: false,
                force_colors: true,
                experimental: self.config.experimental.unwrap_or(false),
                sandbox_config: None,
                exclude_newer: None,
                env_isolation: Default::default(),
                repodata_revision,
            },
            finalized_dependencies: Some(from_build_v1_args_to_finalized_dependencies(
                params.build_prefix,
                params.host_prefix,
                params.run_dependencies,
                params.run_constraints,
                params.run_exports,
                params.extra_dependencies,
            )),
            finalized_sources: None,
            finalized_cache_dependencies: None,
            finalized_cache_sources: None,
            build_summary: Arc::default(),
            system_tools: rattler_build_core::system_tools::SystemTools::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ),
            extra_meta: None,
            staging_library_name_map: None,
        };

        let (output, output_path) =
            // rattler-build requires a clean work dir
            run_build(output, &tool_config, WorkingDirectoryBehavior::Cleanup).await?;

        Ok(CondaBuildV1Result {
            output_file: output_path,
            input_globs: build_input_globs(
                &self.manifest_root,
                &self.recipe_source.path,
                extract_mutable_package_sources(&output),
                self.config.extra_input_globs.clone(),
            )?,
            input_glob_sets: None,
            name: output.name().as_normalized().to_string(),
            version: output.version().clone(),
            build: output.build_string().into_owned(),
            subdir: *output.target_platform(),
        })
    }
}

/// Extracts the package sources from an `Output` object that are mutable and
/// should be watched for changes.
fn extract_mutable_package_sources(output: &Output) -> Option<Vec<PathBuf>> {
    output.finalized_sources.as_ref().map(|package_sources| {
        package_sources
            .iter()
            .filter_map(|source| {
                if let RecipeSource::Path(path_source) = source {
                    Some(path_source.path.clone())
                } else {
                    None
                }
            })
            .collect()
    })
}

/// Returns the relative path from `base` to `input`, joined by "/".
fn build_relative_glob(base: &std::path::Path, input: &std::path::Path) -> miette::Result<String> {
    // Get the difference between paths
    let rel = pathdiff::diff_paths(input, base).ok_or_else(|| {
        miette::miette!(
            "could not compute relative path from '{:?}' to '{:?}'",
            input,
            base
        )
    })?;

    // Normalize the path
    let joined = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");

    if input.is_dir() {
        // This means the base is the same as the input
        // just use `**` in that case that matches everything
        if joined.is_empty() {
            Ok("**".to_string())
        } else {
            Ok(format!("{joined}/**"))
        }
    } else {
        // This is a file so lets just use that
        Ok(joined)
    }
}

fn build_input_globs(
    manifest_root: &Path,
    source: &Path,
    package_sources: Option<Vec<PathBuf>>,
    extra_globs: Vec<String>,
) -> miette::Result<Vec<String>> {
    // Get parent directory path
    let src_parent = if source.is_file() {
        // use the parent path as glob
        source.parent().unwrap_or(source).to_path_buf()
    } else {
        // use the source path as glob
        source.to_path_buf()
    };

    // Always add the current directory of the package to the globs
    let mut input_globs = vec![build_relative_glob(manifest_root, &src_parent)?];

    // If there are sources add them to the globs as well
    if let Some(package_sources) = package_sources {
        for source in package_sources {
            let source = if source.is_absolute() {
                source
            } else {
                src_parent.join(source)
            };
            input_globs.push(build_relative_glob(manifest_root, &source)?);
        }
    }

    // Extend with extra input globs
    input_globs.extend(extra_globs);

    Ok(input_globs)
}

/// Returns the input globs for conda_get_metadata, as used in the
/// CondaMetadataResult.
fn get_metadata_input_globs(
    manifest_root: &Path,
    recipe_source_path: &Path,
) -> miette::Result<Vec<String>> {
    match build_relative_glob(manifest_root, recipe_source_path) {
        Ok(rel) if !rel.is_empty() => Ok(vec![rel]),
        Ok(_) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

#[async_trait::async_trait]
impl ProtocolInstantiator for RattlerBuildBackendInstantiator {
    async fn initialize(
        &self,
        params: InitializeParams,
    ) -> miette::Result<(Box<dyn Protocol + Send + Sync + 'static>, InitializeResult)> {
        let config = if let Some(config) = params.configuration {
            serde_json::from_value(config)
                .into_diagnostic()
                .context("failed to parse configuration")?
        } else {
            RattlerBuildBackendConfig::default()
        };

        if let Some(path) = config.debug_dir.as_ref() {
            warn!(
                path = %path.display(),
                "`debug-dir` backend configuration is deprecated and ignored; debug data is now written to the build work directory."
            );
        }

        let mut workspace_dependencies = HashMap::new();

        let build_string_prefix = params
            .project_model
            .as_ref()
            .and_then(|m| m.build_string_prefix.clone());
        let build_number = params.project_model.as_ref().and_then(|m| m.build_number);

        if let Some(target) = params.project_model.and_then(|m| m.targets) {
            fn extract_workspace_deps(
                target: Target,
                workspace_deps: &mut HashMap<String, SourcePackageSpec>,
            ) -> miette::Result<()> {
                // Run-exports come from the recipe for this backend; silently
                // ignoring a manifest-declared table would drop them from the
                // built package.
                if target.run_exports.as_ref().is_some_and(|re| !re.is_empty()) {
                    return Err(miette::miette!(
                        "`[package.run-exports]` is not supported in pixi-build-rattler-build; declare run-exports in the recipe instead"
                    ));
                }

                for dep_list in [
                    target.build_dependencies,
                    target.host_dependencies,
                    target.run_dependencies,
                ] {
                    let Some(deps) = dep_list else {
                        continue;
                    };

                    for (name, spec) in deps {
                        match spec {
                            pixi_build_types::PackageSpec::Source(source_spec) => {
                                // Source dependencies are allowed - they represent workspace packages
                                workspace_deps.insert(name.to_string(), source_spec);
                            }
                            pixi_build_types::PackageSpec::Binary(_) => {
                                // Binary dependencies must be specified in the recipe, not here
                                return Err(miette::miette!(
                                    "Binary dependency '{}' is not allowed in pixi-build-rattler-build. Please specify all binary dependencies in the recipe.",
                                    name
                                ));
                            }
                            pixi_build_types::PackageSpec::PinCompatible(_) => {
                                // Pins come from the recipe for this backend.
                                return Err(miette::miette!(
                                    "`pin-compatible` dependency '{}' is not supported in pixi-build-rattler-build; use `${{{{ pin_compatible('{}') }}}}` in the recipe instead",
                                    name,
                                    name
                                ));
                            }
                            pixi_build_types::PackageSpec::PinSubpackage(_) => {
                                return Err(miette::miette!(
                                    "`pin-subpackage` dependency '{}' is not supported in pixi-build-rattler-build; use `${{{{ pin_subpackage('{}') }}}}` in the recipe instead",
                                    name,
                                    name
                                ));
                            }
                        }
                    }
                }
                Ok(())
            }

            if let Some(default_target) = target.default_target {
                extract_workspace_deps(default_target, &mut workspace_dependencies)?;
            }

            if let Some(conditional) = target.conditional {
                for (_, target) in conditional {
                    extract_workspace_deps(target, &mut workspace_dependencies)?;
                }
            }
        }

        let mut instance = RattlerBuildBackend::new(
            params.source_directory,
            params.manifest_path.as_path(),
            self.logging_output_handler.clone(),
            params.cache_directory,
            config,
        )?;

        instance.workspace_dependencies = workspace_dependencies;
        instance.build_string_prefix = build_string_prefix;
        instance.build_number = build_number;

        Ok((Box::new(instance), InitializeResult {}))
    }

    async fn negotiate_capabilities(
        _params: NegotiateCapabilitiesParams,
    ) -> miette::Result<NegotiateCapabilitiesResult> {
        Ok(NegotiateCapabilitiesResult {
            capabilities: default_capabilities(),
        })
    }
}

pub(crate) fn default_capabilities() -> BackendCapabilities {
    BackendCapabilities {
        provides_conda_outputs: Some(true),
        provides_conda_build_v1: Some(true),
    }
}

/// Parses `SOURCE_DATE_EPOCH` (Unix seconds) into a `jiff::Timestamp`.
/// Returns `None` when unset, empty, or invalid.
fn parse_source_date_epoch(raw: Option<&str>) -> Option<jiff::Timestamp> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let secs = match raw.parse::<i64>() {
        Ok(secs) => secs,
        Err(err) => {
            tracing::warn!(
                "Ignoring malformed SOURCE_DATE_EPOCH={raw:?}: {err}; using current timestamp."
            );
            return None;
        }
    };
    match jiff::Timestamp::from_second(secs) {
        Ok(ts) => Some(ts),
        Err(err) => {
            tracing::warn!(
                "Ignoring out-of-range SOURCE_DATE_EPOCH={raw:?}: {err}; using current timestamp."
            );
            None
        }
    }
}

fn resolve_build_timestamp() -> jiff::Timestamp {
    parse_source_date_epoch(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())
        .unwrap_or_else(jiff::Timestamp::now)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    #[test]
    fn test_parse_source_date_epoch() {
        assert_eq!(
            super::parse_source_date_epoch(Some("315532800")),
            Some(jiff::Timestamp::from_second(315_532_800).unwrap())
        );
        assert_eq!(
            super::parse_source_date_epoch(Some(" 0 \n")),
            Some(jiff::Timestamp::from_second(0).unwrap())
        );
        assert_eq!(super::parse_source_date_epoch(None), None);
        assert_eq!(super::parse_source_date_epoch(Some("")), None);
        assert_eq!(super::parse_source_date_epoch(Some("   ")), None);
        assert_eq!(super::parse_source_date_epoch(Some("not-a-number")), None);
    }

    use fs_err as fs;
    use pixi_build_backend::utils::test::conda_outputs_snapshot;
    use pixi_build_types::{VariantValue, procedures::initialize::InitializeParams};
    use rattler_build_core::console_utils::LoggingOutputHandler;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn test_conda_outputs() {
        insta::glob!("../../../tests/recipe", "*/recipe.yaml", |recipe_path| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let factory = RattlerBuildBackendInstantiator::new(LoggingOutputHandler::default())
                    .initialize(InitializeParams {
                        workspace_directory: None,
                        checkout_root: None,
                        source_directory: None,
                        manifest_path: recipe_path.to_path_buf(),
                        project_model: None,
                        configuration: None,
                        target_configuration: None,
                        cache_directory: None,
                        workspace_scratch_directory: None,
                    })
                    .await
                    .unwrap();

                let current_dir = std::env::current_dir().unwrap();

                let result = factory
                    .0
                    .conda_outputs(CondaOutputsParams {
                        channels: vec![],
                        host_platform: Subdir::Linux64,
                        build_platform: Subdir::Linux64,
                        variant_configuration: None,
                        variant_files: None,
                        work_directory: current_dir,
                    })
                    .await
                    .unwrap();

                insta::assert_snapshot!(conda_outputs_snapshot(result));
            });
        });
    }

    const VARIANT_RECIPE: &str = r#"
    package:
      name: variant-test
      version: 0.1.0

    build:
      number: 0

    requirements:
      host:
        - python
        - numpy
    "#;

    #[tokio::test]
    async fn test_variant_files_are_applied() {
        let temp_dir = tempdir().unwrap();
        let recipe_path = temp_dir.path().join("recipe.yaml");
        tokio::fs::write(&recipe_path, VARIANT_RECIPE)
            .await
            .expect("Failed to write variant recipe");

        let variant_file = temp_dir.path().join("global-variants.yaml");
        tokio::fs::write(
            &variant_file,
            r#"python:
  - "3.9"
"#,
        )
        .await
        .expect("Failed to write variant file");

        let factory = RattlerBuildBackendInstantiator::new(LoggingOutputHandler::default())
            .initialize(InitializeParams {
                workspace_directory: None,
                checkout_root: None,
                source_directory: None,
                manifest_path: recipe_path,
                project_model: None,
                configuration: None,
                target_configuration: None,
                cache_directory: None,
                workspace_scratch_directory: None,
            })
            .await
            .unwrap();

        let result = factory
            .0
            .conda_outputs(CondaOutputsParams {
                channels: vec![],
                host_platform: Subdir::Linux64,
                build_platform: Subdir::Linux64,
                variant_configuration: None,
                variant_files: Some(vec![variant_file.clone()]),
                work_directory: temp_dir.path().to_path_buf(),
            })
            .await
            .unwrap();

        assert_eq!(result.outputs.len(), 1);
        let python_value = result.outputs[0]
            .metadata
            .variant
            .get("python")
            .expect("python variant present");
        assert_eq!(python_value, &VariantValue::from("3.9"));
    }

    #[tokio::test]
    async fn test_variant_configuration_is_applied() {
        let temp_dir = tempdir().unwrap();
        let recipe_path = temp_dir.path().join("recipe.yaml");
        tokio::fs::write(&recipe_path, VARIANT_RECIPE)
            .await
            .expect("Failed to write recipe");

        let mut variant_configuration = BTreeMap::new();
        variant_configuration.insert("python".to_string(), vec![VariantValue::from("3.11")]);

        let factory = RattlerBuildBackendInstantiator::new(LoggingOutputHandler::default())
            .initialize(InitializeParams {
                workspace_directory: None,
                checkout_root: None,
                source_directory: None,
                manifest_path: recipe_path.clone(),
                project_model: None,
                configuration: None,
                target_configuration: None,
                cache_directory: None,
                workspace_scratch_directory: None,
            })
            .await
            .unwrap();

        let result = factory
            .0
            .conda_outputs(CondaOutputsParams {
                channels: vec![],
                host_platform: Subdir::Linux64,
                build_platform: Subdir::Linux64,
                variant_configuration: Some(variant_configuration),
                variant_files: None,
                work_directory: temp_dir.path().to_path_buf(),
            })
            .await
            .unwrap();

        assert_eq!(
            result.outputs[0].metadata.variant["python"],
            VariantValue::from("3.11"),
            "Python variant should come from the provided configuration"
        );
        // target_platform may or may not be in the variant map depending on
        // rattler-build version. If present, verify it matches.
        if let Some(tp) = result.outputs[0].metadata.variant.get("target_platform") {
            assert_eq!(
                tp,
                &VariantValue::from("linux-64"),
                "Target platform should match the requested platform"
            );
        }
    }

    #[tokio::test]
    async fn test_variant_configuration_overrides_variant_files() {
        let temp_dir = tempdir().unwrap();
        let recipe_path = temp_dir.path().join("recipe.yaml");
        tokio::fs::write(&recipe_path, VARIANT_RECIPE)
            .await
            .expect("Failed to write variant recipe");

        let variant_file = temp_dir.path().join("shared-variants.yaml");
        tokio::fs::write(
            &variant_file,
            r#"python:
  - "3.8"
numpy:
  - "1.22"
"#,
        )
        .await
        .expect("Failed to write shared variants");

        let mut variant_configuration = BTreeMap::new();
        variant_configuration.insert("python".to_string(), vec![VariantValue::from("3.10")]);

        let factory = RattlerBuildBackendInstantiator::new(LoggingOutputHandler::default())
            .initialize(InitializeParams {
                workspace_directory: None,
                checkout_root: None,
                source_directory: None,
                manifest_path: recipe_path,
                project_model: None,
                configuration: None,
                target_configuration: None,
                cache_directory: None,
                workspace_scratch_directory: None,
            })
            .await
            .unwrap();

        let result = factory
            .0
            .conda_outputs(CondaOutputsParams {
                channels: vec![],
                host_platform: Subdir::Linux64,
                build_platform: Subdir::Linux64,
                variant_configuration: Some(variant_configuration),
                variant_files: Some(vec![variant_file.clone()]),
                work_directory: temp_dir.path().to_path_buf(),
            })
            .await
            .unwrap();

        assert_eq!(result.outputs.len(), 1);
        let python_value = result.outputs[0]
            .metadata
            .variant
            .get("python")
            .expect("python variant present");
        assert_eq!(python_value, &VariantValue::from("3.10"));
        assert_eq!(
            result.outputs[0]
                .metadata
                .variant
                .get("numpy")
                .expect("numpy variant present from variant file"),
            &VariantValue::from("1.22")
        );
    }

    #[tokio::test]
    async fn test_variant_files_override_auto_discovered_variant() {
        let temp_dir = tempdir().unwrap();
        let recipe_path = temp_dir.path().join("recipe.yaml");
        tokio::fs::write(&recipe_path, VARIANT_RECIPE)
            .await
            .expect("Failed to write variant recipe");

        let auto_discovered_variant = temp_dir.path().join("variants.yaml");
        tokio::fs::write(
            &auto_discovered_variant,
            r#"python:
  - "3.8"
numpy:
  - "1.22"
"#,
        )
        .await
        .expect("Failed to write auto-discovered variants");

        let variant_file = temp_dir.path().join("override-variants.yaml");
        tokio::fs::write(
            &variant_file,
            r#"python:
  - "3.10"
"#,
        )
        .await
        .expect("Failed to write overriding variants");

        let factory = RattlerBuildBackendInstantiator::new(LoggingOutputHandler::default())
            .initialize(InitializeParams {
                workspace_directory: None,
                checkout_root: None,
                source_directory: None,
                manifest_path: recipe_path,
                project_model: None,
                configuration: None,
                target_configuration: None,
                cache_directory: None,
                workspace_scratch_directory: None,
            })
            .await
            .unwrap();

        let result = factory
            .0
            .conda_outputs(CondaOutputsParams {
                channels: vec![],
                host_platform: Subdir::Linux64,
                build_platform: Subdir::Linux64,
                variant_configuration: None,
                variant_files: Some(vec![variant_file.clone()]),
                work_directory: temp_dir.path().to_path_buf(),
            })
            .await
            .unwrap();

        assert_eq!(result.outputs.len(), 1);
        let variant = &result.outputs[0].metadata.variant;
        assert_eq!(
            variant
                .get("python")
                .expect("python variant present after override"),
            &VariantValue::from("3.10")
        );
        assert_eq!(
            variant
                .get("numpy")
                .expect("numpy variant present from auto-discovered file"),
            &VariantValue::from("1.22")
        );
    }

    const FAKE_RECIPE: &str = r#"
    package:
      name: foobar
      version: 0.1.0
    "#;

    #[tokio::test]
    async fn test_manifest_run_exports_are_rejected() {
        // Run-exports belong in the recipe for this backend; accepting the
        // manifest table would silently drop them from the built package.
        let tmp = tempdir().unwrap();
        let recipe_path = tmp.path().join("recipe.yaml");
        fs::write(&recipe_path, FAKE_RECIPE).unwrap();

        let run_exports = pixi_build_types::RunExports {
            weak: Some(
                [(
                    pixi_build_types::SourcePackageName::from(
                        rattler_conda_types::PackageName::new_unchecked("libzlib"),
                    ),
                    pixi_build_types::PackageSpec::Binary(Box::default()),
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        };
        let project_model = pixi_build_types::ProjectModel {
            targets: Some(pixi_build_types::Targets {
                default_target: Some(Target {
                    run_exports: Some(run_exports),
                    ..Default::default()
                }),
                conditional: None,
            }),
            ..Default::default()
        };

        let result = RattlerBuildBackendInstantiator::new(LoggingOutputHandler::default())
            .initialize(InitializeParams {
                workspace_directory: None,
                checkout_root: None,
                source_directory: None,
                manifest_path: recipe_path,
                project_model: Some(project_model),
                configuration: None,
                target_configuration: None,
                cache_directory: None,
                workspace_scratch_directory: None,
            })
            .await;
        let err = match result {
            Ok(_) => panic!("manifest-declared run-exports must be rejected"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("run-exports"),
            "unexpected error: {err}"
        );
    }

    async fn try_initialize(
        manifest_path: impl AsRef<Path>,
        config: Option<RattlerBuildBackendConfig>,
    ) -> miette::Result<RattlerBuildBackend> {
        RattlerBuildBackend::new(
            None,
            manifest_path.as_ref(),
            LoggingOutputHandler::default(),
            None,
            config.unwrap_or_default(),
        )
    }

    #[tokio::test]
    async fn test_recipe_discovery() {
        let tmp = tempdir().unwrap();
        let recipe = tmp.path().join("recipe.yaml");
        fs::write(&recipe, FAKE_RECIPE).unwrap();
        assert_eq!(
            try_initialize(&tmp.path().join("pixi.toml"), None)
                .await
                .unwrap()
                .recipe_source
                .path,
            recipe
        );
        assert_eq!(
            try_initialize(&recipe, None)
                .await
                .unwrap()
                .recipe_source
                .path,
            recipe
        );

        let tmp = tempdir().unwrap();
        let recipe = tmp.path().join("recipe.yml");
        fs::write(&recipe, FAKE_RECIPE).unwrap();
        assert_eq!(
            try_initialize(&tmp.path().join("pixi.toml"), None)
                .await
                .unwrap()
                .recipe_source
                .path,
            recipe
        );
        assert_eq!(
            try_initialize(&recipe, None)
                .await
                .unwrap()
                .recipe_source
                .path,
            recipe
        );

        let tmp = tempdir().unwrap();
        let recipe_dir = tmp.path().join("recipe");
        let recipe = recipe_dir.join("recipe.yaml");
        fs::create_dir(&recipe_dir).unwrap();
        fs::write(&recipe, FAKE_RECIPE).unwrap();
        assert_eq!(
            try_initialize(&tmp.path().join("pixi.toml"), None)
                .await
                .unwrap()
                .recipe_source
                .path,
            recipe
        );

        let tmp = tempdir().unwrap();
        let recipe_dir = tmp.path().join("recipe");
        let recipe = recipe_dir.join("recipe.yml");
        fs::create_dir(&recipe_dir).unwrap();
        fs::write(&recipe, FAKE_RECIPE).unwrap();
        assert_eq!(
            try_initialize(&tmp.path().join("pixi.toml"), None)
                .await
                .unwrap()
                .recipe_source
                .path,
            recipe
        );

        // Test custom recipe path (relative)
        let tmp = tempdir().unwrap();
        let custom_recipe = tmp.path().join("custom").join("my_recipe.yaml");
        fs::create_dir_all(custom_recipe.parent().unwrap()).unwrap();
        fs::write(&custom_recipe, FAKE_RECIPE).unwrap();
        let config = RattlerBuildBackendConfig {
            recipe: Some(PathBuf::from("custom/my_recipe.yaml")),
            ..Default::default()
        };
        assert_eq!(
            try_initialize(&tmp.path().join("pixi.toml"), Some(config))
                .await
                .unwrap()
                .recipe_source
                .path,
            custom_recipe
        );

        // Test custom recipe path overrides autodiscovery
        let tmp = tempdir().unwrap();
        let default_recipe = tmp.path().join("recipe.yaml");
        fs::write(&default_recipe, FAKE_RECIPE).unwrap();
        let custom_recipe = tmp.path().join("custom").join("recipe.yaml");
        fs::create_dir_all(custom_recipe.parent().unwrap()).unwrap();
        fs::write(&custom_recipe, FAKE_RECIPE).unwrap();
        let config = RattlerBuildBackendConfig {
            recipe: Some(PathBuf::from("custom/recipe.yaml")),
            ..Default::default()
        };
        assert_eq!(
            try_initialize(&tmp.path().join("pixi.toml"), Some(config))
                .await
                .unwrap()
                .recipe_source
                .path,
            custom_recipe
        );

        // Test custom recipe path (absolute)
        let tmp = tempdir().unwrap();
        let recipe = tmp.path().join("abs_recipe.yaml");
        fs::write(&recipe, FAKE_RECIPE).unwrap();
        let config = RattlerBuildBackendConfig {
            recipe: Some(recipe.clone()),
            ..Default::default()
        };
        assert_eq!(
            try_initialize(&tmp.path().join("pixi.toml"), Some(config))
                .await
                .unwrap()
                .recipe_source
                .path,
            recipe
        );
    }

    #[test]
    fn test_relative_path_joined() {
        use std::path::Path;
        // Simple case
        let base = Path::new("/foo/bar");
        let input = Path::new("/foo/bar/baz/qux.txt");
        assert_eq!(
            super::build_relative_glob(base, input).unwrap(),
            "baz/qux.txt"
        );
        // Same path
        let base = Path::new("/foo/bar");
        let input = Path::new("/foo/bar");
        assert_eq!(super::build_relative_glob(base, input).unwrap(), "");
        // Input not under base
        let base = Path::new("/foo/bar");
        let input = Path::new("/foo/other");
        assert_eq!(super::build_relative_glob(base, input).unwrap(), "../other");
        // Relative paths
        let base = Path::new("foo/bar");
        let input = Path::new("foo/bar/baz");
        assert_eq!(super::build_relative_glob(base, input).unwrap(), "baz");
    }

    #[test]
    #[cfg(windows)]
    fn test_relative_path_joined_windows() {
        use std::path::Path;
        let base = Path::new(r"C:\foo\bar");
        let input = Path::new(r"C:\foo\bar\baz\qux.txt");
        assert_eq!(
            super::build_relative_glob(base, input).unwrap(),
            "baz/qux.txt"
        );
        let base = Path::new(r"C:\foo\bar");
        let input = Path::new(r"C:\foo\bar");
        assert_eq!(super::build_relative_glob(base, input).unwrap(), "");
        let base = Path::new(r"C:\foo\bar");
        let input = Path::new(r"C:\foo\other");
        assert_eq!(super::build_relative_glob(base, input).unwrap(), "../other");
    }

    #[test]
    fn test_build_input_globs_with_tempdirs() {
        // Create a temp directory to act as the base
        let base_dir = tempdir().unwrap();
        let base_path = base_dir.path();

        // Case 1: source is a file in the base dir
        let recipe_path = base_path.join("recipe.yaml");
        fs::write(&recipe_path, "fake").unwrap();
        let globs = super::build_input_globs(base_path, &recipe_path, None, Vec::new()).unwrap();
        assert_eq!(globs, vec![String::from("**")]);

        // Case 2: source is a directory, with a file and a dir as package sources
        let pkg_dir = base_path.join("pkg");
        let pkg_file = pkg_dir.join("file.txt");
        let pkg_subdir = pkg_dir.join("dir");
        fs::create_dir_all(&pkg_subdir).unwrap();
        fs::write(&pkg_file, "fake").unwrap();
        let globs = super::build_input_globs(
            base_path,
            base_path,
            Some(vec![pkg_file.clone(), pkg_subdir.clone()]),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            globs,
            vec![
                String::from("**"),
                String::from("pkg/file.txt"),
                String::from("pkg/dir/**"),
            ]
        );

        // Case 3: source is a file in a subdirectory (custom recipe path)
        let custom_dir = base_path.join("custom");
        let custom_recipe = custom_dir.join("my_recipe.yaml");
        fs::create_dir_all(&custom_dir).unwrap();
        fs::write(&custom_recipe, "fake").unwrap();
        let globs = super::build_input_globs(base_path, &custom_recipe, None, Vec::new()).unwrap();
        assert_eq!(globs, vec![String::from("custom/**")]);
    }

    #[test]
    fn test_build_input_globs_two_folders_in_tempdir() {
        // Create a temp directory
        let temp = tempdir().unwrap();
        let temp_path = temp.path();

        // Create two folders: source_dir and package_source_dir
        let source_dir = temp_path.join("source");
        let package_source_dir = temp_path.join("pkgsrc");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&package_source_dir).unwrap();

        // Call build_input_globs with source_dir as source, and package_source_dir as
        // package source
        let globs = super::build_input_globs(
            temp_path,
            &source_dir,
            Some(vec![package_source_dir.clone()]),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            globs,
            vec![String::from("source/**"), String::from("pkgsrc/**")]
        );
    }

    #[test]
    fn test_build_input_globs_relative_source() {
        use std::path::PathBuf;

        // Create a temp directory to act as the base
        let base_dir = tempdir().unwrap();
        let base_path = base_dir.path();

        // Case: source is a directory, package_sources contains a relative path
        let rel_dir = PathBuf::from("rel_folder");
        let abs_rel_dir = base_path.join(&rel_dir);
        fs::create_dir_all(&abs_rel_dir).unwrap();

        // Call build_input_globs with base_path as source, and rel_dir as package
        // source (relative)
        let globs = super::build_input_globs(
            base_path,
            base_path,
            Some(vec![rel_dir.clone()]),
            Vec::new(),
        )
        .unwrap();
        // The relative path from base_path to rel_dir should be "rel_folder/**"
        assert_eq!(
            globs,
            vec![String::from("**"), String::from("rel_folder/**")]
        );
    }

    #[test]
    fn test_get_metadata_input_globs() {
        use std::path::PathBuf;
        // Case: file with name
        let manifest_root = PathBuf::from("/foo/bar");
        let path = PathBuf::from("/foo/bar/recipe.yaml");
        let globs = super::get_metadata_input_globs(&manifest_root, &path).unwrap();
        assert_eq!(globs, vec![String::from("recipe.yaml")]);
        // Case: file with no name (root)
        let manifest_root = PathBuf::from("/");
        let path = PathBuf::from("/");
        let globs = super::get_metadata_input_globs(&manifest_root, &path).unwrap();
        assert_eq!(globs, vec![String::from("**")]);
        // Case: file with .yml extension
        let manifest_root = PathBuf::from("/foo/bar");
        let path = PathBuf::from("/foo/bar/recipe.yml");
        let globs = super::get_metadata_input_globs(&manifest_root, &path).unwrap();
        assert_eq!(globs, vec![String::from("recipe.yml")]);
        // Case: file in subdir
        let manifest_root = PathBuf::from("/foo");
        let path = PathBuf::from("/foo/bar/recipe.yaml");
        let globs = super::get_metadata_input_globs(&manifest_root, &path).unwrap();
        assert_eq!(globs, vec![String::from("bar/recipe.yaml")]);
        // Case: custom recipe in nested subdir
        let manifest_root = PathBuf::from("/tmp/xxx");
        let path = PathBuf::from("/tmp/xxx/custom/my_recipe.yaml");
        let globs = super::get_metadata_input_globs(&manifest_root, &path).unwrap();
        assert_eq!(globs, vec![String::from("custom/my_recipe.yaml")]);
    }

    #[test]
    fn test_build_input_globs_includes_extra_globs() {
        // Create a temp directory to act as the base
        let base_dir = tempdir().unwrap();
        let base_path = base_dir.path();

        // Create a recipe file
        let recipe_path = base_path.join("recipe.yaml");
        fs::write(&recipe_path, "fake").unwrap();

        // Test with extra globs
        let extra_globs = vec!["custom/*.txt".to_string(), "extra/**/*.py".to_string()];
        let globs =
            super::build_input_globs(base_path, &recipe_path, None, extra_globs.clone()).unwrap();

        let contains = |needle: &str| globs.iter().any(|g| g == needle);

        // Verify that all extra globs are included in the result
        for extra_glob in &extra_globs {
            assert!(
                contains(extra_glob),
                "Result should contain extra glob: {extra_glob}"
            );
        }

        // Verify that the basic manifest glob is still present
        assert!(contains("**"));
    }
}
