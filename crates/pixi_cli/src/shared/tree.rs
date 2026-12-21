//! Builds dependency trees and renders them as text or JSON.

use ahash::{HashSet, HashSetExt};
use console::Color;
use regex::Regex;
use serde::Serialize;
use std::collections::HashMap;
use std::io::Write;

/// Defines the source of a package. Global packages can only have Conda dependencies.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageSource {
    Conda,
    Pypi,
}

/// Identifies a package of a dependency map. A conda and a PyPI package can
/// have the same name, e.g. when a PyPI package shadows a conda package that
/// doesn't declare its PyPI name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackageId {
    pub name: String,
    pub source: PackageSource,
}

/// An edge from a package to one of its dependencies, optionally tagged with
/// the parent extras that activated it.
#[derive(Debug, Clone)]
pub struct Dependency {
    pub id: PackageId,
    /// Names of the parent's extras whose marker made this edge active. Empty
    /// for base (non-extra-gated) dependencies.
    pub via_extras: Vec<String>,
}

/// A feature of the manifest that requests a package directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirectRequirement {
    pub feature: String,
    #[serde(flatten)]
    pub dependency_type: DependencyType,
}

/// How a feature requests a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "dependency_type", rename_all = "lowercase")]
pub enum DependencyType {
    /// A standard conda dependency, from e.g. `[dependencies]`.
    Conda,
    /// A dependency from a Pypi package source, e.g. `[pypi-dependencies]`.
    Pypi,
    /// A dependency of the source package of a `[dev]` entry.
    Dev { source: String },
}

/// Whether the inverted tree names the feature of each request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureLabels {
    /// Follow each requested package with a line per request, naming the
    /// feature and the dependency type.
    Show,
    /// Label the requested package's own line with its dependency types, as
    /// the tree without `--invert` does, because the workspace has only the
    /// default feature.
    Hide,
}

impl DirectRequirement {
    /// The text of the request line.
    fn label(&self) -> String {
        let feature = format!("[feature: '{}']", self.feature);
        match &self.dependency_type {
            DependencyType::Conda => feature,
            DependencyType::Pypi => format!("{feature} (pypi)"),
            DependencyType::Dev { source } => format!("{feature} (dev: {source})"),
        }
    }
}

/// Represents a view of a Package with only the fields required for the tree visualization.
#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    /// `None` if the lock file doesn't record a version.
    pub version: Option<String>,
    pub dependencies: Vec<Dependency>,
    pub needed_by: Vec<PackageId>,
    pub source: PackageSource,
    /// The `[dev]` entries whose source packages require this package.
    pub dev_sources: Vec<String>,
    /// The features that request this package directly, or `None` where
    /// requests aren't tracked, such as in global environments.
    pub requested_in: Option<Vec<DirectRequirement>>,
}

impl Package {
    pub fn id(&self) -> PackageId {
        PackageId {
            name: self.name.clone(),
            source: self.source,
        }
    }
}

/// A node of a rendered dependency tree.
///
/// Every package is expanded only once. Later occurrences are marked with
/// `is_deduplicated` and have no children.
#[derive(Debug, Serialize)]
pub struct TreeNode {
    pub name: String,
    /// `None` for source packages, and for packages that aren't part of the
    /// locked environment.
    pub version: Option<String>,
    /// `None` if the package isn't part of the locked environment.
    pub kind: Option<PackageSource>,
    /// Whether the package is directly specified in the manifest.
    pub is_explicit: bool,
    /// The `[dev]` entries whose source packages require this package.
    pub dev_sources: Vec<String>,
    /// The features that request this package directly, or `None` where
    /// requests aren't tracked, such as in global environments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_in: Option<Vec<DirectRequirement>>,
    pub via_extras: Vec<String>,
    pub is_deduplicated: bool,
    /// Whether `--depth` or the path limit hid some of the packages that
    /// depend on this one.
    pub is_truncated: bool,
    #[serde(flatten)]
    pub children: Children,
}

/// The children of a [`TreeNode`], serialized under a key that depends on
/// the direction of the tree.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Children {
    Dependencies(Vec<TreeNode>),
    RequiredBy(Vec<TreeNode>),
}

impl Children {
    fn nodes(&self) -> &[TreeNode] {
        match self {
            Children::Dependencies(nodes) | Children::RequiredBy(nodes) => nodes,
        }
    }
}

#[derive(Debug)]
pub enum Tree {
    /// Packages with their dependencies below them.
    Dependencies {
        roots: Vec<TreeNode>,
        /// The roots are transitive dependencies because no direct dependency
        /// matched the regex.
        transitive_roots: bool,
    },
    /// Packages with the packages that depend on them below them.
    Inverted {
        roots: Vec<TreeNode>,
        /// The tree stops after [`MAX_PATHS`] paths.
        is_cut_short: bool,
    },
}

impl Tree {
    pub fn roots(&self) -> &[TreeNode] {
        match self {
            Tree::Dependencies { roots, .. } | Tree::Inverted { roots, .. } => roots,
        }
    }

    /// Whether the tree stops after [`MAX_PATHS`] paths.
    pub fn is_cut_short(&self) -> bool {
        matches!(
            self,
            Tree::Inverted {
                is_cut_short: true,
                ..
            }
        )
    }
}

/// The most paths an inverted tree shows. Without deduplication, a low-level
/// package such as `libgcc` can be reached through billions of paths.
pub const MAX_PATHS: usize = 10_000;

/// How an inverted tree walks from a package to the packages that depend on it.
#[derive(Debug, Clone)]
pub struct InvertOptions {
    /// Show the dependents of a package every time it appears, instead of
    /// once followed by `(*)`.
    pub no_dedupe: bool,
    /// The most levels of dependents shown below a matching package.
    pub depth: usize,
}

impl Default for InvertOptions {
    fn default() -> Self {
        Self {
            no_dedupe: false,
            depth: 255,
        }
    }
}

/// An error from building or printing a dependency tree.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum TreeError {
    #[error("invalid regular expression")]
    InvalidRegex(#[source] regex::Error),

    #[error("no packages match '{0}'")]
    NoMatch(String),

    #[error("failed to write the dependency tree")]
    Write(#[source] std::io::Error),
}

struct Symbols {
    down: &'static str,
    tee: &'static str,
    ell: &'static str,
    empty: &'static str,
}

static UTF8_SYMBOLS: Symbols = Symbols {
    down: "│  ",
    tee: "├──",
    ell: "└──",
    empty: "   ",
};

/// How [`print_requested_tree`] prints a tree.
pub enum TreeOutput<'a> {
    Text(FeatureLabels),
    /// A JSON array with the tree of `environment` as its only
    /// [`EnvironmentTree`].
    Json {
        environment: &'a str,
        platform: Option<&'a str>,
    },
}

/// Builds the tree requested on the command line and prints it.
pub fn print_requested_tree(
    dep_map: &HashMap<PackageId, Package>,
    direct_deps: &HashSet<PackageId>,
    regex: Option<&str>,
    invert: Option<&InvertOptions>,
    output: TreeOutput<'_>,
) -> Result<(), TreeError> {
    let tree = build_requested_tree(dep_map, direct_deps, regex, invert)?;

    let mut handle = std::io::stdout().lock();
    match output {
        TreeOutput::Text(feature_labels) => print_tree(&mut handle, &tree, feature_labels),
        TreeOutput::Json {
            environment,
            platform,
        } => print_trees_json(
            &mut handle,
            &[EnvironmentTree {
                environment,
                platform,
                tree: tree.roots(),
            }],
        ),
    }
    .map_err(TreeError::Write)?;

    if tree.is_cut_short() {
        warn_cut_short();
    }
    Ok(())
}

/// Builds the tree requested on the command line: inverted with `invert`,
/// which clap only accepts together with a regex.
pub fn build_requested_tree(
    dep_map: &HashMap<PackageId, Package>,
    direct_deps: &HashSet<PackageId>,
    regex: Option<&str>,
    invert: Option<&InvertOptions>,
) -> Result<Tree, TreeError> {
    match (regex, invert) {
        (Some(regex), Some(options)) => build_inverted_dependency_tree(
            &build_reverse_dependency_map(dep_map),
            direct_deps,
            regex,
            options,
        ),
        _ => build_dependency_tree(dep_map, direct_deps, regex),
    }
}

/// Warns that an inverted tree stops after [`MAX_PATHS`] paths.
pub fn warn_cut_short() {
    tracing::warn!("stopped after {MAX_PATHS} paths, use a lower `--depth` to see more packages");
}

/// Builds a tree with the direct dependencies as roots and their transitive
/// dependencies below them.
///
/// Packages required by a `[dev]` entry, and packages that no other package
/// depends on, are roots too, listed after the direct dependencies. Without a regex, so are packages left unreached in a cycle,
/// so that every package appears in the tree.
///
/// If a regex is given, only roots matching it are kept. If no root matches,
/// the matching transitive dependencies become the roots.
pub fn build_dependency_tree(
    dep_map: &HashMap<PackageId, Package>,
    direct_deps: &HashSet<PackageId>,
    regex: Option<&str>,
) -> Result<Tree, TreeError> {
    let required: HashSet<&PackageId> = dep_map
        .values()
        .flat_map(|p| p.dependencies.iter().map(|d| &d.id))
        .collect();
    let mut direct_roots: Vec<PackageId> = direct_deps.iter().cloned().collect();
    direct_roots.sort();
    let mut other_roots: Vec<PackageId> = dep_map
        .iter()
        .filter(|(id, p)| {
            !direct_deps.contains(*id) && (!p.dev_sources.is_empty() || !required.contains(id))
        })
        .map(|(id, _)| id.clone())
        .collect();
    other_roots.sort();
    let mut root_names: Vec<PackageId> = direct_roots.into_iter().chain(other_roots).collect();
    let mut transitive_roots = false;

    if let Some(pattern) = regex {
        let regex = Regex::new(pattern).map_err(TreeError::InvalidRegex)?;

        root_names.retain(|p| regex.is_match(&p.name));

        if root_names.is_empty() {
            root_names = dep_map
                .keys()
                .filter(|p| regex.is_match(&p.name))
                .cloned()
                .collect();
            root_names.sort();

            if root_names.is_empty() {
                return Err(TreeError::NoMatch(pattern.to_string()));
            }

            tracing::info!(
                "No top-level dependencies matched the regular expression, showing matching transitive dependencies"
            );
            transitive_roots = true;
        }
    }

    let mut visited = HashSet::new();
    let mut roots = Vec::new();
    for name in root_names {
        let Some(package) = dep_map.get(&name) else {
            continue;
        };
        // Roots that were already expanded below an earlier root are kept,
        // so that every root is listed.
        let is_deduplicated = !visited.insert(name);
        let children = if is_deduplicated {
            Vec::new()
        } else {
            dependency_nodes(package, dep_map, direct_deps, &mut visited)
        };
        roots.push(package_node(
            package,
            direct_deps,
            Vec::new(),
            is_deduplicated,
            Children::Dependencies(children),
        ));
    }

    if regex.is_none() {
        // Packages in a cycle that nothing outside the cycle depends on.
        let mut names: Vec<&PackageId> = dep_map.keys().collect();
        names.sort();
        for name in names {
            if !visited.insert(name.clone()) {
                continue;
            }
            let package = &dep_map[name];
            let children = dependency_nodes(package, dep_map, direct_deps, &mut visited);
            roots.push(package_node(
                package,
                direct_deps,
                Vec::new(),
                false,
                Children::Dependencies(children),
            ));
        }
    }

    Ok(Tree::Dependencies {
        roots,
        transitive_roots,
    })
}

fn dependency_nodes(
    package: &Package,
    dep_map: &HashMap<PackageId, Package>,
    direct_deps: &HashSet<PackageId>,
    visited: &mut HashSet<PackageId>,
) -> Vec<TreeNode> {
    let mut nodes = Vec::with_capacity(package.dependencies.len());
    for edge in &package.dependencies {
        let is_deduplicated = !visited.insert(edge.id.clone());
        let node = match dep_map.get(&edge.id) {
            Some(dep) => {
                let children = if is_deduplicated {
                    Vec::new()
                } else {
                    dependency_nodes(dep, dep_map, direct_deps, visited)
                };
                package_node(
                    dep,
                    direct_deps,
                    edge.via_extras.clone(),
                    is_deduplicated,
                    Children::Dependencies(children),
                )
            }
            None => TreeNode {
                name: edge.id.name.clone(),
                version: None,
                kind: None,
                is_explicit: false,
                dev_sources: Vec::new(),
                // Tracked like the requests of the package that requires it.
                requested_in: package.requested_in.as_ref().map(|_| Vec::new()),
                via_extras: edge.via_extras.clone(),
                is_deduplicated,
                is_truncated: false,
                children: Children::Dependencies(Vec::new()),
            },
        };
        nodes.push(node);
    }
    nodes
}

/// Builds a tree with the packages matching `regex` as roots and the packages
/// that depend on them below them.
///
/// Packages that the manifest or a `[dev]` entry requests are followed by the
/// features that request them, so that the tree shows why the matching
/// package is installed.
///
/// `inverted_dep_map` must have its `needed_by` fields filled via
/// [`build_reverse_dependency_map`].
pub fn build_inverted_dependency_tree(
    inverted_dep_map: &HashMap<PackageId, Package>,
    direct_deps: &HashSet<PackageId>,
    pattern: &str,
    options: &InvertOptions,
) -> Result<Tree, TreeError> {
    let regex = Regex::new(pattern).map_err(TreeError::InvalidRegex)?;

    let mut root_names: Vec<&PackageId> = inverted_dep_map
        .keys()
        .filter(|p| regex.is_match(&p.name))
        .collect();
    if root_names.is_empty() {
        return Err(TreeError::NoMatch(pattern.to_string()));
    }
    root_names.sort();

    let mut walk = InvertedWalk {
        dep_map: inverted_dep_map,
        direct_deps,
        options,
        visited: HashSet::new(),
        ancestors: Vec::new(),
        paths: 0,
        is_cut_short: false,
    };
    // Roots past the path limit are still listed, marked as truncated.
    let roots = root_names
        .into_iter()
        .map(|name| walk.node(&inverted_dep_map[name], 0))
        .collect();

    Ok(Tree::Inverted {
        roots,
        is_cut_short: walk.is_cut_short,
    })
}

/// The state of building an inverted tree.
struct InvertedWalk<'a> {
    dep_map: &'a HashMap<PackageId, Package>,
    direct_deps: &'a HashSet<PackageId>,
    options: &'a InvertOptions,
    /// The packages already expanded, when deduplicating.
    visited: HashSet<PackageId>,
    /// The packages on the path from the root to the current node, which stop
    /// cycles when not deduplicating.
    ancestors: Vec<PackageId>,
    /// The number of branches ended so far.
    paths: usize,
    is_cut_short: bool,
}

impl<'a> InvertedWalk<'a> {
    /// Builds the node of `package`, `level` levels below a root.
    fn node(&mut self, package: &'a Package, level: usize) -> TreeNode {
        let id = package.id();
        let is_deduplicated = if self.options.no_dedupe {
            self.ancestors.contains(&id)
        } else {
            !self.visited.insert(id.clone())
        };
        let expand = !is_deduplicated && !package.needed_by.is_empty();
        let mut is_truncated = expand && level >= self.options.depth;

        let mut children = Vec::new();
        if expand && !is_truncated {
            let dep_map = self.dep_map;
            self.ancestors.push(id);
            for dependent_id in &package.needed_by {
                let Some(dependent) = dep_map.get(dependent_id) else {
                    continue;
                };
                if self.paths >= MAX_PATHS {
                    self.is_cut_short = true;
                    is_truncated = true;
                    break;
                }
                children.push(self.node(dependent, level + 1));
            }
            self.ancestors.pop();
        }
        if children.is_empty() {
            self.paths += 1;
        }

        let mut node = package_node(
            package,
            self.direct_deps,
            Vec::new(),
            is_deduplicated,
            Children::RequiredBy(children),
        );
        node.is_truncated = is_truncated;
        node
    }
}

fn package_node(
    package: &Package,
    direct_deps: &HashSet<PackageId>,
    via_extras: Vec<String>,
    is_deduplicated: bool,
    children: Children,
) -> TreeNode {
    TreeNode {
        name: package.name.clone(),
        version: package.version.clone(),
        kind: Some(package.source),
        is_explicit: direct_deps.contains(&package.id()),
        dev_sources: package.dev_sources.clone(),
        requested_in: package.requested_in.clone(),
        via_extras,
        is_deduplicated,
        is_truncated: false,
        children,
    }
}

/// Prints the tree with box-drawing characters.
pub fn print_tree(
    handle: &mut impl Write,
    tree: &Tree,
    feature_labels: FeatureLabels,
) -> std::io::Result<()> {
    match tree {
        Tree::Dependencies {
            roots,
            transitive_roots,
        } => {
            for (index, root) in roots.iter().enumerate() {
                let last = index == roots.len() - 1;
                let symbol = match (transitive_roots, last) {
                    (true, _) => "",
                    (false, true) => UTF8_SYMBOLS.ell,
                    (false, false) => UTF8_SYMBOLS.tee,
                };
                // Without a manifest dependency above it, a root needs a reason.
                let note = if !transitive_roots && !root.is_explicit && root.dev_sources.is_empty()
                {
                    " (not required by any dependency)"
                } else {
                    ""
                };
                print_node(handle, &format!("{symbol} "), root, note, false)?;
                let prefix = if last {
                    UTF8_SYMBOLS.empty
                } else {
                    UTF8_SYMBOLS.down
                };
                print_children(handle, &format!("{prefix} "), root, false)?;
            }
        }
        Tree::Inverted { roots, .. } => {
            let request_lines = feature_labels == FeatureLabels::Show;
            for root in roots {
                print_node(handle, "\n", root, "", request_lines)?;
                print_children(handle, "", root, request_lines)?;
            }
        }
    }
    Ok(())
}

/// Prints the children of `node`. With `request_lines`, the features that
/// request the node come first, each as the end of a branch, unless the node
/// is deduplicated.
fn print_children(
    handle: &mut impl Write,
    prefix: &str,
    node: &TreeNode,
    request_lines: bool,
) -> std::io::Result<()> {
    let requests: Vec<String> = if request_lines && !node.is_deduplicated {
        node.requested_in
            .iter()
            .flatten()
            .map(DirectRequirement::label)
            .collect()
    } else {
        // A deduplicated node was shown with its requests earlier.
        Vec::new()
    };
    let children = node.children.nodes();
    let count = requests.len() + children.len();
    for (index, request) in requests.iter().enumerate() {
        let symbol = if index == count - 1 {
            UTF8_SYMBOLS.ell
        } else {
            UTF8_SYMBOLS.tee
        };
        write_or_exit(writeln!(
            handle,
            "{prefix}{symbol} {}",
            console::style(request).fg(Color::Green)
        ))?;
    }
    for (index, child) in children.iter().enumerate() {
        let last = requests.len() + index == count - 1;
        let (symbol, continuation) = if last {
            (UTF8_SYMBOLS.ell, UTF8_SYMBOLS.empty)
        } else {
            (UTF8_SYMBOLS.tee, UTF8_SYMBOLS.down)
        };
        print_node(
            handle,
            &format!("{prefix}{symbol} "),
            child,
            "",
            request_lines,
        )?;
        print_children(
            handle,
            &format!("{prefix}{continuation} "),
            child,
            request_lines,
        )?;
    }
    Ok(())
}

/// Prints one line for `node`, labelled `(pypi)` if a PyPI dependency requests
/// it and with the `[dev]` entries that require it. With `request_lines`, both
/// are left to its request lines.
fn print_node(
    handle: &mut impl Write,
    prefix: &str,
    node: &TreeNode,
    note: &str,
    request_lines: bool,
) -> std::io::Result<()> {
    let extras_label = if node.via_extras.is_empty() {
        String::new()
    } else {
        format!("(extra: {})", node.via_extras.join(", "))
    };
    let is_pypi_request = node
        .requested_in
        .iter()
        .flatten()
        .any(|request| request.dependency_type == DependencyType::Pypi);
    let pypi_label = if request_lines || !is_pypi_request {
        ""
    } else {
        " (pypi)"
    };
    let dev_label = if request_lines || node.dev_sources.is_empty() {
        String::new()
    } else {
        format!(" (dev: {})", node.dev_sources.join(", "))
    };
    let name = if node.is_explicit {
        console::style(node.name.as_str()).fg(Color::Green).bold()
    } else {
        console::style(node.name.as_str())
    };
    let version = match (&node.version, node.kind) {
        (Some(version), _) => version.as_str(),
        (None, Some(_)) => "<source>",
        (None, None) => "",
    };
    let version = console::style(version).fg(match node.kind {
        Some(PackageSource::Pypi) => Color::Blue,
        Some(PackageSource::Conda) | None => Color::Yellow,
    });
    write_or_exit(writeln!(
        handle,
        "{}{} {} {}{}{}{}{}{}",
        prefix,
        name,
        version,
        console::style(extras_label).fg(Color::Cyan),
        console::style(pypi_label).fg(Color::Magenta),
        console::style(dev_label).fg(Color::Magenta),
        if node.is_deduplicated { " (*)" } else { "" },
        if node.is_truncated { " (…)" } else { "" },
        console::style(note).dim()
    ))
}

/// The tree of one environment on one platform, as an element of the JSON
/// array that `--json` prints.
#[derive(Debug, Serialize)]
pub struct EnvironmentTree<'a> {
    pub environment: &'a str,
    /// The workspace platform name, left out for global environments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<&'a str>,
    /// The roots of the tree, empty if no package matches the regex.
    pub tree: &'a [TreeNode],
}

/// Prints the trees as a JSON array.
pub fn print_trees_json(
    handle: &mut impl Write,
    trees: &[EnvironmentTree<'_>],
) -> std::io::Result<()> {
    let json =
        serde_json::to_string_pretty(trees).expect("a tree only contains strings and booleans");
    write_or_exit(writeln!(handle, "{json}"))
}

/// Exits gracefully if the reader closed the pipe, e.g. `pixi tree | head`.
pub fn write_or_exit(result: std::io::Result<()>) -> std::io::Result<()> {
    if let Err(e) = &result
        && e.kind() == std::io::ErrorKind::BrokenPipe
    {
        std::process::exit(0);
    }
    result
}

/// Creates an inverted dependency graph by populating each package's `needed_by` field with the packages
/// that directly depend on it, sorted by name.
pub fn build_reverse_dependency_map(
    dep_map: &HashMap<PackageId, Package>,
) -> HashMap<PackageId, Package> {
    let mut inverted_deps = dep_map.clone();

    for pkg in dep_map.values() {
        for edge in pkg.dependencies.iter() {
            if let Some(idep) = inverted_deps.get_mut(&edge.id) {
                idep.needed_by.push(pkg.id());
            }
        }
    }
    for pkg in inverted_deps.values_mut() {
        pkg.needed_by.sort();
    }

    inverted_deps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str, source: PackageSource, deps: &[(&str, &[&str])]) -> Package {
        Package {
            name: name.to_string(),
            version: Some("1.0".to_string()),
            dependencies: deps
                .iter()
                .map(|(name, extras)| Dependency {
                    id: conda_id(name),
                    via_extras: extras.iter().map(ToString::to_string).collect(),
                })
                .collect(),
            needed_by: Vec::new(),
            source,
            dev_sources: Vec::new(),
            requested_in: Some(Vec::new()),
        }
    }

    fn conda_id(name: &str) -> PackageId {
        PackageId {
            name: name.to_string(),
            source: PackageSource::Conda,
        }
    }

    /// `a -> b -> c -> a` is a cycle, `d` reaches `c` through an extra and
    /// `a` depends on `ghost`, which isn't locked. Nothing direct reaches
    /// `e -> f` or the cycle `g -> h -> g`. The `[dev]` entry `mypkg` requires
    /// `c` and `e`, and `otherpkg` requires `c`.
    fn graph() -> (HashMap<PackageId, Package>, HashSet<PackageId>) {
        let packages = [
            package(
                "a",
                PackageSource::Conda,
                &[("b", &[]), ("c", &[]), ("ghost", &[])],
            ),
            package("b", PackageSource::Conda, &[("c", &[])]),
            package("c", PackageSource::Conda, &[("a", &[])]),
            package("d", PackageSource::Pypi, &[("c", &["x"])]),
            package("e", PackageSource::Conda, &[("f", &[])]),
            package("f", PackageSource::Conda, &[]),
            package("g", PackageSource::Conda, &[("h", &[])]),
            package("h", PackageSource::Conda, &[("g", &[])]),
        ];
        let direct_deps = packages
            .iter()
            .filter(|p| ["a", "b", "d"].contains(&p.name.as_str()))
            .map(Package::id)
            .collect();
        let mut dep_map: HashMap<PackageId, Package> =
            packages.into_iter().map(|p| (p.id(), p)).collect();
        dep_map.get_mut(&conda_id("c")).unwrap().dev_sources =
            vec!["mypkg".into(), "otherpkg".into()];
        dep_map.get_mut(&conda_id("e")).unwrap().dev_sources = vec!["mypkg".into()];
        let request = |feature: &str, dependency_type: DependencyType| DirectRequirement {
            feature: feature.into(),
            dependency_type,
        };
        dep_map.get_mut(&conda_id("a")).unwrap().requested_in =
            Some(vec![request("default", DependencyType::Conda)]);
        dep_map.get_mut(&conda_id("b")).unwrap().requested_in = Some(vec![
            request("default", DependencyType::Conda),
            request("test", DependencyType::Conda),
        ]);
        dep_map
            .get_mut(&PackageId {
                name: "d".into(),
                source: PackageSource::Pypi,
            })
            .unwrap()
            .requested_in = Some(vec![request("default", DependencyType::Pypi)]);
        let dev = |source: &str| {
            request(
                "default",
                DependencyType::Dev {
                    source: source.into(),
                },
            )
        };
        dep_map.get_mut(&conda_id("c")).unwrap().requested_in =
            Some(vec![dev("mypkg"), dev("otherpkg")]);
        dep_map.get_mut(&conda_id("e")).unwrap().requested_in = Some(vec![dev("mypkg")]);
        (dep_map, direct_deps)
    }

    fn inverted(pattern: &str, options: InvertOptions) -> Tree {
        let (dep_map, direct_deps) = graph();
        build_inverted_dependency_tree(
            &build_reverse_dependency_map(&dep_map),
            &direct_deps,
            pattern,
            &options,
        )
        .unwrap()
    }

    fn render_text(tree: &Tree, feature_labels: FeatureLabels) -> String {
        console::set_colors_enabled(false);
        let mut text = Vec::new();
        print_tree(&mut text, tree, feature_labels).unwrap();
        String::from_utf8(text)
            .unwrap()
            .trim_start()
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Renders `tree` as `--json` prints it, for the default environment on
    /// `platform`.
    fn render_json(tree: &Tree, platform: Option<&str>) -> String {
        let mut json = Vec::new();
        print_trees_json(
            &mut json,
            &[EnvironmentTree {
                environment: "default",
                platform,
                tree: tree.roots(),
            }],
        )
        .unwrap();
        String::from_utf8(json).unwrap()
    }

    fn render(tree: &Tree) -> String {
        console::set_colors_enabled(false);
        let mut text = Vec::new();
        print_tree(&mut text, tree, FeatureLabels::Show).unwrap();
        format!(
            "{}\n{}",
            String::from_utf8(text).unwrap(),
            render_json(tree, Some("linux-64"))
        )
    }

    #[test]
    fn full_tree() {
        let (dep_map, direct_deps) = graph();
        let tree = build_dependency_tree(&dep_map, &direct_deps, None).unwrap();
        insta::assert_snapshot!(render(&tree));
    }

    #[test]
    fn regex_matching_direct_dependency() {
        let (dep_map, direct_deps) = graph();
        let tree = build_dependency_tree(&dep_map, &direct_deps, Some("^d$")).unwrap();
        insta::assert_snapshot!(render(&tree));
    }

    #[test]
    fn regex_matching_non_direct_root() {
        let (dep_map, direct_deps) = graph();
        let tree = build_dependency_tree(&dep_map, &direct_deps, Some("^e$")).unwrap();
        insta::assert_snapshot!(render(&tree));
    }

    #[test]
    fn regex_falls_back_to_transitive_dependencies() {
        let (dep_map, direct_deps) = graph();
        let tree = build_dependency_tree(&dep_map, &direct_deps, Some("^c$")).unwrap();
        insta::assert_snapshot!(render(&tree));
    }

    #[test]
    fn regex_without_match() {
        let (dep_map, direct_deps) = graph();
        let error = build_dependency_tree(&dep_map, &direct_deps, Some("^nope$")).unwrap_err();
        assert!(matches!(error, TreeError::NoMatch(_)), "{error:?}");
    }

    #[test]
    fn inverted_tree() {
        let (dep_map, direct_deps) = graph();
        let tree = build_inverted_dependency_tree(
            &build_reverse_dependency_map(&dep_map),
            &direct_deps,
            "^[bc]$",
            &InvertOptions::default(),
        )
        .unwrap();
        insta::assert_snapshot!(render(&tree));
    }

    /// Branches climb past direct dependencies, and cycles end in `(*)`.
    #[test]
    fn inverted_tree_climbs_past_direct_dependencies() {
        let tree = inverted("^c$", InvertOptions::default());
        insta::assert_snapshot!(render_text(&tree, FeatureLabels::Show), @r"
        c 1.0
        ├── [feature: 'default'] (dev: mypkg)
        ├── [feature: 'default'] (dev: otherpkg)
        ├── a 1.0
        │   ├── [feature: 'default']
        │   └── c 1.0  (*)
        ├── b 1.0
        │   ├── [feature: 'default']
        │   ├── [feature: 'test']
        │   └── a 1.0  (*)
        └── d 1.0
            └── [feature: 'default'] (pypi)
        ");
    }

    /// Without feature labels, the requested packages are labelled with their
    /// dependency types on their own line, as in the tree without `--invert`.
    #[test]
    fn inverted_tree_without_feature_labels() {
        let tree = inverted("^c$", InvertOptions::default());
        insta::assert_snapshot!(render_text(&tree, FeatureLabels::Hide), @r"
        c 1.0  (dev: mypkg, otherpkg)
        ├── a 1.0
        │   └── c 1.0  (dev: mypkg, otherpkg) (*)
        ├── b 1.0
        │   └── a 1.0  (*)
        └── d 1.0  (pypi)
        ");
    }

    /// Without tracked requests, as in global environments, the JSON nodes
    /// have no `requested_in` field.
    #[test]
    fn json_omits_untracked_requests() {
        let (mut dep_map, direct_deps) = graph();
        for package in dep_map.values_mut() {
            package.requested_in = None;
        }
        let tree = build_dependency_tree(&dep_map, &direct_deps, None).unwrap();
        assert!(!render_json(&tree, None).contains("requested_in"));
    }

    /// Without deduplication, `a` is expanded below both `c` and `b`, and only
    /// a package already on the path ends a branch with `(*)`.
    #[test]
    fn inverted_tree_without_dedupe() {
        let tree = inverted(
            "^c$",
            InvertOptions {
                no_dedupe: true,
                ..Default::default()
            },
        );
        insta::assert_snapshot!(render_text(&tree, FeatureLabels::Show), @r"
        c 1.0
        ├── [feature: 'default'] (dev: mypkg)
        ├── [feature: 'default'] (dev: otherpkg)
        ├── a 1.0
        │   ├── [feature: 'default']
        │   └── c 1.0  (*)
        ├── b 1.0
        │   ├── [feature: 'default']
        │   ├── [feature: 'test']
        │   └── a 1.0
        │       ├── [feature: 'default']
        │       └── c 1.0  (*)
        └── d 1.0
            └── [feature: 'default'] (pypi)
        ");
    }

    /// `--depth` marks the packages whose dependents it hides with `(…)`.
    #[test]
    fn inverted_tree_depth() {
        let tree = inverted(
            "^h$",
            InvertOptions {
                depth: 1,
                no_dedupe: true,
            },
        );
        insta::assert_snapshot!(render_text(&tree, FeatureLabels::Show), @r"
        h 1.0
        └── g 1.0  (…)
        ");
    }

    /// Each package matching `x0` is reached through 2^14 paths, of which the
    /// tree shows the first `MAX_PATHS`. The packages whose dependents were cut
    /// off are marked as truncated, including `x0b`, which is never reached.
    #[test]
    fn inverted_tree_stops_after_max_paths() {
        let levels = 14;
        let mut dep_map = HashMap::new();
        for level in 0..=levels {
            for side in ["a", "b"] {
                let deps: Vec<(String, &[&str])> = if level == 0 {
                    Vec::new()
                } else {
                    vec![
                        (format!("x{}a", level - 1), &[]),
                        (format!("x{}b", level - 1), &[]),
                    ]
                };
                let deps: Vec<(&str, &[&str])> =
                    deps.iter().map(|(n, e)| (n.as_str(), *e)).collect();
                let p = package(&format!("x{level}{side}"), PackageSource::Conda, &deps);
                dep_map.insert(p.id(), p);
            }
        }
        let tree = build_inverted_dependency_tree(
            &build_reverse_dependency_map(&dep_map),
            &HashSet::new(),
            "^x0[ab]$",
            &InvertOptions {
                no_dedupe: true,
                ..Default::default()
            },
        )
        .unwrap();

        fn leaves(node: &TreeNode) -> usize {
            match node.children.nodes() {
                [] => 1,
                children => children.iter().map(leaves).sum(),
            }
        }
        let Tree::Inverted {
            roots,
            is_cut_short,
        } = &tree
        else {
            panic!("expected an inverted tree");
        };
        fn truncated(node: &TreeNode) -> usize {
            usize::from(node.is_truncated)
                + node.children.nodes().iter().map(truncated).sum::<usize>()
        }
        assert!(is_cut_short);
        let [x0a, x0b] = roots.as_slice() else {
            panic!("expected both matching packages");
        };
        assert_eq!(leaves(x0a), MAX_PATHS);
        assert!(truncated(x0a) > 0);
        assert!(x0b.is_truncated);
        assert!(x0b.children.nodes().is_empty());
    }

    /// Without deduplication, a root that already appeared below an earlier
    /// root is expanded again instead of ending in `(*)`.
    #[test]
    fn inverted_tree_without_dedupe_expands_every_root() {
        let tree = inverted(
            "^[bc]$",
            InvertOptions {
                no_dedupe: true,
                ..Default::default()
            },
        );
        insta::assert_snapshot!(render_text(&tree, FeatureLabels::Show), @r"
        b 1.0
        ├── [feature: 'default']
        ├── [feature: 'test']
        └── a 1.0
            ├── [feature: 'default']
            └── c 1.0
                ├── [feature: 'default'] (dev: mypkg)
                ├── [feature: 'default'] (dev: otherpkg)
                ├── a 1.0  (*)
                ├── b 1.0  (*)
                └── d 1.0
                    └── [feature: 'default'] (pypi)

        c 1.0
        ├── [feature: 'default'] (dev: mypkg)
        ├── [feature: 'default'] (dev: otherpkg)
        ├── a 1.0
        │   ├── [feature: 'default']
        │   └── c 1.0  (*)
        ├── b 1.0
        │   ├── [feature: 'default']
        │   ├── [feature: 'test']
        │   └── a 1.0
        │       ├── [feature: 'default']
        │       └── c 1.0  (*)
        └── d 1.0
            └── [feature: 'default'] (pypi)
        ");
    }

    #[test]
    fn inverted_tree_without_match() {
        let (dep_map, direct_deps) = graph();
        let error = build_inverted_dependency_tree(
            &build_reverse_dependency_map(&dep_map),
            &direct_deps,
            "^nope$",
            &InvertOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(error, TreeError::NoMatch(_)), "{error:?}");
    }
}
