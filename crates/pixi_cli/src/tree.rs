use crate::cli_config::{
    LockFileUpdateConfig, NoInstallConfig, ScriptWorkspaceConfig, script_lock_file_usage,
};
use crate::shared::tree::{
    Dependency, DependencyType, DirectRequirement, EnvironmentTree, FeatureLabels, InvertOptions,
    Package, PackageId, PackageSource, Tree, TreeError, TreeOutput, build_requested_tree,
    print_requested_tree, print_tree, print_trees_json, warn_cut_short, write_or_exit,
};
use ahash::HashSet;
use clap::Parser;
use console::Color;
use fancy_display::FancyDisplay;
use indexmap::IndexMap;
use itertools::Itertools;
use pep508_rs::{ExtraName, MarkerEnvironment, Requirement};
use pixi_command_dispatcher::CommandDispatcher;
use pixi_core::Workspace;
use pixi_core::lock_file::{
    PypiPackageIdentifier, UpdateLockFileOptions, resolve_environment_dev_dependencies,
    resolve_lock_platform_for,
};
use pixi_core::workspace::Environment;
use pixi_core::workspace::platform_selection::{
    PrefixPolicy, explicit_platform, resolve_operational_platform,
};
use pixi_manifest::{
    FeaturesExt, HasFeaturesIter, HasWorkspaceManifest, PixiPlatform, PixiPlatformName, SpecType,
};
use pixi_pypi_spec::PixiPypiSpec;
use pixi_uv_conversions::to_marker_environment;
use pypi_modifiers::pypi_marker_env::determine_marker_environment;
use rattler_conda_types::PackageName;
use rattler_lock::LockFile;
use rattler_lock::{LockedPackage, PypiPackageData};
use std::collections::HashMap;
use std::io::Write;

/// Show a tree of workspace dependencies
#[derive(Debug, Parser)]
#[clap(arg_required_else_help = false, long_about = format!(
    "\
    Show a tree of workspace dependencies\n\
    \n\
    Dependency names highlighted in {} are directly specified in the manifest. \
    {} version numbers are conda packages, PyPI version numbers are {}.
    ",
    console::style("green").fg(Color::Green).bold(),
    console::style("Yellow").fg(Color::Yellow),
    console::style("blue").fg(Color::Blue)
))]
pub struct Args {
    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    /// List only packages matching a regular expression
    #[arg()]
    pub regex: Option<String>,

    /// The platform to list packages for. Defaults to the platform best
    /// matching this machine, or to every locked platform with `--all`.
    /// Accepts a workspace platform name; a bare conda subdir (e.g.
    /// `linux-64`) is also accepted. Pass it more than once to show the tree
    /// on each platform, printing identical trees once
    #[arg(long, short)]
    pub platform: Vec<PixiPlatformName>,

    #[clap(flatten)]
    pub workspace_config: ScriptWorkspaceConfig,

    /// The environment to list packages for. Defaults to the default
    /// environment, or to every environment with `--all`. Pass it more than
    /// once to show the tree of each environment, printing identical trees
    /// once
    #[arg(short, long)]
    pub environment: Option<Vec<String>>,

    #[clap(flatten)]
    pub lock_file_update_config: LockFileUpdateConfig,

    #[clap(flatten)]
    pub no_install_config: NoInstallConfig,

    /// Invert tree and show what depends on given package in the regex argument
    #[arg(short, long, requires = "regex")]
    pub invert: bool,

    #[clap(flatten)]
    pub invert_options: InvertArgs,

    /// Show the tree for every environment on each of its locked platforms,
    /// printing identical trees once. `--environment` and `--platform` limit
    /// it to the environments and platforms passed
    #[arg(short, long)]
    pub all: bool,

    /// Output the dependency tree as JSON
    #[arg(long)]
    pub json: bool,
}

/// Options of an inverted tree, shared with `pixi global tree`.
#[derive(Debug, clap::Args)]
pub struct InvertArgs {
    /// Show the packages that depend on a package every time it appears,
    /// instead of once followed by `(*)`
    #[arg(long, requires = "invert")]
    pub no_dedupe: bool,

    /// The most levels of dependents shown below a matching package
    #[arg(short, long, default_value_t = 255, requires = "invert")]
    pub depth: usize,
}

impl InvertArgs {
    pub fn options(&self) -> InvertOptions {
        InvertOptions {
            no_dedupe: self.no_dedupe,
            depth: self.depth,
        }
    }
}

pub async fn execute(args: Args) -> miette::Result<()> {
    if args.workspace_config.script.is_some() && args.environment.is_some() {
        return Err(miette::miette!(
            help = "A PEP 723 script has one implicit default run environment.",
            "`pixi tree --script` does not support --environment"
        ));
    }

    let workspace = crate::workspace_locator()
        .with_global_config_source(args.config_source.source())
        .with_search_start(args.workspace_config.workspace_locator_start())
        .locate()
        .await?;

    let names = args
        .environment
        .map(|names| names.into_iter().unique().collect_vec())
        .unwrap_or_default();
    let platforms = args.platform.into_iter().unique().collect_vec();
    let environments = if !names.is_empty() {
        names
            .into_iter()
            .map(|name| workspace.environment_from_name_or_env_var(Some(name)))
            .collect::<Result<_, _>>()?
    } else if args.all {
        workspace.environments()
    } else {
        vec![workspace.environment_from_name_or_env_var(None)?]
    };
    let selection = if args.all {
        EnvironmentSelection::All(environments)
    } else if let ([environment], [] | [_]) = (environments.as_slice(), platforms.as_slice()) {
        EnvironmentSelection::One(environment.clone(), platforms.first().cloned())
    } else {
        EnvironmentSelection::Several(environments)
    };

    let lock_file_usage = script_lock_file_usage(
        args.lock_file_update_config.lock_file_usage()?,
        args.workspace_config.script.is_some(),
        workspace.lock_file_path().is_file(),
    )?;
    // Scoped so the bars are cleared before the output is printed.
    let progress = pixi_reporters::TopLevelProgress::from_global();
    let clear_progress = pixi_reporters::TopLevelProgress::clear_when_done(Some(&progress));
    let lock_file_data = workspace
        .update_lock_file(
            Some(progress.clone()),
            UpdateLockFileOptions {
                lock_file_usage,
                no_install: args.no_install_config.no_install,
                max_concurrent_solves: workspace.config().max_concurrent_solves(),
                ..Default::default()
            },
        )
        .await?
        .0;
    // The dispatcher that verified the lock file, which already queried the
    // build backends for the `[dev]` dependencies.
    let command_dispatcher = lock_file_data.command_dispatcher.clone();
    let lock_file = lock_file_data.into_lock_file();
    drop(clear_progress);

    // With only the default feature, naming it says nothing.
    let feature_labels = if (&workspace).workspace_manifest().features().len() == 1 {
        FeatureLabels::Hide
    } else {
        FeatureLabels::Show
    };
    let invert = args.invert.then(|| args.invert_options.options());
    let targets = match selection {
        EnvironmentSelection::One(environment, platform) => {
            let platform =
                operational_platform(&workspace, &environment, &lock_file, platform.as_ref())
                    .await?;
            let (dep_map, direct_deps) =
                dependency_map(&environment, &platform, &lock_file, &command_dispatcher).await;

            if !environment.is_default() {
                eprintln!("Environment: {}", environment.name().fancy_display());
            }
            if let Some(platform) =
                crate::shared::platform_note::installed_platform_note(&environment)
            {
                eprintln!("Installed for: {platform}");
            }

            let output = if args.json {
                TreeOutput::Json {
                    environment: environment.name().as_str(),
                    platform: Some(platform.name().as_str()),
                }
            } else {
                TreeOutput::Text(feature_labels)
            };
            return print_requested_tree(
                &dep_map,
                &direct_deps,
                args.regex.as_deref(),
                invert.as_ref(),
                output,
            )
            .map_err(miette::Report::new);
        }
        EnvironmentSelection::Several(environments) => {
            // Without `--platform`, each environment is shown on the platform
            // it runs on.
            let requested = if platforms.is_empty() {
                vec![None]
            } else {
                platforms.iter().map(Some).collect()
            };
            let mut targets = Vec::new();
            for environment in environments {
                for &platform in &requested {
                    let platform =
                        operational_platform(&workspace, &environment, &lock_file, platform)
                            .await?;
                    targets.push((environment.clone(), platform));
                }
            }
            targets
        }
        EnvironmentSelection::All(environments) => environments
            .into_iter()
            .flat_map(|environment| {
                locked_platforms(&environment, &lock_file, &platforms)
                    .into_iter()
                    .map(move |platform| (environment.clone(), platform))
                    .collect_vec()
            })
            .collect(),
    };
    let trees = build_trees(
        &targets,
        &lock_file,
        &command_dispatcher,
        args.regex.as_deref(),
        invert.as_ref(),
    )
    .await?;
    if args.json {
        print_environments_json(&targets, &trees)?;
    } else {
        print_environments(&targets, &trees, feature_labels)?;
    }
    if trees.iter().flatten().any(Tree::is_cut_short) {
        warn_cut_short();
    }
    Ok(())
}

/// Builds the dependency map and the direct dependencies of `environment` on
/// `platform` from the lock file.
async fn dependency_map(
    environment: &Environment<'_>,
    platform: &PixiPlatform,
    lock_file: &LockFile,
    command_dispatcher: &CommandDispatcher,
) -> (HashMap<PackageId, Package>, HashSet<PackageId>) {
    let locked_deps = lock_file
        .environment(environment.name().as_str())
        .and_then(|env| {
            let p = resolve_lock_platform_for(lock_file, platform)?;
            env.packages(p).map(Vec::from_iter)
        })
        .unwrap_or_default();

    let builder = DependencyMapBuilder::new(environment, platform, &locked_deps);
    let mut dep_map = builder.build();
    let direct_deps = builder.direct_dependencies(environment, platform, &dep_map);
    builder.add_requested_in(environment, platform, &mut dep_map);
    add_dev_sources(environment, platform, command_dispatcher, &mut dep_map).await;
    (dep_map, direct_deps)
}

/// The environments whose tree `pixi tree` shows.
enum EnvironmentSelection<'a> {
    /// One environment on the given platform or the platform it runs on,
    /// which may be printed as JSON.
    One(Environment<'a>, Option<PixiPlatformName>),
    /// Several environments or platforms: each environment on each of the
    /// given platforms, or on the platform it runs on.
    Several(Vec<Environment<'a>>),
    /// With `--all`: the given environments or every environment, each on the
    /// given platforms or on each of its locked platforms.
    All(Vec<Environment<'a>>),
}

/// The platform `environment` runs on, or `platform` if given, which must be
/// one of the environment's platforms.
async fn operational_platform(
    workspace: &Workspace,
    environment: &Environment<'_>,
    lock_file: &LockFile,
    platform: Option<&PixiPlatformName>,
) -> miette::Result<PixiPlatform> {
    if platform.is_none() && environment.installed_resolved_platform().is_none() {
        workspace
            .refresh_locked_environment_host(environment, lock_file)
            .await?;
    }
    let selection =
        resolve_operational_platform(environment, lock_file, platform, PrefixPolicy::Reuse)?;
    Ok(selection.platform().clone())
}

/// The platforms `environment` is locked for, in workspace order, or only
/// those of them in `selected`, in that order, if it isn't empty.
fn locked_platforms<'p>(
    environment: &Environment<'p>,
    lock_file: &LockFile,
    selected: &[PixiPlatformName],
) -> Vec<PixiPlatform> {
    let locked = lock_file.environment(environment.name().as_str());
    let is_locked = |platform: &&PixiPlatform| {
        locked.is_some_and(|env| {
            resolve_lock_platform_for(lock_file, platform)
                .is_some_and(|p| env.packages(p).is_some())
        })
    };
    let candidates: Vec<&'p PixiPlatform> = if selected.is_empty() {
        let platforms = environment.platforms();
        environment
            .workspace_manifest()
            .workspace
            .platforms
            .iter()
            .filter(|platform| platforms.contains(platform.name()))
            .collect()
    } else {
        // A platform can be selected by its name and by its subdir.
        selected
            .iter()
            .filter_map(|name| explicit_platform(environment, name).ok())
            .unique_by(|platform| platform.name())
            .collect()
    };
    candidates.into_iter().filter(is_locked).cloned().collect()
}

/// Builds the tree of each environment in `targets` on its platform, or
/// `None` where no package matches `regex`. Fails if no package matches in any
/// of them.
async fn build_trees(
    targets: &[(Environment<'_>, PixiPlatform)],
    lock_file: &LockFile,
    command_dispatcher: &CommandDispatcher,
    regex: Option<&str>,
    invert: Option<&InvertOptions>,
) -> Result<Vec<Option<Tree>>, TreeError> {
    let mut trees = Vec::with_capacity(targets.len());
    for (environment, platform) in targets {
        let (dep_map, direct_deps) =
            dependency_map(environment, platform, lock_file, command_dispatcher).await;
        trees.push(
            match build_requested_tree(&dep_map, &direct_deps, regex, invert) {
                Ok(tree) => Some(tree),
                Err(TreeError::NoMatch(_)) => None,
                Err(err) => return Err(err),
            },
        );
    }
    if trees.iter().all(Option::is_none)
        && let Some(regex) = regex
    {
        return Err(TreeError::NoMatch(regex.to_string()));
    }
    Ok(trees)
}

/// Prints `trees`, built by [`build_trees`] from `targets`. Identical trees
/// are printed once, below a header that lists the environments and platforms
/// they belong to. Environments without a package matching the regex are left
/// out.
fn print_environments(
    targets: &[(Environment<'_>, PixiPlatform)],
    trees: &[Option<Tree>],
    feature_labels: FeatureLabels,
) -> Result<(), TreeError> {
    // The rendered trees, each with the environments and platforms it
    // belongs to, in the order of `targets`.
    let mut groups: IndexMap<Vec<u8>, IndexMap<&str, Vec<&str>>> = IndexMap::new();
    for ((environment, platform), tree) in targets.iter().zip(trees) {
        let Some(tree) = tree else { continue };
        let mut text = Vec::new();
        print_tree(&mut text, tree, feature_labels).map_err(TreeError::Write)?;
        groups
            .entry(text)
            .or_default()
            .entry(environment.name().as_str())
            .or_default()
            .push(platform.name().as_str());
    }

    let mut handle = std::io::stdout().lock();
    for (index, (text, environments)) in groups.iter().enumerate() {
        let header = environments
            .iter()
            .map(|(environment, platforms)| format!("{environment} ({})", platforms.join(", ")))
            .join(", ");
        let separator = if index == 0 { "" } else { "\n" };
        write_or_exit(writeln!(
            handle,
            "{separator}{}",
            console::style(format!("Environments: {header}")).bold()
        ))
        .and_then(|()| write_or_exit(handle.write_all(text)))
        .map_err(TreeError::Write)?;
    }
    Ok(())
}

/// Prints `trees`, built by [`build_trees`] from `targets`, as a JSON array
/// with an element for each environment and platform, whose tree is empty if
/// no package matches the regex.
fn print_environments_json(
    targets: &[(Environment<'_>, PixiPlatform)],
    trees: &[Option<Tree>],
) -> Result<(), TreeError> {
    let trees = targets
        .iter()
        .zip(trees)
        .map(|((environment, platform), tree)| EnvironmentTree {
            environment: environment.name().as_str(),
            platform: Some(platform.name().as_str()),
            tree: tree.as_ref().map_or(&[], Tree::roots),
        })
        .collect_vec();
    print_trees_json(&mut std::io::stdout().lock(), &trees).map_err(TreeError::Write)
}

/// Per-package activated PyPI extras, propagated transitively from the
/// manifest direct deps through `requires_dist` to a fixed point.
pub(crate) struct PypiExtrasResolver {
    marker_env: Option<MarkerEnvironment>,
    activated: HashMap<String, Vec<ExtraName>>,
}

impl PypiExtrasResolver {
    pub fn new(
        environment: &Environment<'_>,
        platform: &PixiPlatform,
        locked_deps: &[&LockedPackage],
    ) -> Self {
        let marker_env = Self::build_marker_env(locked_deps, platform);
        let activated = Self::propagate(environment, platform, locked_deps, marker_env.as_ref());
        Self {
            marker_env,
            activated,
        }
    }

    pub fn extras_for(&self, name: &str) -> &[ExtraName] {
        self.activated
            .get(name)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Falls back to `marker.is_true()` when no Python is locked.
    pub fn is_active(&self, req: &Requirement, parent_extras: &[ExtraName]) -> bool {
        match &self.marker_env {
            Some(env) => req.evaluate_markers(env, parent_extras),
            None => req.marker.is_true(),
        }
    }

    /// Whether a PyPI dependency of the manifest applies on this platform,
    /// given its `env-markers`. Falls back to `marker.is_true()` when no
    /// Python is locked.
    pub fn applies(&self, spec: &PixiPypiSpec) -> bool {
        match &self.marker_env {
            Some(env) => spec.env_markers().evaluate(env, &[]),
            None => spec.env_markers().is_true(),
        }
    }

    /// Parent extras whose presence is required for `req`'s marker to pass.
    /// Empty for base dependencies.
    pub fn activating_extras<'a>(
        &'a self,
        req: &'a Requirement,
        parent_extras: &'a [ExtraName],
    ) -> impl Iterator<Item = &'a ExtraName> + 'a {
        let gating_env = self
            .marker_env
            .as_ref()
            .filter(|env| !req.marker.is_true() && !req.evaluate_markers(env, &[]));
        parent_extras.iter().filter(move |e| {
            gating_env.is_some_and(|env| req.evaluate_markers(env, std::slice::from_ref(*e)))
        })
    }

    fn build_marker_env(
        locked_deps: &[&LockedPackage],
        platform: &PixiPlatform,
    ) -> Option<MarkerEnvironment> {
        let python_record = locked_deps
            .iter()
            .filter_map(|p| p.as_conda())
            .find(|c| c.name().as_normalized() == "python")
            .and_then(|c| c.record())?;
        let uv_env = determine_marker_environment(platform, python_record).ok()?;
        to_marker_environment(&uv_env).ok()
    }

    fn propagate(
        environment: &Environment<'_>,
        platform: &PixiPlatform,
        locked_deps: &[&LockedPackage],
        marker_env: Option<&MarkerEnvironment>,
    ) -> HashMap<String, Vec<ExtraName>> {
        let pypi_by_name: HashMap<String, &PypiPackageData> = locked_deps
            .iter()
            .filter_map(|p| p.as_pypi())
            .map(|p| (p.name().as_dist_info_name().into_owned(), p))
            .collect();

        // Pre-populate so the propagation loop can use `get_mut(&str)` and
        // skip allocating an owned key per requirement.
        let mut activated: HashMap<String, Vec<ExtraName>> = pypi_by_name
            .keys()
            .map(|name| (name.clone(), Vec::new()))
            .collect();

        for (name, specs) in environment.pypi_dependencies(Some(platform)) {
            let key = name.as_normalized().as_dist_info_name();
            if let Some(entry) = activated.get_mut(key.as_ref() as &str) {
                for spec in specs {
                    for e in spec.extras() {
                        if !entry.contains(e) {
                            entry.push(e.clone());
                        }
                    }
                }
            }
        }

        loop {
            let mut changed = false;
            for (name, pkg) in &pypi_by_name {
                let extras_snapshot: Vec<ExtraName> =
                    activated.get(name).cloned().unwrap_or_default();
                for req in pkg.requires_dist() {
                    let active = match marker_env {
                        Some(env) => req.evaluate_markers(env, &extras_snapshot),
                        None => req.marker.is_true(),
                    };
                    if !active {
                        continue;
                    }
                    let target = req.name.as_dist_info_name();
                    let Some(entry) = activated.get_mut(target.as_ref() as &str) else {
                        continue;
                    };
                    for e in &req.extras {
                        if !entry.contains(e) {
                            entry.push(e.clone());
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        activated
    }
}

/// Turns a list of locked packages into the dependency map consumed by the
/// renderer. Uses [`PypiExtrasResolver`] to evaluate PyPI markers with the
/// correct activated-extras context.
pub(crate) struct DependencyMapBuilder<'a> {
    locked_deps: &'a [&'a LockedPackage],
    resolver: PypiExtrasResolver,
    /// Names of the conda packages that provide a PyPI distribution, keyed by
    /// the distribution's dist-info name, so that `requires_dist` edges reach
    /// conda packages whose name differs (`charset-normalizer`, `pytorch`).
    conda_by_pypi_name: HashMap<String, Vec<String>>,
}

impl<'a> DependencyMapBuilder<'a> {
    pub fn new(
        environment: &Environment<'_>,
        platform: &PixiPlatform,
        locked_deps: &'a [&'a LockedPackage],
    ) -> Self {
        Self {
            locked_deps,
            resolver: PypiExtrasResolver::new(environment, platform, locked_deps),
            conda_by_pypi_name: Self::conda_by_pypi_name(locked_deps),
        }
    }

    /// Maps PyPI names to all conda packages whose `purls` provide them, in
    /// lock order. Distributions that are locked from PyPI themselves are left
    /// out, since `requires_dist` edges to them already resolve.
    fn conda_by_pypi_name(locked_deps: &[&LockedPackage]) -> HashMap<String, Vec<String>> {
        let locked_pypi: HashSet<String> = locked_deps
            .iter()
            .filter_map(|p| p.as_pypi())
            .map(|p| p.name().as_dist_info_name().into_owned())
            .collect();
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        for conda in locked_deps.iter().filter_map(|p| p.as_conda()) {
            let Ok(identifiers) = PypiPackageIdentifier::from_locked_conda(conda) else {
                continue;
            };
            for identifier in identifiers {
                let pypi_name = identifier
                    .name
                    .as_normalized()
                    .as_dist_info_name()
                    .into_owned();
                if !locked_pypi.contains(&pypi_name) {
                    out.entry(pypi_name)
                        .or_default()
                        .push(conda.name().as_normalized().to_string());
                }
            }
        }
        out
    }

    /// Extracts the direct conda and PyPI dependencies of the environment.
    /// A PyPI dependency that a conda package provides marks that conda
    /// package as direct.
    pub fn direct_dependencies(
        &self,
        environment: &Environment<'_>,
        platform: &PixiPlatform,
        dep_map: &HashMap<PackageId, Package>,
    ) -> HashSet<PackageId> {
        let mut project_dependency_ids = environment
            .combined_dependencies(Some(platform))
            .names()
            .map(|p| PackageId {
                name: p.as_normalized().to_string(),
                source: PackageSource::Conda,
            })
            .collect::<HashSet<_>>();

        for (name, specs) in environment.pypi_dependencies(Some(platform)) {
            if !specs.iter().any(|spec| self.resolver.applies(spec)) {
                continue;
            }
            let name = name.as_normalized().as_dist_info_name().into_owned();
            match self.conda_by_pypi_name.get(&name) {
                Some(conda_names) => {
                    project_dependency_ids.extend(conda_names.iter().map(|conda_name| PackageId {
                        name: conda_name.clone(),
                        source: PackageSource::Conda,
                    }))
                }
                None => {
                    project_dependency_ids.insert(PackageId {
                        name,
                        source: PackageSource::Pypi,
                    });
                }
            }
        }
        project_dependency_ids.retain(|id| dep_map.contains_key(id));
        project_dependency_ids
    }

    /// Records on each package of `dep_map` the features that request it.
    ///
    /// `combined_dependencies` merges the features of the environment, so this
    /// reads each feature on its own. A PyPI dependency that a conda package
    /// provides is recorded on that conda package.
    pub fn add_requested_in(
        &self,
        environment: &Environment<'_>,
        platform: &PixiPlatform,
        dep_map: &mut HashMap<PackageId, Package>,
    ) {
        let mut record = |id: PackageId, requirement: DirectRequirement| {
            if let Some(package) = dep_map.get_mut(&id) {
                let requested_in = package.requested_in.get_or_insert_default();
                if !requested_in.contains(&requirement) {
                    requested_in.push(requirement);
                }
            }
        };
        for feature in environment
            .features()
            .filter(|f| environment.feature_supports_platform(f, Some(platform)))
        {
            let feature_name = feature.name.to_string();
            for spec_type in [SpecType::Run, SpecType::Host, SpecType::Build] {
                let Some(deps) = feature.dependencies(spec_type, Some(platform)) else {
                    continue;
                };
                for name in deps.names() {
                    record(
                        PackageId {
                            name: name.as_normalized().to_string(),
                            source: PackageSource::Conda,
                        },
                        DirectRequirement {
                            feature: feature_name.clone(),
                            dependency_type: DependencyType::Conda,
                        },
                    );
                }
            }
            let Some(deps) = feature.pypi_dependencies(Some(platform)) else {
                continue;
            };
            for (name, specs) in deps.iter() {
                if !specs.iter().any(|spec| self.resolver.applies(spec)) {
                    continue;
                }
                let name = name.as_normalized().as_dist_info_name().into_owned();
                let ids: Vec<PackageId> = match self.conda_by_pypi_name.get(&name) {
                    Some(conda_names) => conda_names
                        .iter()
                        .map(|conda_name| PackageId {
                            name: conda_name.clone(),
                            source: PackageSource::Conda,
                        })
                        .collect(),
                    None => vec![PackageId {
                        name,
                        source: PackageSource::Pypi,
                    }],
                };
                for id in ids {
                    record(
                        id,
                        DirectRequirement {
                            feature: feature_name.clone(),
                            dependency_type: DependencyType::Pypi,
                        },
                    );
                }
            }
        }
    }

    pub fn build(&self) -> HashMap<PackageId, Package> {
        let mut out = HashMap::new();
        for &package in self.locked_deps {
            let Some((name, source, edges)) = self.package_view(package) else {
                continue;
            };
            let version = match package {
                LockedPackage::Conda(c) => c.record().map(|r| r.version.to_string()),
                LockedPackage::Pypi(p) => p.version().map(ToString::to_string),
            };
            let dependencies =
                Self::merge_edges(edges.into_iter().filter(|e| !e.id.name.starts_with("__")));
            let package = Package {
                name,
                version,
                dependencies,
                needed_by: Vec::new(),
                dev_sources: Vec::new(),
                requested_in: Some(Vec::new()),
                source,
            };
            out.insert(package.id(), package);
        }
        out
    }

    fn package_view(
        &self,
        package: &LockedPackage,
    ) -> Option<(String, PackageSource, Vec<Dependency>)> {
        if let Some(conda) = package.as_conda() {
            let name = conda.name().as_normalized().to_string();
            let edges: Vec<Dependency> = conda
                .depends()
                .iter()
                .map(|d| Dependency {
                    id: PackageId {
                        name: PackageName::from_matchspec_str_unchecked(d)
                            .as_normalized()
                            .to_string(),
                        source: PackageSource::Conda,
                    },
                    via_extras: Vec::new(),
                })
                .collect();
            Some((name, PackageSource::Conda, edges))
        } else if let Some(pypi) = package.as_pypi() {
            let name = pypi.name().as_dist_info_name().into_owned();
            let parent_extras = self.resolver.extras_for(&name);
            let edges = pypi
                .requires_dist()
                .iter()
                .flat_map(|req| {
                    if !self.resolver.is_active(req, parent_extras) {
                        tracing::info!(
                            "Skipping {} specified by {} due to marker {:?}",
                            req.name,
                            name,
                            req.marker
                        );
                        return Vec::new();
                    }
                    let target = req.name.as_dist_info_name().into_owned();
                    // One edge to every conda package that provides the
                    // distribution, or to the PyPI package of that name.
                    let ids: Vec<PackageId> = match self.conda_by_pypi_name.get(&target) {
                        Some(conda_names) => conda_names
                            .iter()
                            .map(|conda_name| PackageId {
                                name: conda_name.clone(),
                                source: PackageSource::Conda,
                            })
                            .collect(),
                        None => vec![PackageId {
                            name: target,
                            source: PackageSource::Pypi,
                        }],
                    };
                    let via_extras: Vec<String> = self
                        .resolver
                        .activating_extras(req, parent_extras)
                        .map(ToString::to_string)
                        .collect();
                    ids.into_iter()
                        .map(|id| Dependency {
                            id,
                            via_extras: via_extras.clone(),
                        })
                        .collect()
                })
                .collect();
            Some((name, PackageSource::Pypi, edges))
        } else {
            None
        }
    }

    /// Dedup by name, preserving `requires_dist` order. Base edges win over
    /// extra-gated duplicates; extras are unioned otherwise.
    fn merge_edges<I: IntoIterator<Item = Dependency>>(edges: I) -> Vec<Dependency> {
        let mut by_name: indexmap::IndexMap<PackageId, Dependency> = indexmap::IndexMap::new();
        for edge in edges {
            if let Some(existing) = by_name.get_mut(&edge.id) {
                if existing.via_extras.is_empty() || edge.via_extras.is_empty() {
                    existing.via_extras.clear();
                    continue;
                }
                for e in edge.via_extras {
                    if !existing.via_extras.contains(&e) {
                        existing.via_extras.push(e);
                    }
                }
            } else {
                by_name.insert(edge.id.clone(), edge);
            }
        }
        by_name.into_values().collect()
    }
}

/// Records on each package of `dep_map` the `[dev]` entries that require it.
///
/// Asking the build backends can fail, for example offline with `--frozen`.
/// The tree is then shown without `[dev]` labels.
async fn add_dev_sources(
    environment: &Environment<'_>,
    platform: &PixiPlatform,
    command_dispatcher: &CommandDispatcher,
    dep_map: &mut HashMap<PackageId, Package>,
) {
    match resolve_environment_dev_dependencies(environment, platform, command_dispatcher).await {
        Ok(dev_requirements) => {
            // The features that declare each `[dev]` entry, with their own
            // spelling of its name. The merged entries keep only one spelling.
            let mut features_by_source: HashMap<PackageName, Vec<(String, String)>> =
                HashMap::new();
            for feature in environment
                .features()
                .filter(|f| environment.feature_supports_platform(f, Some(platform)))
            {
                let Some(dev_dependencies) = feature.dev_dependencies(Some(platform)) else {
                    continue;
                };
                for name in dev_dependencies.names() {
                    features_by_source
                        .entry(name.clone())
                        .or_default()
                        .push((feature.name.to_string(), name.as_source().to_string()));
                }
            }
            for (name, requirement) in dev_requirements {
                let id = PackageId {
                    name: name.as_normalized().to_string(),
                    source: PackageSource::Conda,
                };
                let Some(package) = dep_map.get_mut(&id) else {
                    continue;
                };
                for source in &requirement.sources {
                    let Ok(source) = PackageName::try_from(source.as_str()) else {
                        continue;
                    };
                    for (feature, spelling) in features_by_source.get(&source).into_iter().flatten()
                    {
                        package
                            .requested_in
                            .get_or_insert_default()
                            .push(DirectRequirement {
                                feature: feature.clone(),
                                dependency_type: DependencyType::Dev {
                                    source: spelling.clone(),
                                },
                            });
                    }
                }
                package.dev_sources = requirement.sources;
            }
        }
        Err(err) => {
            tracing::warn!(
                "could not determine which packages the `[dev]` dependencies require, showing the tree without `[dev]` labels: {err}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::tree::{
        Tree, build_dependency_tree, build_inverted_dependency_tree, build_reverse_dependency_map,
        print_tree,
    };
    use rattler_conda_types::Subdir;

    /// Build the tree of the PyPI subset of an example workspace.
    fn build_pypi_tree(manifest: &std::path::Path, platform: Subdir) -> Tree {
        let workspace = Workspace::from_path(manifest).unwrap();
        let environment = workspace.default_environment();
        let pixi_platform = (&workspace)
            .workspace_manifest()
            .workspace
            .platforms
            .iter()
            .find(|p| p.subdir() == platform)
            .expect("test workspace must declare the requested platform");
        let lock_file = LockFile::from_path(&workspace.lock_file_path()).unwrap();
        let pkgs: Vec<&LockedPackage> = lock_file
            .environment(environment.name().as_str())
            .and_then(|env| {
                let p = resolve_lock_platform_for(&lock_file, pixi_platform)?;
                env.packages(p).map(Vec::from_iter)
            })
            .unwrap_or_default();

        let builder = DependencyMapBuilder::new(&environment, pixi_platform, &pkgs);
        let dep_map: HashMap<PackageId, Package> = builder
            .build()
            .into_iter()
            .filter(|(_, p)| p.source == PackageSource::Pypi)
            .collect();
        let mut direct_deps = builder.direct_dependencies(&environment, pixi_platform, &dep_map);
        direct_deps.retain(|n| dep_map.contains_key(n));

        build_dependency_tree(&dep_map, &direct_deps, None).unwrap()
    }

    fn render_pypi_tree(manifest: &std::path::Path, platform: Subdir) -> String {
        console::set_colors_enabled(false);
        let mut buf: Vec<u8> = Vec::new();
        print_tree(
            &mut buf,
            &build_pypi_tree(manifest, platform),
            FeatureLabels::Show,
        )
        .unwrap();
        String::from_utf8(buf).unwrap()
    }

    fn render_pypi_tree_json(manifest: &std::path::Path, platform: Subdir) -> String {
        let tree = build_pypi_tree(manifest, platform);
        let mut json = Vec::new();
        print_trees_json(
            &mut json,
            &[EnvironmentTree {
                environment: "default",
                platform: Some(platform.as_str()),
                tree: tree.roots(),
            }],
        )
        .unwrap();
        String::from_utf8(json).unwrap()
    }

    #[test]
    fn pypi_extras_tree_snapshots() {
        insta::glob!(
            concat!(env!("CARGO_WORKSPACE_DIR"), "/examples"),
            "{editable-with-extras,pypi}/pixi.toml",
            |manifest| {
                insta::assert_snapshot!(render_pypi_tree(manifest, Subdir::Linux64));
            }
        );
    }

    /// Renders the tree of a workspace given as a manifest and a lock file:
    /// inverted for `invert_pattern`, or the full tree without one.
    fn render_tree(manifest: &str, lock: &str, invert_pattern: Option<&str>) -> String {
        let workspace = Workspace::from_str(std::path::Path::new("pixi.toml"), manifest).unwrap();
        let environment = workspace.default_environment();
        let pixi_platform = (&workspace)
            .workspace_manifest()
            .workspace
            .platforms
            .iter()
            .next()
            .unwrap();
        let lock_file = LockFile::from_str_with_base_directory(lock, None).unwrap();
        let pkgs: Vec<&LockedPackage> = lock_file
            .default_environment()
            .unwrap()
            .packages(resolve_lock_platform_for(&lock_file, pixi_platform).unwrap())
            .unwrap()
            .collect();
        let builder = DependencyMapBuilder::new(&environment, pixi_platform, &pkgs);
        let mut dep_map = builder.build();
        let direct_deps = builder.direct_dependencies(&environment, pixi_platform, &dep_map);
        builder.add_requested_in(&environment, pixi_platform, &mut dep_map);
        let tree = match invert_pattern {
            Some(pattern) => build_inverted_dependency_tree(
                &build_reverse_dependency_map(&dep_map),
                &direct_deps,
                pattern,
                &InvertOptions::default(),
            ),
            None => build_dependency_tree(&dep_map, &direct_deps, None),
        }
        .unwrap();

        console::set_colors_enabled(false);
        let mut buf: Vec<u8> = Vec::new();
        print_tree(&mut buf, &tree, FeatureLabels::Show).unwrap();
        String::from_utf8(buf)
            .unwrap()
            .trim_start()
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// PyPI packages that require a distribution provided by a conda package
    /// are listed as its dependents, also when the names differ or several
    /// conda packages provide the distribution. Records
    /// without `purls` (older lock files) provide their own name.
    #[test]
    fn inverted_tree_links_pypi_dependents_through_purls() {
        let manifest = r#"
            [workspace]
            channels = ["conda-forge"]
            platforms = ["linux-64"]

            [dependencies]
            charset-normalizer = "*"
            pytorch = "*"
            typing-extensions = "*"

            [pypi-dependencies]
            pydantic = "*"
            requests = "*"
            torchmetrics = "*"
        "#;
        // spellchecker:off
        let lock = r#"
version: 7
platforms:
- name: linux-64
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    indexes:
    - https://pypi.org/simple
    packages:
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/noarch/charset-normalizer-3.5.3-h1114479_0.conda
      - conda: https://conda.anaconda.org/conda-forge/linux-64/pytorch-2.15.0-cpu_h161a38f_102.conda
      - conda: https://conda.anaconda.org/conda-forge/linux-64/pytorch-gpu-2.15.0-cuda_h0a1b2c3_102.conda
      - conda: https://conda.anaconda.org/conda-forge/noarch/typing-extensions-4.16.0-pyhd8ed1ab_0.conda
      - pypi: https://files.pythonhosted.org/packages/pydantic-2.13.0-py3-none-any.whl
      - pypi: https://files.pythonhosted.org/packages/requests-2.34.2-py3-none-any.whl
      - pypi: https://files.pythonhosted.org/packages/torchmetrics-1.9.0-py3-none-any.whl
packages:
- conda: https://conda.anaconda.org/conda-forge/noarch/charset-normalizer-3.5.3-h1114479_0.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  purls:
  - pkg:pypi/charset-normalizer
- conda: https://conda.anaconda.org/conda-forge/linux-64/pytorch-2.15.0-cpu_h161a38f_102.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  purls:
  - pkg:pypi/torch
- conda: https://conda.anaconda.org/conda-forge/linux-64/pytorch-gpu-2.15.0-cuda_h0a1b2c3_102.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  purls:
  - pkg:pypi/torch
- conda: https://conda.anaconda.org/conda-forge/noarch/typing-extensions-4.16.0-pyhd8ed1ab_0.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
- pypi: https://files.pythonhosted.org/packages/pydantic-2.13.0-py3-none-any.whl
  name: pydantic
  version: 2.13.0
  requires_dist:
  - typing-extensions>=4.14.1
- pypi: https://files.pythonhosted.org/packages/requests-2.34.2-py3-none-any.whl
  name: requests
  version: 2.34.2
  requires_dist:
  - charset-normalizer>=2,<4
- pypi: https://files.pythonhosted.org/packages/torchmetrics-1.9.0-py3-none-any.whl
  name: torchmetrics
  version: 1.9.0
  requires_dist:
  - torch>=2.0.0
"#;
        // spellchecker:on
        insta::assert_snapshot!(
            render_tree(
                manifest,
                lock,
                Some("^(charset-normalizer|pytorch|pytorch-gpu|typing-extensions)$")
            ),
            @"
        charset-normalizer 3.5.3
        ├── [feature: 'default']
        └── requests 2.34.2
            └── [feature: 'default'] (pypi)

        pytorch 2.15.0
        ├── [feature: 'default']
        └── torchmetrics 1.9.0
            └── [feature: 'default'] (pypi)

        pytorch-gpu 2.15.0
        └── torchmetrics 1.9.0  (*)

        typing-extensions 4.16.0
        ├── [feature: 'default']
        └── pydantic 2.13.0
            └── [feature: 'default'] (pypi)
        "
        );
    }

    /// A conda and a PyPI package with the same name stay separate packages,
    /// each with its own dependents.
    #[test]
    fn inverted_tree_keeps_conda_and_pypi_packages_with_the_same_name() {
        let manifest = r#"
            [workspace]
            channels = ["conda-forge"]
            platforms = ["linux-64"]

            [dependencies]
            cmake = "*"

            [pypi-dependencies]
            cmake = "*"
            zstd = "*"
        "#;
        let lock = r#"
version: 7
platforms:
- name: linux-64
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    indexes:
    - https://pypi.org/simple
    packages:
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/linux-64/cmake-4.5.1-h35f8eb4_1.conda
      - conda: https://conda.anaconda.org/conda-forge/linux-64/zstd-1.6.0-h5c3369b_0.conda
      - pypi: https://files.pythonhosted.org/packages/cmake-4.0.0-py3-none-any.whl
      - pypi: https://files.pythonhosted.org/packages/zstd-1.5.7.2-cp312-cp312-manylinux_2_14_x86_64.whl
packages:
- conda: https://conda.anaconda.org/conda-forge/linux-64/cmake-4.5.1-h35f8eb4_1.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  depends:
  - zstd >=1.6.0,<1.7.0a0
  purls: []
- conda: https://conda.anaconda.org/conda-forge/linux-64/zstd-1.6.0-h5c3369b_0.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  purls: []
- pypi: https://files.pythonhosted.org/packages/cmake-4.0.0-py3-none-any.whl
  name: cmake
  version: 4.0.0
- pypi: https://files.pythonhosted.org/packages/zstd-1.5.7.2-cp312-cp312-manylinux_2_14_x86_64.whl
  name: zstd
  version: 1.5.7.2
"#;
        insta::assert_snapshot!(
            render_tree(manifest, lock, Some("^(cmake|zstd)$")),
            @"
        cmake 4.5.1
        └── [feature: 'default']

        cmake 4.0.0
        └── [feature: 'default'] (pypi)

        zstd 1.6.0
        └── cmake 4.5.1  (*)

        zstd 1.5.7.2
        └── [feature: 'default'] (pypi)
        "
        );
    }

    /// A PyPI manifest dependency that a conda package provides makes that
    /// conda package a direct dependency.
    #[test]
    fn pypi_dependency_provided_by_conda_is_direct() {
        let manifest = r#"
            [workspace]
            channels = ["conda-forge"]
            platforms = ["linux-64"]

            [pypi-dependencies]
            torch = "*"
        "#;
        let lock = r#"
version: 7
platforms:
- name: linux-64
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    indexes:
    - https://pypi.org/simple
    packages:
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/linux-64/libtorch-2.15.0-cpu_hd931567_102.conda
      - conda: https://conda.anaconda.org/conda-forge/linux-64/pytorch-2.15.0-cpu_h161a38f_102.conda
packages:
- conda: https://conda.anaconda.org/conda-forge/linux-64/libtorch-2.15.0-cpu_hd931567_102.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  purls: []
- conda: https://conda.anaconda.org/conda-forge/linux-64/pytorch-2.15.0-cpu_h161a38f_102.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  depends:
  - libtorch 2.15.0
  purls:
  - pkg:pypi/torch
"#;
        insta::assert_snapshot!(render_tree(manifest, lock, None), @"
        └── pytorch 2.15.0  (pypi)
            └── libtorch 2.15.0
        ");
    }

    /// A conda manifest dependency spelled with uppercase letters is direct.
    #[test]
    fn conda_dependency_with_uppercase_name_is_direct() {
        let manifest = r#"
            [workspace]
            channels = ["conda-forge"]
            platforms = ["linux-64"]

            [dependencies]
            BZip2 = "*"
        "#;
        let lock = r#"
version: 7
platforms:
- name: linux-64
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/linux-64/bzip2-1.0.8-hda65f42_8.conda
packages:
- conda: https://conda.anaconda.org/conda-forge/linux-64/bzip2-1.0.8-hda65f42_8.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  purls: []
"#;
        insta::assert_snapshot!(render_tree(manifest, lock, None), @"└── bzip2 1.0.8");
    }

    /// A PyPI dependency whose `env-markers` exclude this platform is neither
    /// direct nor requested, even when another package requires it.
    #[test]
    fn pypi_dependency_excluded_by_env_markers_is_not_requested() {
        let manifest = r#"
            [workspace]
            channels = ["conda-forge"]
            platforms = ["linux-64"]

            [dependencies]
            python = "3.12.*"

            [pypi-dependencies]
            pygments = { version = "*", env-markers = "sys_platform == 'win32'" }
            rich = "*"
        "#;
        let lock = r#"
version: 7
platforms:
- name: linux-64
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    indexes:
    - https://pypi.org/simple
    packages:
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/linux-64/python-3.12.12-hd63d673_1_cpython.conda
      - pypi: https://files.pythonhosted.org/packages/pygments-2.21.0-py3-none-any.whl
      - pypi: https://files.pythonhosted.org/packages/rich-15.0.0-py3-none-any.whl
packages:
- conda: https://conda.anaconda.org/conda-forge/linux-64/python-3.12.12-hd63d673_1_cpython.conda
  sha256: c8ecd41f15993ddc8a41612403f7df7506aa23993064beb29bcba9403eb853cf
  purls: []
- pypi: https://files.pythonhosted.org/packages/pygments-2.21.0-py3-none-any.whl
  name: pygments
  version: 2.21.0
- pypi: https://files.pythonhosted.org/packages/rich-15.0.0-py3-none-any.whl
  name: rich
  version: 15.0.0
  requires_dist:
  - pygments>=2.13.0
"#;
        insta::assert_snapshot!(render_tree(manifest, lock, Some("^pygments$")), @"
        pygments 2.21.0
        └── rich 15.0.0
            └── [feature: 'default'] (pypi)
        ");
        insta::assert_snapshot!(render_tree(manifest, lock, None), @"
        ├── python 3.12.12
        └── rich 15.0.0  (pypi)
            └── pygments 2.21.0
        ");
    }

    #[test]
    fn pypi_extras_tree_json_snapshot() {
        let manifest = std::path::Path::new(env!("CARGO_WORKSPACE_DIR"))
            .join("examples/editable-with-extras/pixi.toml");
        insta::assert_snapshot!(render_pypi_tree_json(&manifest, Subdir::Linux64));
    }
}
