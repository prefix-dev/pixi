use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    iter::once,
    ops::Deref,
    panic,
    path::{Path, PathBuf},
    rc::Rc,
    str::FromStr,
    sync::{Arc, Mutex},
};

use futures::FutureExt;

use indexmap::IndexMap;
use indicatif::ProgressBar;
use itertools::{Either, Itertools};
use ordermap::OrderSet;
use pixi_install_pypi::{LockedPypiRecord, UnresolvedPypiRecord};
use pixi_manifest::{
    EnvironmentName, HasWorkspaceManifest, PixiPlatform, PixiPlatformName, PyPiConstraints,
    SolveStrategy, pypi::pypi_options::PypiOptions,
};
use pixi_pypi_spec::PixiPypiSpec;
use pixi_record::{LockedGitUrl, PixiRecord};
use pixi_reporters::{UvReporter, UvReporterOptions};
use pixi_uv_conversions::{
    AnchorError, AsPep508Error, ConversionError, ConvertFlatIndexLocationError, GitUrlWithPrefix,
    WorkspaceAnchor, as_uv_req, configure_insecure_hosts_for_tls_bypass,
    convert_uv_requirements_to_pep508, into_pinned_git_spec, into_uv_git_reference,
    into_uv_git_sha, pypi_cache_config_settings_with_macos_deployment_target,
    pypi_options_to_build_options, pypi_options_to_index_locations, to_index_strategy,
    to_prerelease_mode, to_requirements_relative_to, to_uv_normalize, to_uv_version,
    to_version_specifiers,
};
use pypi_modifiers::{
    pypi_marker_env::{MarkerEnvironmentError, determine_marker_environment},
    pypi_tags::{PyPITagError, get_pypi_tags, is_python_record, macos_deployment_target},
};
use rattler_digest::{Md5, Sha256, parse_digest_from_hex};
use rattler_lock::{
    PackageHashes, PypiDistributionData, PypiPackageData, PypiSourceData, SourceData, UrlOrPath,
    Verbatim,
};
use typed_path::Utf8TypedPathBuf;
use url::Url;
use uv_cache_key::GitUpstreamUrl;
use uv_client::{RegistryClient, RegistryClientBuilder};
use uv_configuration::{Constraints, DependencyModifiers, Overrides};
use uv_distribution::DistributionDatabase;
use uv_distribution_types::{
    ArchiveHashOptions, BuiltDist, CanonicalFileLocation, ConfigSettings, DependencyMetadata,
    Diagnostic, Dist, ExpectedHashes, FileLocation, HashOutput, IndexCapabilities, IndexUrl, Name,
    RequirementSource, RequiresPython, Resolution, ResolvedDist, SourceDist, ToUrlError,
};
use uv_git::RepositoryReference;
use uv_install_wheel::LinkMode;
use uv_pypi_types::{Conflicts, HashAlgorithm, HashDigests, ResolutionMetadata};
use uv_requirements::LookaheadResolver;
use uv_resolver::{
    AllowedYanks, DefaultResolverProvider, FlatIndex, InMemoryIndex, Manifest, Options, Preference,
    PreferenceError, Preferences, Prerelease, PythonRequirement, ResolutionMode, ResolveError,
    Resolver, ResolverEnvironment,
};
use uv_types::{BuildContext, EmptyInstalledPackages, HashStrategy};

use crate::{
    environment::{CondaPrefixUpdated, CondaPrefixUpdaterBuildError},
    lock_file::{
        CondaPrefixUpdater, LockedPypiRecords, PixiRecordsByName, PypiPackageIdentifier,
        outdated::PypiEnvironmentBuildCache,
        records_by_name::HasNameVersion,
        resolve::{
            build_dispatch::{LazyBuildDispatch, LazyBuildDispatchError, UvBuildDispatchParams},
            resolver_provider::CondaResolverProvider,
        },
    },
    workspace::{Environment, EnvironmentVars, grouped_environment::GroupedEnvironment},
};
use pixi_command_dispatcher::CommandDispatcher;
use pixi_manifest::platform::host::host_baseline;
use pixi_uv_context::UvResolutionContext;

#[derive(Debug, thiserror::Error)]
#[error("invalid {1} hash '{0}'")]
pub struct InvalidHash(String, String);

fn parse_hashes_from_hash_vec(hashes: &HashDigests) -> Result<Option<PackageHashes>, InvalidHash> {
    let mut sha256 = None;
    let mut md5 = None;

    for hash in hashes.iter() {
        match hash.algorithm() {
            HashAlgorithm::Sha256 => {
                sha256 = Some(hash.digest().to_string());
            }
            HashAlgorithm::Md5 => {
                md5 = Some(hash.digest().to_string());
            }
            HashAlgorithm::Sha384 | HashAlgorithm::Sha512 | HashAlgorithm::Blake2b256 => {
                // We do not support these algorithms
            }
        }
    }

    match (sha256, md5) {
        (Some(sha256), None) => Ok(Some(PackageHashes::Sha256(
            parse_digest_from_hex::<Sha256>(&sha256)
                .ok_or_else(|| InvalidHash(sha256.clone(), "sha256".to_string()))?,
        ))),
        (None, Some(md5)) => Ok(Some(PackageHashes::Md5(
            parse_digest_from_hex::<Md5>(&md5)
                .ok_or_else(|| InvalidHash(md5.clone(), "md5".to_string()))?,
        ))),
        (Some(sha256), Some(md5)) => Ok(Some(PackageHashes::Md5Sha256(
            parse_digest_from_hex::<Md5>(&md5)
                .ok_or_else(|| InvalidHash(md5.clone(), "md5".to_string()))?,
            parse_digest_from_hex::<Sha256>(&sha256)
                .ok_or_else(|| InvalidHash(sha256.clone(), "sha256".to_string()))?,
        ))),
        (None, None) => Ok(None),
    }
}

type CondaPythonPackages = HashMap<uv_normalize::PackageName, (PixiRecord, PypiPackageIdentifier)>;

/// Prints the number of overridden uv PyPI package requests
fn print_overridden_requests(package_requests: &HashMap<uv_normalize::PackageName, u32>) {
    if !package_requests.is_empty() {
        // Print package requests in form of (PackageName, NumRequest)
        let package_requests = package_requests
            .iter()
            .map(|(name, value)| format!("[{name}: {value}]"))
            .collect::<Vec<_>>()
            .join(",");
        tracing::debug!("overridden uv PyPI package requests [name: amount]: {package_requests}");
    } else {
        tracing::debug!("no uv PyPI package requests overridden by locked conda dependencies");
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum SolveError {
    #[error("failed to resolve pypi dependencies")]
    NoSolution {
        source: Box<uv_resolver::NoSolutionError>,
        #[help]
        advice: Option<String>,
    },
    #[error("failed to resolve pypi dependencies")]
    Other(#[from] ResolveError),
    #[error("build dispatch initialization failed")]
    BuildDispatchPanic {
        #[source]
        #[diagnostic_source]
        source: LazyBuildDispatchError,
        /// Help carried over from the underlying diagnostic (e.g. the
        /// `CONDA_OVERRIDE_*` hints for an unsupported platform), kept separate
        /// so miette renders it as its own help section.
        #[help]
        help: Option<String>,
    },
    #[error("unexpected panic during PyPI resolution: {message}")]
    GeneralPanic { message: String },

    #[error(transparent)]
    LookAhead(uv_requirements::Error),

    #[error("git archive dependency '{name}' is not supported")]
    UnsupportedGitArchive {
        name: String,
        #[source]
        source: uv_requirements::Error,
    },

    #[error(transparent)]
    #[diagnostic(transparent)]
    Locking(#[from] LockPypiPackagesError),

    #[error("failed to extract python packages from conda metadata")]
    CondaPythonPackages(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("no Python interpreter found in the dependencies")]
    #[diagnostic(help("Try `pixi add python`."))]
    NoPythonInterpreter,

    #[error("workspace does not define a platform named '{0}'")]
    UnknownPlatform(PixiPlatformName),

    #[error(transparent)]
    #[diagnostic(transparent)]
    MarkerEnvironment(#[from] MarkerEnvironmentError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Tags(#[from] PyPITagError),

    #[error(transparent)]
    Requirement(AsPep508Error),

    #[error("failed to convert dependency override '{name}' to a uv requirement")]
    DependencyOverride {
        name: String,
        #[source]
        source: AsPep508Error,
    },

    #[error("failed to convert pypi constraint '{name}' to a uv requirement")]
    PypiConstraint {
        name: String,
        #[source]
        source: AsPep508Error,
    },

    #[error(transparent)]
    PythonVersion(#[from] uv_pep440::VersionParseError),

    #[error("error creating version specifier for python version")]
    PythonVersionSpecifier(#[source] uv_pep440::VersionSpecifierBuildError),

    #[error(transparent)]
    IndexLocations(#[from] ConvertFlatIndexLocationError),

    #[error(transparent)]
    BuildOptions(#[from] uv_normalize::InvalidNameError),

    #[error(transparent)]
    RegistryClient(#[from] uv_client::ClientBuildError),

    #[error(transparent)]
    FlatIndex(#[from] uv_client::FlatIndexError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CondaPrefixUpdater(#[from] CondaPrefixUpdaterBuildError),

    #[error(transparent)]
    Constraints(#[from] ConversionError),

    #[error(transparent)]
    Preferences(#[from] PixiPreferencesError),
}

#[derive(Debug, thiserror::Error)]
pub enum PixiPreferencesError {
    #[error(transparent)]
    Conversion(#[from] ConversionError),
    #[error(transparent)]
    Preference(#[from] PreferenceError),

    #[error(transparent)]
    OidParse(#[from] uv_git_types::OidParseError),

    #[error(transparent)]
    GitUrlParse(#[from] uv_git_types::GitUrlParseError),
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum LockPypiPackagesError {
    #[error("cannot get wheel metadata")]
    WheelMetadata(#[source] uv_client::Error),

    #[error(transparent)]
    BuildWheelMetadata(#[from] uv_distribution::Error),

    #[error("cannot parse hashes for registry dist")]
    RegistryDistHashes(#[source] InvalidHash),

    #[error("cannot parse hashes for sdist")]
    SdistHashes(#[source] InvalidHash),

    #[error("cannot convert registry dist")]
    RegistryDistLocation(#[source] GetUrlOrPathError),

    #[error("cannot convert registry sdist")]
    RegistrySdistLocation(#[source] GetUrlOrPathError),

    #[error("cannot create direct url")]
    DirectUrl(#[source] url::ParseError),

    #[error(transparent)]
    Anchor(#[from] AnchorError),

    #[error("git archive dependency '{0}' is not supported")]
    UnsupportedGitArchive(String),

    #[error("cannot convert version")]
    Version(#[source] pep440_rs::VersionParseError),

    #[error("cannot convert name")]
    Name(#[source] pep508_rs::InvalidNameError),

    #[error(transparent)]
    Conversion(#[from] ConversionError),
}

/// Creates a custom `SolveError` from a `ResolveError`.
/// to add some extra information about locked conda packages
fn create_solve_error(
    error: ResolveError,
    conda_python_packages: &CondaPythonPackages,
) -> SolveError {
    match error {
        ResolveError::NoSolution(no_solution) => {
            let packages: HashSet<_> = no_solution.packages().collect();
            let conflicting_packages: Vec<String> = conda_python_packages
                .iter()
                .filter_map(|(pypi_name, (_, pypi_identifier))| {
                    if packages.contains(pypi_name) {
                        Some(format!(
                            "{}=={}",
                            pypi_identifier.name.as_source(),
                            pypi_identifier.version
                        ))
                    } else {
                        None
                    }
                })
                .collect();

            let advice = if conflicting_packages.is_empty() {
                None
            } else {
                Some(format!(
                    "The following PyPI packages have been pinned by the conda solve, and this version may be causing a conflict:\n{}
See https://pixi.sh/latest/concepts/conda_pypi/#pinned-package-conflicts for more information.",
                    conflicting_packages.join("\n")
                ))
            };

            SolveError::NoSolution {
                source: no_solution,
                advice,
            }
        }
        _ => SolveError::Other(error),
    }
}

#[allow(clippy::too_many_arguments, clippy::result_large_err)]
pub async fn resolve_pypi(
    context: UvResolutionContext,
    pypi_options: &PypiOptions,
    dependencies: IndexMap<uv_normalize::PackageName, OrderSet<PixiPypiSpec>>,
    pypi_constraints: PyPiConstraints,
    locked_pixi_records: &[PixiRecord],
    locked_pypi_packages: &[UnresolvedPypiRecord],
    platform: PixiPlatformName,
    pb: &ProgressBar,
    project_root: &Path,
    command_dispatcher: CommandDispatcher,
    repodata_building_records: Result<
        Arc<PixiRecordsByName>,
        Box<dyn miette::Diagnostic + Send + Sync>,
    >,
    project_env_vars: HashMap<EnvironmentName, EnvironmentVars>,
    environment: Environment<'_>,
    disallow_install_conda_prefix: bool,
    exclude_newer: uv_resolver::ExcludeNewer,
    solve_strategy: SolveStrategy,
    build_cache: Arc<PypiEnvironmentBuildCache>,
    link_mode: LinkMode,
) -> Result<(LockedPypiRecords, Option<CondaPrefixUpdated>), SolveError> {
    // Solve python packages
    pb.set_message("resolving pypi dependencies");

    // Determine which pypi packages are already installed as conda package.
    PypiPackageIdentifier::trace_legacy_purl_fallbacks(
        locked_pixi_records.iter().filter_map(PixiRecord::as_binary),
    );
    let conda_python_packages = locked_pixi_records
        .iter()
        .flat_map(|record| {
            let result = match record {
                PixiRecord::Binary(repodata_record) => {
                    PypiPackageIdentifier::from_repodata_record(repodata_record)
                }
                PixiRecord::Source(source_record) => {
                    PypiPackageIdentifier::from_package_record(source_record.package_record())
                }
            };

            result.map_or_else(
                |err| Either::Right(once(Err(err))),
                |identifiers| {
                    Either::Left(identifiers.into_iter().map(|i| Ok((record.clone(), i))))
                },
            )
        })
        .map_ok(|(record, p)| {
            Ok((
                uv_normalize::PackageName::from_str(p.name.as_normalized().as_ref())?,
                (record.clone(), p),
            ))
        })
        .collect::<Result<Result<HashMap<_, _>, uv_normalize::InvalidNameError>, _>>()
        .map_err(|e| SolveError::CondaPythonPackages(Box::new(e)))?
        .map_err(|e| SolveError::CondaPythonPackages(Box::new(e)))?;

    if !conda_python_packages.is_empty() {
        tracing::info!(
            "the following python packages are assumed to be installed by conda: {conda_python_packages}",
            conda_python_packages = conda_python_packages
                .values()
                .format_with(", ", |(_, p), f| f(&format_args!(
                    "{name} {version}",
                    name = p.name.as_source(),
                    version = p.version
                )))
                .to_string()
        );
    } else {
        tracing::info!("there are no python packages installed by conda");
    }

    // Build a lookup map of original git references before consuming dependencies.
    // This is used later to preserve branch/tag info in the lock file that uv normalizes away.
    let original_git_references = dependencies
        .iter()
        .filter_map(|(name, specs)| {
            specs.iter().find_map(|spec| {
                spec.source
                    .as_git()
                    .and_then(|git_spec| git_spec.rev.clone())
                    .map(|rev| (name.clone(), rev))
            })
        })
        .collect();

    // Determine git references of packages that are being resolved afresh (not locked).
    // If a package is targeted for update, its git repository should not be pre-populated
    // with a stale commit from another locked package sharing the same repository.
    let locked_package_names: std::collections::HashSet<uv_normalize::PackageName> =
        locked_pypi_packages
            .iter()
            .filter_map(|r| to_uv_normalize(r.name()).ok())
            .collect();

    let unlocked_git_references: std::collections::HashSet<RepositoryReference> = dependencies
        .iter()
        .filter(|(name, _)| !locked_package_names.contains(name))
        .flat_map(|(_, specs)| {
            specs.iter().filter_map(|spec| {
                let git_spec = spec.source.as_git()?;
                let git_url = GitUrlWithPrefix::from(&git_spec.git);
                let repository_url = GitUpstreamUrl::new(git_url.to_display_safe_url());
                let git_ref = git_spec
                    .rev
                    .as_ref()
                    .map(|rev| into_uv_git_reference(rev.clone().into()))
                    .unwrap_or(uv_git_types::GitReference::DefaultBranch);
                Some(RepositoryReference {
                    url: repository_url,
                    reference: git_ref,
                })
            })
        })
        .collect();

    // Pre-populate the git resolver with locked git references.
    // This ensures that when uv resolves git dependencies, it will find the cached commit
    // and not panic in `url_to_precise` function.
    for package_data in locked_pypi_packages {
        if let Some(location) = package_data.as_package_data().location().as_url()
            && LockedGitUrl::is_locked_git_url(location)
        {
            let locked_url = LockedGitUrl::new(location.clone());
            if let Ok(pinned_git_spec) = locked_url.to_pinned_git_spec() {
                // Convert pixi types to uv types and insert into the git resolver
                // pixi_spec::GitReference -> pixi_git::git::GitReference -> uv_git_types::GitReference
                let pixi_git_ref = pinned_git_spec.source.reference.clone().into();

                let uv_reference = into_uv_git_reference(pixi_git_ref);
                let uv_sha = into_uv_git_sha(pinned_git_spec.source.commit);

                let display_safe_url = uv_redacted::SafeUrl::from_url(pinned_git_spec.git.clone());

                let repository_url = GitUpstreamUrl::new(display_safe_url);
                let reference = RepositoryReference {
                    url: repository_url,
                    reference: uv_reference,
                };

                if unlocked_git_references.contains(&reference) {
                    tracing::debug!(
                        "skipping pre-populating git resolver for {:?} because it is targeted for update",
                        reference
                    );
                    continue;
                }

                tracing::debug!("pre-populating git resolver: {:?} -> {}", reference, uv_sha);
                context.shared_state.git().insert(reference, uv_sha);
            }
        }
    }

    // Determine the python interpreter that is installed as part of the conda
    // packages.
    let python_record = locked_pixi_records
        .iter()
        .find(|r| is_python_record(r))
        .ok_or(SolveError::NoPythonInterpreter)?;

    // Construct the marker environment for the target platform
    let pixi_platform = environment
        .workspace_manifest()
        .workspace
        .platform_by_name(&platform)
        .ok_or_else(|| SolveError::UnknownPlatform(platform.clone()))?;
    let marker_environment = determine_marker_environment(pixi_platform, python_record.as_ref())?;

    // Keep package-specific file prefixes only for active requirements.
    let mut requirements = Vec::with_capacity(dependencies.len());
    let mut explicit_indexes = Vec::new();
    for (name, specs) in &dependencies {
        for spec in specs {
            let req =
                as_uv_req(spec, name.as_ref(), project_root).map_err(SolveError::Requirement)?;
            if !req.evaluate_markers(Some(&marker_environment), &req.extras) {
                continue;
            }

            // Preserve the manifest metadata that uv's requirement URL omits.
            if !context.proxy_indexes.is_empty()
                && let Some(index) = spec.registry_index()
            {
                explicit_indexes.push(index.route());
            }
            requirements.push(req);
        }
    }

    // Determine the tags for this particular solve.
    let tags = get_pypi_tags(pixi_platform, python_record.as_ref())?;

    // We need to setup both an interpreter and a requires_python specifier.
    // The interpreter is used to (potentially) build the wheel, and the
    // requires_python specifier is used to determine the python version of the
    // wheel. So make sure the interpreter does not touch the solve parts of
    // this function
    // A python-3.10.6-xxx.conda package record becomes a "==3.10.6.*" requires python specifier.
    let python_specifier = uv_pep440::VersionSpecifier::from_version(
        uv_pep440::Operator::EqualStar,
        uv_pep440::Version::from_str(
            &python_record
                .version()
                .expect("python record always has a version")
                .as_str(),
        )?,
    )
    .map_err(SolveError::PythonVersionSpecifier)?;

    let requires_python =
        RequiresPython::from_specifiers(uv_pep440::VersionSpecifiers::from(python_specifier));
    tracing::debug!(
        "using requires-python specifier (this may differ from the above): {}",
        requires_python
    );

    let index_strategy = to_index_strategy(pypi_options.index_strategy.as_ref());

    let dependency_overrides = pypi_options
        .dependency_overrides
        .as_ref()
        .map(|overrides| {
            overrides
                .iter()
                .map(|(name, spec)| {
                    as_uv_req(spec, name.as_normalized().as_ref(), project_root).map_err(|source| {
                        SolveError::DependencyOverride {
                            name: name.as_source().to_string(),
                            source,
                        }
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();

    let pypi_constraints = pypi_constraints
        .iter_specs()
        .map(|(name, spec)| {
            as_uv_req(spec, name.as_normalized().as_ref(), project_root).map_err(|source| {
                SolveError::PypiConstraint {
                    name: name.as_source().to_string(),
                    source,
                }
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let index_locations = pypi_options_to_index_locations(
        pypi_options,
        project_root,
        &context.proxy_indexes,
        explicit_indexes.into_iter(),
    )?;

    // Create build options
    let build_options = pypi_options_to_build_options(
        &pypi_options.no_build.clone().unwrap_or_default(),
        &pypi_options.no_binary.clone().unwrap_or_default(),
    )?;

    // Configure insecure hosts for TLS verification bypass
    let allow_insecure_hosts = configure_insecure_hosts_for_tls_bypass(
        context.allow_insecure_host.clone(),
        context.tls_no_verify,
        &index_locations,
    );

    let registry_client = {
        let base_client_builder =
            context.base_client_builder(allow_insecure_hosts, context.connectivity);

        let mut uv_client_builder =
            RegistryClientBuilder::new(base_client_builder, context.cache.clone())
                .index_locations(index_locations.clone())
                .index_strategy(index_strategy)
                .markers(&marker_environment);

        for p in &context.proxies {
            uv_client_builder = uv_client_builder.proxy(p.clone())
        }

        Arc::new(uv_client_builder.build()?)
    };

    // Lock-time resolution creates the lock file; there are no locked
    // digests to verify against yet.
    let flat_index = FlatIndex::load(&registry_client, &context.cache, &index_locations).await?;

    let resolution_mode = match solve_strategy {
        SolveStrategy::Highest => ResolutionMode::Highest,
        SolveStrategy::Lowest => ResolutionMode::Lowest,
        SolveStrategy::LowestDirect => ResolutionMode::LowestDirect,
    };

    let prerelease_mode = to_prerelease_mode(pypi_options.prerelease_mode.as_ref());

    // Hi maintainers! For anyone coming here, if you expose any additional `uv`
    // options, similar to `index_strategy`, make sure to include them in this
    // struct as well instead of relying on the default. Otherwise there be
    // panics.
    let options = Options {
        resolution_mode,
        prerelease: Prerelease {
            global: prerelease_mode,
            ..Prerelease::default()
        },
        index_strategy,
        build_options: build_options.clone(),
        exclude_newer: exclude_newer.clone(),
        ..Options::default()
    };

    let dependency_metadata = DependencyMetadata::default();

    // Source-build metadata is independent of the conda environment, so do not
    // include the conda fingerprint here. Only include cache discriminators that
    // affect the wheel artifact itself.
    let config_settings = ConfigSettings::default();
    let deployment_target = macos_deployment_target(pixi_platform);
    let cache_config_settings = pypi_cache_config_settings_with_macos_deployment_target(
        &config_settings,
        deployment_target.as_deref(),
    );
    let hash_strategy = HashStrategy::default();
    let build_params = UvBuildDispatchParams::new(
        &registry_client,
        &context.cache,
        &index_locations,
        &flat_index,
        &dependency_metadata,
        &config_settings,
        &build_options,
        &hash_strategy,
    )
    .with_index_strategy(index_strategy)
    .with_exclude_newer(options.exclude_newer.clone())
    .with_capabilities(context.capabilities.clone())
    .with_workspace_cache(context.workspace_cache.clone())
    // Create a forked shared state that condains the in-memory index.
    // We need two in-memory indexes, one for the build dispatch and one for the
    // resolver. because we manually override requests for the resolver,
    // but we don't want to override requests for the build dispatch.
    //
    // The BuildDispatch might resolve or install when building wheels which will be
    // mostly with build isolation. In that case we want to use fresh
    // non-tampered requests.
    .with_shared_state(context.shared_state.fork().into_inner())
    .with_no_sources(context.no_sources.clone())
    .with_concurrency(context.concurrency.clone())
    .with_link_mode(link_mode)
    .with_cache_config_settings(&cache_config_settings);

    // Use cached build dispatch dependencies
    let lazy_build_dispatch_deps = &build_cache.lazy_build_dispatch_deps;

    let last_error = Arc::new(Mutex::new(None));

    // Use cached conda_prefix_updater if available, otherwise create new
    let conda_prefix_updater = build_cache
        .conda_prefix_updater
        .get_or_try_init(|| {
            // The conda prefix has to run on the current system; cross-platform
            // pypi resolves still need a local Python to compute wheel tags. Fall
            // back to a bare current-subdir platform when no declared workspace
            // platform matches this machine.
            let host_platform;
            let prefix_platform: &PixiPlatform = match environment.best_declared_platform() {
                Some(p) => p,
                None => {
                    host_platform = host_baseline();
                    &host_platform
                }
            };
            let group = GroupedEnvironment::Environment(environment.clone());
            let virtual_packages = environment.virtual_packages(prefix_platform);

            CondaPrefixUpdater::builder(
                group,
                prefix_platform.clone(),
                virtual_packages,
                command_dispatcher,
            )
            .finish()
        })?
        .clone();

    let lazy_build_dispatch = LazyBuildDispatch::new(
        build_params,
        conda_prefix_updater,
        project_env_vars,
        environment,
        repodata_building_records.map(|r| r.records.clone()),
        pypi_options.no_build_isolation.clone(),
        lazy_build_dispatch_deps,
        None,
        deployment_target,
        disallow_install_conda_prefix,
        Arc::clone(&last_error),
    );

    // Constrain the conda packages to the specific python packages
    let constraints = conda_python_packages
        .values()
        .map(|(_, p)| {
            // Create pep440 version from the conda version
            let specifier = uv_pep440::VersionSpecifier::from_version(
                uv_pep440::Operator::Equal,
                to_uv_version(&p.version)?,
            )?;

            // Only one requirement source and we just assume that's a PyPI source
            let source = RequirementSource::Registry {
                specifier: specifier.into(),
                index: None,
                conflict: None,
            };

            Ok::<_, ConversionError>(uv_distribution_types::Requirement {
                name: to_uv_normalize(p.name.as_normalized())?,
                extras: vec![].into(),
                marker: Default::default(),
                source,
                groups: Default::default(),
                scope: Default::default(),
                origin: None,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    // Create preferences from the locked pypi packages
    // This will ensure minimal lock file updates
    let preferences = locked_pypi_packages
        .iter()
        .map(|record| {
            let Some(version) = record.version() else {
                return Ok(None);
            };
            let requirement = uv_pep508::Requirement {
                name: to_uv_normalize(record.name())?,
                extras: Vec::new().into(),
                version_or_url: Some(uv_pep508::VersionOrUrl::VersionSpecifier(
                    uv_pep440::VersionSpecifiers::from(
                        uv_pep440::VersionSpecifier::equals_version(to_uv_version(version)?),
                    ),
                )),
                marker: uv_pep508::MarkerTree::TRUE,
                origin: None,
            };

            // For git packages, we don't add them as preferences.
            // because they are resolved based on the reference (branch/tag/rev) in the manifest.
            // This matches how uv handles git dependencies - it doesn't try to pin them via preferences.
            // The git resolver cache (pre-populated above) ensures the locked commit is preferred.
            if let Some(location) = record.as_package_data().location().as_url()
                && LockedGitUrl::is_locked_git_url(location)
            {
                // Skip git packages - they'll be resolved based on manifest reference
                // with the cached commit from the git resolver
                return Ok(None);
            }

            // Create preference for registry and URL packages
            let named = uv_requirements_txt::RequirementsTxtRequirement::Named(requirement);
            let entry = uv_requirements_txt::RequirementEntry {
                requirement: named,
                hashes: Default::default(),
            };

            Ok(Preference::from_entry(entry)?)
        })
        .filter_map(|pref| pref.transpose())
        .collect::<Result<Vec<_>, PixiPreferencesError>>()?;

    let resolver_env = ResolverEnvironment::specific(marker_environment.clone().into());

    let constraints =
        Constraints::from_requirements(constraints.into_iter().chain(pypi_constraints));

    // Pixi does not exclude any dependencies.
    let modifiers = DependencyModifiers::new(
        Overrides::from_requirements(dependency_overrides),
        uv_configuration::Excludes::default(),
    );

    // Wrap the resolution in panic catching to handle conda prefix initialization failures
    // This includes both lookahead resolution and main resolution since both use lazy_build_dispatch
    let package_requests = Rc::new(RefCell::new(Default::default()));

    let resolution_future = panic::AssertUnwindSafe(async {
        let lookahead_index = InMemoryIndex::default();
        // uv 0.11.4 changed `LookaheadResolver::resolve` to return both the
        // lookaheads and a hash strategy refined by what it discovered along
        // the way. We adopt the refined strategy for the downstream resolver
        // matching uv's own `pip` flow.
        let (lookaheads, hash_strategy) = Box::pin(
            LookaheadResolver::new(
                &requirements,
                &constraints,
                &modifiers,
                &hash_strategy,
                &lookahead_index,
                DistributionDatabase::new(
                    &registry_client,
                    &lazy_build_dispatch,
                    context.concurrency.downloads_semaphore.clone(),
                ),
            )
            .with_reporter(UvReporter::new_arc(
                UvReporterOptions::new().with_existing(pb.clone()),
            ))
            .resolve(&resolver_env),
        )
        .await
        .map_err(|err| match &err {
            uv_requirements::Error::Dist(_, dist, _)
                if matches!(
                    dist.as_ref(),
                    Dist::Built(BuiltDist::GitPath(_)) | Dist::Source(SourceDist::GitPath(_))
                ) =>
            {
                SolveError::UnsupportedGitArchive {
                    name: dist.name().to_string(),
                    source: err,
                }
            }
            _ => SolveError::LookAhead(err),
        })?;

        // Move manifest and provider setup inside catch_unwind
        let manifest = Manifest::new(
            requirements,
            constraints,
            modifiers,
            Preferences::from_iter(preferences, &resolver_env),
            None,
            Default::default(),
            uv_resolver::Exclusions::default(),
            lookaheads,
        );

        let provider_tags = tags.clone();
        let fallback_provider = DefaultResolverProvider::new(
            DistributionDatabase::new(
                &registry_client,
                &lazy_build_dispatch,
                context.concurrency.downloads_semaphore.clone(),
            ),
            &flat_index,
            Some(&provider_tags),
            &requires_python,
            AllowedYanks::from_manifest(&manifest, &resolver_env, options.dependency_mode),
            &hash_strategy,
            options.exclude_newer.clone(),
            &index_locations,
            &build_options,
            &context.capabilities,
            None,
        );

        let provider = CondaResolverProvider {
            fallback: fallback_provider,
            conda_python_identifiers: &conda_python_packages,
            package_requests: package_requests.clone(),
        };

        // We need a new in-memory index for the resolver so that it does not conflict
        // with the build dispatch one. As we have noted in the comment above.
        let resolver_in_memory_index = InMemoryIndex::default();
        let resolver = Resolver::new_custom_io(
            manifest,
            options,
            &hash_strategy,
            resolver_env,
            &marker_environment,
            Some(tags),
            &PythonRequirement::from_marker_environment(
                &marker_environment,
                requires_python.clone(),
            ),
            Conflicts::default(),
            &resolver_in_memory_index,
            context.shared_state.git(),
            &context.capabilities,
            &index_locations,
            provider,
            EmptyInstalledPackages,
        )
        .with_reporter(UvReporter::new_arc(
            UvReporterOptions::new().with_existing(pb.clone()),
        ));

        let resolution = Box::pin(resolver.resolve())
            .await
            .map_err(|e| create_solve_error(e, &conda_python_packages))?;

        let resolution = Resolution::from(resolution);

        // Print the overridden package requests
        print_overridden_requests(package_requests.borrow().deref());

        // Print any diagnostics
        for diagnostic in resolution.diagnostics() {
            tracing::warn!("{}", diagnostic.message());
        }

        let locked_packages = lock_pypi_packages(
            conda_python_packages,
            &lazy_build_dispatch,
            &registry_client,
            resolution,
            &context.capabilities,
            context.concurrency.downloads_semaphore.clone(),
            project_root,
            &original_git_references,
        )
        .await?;

        let conda_task = lazy_build_dispatch.conda_task;

        Ok::<_, SolveError>((locked_packages, conda_task))
    });

    // We try to distinguish between build dispatch panics and any other panics that occur
    let (locked_packages, conda_task) = match resolution_future.catch_unwind().await {
        Ok(result) => result?,
        Err(panic_payload) => {
            // Try to get the stored initialization error from the last_error holder
            let stored_error = last_error.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(stored_error) = stored_error {
                // The inner diagnostic's help (e.g. the `CONDA_OVERRIDE_*` hints for an
                // unsupported platform) is carried across in a separate field so
                // miette renders it in the top-level help section while preserving
                // the full causal chain from `stored_error`.
                let help = miette::Diagnostic::help(&stored_error).map(|help| help.to_string());
                return Err(SolveError::BuildDispatchPanic {
                    source: stored_error,
                    help,
                });
            } else {
                // Use the original panic message for general panics
                let panic_message = if let Some(s) = panic_payload.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(&s) = panic_payload.downcast_ref::<&str>() {
                    s.to_string()
                } else {
                    "unknown panic occurred during PyPI resolution".to_string()
                };

                return Err(SolveError::GeneralPanic {
                    message: panic_message,
                });
            }
        }
    };

    Ok((locked_packages, conda_task))
}

#[derive(Debug, thiserror::Error)]
pub enum GetUrlOrPathError {
    #[error("expected absolute path found: {path}", path = .0.display())]
    InvalidAbsolutePath(PathBuf),
    #[error("invalid base url: {0}")]
    InvalidBaseUrl(String),
    #[error("cannot join these urls {0} + {1}")]
    CannotJoin(String, String),
    #[error("expected path found: {0}")]
    ExpectedPath(String),
    #[error("invalid URL")]
    InvalidUrl(#[from] ToUrlError),
}

/// Get the UrlOrPath from the index url and file location
/// This will be used to handle the case of a source or built distribution
/// coming from a registry index or a `--find-links` path
fn get_url_or_path(
    index_url: &IndexUrl,
    file_location: &CanonicalFileLocation,
    abs_project_root: &Path,
) -> Result<UrlOrPath, GetUrlOrPathError> {
    const RELATIVE_BASE: &str = "./";
    match index_url {
        // This is the case where the registry index is a PyPI index
        // or an URL
        IndexUrl::Pypi(_) | IndexUrl::Url(_) => {
            let url = match file_location {
                // Normal case, can be something like:
                // https://files.pythonhosted.org/packages/12/90/3c9ff0512038035f59d279fddeb79f5f1eccd8859f06d6163c58798b9487/certifi-2024.8.30-py3-none-any.whl
                FileLocation::AbsoluteUrl { 0: url, .. } => {
                    UrlOrPath::Url(Url::from_str(url.as_ref()).map_err(|_| {
                        GetUrlOrPathError::InvalidAbsolutePath(PathBuf::from(url.to_string()))
                    })?)
                }
                // This happens when it is relative to the non-standard index
                // because we only lock absolute URLs, we need to join with the base
                FileLocation::RelativeUrl {
                    0: base,
                    1: relative,
                    ..
                } => {
                    let base = Url::from_str(base)
                        .map_err(|_| GetUrlOrPathError::InvalidBaseUrl(base.to_string()))?;
                    let url = base.join(relative).map_err(|_| {
                        GetUrlOrPathError::CannotJoin(base.to_string(), relative.to_string())
                    })?;
                    UrlOrPath::Url(url)
                }
            };
            Ok(url)
        }
        // From observation this is the case where the index is a `--find-links` path
        // i.e a path to a directory. This is not a PyPI index, but a directory or a file with links
        // to wheels
        IndexUrl::Path(_) => {
            let url = match file_location {
                // Okay we would have something like:
                // file:///home/user/project/dist/certifi-2024.8.30-py3-none-any.whl
                FileLocation::AbsoluteUrl { 0: url, .. } => {
                    // Convert to a relative path from the base path
                    let absolute = url
                        .to_url()?
                        .to_file_path()
                        .map_err(|_| GetUrlOrPathError::ExpectedPath(url.to_string()))?;
                    // !IMPORTANT! We need to strip the base path from the absolute path
                    // not the path returned by the uv solver. Why? Because we need the path
                    // relative to the project root, **not** the path relative
                    // to the --find-links path. This is because during
                    // installation we do something like: `project_root.join(relative_path)`
                    let relative = absolute.strip_prefix(abs_project_root);
                    let path = match relative {
                        // Apparently, we can make it relative to the project root
                        Ok(relative) => PathBuf::from_str(RELATIVE_BASE)
                            .map_err(|_| {
                                GetUrlOrPathError::ExpectedPath(RELATIVE_BASE.to_string())
                            })?
                            .join(relative),
                        // We can't make it relative to the project root
                        // so we just return the absolute path
                        Err(_) => absolute,
                    };
                    UrlOrPath::Path(Utf8TypedPathBuf::from(path.to_string_lossy().to_string()))
                }
                // This happens when it is relative to the non-standard index
                // location on disk.
                FileLocation::RelativeUrl {
                    0: base,
                    1: relative,
                    ..
                } => {
                    // base is a file:// url, but we need to convert it to a path
                    // This is the same logic as the `AbsoluteUrl` case
                    // basically but we just make an absolute path first
                    let base = Url::from_str(base)
                        .map_err(|_| GetUrlOrPathError::InvalidBaseUrl(base.to_string()))?;
                    let base = base
                        .to_file_path()
                        .map_err(|_| GetUrlOrPathError::ExpectedPath(base.to_string()))?;

                    let relative = PathBuf::from_str(relative)
                        .map_err(|_| GetUrlOrPathError::ExpectedPath(relative.to_string()))?;
                    let absolute = base.join(relative);

                    let relative = absolute.strip_prefix(abs_project_root);
                    let path = match relative {
                        Ok(relative) => PathBuf::from_str(RELATIVE_BASE)
                            .map_err(|_| {
                                GetUrlOrPathError::ExpectedPath(RELATIVE_BASE.to_string())
                            })?
                            .join(relative),
                        Err(_) => absolute,
                    };
                    UrlOrPath::Path(Utf8TypedPathBuf::from(path.to_string_lossy().to_string()))
                }
            };
            Ok(url)
        }
    }
}

/// Create a vector of locked packages from a resolution
#[allow(clippy::too_many_arguments)]
async fn lock_pypi_packages(
    conda_python_packages: CondaPythonPackages,
    pixi_build_dispatch: &LazyBuildDispatch<'_>,
    registry_client: &Arc<RegistryClient>,
    resolution: Resolution,
    index_capabilities: &IndexCapabilities,
    downloads_semaphore: Arc<tokio::sync::Semaphore>,
    abs_project_root: &Path,
    original_git_references: &HashMap<uv_normalize::PackageName, pixi_spec::GitReference>,
) -> Result<LockedPypiRecords, LockPypiPackagesError> {
    let mut locked_packages = Vec::with_capacity(resolution.len());
    let database =
        DistributionDatabase::new(registry_client, pixi_build_dispatch, downloads_semaphore);
    for dist in resolution.distributions() {
        // If this refers to a conda package we can skip it
        if conda_python_packages.contains_key(dist.name()) {
            continue;
        }

        match dist {
            // Ignore installed distributions
            ResolvedDist::Installed { .. } => {
                continue;
            }

            ResolvedDist::Installable { dist, .. } => match &**dist {
                Dist::Built(dist) => {
                    fn wheel(
                        metadata: ResolutionMetadata,
                        location: UrlOrPath,
                        hash: Option<PackageHashes>,
                        index_url: Option<Url>,
                    ) -> Result<LockedPypiRecord, LockPypiPackagesError> {
                        let locked_version =
                            pep440_rs::Version::from_str(&metadata.version.to_string())
                                .map_err(LockPypiPackagesError::Version)?;
                        Ok(
                            UnresolvedPypiRecord::from(PypiPackageData::Distribution(Box::new(
                                PypiDistributionData {
                                    name: pep508_rs::PackageName::new(metadata.name.to_string())
                                        .map_err(LockPypiPackagesError::Name)?,
                                    hash,
                                    index_url,
                                    location: Verbatim::new(location),
                                    version: locked_version.clone(),
                                    requires_python: metadata
                                        .requires_python
                                        .map(|r| to_version_specifiers(&r))
                                        .transpose()?,
                                    requires_dist: convert_uv_requirements_to_pep508(
                                        metadata.requires_dist.iter(),
                                    )?,
                                },
                            )))
                            .lock(locked_version),
                        )
                    }

                    let metadata = registry_client
                        .wheel_metadata(dist, pixi_build_dispatch.git(), index_capabilities, None)
                        .await
                        .map_err(LockPypiPackagesError::WheelMetadata)?;

                    match &dist {
                        BuiltDist::Registry(dist) => {
                            let best_wheel = dist.best_wheel();
                            let hash = parse_hashes_from_hash_vec(&dist.best_wheel().file.hashes)
                                .map_err(LockPypiPackagesError::RegistryDistHashes)?;
                            let url_or_path = get_url_or_path(
                                &best_wheel.index,
                                &best_wheel.file.location,
                                abs_project_root,
                            )
                            .map_err(LockPypiPackagesError::RegistryDistLocation)?;
                            locked_packages.push(wheel(
                                metadata,
                                url_or_path,
                                hash,
                                Some((*best_wheel.index).clone().into_unsafe_url()),
                            )?);
                        }
                        BuiltDist::DirectUrl(dist) => {
                            let url = dist.url.to_url();
                            let direct_url = Url::parse(&format!("direct+{url}"))
                                .map_err(LockPypiPackagesError::DirectUrl)?;

                            locked_packages.push(wheel(
                                metadata,
                                UrlOrPath::Url(direct_url),
                                None,
                                None,
                            )?);
                        }
                        BuiltDist::Path(dist) => {
                            locked_packages.push(wheel(
                                metadata,
                                UrlOrPath::Path(
                                    WorkspaceAnchor::new(abs_project_root)
                                        .given_for_location(&dist.url, &dist.install_path)?,
                                ),
                                None,
                                None,
                            )?);
                        }
                        BuiltDist::GitPath(_) => {
                            return Err(LockPypiPackagesError::UnsupportedGitArchive(
                                dist.name().to_string(),
                            ));
                        }
                    }
                }
                Dist::Source(source) => {
                    fn wheel(
                        metadata: uv_distribution::Metadata,
                        location: UrlOrPath,
                        hash: Option<PackageHashes>,
                        index_url: Option<Url>,
                        anchor: &WorkspaceAnchor<'_>,
                    ) -> Result<LockedPypiRecord, LockPypiPackagesError> {
                        let locked_version =
                            pep440_rs::Version::from_str(&metadata.version.to_string())
                                .map_err(LockPypiPackagesError::Version)?;
                        Ok(
                            UnresolvedPypiRecord::from(PypiPackageData::Distribution(Box::new(
                                PypiDistributionData {
                                    name: pep508_rs::PackageName::new(metadata.name.to_string())
                                        .map_err(LockPypiPackagesError::Name)?,
                                    hash,
                                    index_url,
                                    location: Verbatim::new(location),
                                    version: locked_version.clone(),
                                    requires_python: metadata
                                        .requires_python
                                        .map(|r| to_version_specifiers(&r))
                                        .transpose()?,
                                    requires_dist: to_requirements_relative_to(
                                        metadata.requires_dist.iter(),
                                        Some(anchor),
                                    )?,
                                },
                            )))
                            .lock(locked_version),
                        )
                    }
                    // Only registry source distributions carry file hashes.
                    let source_file = match source {
                        SourceDist::Registry(reg) => Some(&reg.file),
                        _ => None,
                    };
                    let hash = source_file
                        .and_then(|file| {
                            parse_hashes_from_hash_vec(&file.hashes)
                                .map_err(LockPypiPackagesError::SdistHashes)
                                .transpose()
                        })
                        .transpose()?;

                    let metadata_response = Box::pin(database.get_or_build_wheel_metadata(
                        &Dist::Source(source.clone()),
                        ArchiveHashOptions {
                            output: HashOutput::None,
                            expected: ExpectedHashes::none(),
                        },
                    ))
                    .await?;
                    let metadata = metadata_response.metadata;
                    let anchor = WorkspaceAnchor::new(abs_project_root);

                    // Use the precise url if we got it back
                    // otherwise try to construct it from the source
                    match source {
                        SourceDist::Registry(reg) => {
                            locked_packages.push(wheel(
                                metadata,
                                get_url_or_path(&reg.index, &reg.file.location, abs_project_root)
                                    .map_err(LockPypiPackagesError::RegistrySdistLocation)?,
                                hash,
                                Some((*reg.index).clone().into_unsafe_url()),
                                &anchor,
                            )?);
                        }
                        SourceDist::DirectUrl(direct) => {
                            let url = direct.url.to_url();
                            locked_packages.push(wheel(
                                metadata,
                                Url::parse(&format!("direct+{url}"))
                                    .map_err(LockPypiPackagesError::DirectUrl)?
                                    .into(),
                                hash,
                                None,
                                &anchor,
                            )?);
                        }
                        SourceDist::GitDirectory(git) => {
                            // Look up the original git reference from the manifest dependencies
                            // to preserve branch/tag info that uv normalizes away
                            let package_name = git.name.clone();
                            let original_reference =
                                original_git_references.get(&package_name).cloned();

                            // convert resolved source dist into a pinned git spec
                            let pinned_git_spec =
                                into_pinned_git_spec(git.clone(), original_reference);
                            locked_packages.push(wheel(
                                metadata,
                                pinned_git_spec.into_locked_git_url().to_url().into(),
                                hash,
                                None,
                                &anchor,
                            )?);
                        }
                        SourceDist::Path(path) => {
                            // No hash for directory-based packages.
                            // Satisfiability check uses metadata comparison instead.
                            let hash = None;

                            let install_path =
                                anchor.given_for_location(&path.url, &path.install_path)?;

                            let url_or_path = UrlOrPath::Path(install_path);
                            locked_packages.push(wheel(
                                metadata,
                                url_or_path,
                                hash,
                                None,
                                &anchor,
                            )?);
                        }
                        SourceDist::Directory(dir) => {
                            let install_path =
                                anchor.given_for_location(&dir.url, &dir.install_path)?;

                            // Anchor `given` to `install_path`, not `dir.url.given()`: when this
                            // package was pulled in via another package's `[tool.uv.sources]`,
                            // the latter is relative to that package, not the workspace, and the
                            // lockfile resolves relative paths against itself. `install_path` is
                            // already relative to `abs_project_root`.
                            let location_given = install_path.to_string();
                            let location = Verbatim::new_with_given(
                                UrlOrPath::Path(install_path),
                                location_given,
                            );
                            let locked_version =
                                pep440_rs::Version::from_str(&metadata.version.to_string())
                                    .map_err(LockPypiPackagesError::Version)?;
                            locked_packages.push(
                                UnresolvedPypiRecord::from(PypiPackageData::Source(Box::new(
                                    PypiSourceData {
                                        name: pep508_rs::PackageName::new(
                                            metadata.name.to_string(),
                                        )
                                        .map_err(LockPypiPackagesError::Name)?,
                                        location,
                                        requires_python: metadata
                                            .requires_python
                                            .map(|r| to_version_specifiers(&r))
                                            .transpose()?,
                                        requires_dist: to_requirements_relative_to(
                                            metadata.requires_dist.iter(),
                                            Some(&anchor),
                                        )?,
                                        source_data: SourceData::default(),
                                    },
                                )))
                                .lock(locked_version),
                            );
                        }
                        SourceDist::GitPath(_) => {
                            return Err(LockPypiPackagesError::UnsupportedGitArchive(
                                source.name().to_string(),
                            ));
                        }
                    };
                }
            },
        };
    }

    Ok(locked_packages)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use pixi_uv_conversions::WorkspaceAnchor;

    // In this case we want to make the path relative to the project_root or lock
    // file path
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn process_uv_path_relative_path() {
        let url = uv_pep508::VerbatimUrl::parse_url("file:///a/b/c")
            .unwrap()
            .with_given("./b/c");
        let path = WorkspaceAnchor::new(&PathBuf::from("/a"))
            .given_for_location(&url, &PathBuf::from("/a/b/c"))
            .unwrap();
        assert_eq!(path.as_str(), "./b/c");
    }

    // In this case we want to make the path relative to the project_root or lock
    // file path
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn process_uv_path_project_root_subdir() {
        let url = uv_pep508::VerbatimUrl::parse_url("file:///a/b/c")
            .unwrap()
            .with_given("./b/c");
        let path = WorkspaceAnchor::new(&PathBuf::from("/a/b/f"))
            .given_for_location(&url, &PathBuf::from("/a/c/z"))
            .unwrap();
        assert_eq!(path.as_str(), "../../c/z");
    }

    // In this case we want to make the path relative to the project_root or lock
    // file path
    #[cfg(target_os = "windows")]
    #[test]
    fn process_uv_path_relative_path() {
        let url = uv_pep508::VerbatimUrl::parse_url("file://C/a/b/c")
            .unwrap()
            .with_given("./b/c");
        let path = WorkspaceAnchor::new(&PathBuf::from("C:\\a"))
            .given_for_location(&url, &PathBuf::from("C:\\a\\b\\c"))
            .unwrap();
        assert_eq!(path.as_str(), "./b/c");
    }

    #[test]
    fn test_tls_no_verify_host_conversion() {
        use pixi_uv_conversions::to_uv_trusted_host;
        // Test the logic for converting hosts to trusted hosts when tls_no_verify is enabled
        let test_hosts = vec![
            "pypi.org",
            "test-index.example.com",
            "another-index.example.org",
        ];

        let mut allow_insecure_hosts = vec![];
        let tls_no_verify = true;

        if tls_no_verify {
            for host in &test_hosts {
                if let Ok(trusted_host) = to_uv_trusted_host(host) {
                    allow_insecure_hosts.push(trusted_host);
                }
            }
        }

        assert_eq!(allow_insecure_hosts.len(), 3);

        let host_names: Vec<String> = allow_insecure_hosts.iter().map(|h| h.to_string()).collect();

        assert!(host_names.contains(&"pypi.org".to_string()));
        assert!(host_names.contains(&"test-index.example.com".to_string()));
        assert!(host_names.contains(&"another-index.example.org".to_string()));
    }

    #[test]
    fn test_tls_verify_enabled_preserves_empty_list() {
        use pixi_uv_conversions::to_uv_trusted_host;
        // Test that when tls_no_verify is false, no hosts are added
        let test_hosts = vec!["pypi.org", "test-index.example.com"];

        let mut allow_insecure_hosts = vec![];
        let tls_no_verify = false;

        if tls_no_verify {
            // This should not execute
            for host in &test_hosts {
                if let Ok(trusted_host) = to_uv_trusted_host(host) {
                    allow_insecure_hosts.push(trusted_host);
                }
            }
        }

        assert_eq!(allow_insecure_hosts.len(), 0);
    }

    // In this case we want to make the path relative to the project_root or lock
    // file path
    #[cfg(target_os = "windows")]
    #[test]
    fn process_uv_path_project_root_subdir() {
        let url = uv_pep508::VerbatimUrl::parse_url("file://C/a/b/c")
            .unwrap()
            .with_given("./b/c");
        let path = WorkspaceAnchor::new(&PathBuf::from("C:\\a\\b\\f"))
            .given_for_location(&url, &PathBuf::from("C:\\a\\c\\z"))
            .unwrap();
        assert_eq!(path.as_str(), "../../c/z");
    }

    // In this case we want to keep the absolute path
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn process_uv_path_absolute_path() {
        let url = uv_pep508::VerbatimUrl::parse_url("file:///a/b/c")
            .unwrap()
            .with_given("/a/b/c");
        let path = WorkspaceAnchor::new(&PathBuf::from("/a"))
            .given_for_location(&url, &PathBuf::from("/a/b/c"))
            .unwrap();
        assert_eq!(path.as_str(), "/a/b/c");
    }

    // In this case we want to keep the absolute path
    #[cfg(target_os = "windows")]
    #[test]
    fn process_uv_path_absolute_path() {
        let url = uv_pep508::VerbatimUrl::parse_url("file://C/a/b/c")
            .unwrap()
            .with_given("C:\\a\\b\\c");
        let path = WorkspaceAnchor::new(&PathBuf::from("C:\\a"))
            .given_for_location(&url, &PathBuf::from("C:\\a\\b\\c"))
            .unwrap();
        assert_eq!(path.as_str(), "C:/a/b/c");
    }

    #[test]
    fn test_build_dispatch_panic_diagnostic_renders_cause_chain_and_help() {
        use super::*;
        use pixi_test_utils::format_diagnostic;

        #[derive(Debug, thiserror::Error)]
        #[error("operation timed out after 30s")]
        struct TimeoutError;

        #[derive(Debug, thiserror::Error, miette::Diagnostic)]
        #[error("failed to fetch tzdata-2025c.conda")]
        #[diagnostic(help("check your network connection or proxy configuration"))]
        struct FetchError {
            #[source]
            source: TimeoutError,
        }

        let inner_diag = FetchError {
            source: TimeoutError,
        };

        let lazy_err = LazyBuildDispatchError::InitializationError(Box::new(inner_diag));
        let help = miette::Diagnostic::help(&lazy_err).map(|h| h.to_string());
        let solve_err = SolveError::BuildDispatchPanic {
            source: lazy_err,
            help,
        };

        let rendered = format_diagnostic(&solve_err);
        assert!(
            rendered.contains("build dispatch initialization failed"),
            "should contain top-level message, got:\n{rendered}"
        );
        assert!(
            rendered.contains("failed to fetch tzdata-2025c.conda"),
            "should contain intermediate diagnostic, got:\n{rendered}"
        );
        assert!(
            rendered.contains("operation timed out after 30s"),
            "should contain inner causal source, got:\n{rendered}"
        );
        assert!(
            rendered.contains("check your network connection or proxy configuration"),
            "should contain actionable help text, got:\n{rendered}"
        );
    }

    #[test]
    fn test_last_error_mutex_take() {
        use super::*;

        let last_error = Arc::new(Mutex::new(None));
        assert!(last_error.lock().unwrap().is_none());

        let err = LazyBuildDispatchError::InstallationRequiredButDisallowed;
        {
            let mut g = last_error.lock().unwrap();
            if g.is_none() {
                *g = Some(err);
            }
        }

        let taken = last_error.lock().unwrap().take();
        assert!(taken.is_some());
        assert!(last_error.lock().unwrap().is_none());
    }
}
