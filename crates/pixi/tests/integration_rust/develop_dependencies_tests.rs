use fs_err as fs;
use pixi_build_backend_passthrough::{PassthroughBackend, PassthroughBackendInstantiator};
use pixi_build_frontend::{
    BackendOutputStream, BackendOverride,
    in_memory::{InMemoryBackend, InMemoryBackendInstantiator},
    json_rpc::CommunicationError,
    types::{
        BackendCapabilities, NamedSpec, PackageSpec, PathSpec,
        procedures::{
            conda_outputs::{CondaOutputDependencies, CondaOutputsParams, CondaOutputsResult},
            initialize::InitializeParams,
        },
    },
};
use pixi_cli::cli_interface::CliInterface;
use pixi_consts::consts;
use pixi_core::environment::LockFileUsage;
use rattler_conda_types::Subdir;

use crate::{
    common::{LockFileExt, PixiControl},
    setup_tracing,
};
use pixi_test_utils::{MockRepoData, Package};

/// Helper function to create a package database with common test dependencies
fn create_test_package_database() -> MockRepoData {
    let mut db = MockRepoData::default();

    // Add common dependencies that our test packages will need
    db.add_package(Package::build("cmake", "3.20.0").finish());
    db.add_package(Package::build("make", "4.3.0").finish());
    db.add_package(Package::build("gcc", "11.0.0").finish());
    db.add_package(Package::build("openssl", "3.0.0").finish());
    db.add_package(Package::build("zlib", "1.2.11").finish());
    db.add_package(Package::build("python", "3.9.0").finish());
    db.add_package(Package::build("python", "3.10.0").finish());
    db.add_package(Package::build("python", "3.11.0").finish());
    db.add_package(Package::build("python", "3.12.0").finish());
    db.add_package(Package::build("python", "3.13.0").finish());
    db.add_package(Package::build("numpy", "1.21.0").finish());
    db.add_package(Package::build("requests", "2.26.0").finish());

    db
}

/// Helper function to create a source package directory with a pixi.toml
fn create_source_package(
    base_dir: &std::path::Path,
    name: &str,
    version: &str,
    dependencies: &str,
) -> std::path::PathBuf {
    let package_dir = base_dir.join(name);
    fs::create_dir_all(&package_dir).unwrap();

    let pixi_toml_content = format!(
        r#"
[package]
name = "{name}"
version = "{version}"

[package.build]
backend = {{ name = "in-memory", version = "0.1.0" }}

{dependencies}"#,
    );

    fs::write(package_dir.join("pixi.toml"), pixi_toml_content).unwrap();
    package_dir
}

/// Test that dev dependencies are correctly expanded and included in the lock file
#[tokio::test]
async fn test_dev_dependencies_basic() {
    setup_tracing();

    // Create a package database with common dependencies
    let package_database = create_test_package_database();

    // Convert to channel
    let channel = package_database.into_channel().await.unwrap();

    // Create a PixiControl instance with PassthroughBackend
    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create a source package with dependencies
    let _my_package = create_source_package(
        pixi.workspace_path(),
        "my-package",
        "1.0.0",
        r#"
[package.build-dependencies]
cmake = ">=3.0"

[package.host-dependencies]
openssl = ">=2.0"

[package.run-dependencies]
python = ">=3.8"
"#,
    );

    // Create a manifest with dev dependencies
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dev]
my-package = {{ path = "./my-package" }}
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Verify that the dependencies of my-package are in the lock file
    // but my-package itself is NOT built/installed
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "cmake",
        ),
        "cmake should be in the lock file (build dependency of dev package)"
    );

    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "openssl",
        ),
        "openssl should be in the lock file (host dependency of dev package)"
    );

    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "python",
        ),
        "python should be in the lock file (run dependency of dev package)"
    );

    assert!(
        !lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "my-package",
        ),
        "my-package itself should NOT be in the lock file (it's a dev dependency)"
    );
}

/// Test that source dependencies of dev packages are correctly expanded
#[tokio::test]
async fn test_dev_dependencies_with_source_dependencies() {
    setup_tracing();

    // Create a package database
    let package_database = create_test_package_database();

    let channel = package_database.into_channel().await.unwrap();

    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create package-b inside the workspace
    let package_b_path = create_source_package(
        pixi.workspace_path(),
        "package-b",
        "1.0.0",
        r#"
[package.run-dependencies]
numpy = ">=1.0"
"#,
    );

    // Create package-a inside the workspace that depends on package-b via path
    let _package_a = create_source_package(
        pixi.workspace_path(),
        "package-a",
        "1.0.0",
        &format!(
            r#"
[package.build-dependencies]
gcc = ">=9.0"

[package.run-dependencies]
package-b = {{ path = "{}" }}
requests = ">=2.0"
"#,
            package_b_path.to_string_lossy().replace('\\', "\\\\")
        ),
    );

    // Create a manifest with package-a as a dev dependency
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dev]
package-a = {{ path = "./package-a" }}
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file - this should correctly resolve the relative path from package-a to package-b
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Verify that package-a's dependencies are resolved correctly
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "gcc",
        ),
        "gcc should be in the lock file (build dependency of package-a)"
    );

    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "requests",
        ),
        "requests should be in the lock file (run dependency of package-a)"
    );

    // Verify that package-b's dependencies are also resolved
    // This tests that the relative path ../package-b was correctly resolved
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "numpy",
        ),
        "numpy should be in the lock file (run dependency of package-b, which is a source dependency of package-a)"
    );

    // Verify that package-a is NOT built (it's a dev dependency)
    assert!(
        !lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "package-a",
        ),
        "package-a should NOT be in the lock file (it's a dev dependency)"
    );

    // Note: package-b WILL be in the lock file because it's a source dependency
    // of package-a. Source dependencies need to be built to extract their dependencies.
    // This is expected behavior - only the direct dev dependencies are not built.
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "package-b",
        ),
        "package-b SHOULD be in the lock file (it's a source dependency that needs to be built)"
    );
}

/// Test that when multiple dev dependencies reference each other, they are correctly filtered
#[tokio::test]
async fn test_dev_dependencies_with_cross_references() {
    setup_tracing();

    let package_database = create_test_package_database();

    let channel = package_database.into_channel().await.unwrap();

    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create package-y in the workspace
    let package_y_path = create_source_package(
        pixi.workspace_path(),
        "package-y",
        "1.0.0",
        r#"
[package.host-dependencies]
openssl = ">=2.0"
"#,
    );

    // Create package-x that depends on package-y
    let _package_x = create_source_package(
        pixi.workspace_path(),
        "package-x",
        "1.0.0",
        &format!(
            r#"
[package.build-dependencies]
cmake = ">=3.0"

[package.run-dependencies]
package-y = {{ path = "{}" }}
"#,
            package_y_path.to_string_lossy().replace('\\', "\\\\")
        ),
    );

    // Add BOTH as dev dependencies
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dev]
package-x = {{ path = "./package-x" }}
package-y = {{ path = "{}" }}
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch),
        package_y_path.to_string_lossy().replace('\\', "\\\\")
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Verify that the dependencies are present
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "cmake",
        ),
        "cmake should be in the lock file (build dependency of package-x)"
    );

    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "openssl",
        ),
        "openssl should be in the lock file (host dependency of package-y)"
    );

    // Verify that neither package-x nor package-y are in the lock file
    // This is the key test: package-y is referenced by package-x, but since both are
    // dev dependencies, package-y should be filtered out from package-x's dependencies
    assert!(
        !lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "package-x",
        ),
        "package-x should NOT be in the lock file (it's a dev dependency)"
    );

    assert!(
        !lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "package-y",
        ),
        "package-y should NOT be in the lock file (it's a dev dependency)"
    );
}

/// Test that feature-specific dev dependencies work correctly
#[tokio::test]
async fn test_dev_dependencies_in_features() {
    setup_tracing();

    let package_database = create_test_package_database();

    let channel = package_database.into_channel().await.unwrap();

    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create a package for the feature
    let _feature_package = create_source_package(
        pixi.workspace_path(),
        "feature-package",
        "1.0.0",
        r#"
[package.run-dependencies]
zlib = ">=1.0"
"#,
    );

    // Create a manifest with feature-specific dev dependencies
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[environments]
test = ["test-feature"]

[feature.test-feature.dev]
feature-package = {{ path = "./feature-package" }}
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Verify that zlib is in the "test" environment but not in the default environment
    assert!(
        lock_file.contains_conda_package(
            "test",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "zlib",
        ),
        "zlib should be in the test environment lock file (run dependency of feature-package)"
    );

    assert!(
        !lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "zlib",
        ),
        "zlib should NOT be in the default environment (feature-package is only in test-feature)"
    );

    // Verify that feature-package itself is not built
    assert!(
        !lock_file.contains_conda_package(
            "test",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "feature-package",
        ),
        "feature-package should NOT be in the lock file (it's a dev dependency)"
    );
}

/// Test that a source package can be listed both in [dev] and in dependencies
/// without causing conflicts (the package is essentially included twice, once as a dev dep
/// and once as a regular source dep)
#[tokio::test]
async fn test_dev_and_regular_dependency_same_package() {
    setup_tracing();

    let package_database = create_test_package_database();

    let channel = package_database.into_channel().await.unwrap();

    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create a shared package that will be both a dev dependency and a regular dependency
    let shared_package_path = create_source_package(
        pixi.workspace_path(),
        "shared-package",
        "1.0.0",
        r#"
[package.host-dependencies]
python = ">=3.8"
"#,
    );

    // Create another package that depends on shared-package as a regular source dependency
    let _dependent_package = create_source_package(
        pixi.workspace_path(),
        "dependent-package",
        "1.0.0",
        &format!(
            r#"
[package.run-dependencies]
shared-package = {{ path = "{}" }}
numpy = ">=1.0"
"#,
            shared_package_path.to_string_lossy().replace('\\', "\\\\")
        ),
    );

    // Create a manifest that:
    // 1. Lists shared-package as a dev dependency
    // 2. Lists dependent-package as a regular source dependency
    // This means shared-package appears both as a dev dep and as a transitive source dep
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dependencies]
dependent-package = {{ path = "./dependent-package" }}

[dev]
shared-package = {{ path = "{}" }}
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch),
        shared_package_path.to_string_lossy().replace('\\', "\\\\")
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file - this should work without conflicts
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Verify that python is in the lock file (from shared-package's dependencies)
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "python",
        ),
        "python should be in the lock file (run dependency of shared-package)"
    );

    // Verify that numpy is in the lock file (from dependent-package's dependencies)
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "numpy",
        ),
        "numpy should be in the lock file (run dependency of dependent-package)"
    );

    // Verify that dependent-package IS in the lock file (it's a regular source dependency)
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "dependent-package",
        ),
        "dependent-package SHOULD be in the lock file (it's a regular source dependency)"
    );

    // Key assertion: shared-package WILL appear in the lock file as a built package
    // because it's a source dependency of dependent-package.
    // The fact that it's also in [dev] doesn't prevent it from being built when
    // it's needed as a dependency of another package.
    // This is correct behavior - [dev] means "install my dependencies without building me",
    // but if another package needs it built, it will be built.
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "shared-package",
        ),
        "shared-package SHOULD be in the lock file (it's built as a source dependency of dependent-package)"
    );
}

/// Test that platform-specific dev dependencies work correctly
#[tokio::test]
async fn test_dev_dependencies_platform_specific() {
    setup_tracing();

    let package_database = create_test_package_database();

    let channel = package_database.into_channel().await.unwrap();

    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create a package for the current platform
    let _platform_package = create_source_package(
        pixi.workspace_path(),
        "platform-package",
        "1.0.0",
        r#"
[package.run-dependencies]
make = ">=4.0"
"#,
    );

    // Create a manifest with platform-specific dev dependencies
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[target.{}.dev]
platform-package = {{ path = "./platform-package" }}
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Verify that make is in the lock file for the current platform
    assert!(
        lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "make",
        ),
        "make should be in the lock file (run dependency of platform-package)"
    );

    // Verify that platform-package itself is not built
    assert!(
        !lock_file.contains_conda_package(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "platform-package",
        ),
        "platform-package should NOT be in the lock file (it's a dev dependency)"
    );
}

/// Test that variant selection chooses the highest matching version
/// When python = "*" with variants [3.10, 3.12], should select 3.12 even though 3.13 exists
#[tokio::test]
async fn test_dev_dependency_variant_selection() {
    setup_tracing();
    let package_database = create_test_package_database();

    let channel = package_database.into_channel().await.unwrap();

    // Create the test directory
    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create the variant-python-package directory
    create_source_package(
        pixi.workspace_path(),
        "variant-python-package",
        "0.1.0",
        r#"
[package.run-dependencies]
python = "*"
        "#,
    );

    // Create a manifest with dev dependencies and variants
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dependencies]

[dev]
variant-python-package = {{ path = "./variant-python-package" }}

[workspace.build-variants]
python = ["3.10", "3.12"]
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Verify that python 3.12 is in the lock file (highest variant)
    assert!(
        lock_file.contains_match_spec(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "python ==3.12.0",
        ),
        "Should select python 3.12 (highest available variant), not 3.13"
    );
}

/// Test that variant selection is constrained by regular dependencies
/// When python = "*" with variants [3.10, 3.12], but dependencies require <3.12, should select 3.10
#[tokio::test]
async fn test_dev_dependency_variant_constrained_by_dependencies() {
    setup_tracing();
    let package_database = create_test_package_database();

    let channel = package_database.into_channel().await.unwrap();

    // Create the test directory
    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create the variant-python-package directory
    create_source_package(
        pixi.workspace_path(),
        "variant-python-package",
        "0.1.0",
        r#"
[package.run-dependencies]
python = "*"
        "#,
    );

    // Create a manifest with dev dependencies, variants, and a constraining dependency
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dependencies]
python = "<3.12"

[dev]
variant-python-package = {{ path = "./variant-python-package" }}

[workspace.build-variants]
python = ["3.10", "3.12"]
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Verify that python 3.10 is in the lock file (constrained by dependency)
    assert!(
        lock_file.contains_match_spec(
            consts::DEFAULT_ENVIRONMENT_NAME,
            Subdir::current().unwrap_or(Subdir::NoArch),
            "python ==3.10.0",
        ),
        "Should select python 3.10 (constrained by dependency <3.12), not 3.12"
    );
}

/// Test that dev dependencies work correctly with solve groups.
///
/// When two environments share a solve group, and one of them has dev dependencies,
/// the environment with dev dependencies should include the packages that those
/// dev dependencies bring in.
///
/// This test verifies that when extracting packages for each environment from
/// the solve group's solution, dev dependencies are properly taken into account.
#[tokio::test]
async fn test_dev_dependencies_in_solve_group() {
    setup_tracing();

    let package_database = create_test_package_database();

    let channel = package_database.into_channel().await.unwrap();

    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Create a dev package that has run-dependencies
    let _dev_package = create_source_package(
        pixi.workspace_path(),
        "dev-tools",
        "1.0.0",
        r#"
[package.run-dependencies]
cmake = ">=3.0"
make = ">=4.0"
"#,
    );

    // Create a manifest with:
    // - Two environments in the same solve-group
    // - One environment (dev) has dev dependencies
    // - One environment (prod) does not have dev dependencies
    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dependencies]
python = "*"

[feature.dev-feature.dev]
dev-tools = {{ path = "./dev-tools" }}

[environments]
prod = {{ solve-group = "main" }}
dev = {{ features = ["dev-feature"], solve-group = "main" }}
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );

    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    // Update the lock file
    let lock_file = pixi.update_lock_file().await.unwrap();

    // Both environments should have python (shared dependency)
    assert!(
        lock_file.contains_conda_package(
            "prod",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "python"
        ),
        "prod environment should have python"
    );
    assert!(
        lock_file.contains_conda_package(
            "dev",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "python"
        ),
        "dev environment should have python"
    );

    // The dev environment should have the dependencies brought in by dev-tools
    // (cmake and make are run-dependencies of dev-tools)
    assert!(
        lock_file.contains_conda_package(
            "dev",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "cmake"
        ),
        "dev environment should have cmake (run-dependency of dev-tools)"
    );
    assert!(
        lock_file.contains_conda_package(
            "dev",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "make"
        ),
        "dev environment should have make (run-dependency of dev-tools)"
    );

    // The prod environment should NOT have cmake and make
    // (they are only brought in by dev-tools which is only in the dev environment)
    assert!(
        !lock_file.contains_conda_package(
            "prod",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "cmake"
        ),
        "prod environment should NOT have cmake"
    );
    assert!(
        !lock_file.contains_conda_package(
            "prod",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "make"
        ),
        "prod environment should NOT have make"
    );

    // dev-tools itself should NOT be built (it's a dev dependency)
    assert!(
        !lock_file.contains_conda_package(
            "dev",
            Subdir::current().unwrap_or(Subdir::NoArch),
            "dev-tools"
        ),
        "dev-tools should NOT be in the lock file (it's a dev dependency)"
    );
}

/// Wraps the [`PassthroughBackend`] so that every package also produces a
/// `foo-python` output that depends on the package from the same source, like
/// a multi-output recipe using `pin_subpackage`.
struct SiblingOutputBackend(PassthroughBackend);

impl InMemoryBackend for SiblingOutputBackend {
    fn capabilities(&self) -> BackendCapabilities {
        self.0.capabilities()
    }

    fn identifier(&self) -> &str {
        self.0.identifier()
    }

    fn conda_outputs(
        &self,
        params: CondaOutputsParams,
        output_stream: &(dyn BackendOutputStream + Send + 'static),
    ) -> Result<CondaOutputsResult, Box<CommunicationError>> {
        let mut result = self.0.conda_outputs(params, output_stream)?;
        let siblings: Vec<_> = result
            .outputs
            .iter()
            .map(|output| {
                let mut sibling = output.clone();
                sibling.metadata.name = "foo-python".parse().unwrap();
                sibling.build_dependencies = None;
                sibling.host_dependencies = None;
                sibling.run_dependencies = CondaOutputDependencies {
                    depends: vec![NamedSpec {
                        name: output.metadata.name.clone().into(),
                        spec: PackageSpec::Source(
                            PathSpec {
                                path: ".".to_string(),
                            }
                            .into(),
                        ),
                    }],
                    constraints: Vec::new(),
                };
                sibling
            })
            .collect();
        result.outputs.extend(siblings);
        Ok(result)
    }
}

struct SiblingOutputBackendInstantiator(PassthroughBackendInstantiator);

impl InMemoryBackendInstantiator for SiblingOutputBackendInstantiator {
    type Backend = SiblingOutputBackend;

    fn initialize(
        &self,
        params: InitializeParams,
    ) -> Result<Self::Backend, Box<CommunicationError>> {
        Ok(SiblingOutputBackend(self.0.initialize(params)?))
    }

    fn identifier(&self) -> &str {
        self.0.identifier()
    }
}

/// Test that outputs of a dev source that the requested output depends on are
/// developed as well, instead of being built from that same source.
#[tokio::test]
async fn test_dev_dependency_on_sibling_output() {
    setup_tracing();

    let package_database = create_test_package_database();
    let channel = package_database.into_channel().await.unwrap();

    let backend_override = BackendOverride::from_memory(SiblingOutputBackendInstantiator(
        PassthroughBackend::instantiator(),
    ));
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    // Produces `libfoo` and `foo-python`, which depends on `libfoo`.
    create_source_package(
        pixi.workspace_path(),
        "libfoo",
        "1.0.0",
        r#"
[package.run-dependencies]
zlib = ">=1.0"
"#,
    );

    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dev]
foo-python = {{ path = "./libfoo" }}
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );
    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    let lock_file = pixi.update_lock_file().await.unwrap();
    let platform = Subdir::current().unwrap_or(Subdir::NoArch);

    assert!(
        lock_file.contains_conda_package(consts::DEFAULT_ENVIRONMENT_NAME, platform, "zlib"),
        "zlib should be in the lock file (run dependency of the sibling output)"
    );
    for name in ["libfoo", "foo-python"] {
        assert!(
            !lock_file.contains_conda_package(consts::DEFAULT_ENVIRONMENT_NAME, platform, name),
            "{name} should NOT be in the lock file (it's part of the dev source)"
        );
    }

    pixi.lock().with_check(true).await.unwrap();
}

/// Test that `pixi list` reports, as the requested spec of a package, the
/// specs from both the manifest and the `[dev]` entries that require it.
#[tokio::test]
async fn test_list_requested_specs_of_dev_dependencies() {
    setup_tracing();

    let channel = create_test_package_database().into_channel().await.unwrap();
    let backend_override = BackendOverride::from_memory(PassthroughBackend::instantiator());
    let pixi = PixiControl::new()
        .unwrap()
        .with_backend_override(backend_override);

    create_source_package(
        pixi.workspace_path(),
        "package-a",
        "1.0.0",
        r#"
[package.build-dependencies]
cmake = ">=3.0"

[package.host-dependencies]
zlib = ">=1.2"

[package.run-dependencies]
zlib = "*"
python = ">=3.8"
"#,
    );
    create_source_package(
        pixi.workspace_path(),
        "package-b",
        "1.0.0",
        r#"
[package.host-dependencies]
zlib = "<1.3"

[package.run-dependencies]
python = "<3.12"
"#,
    );

    let manifest_content = format!(
        r#"
[workspace]
channels = ["{}"]
platforms = ["{}"]
preview = ["pixi-build"]

[dev]
package-b = {{ path = "./package-b" }}
package-a = {{ path = "./package-a" }}

[dependencies]
zlib = ">=1.0"
openssl = ">=3.0"
"#,
        channel.url(),
        Subdir::current().unwrap_or(Subdir::NoArch)
    );
    fs::write(pixi.manifest_path(), manifest_content).unwrap();

    let (packages, _) = pixi_api::WorkspaceContext::new(CliInterface {}, pixi.workspace().unwrap())
        .list_packages(None, None, None, false, true, LockFileUsage::Update)
        .await
        .unwrap();
    let mut rendered = packages
        .iter()
        .map(|package| {
            format!(
                "{} explicit={} dev={:?} requested={:?}",
                package.name, package.is_explicit, package.dev_sources, package.requested_spec
            )
        })
        .collect::<Vec<_>>();
    rendered.sort();

    insta::assert_snapshot!(rendered.join("\n"), @r#"
    cmake explicit=false dev=["package-a"] requested=Some(">=3.0")
    openssl explicit=true dev=[] requested=Some(">=3.0")
    python explicit=false dev=["package-a", "package-b"] requested=Some(">=3.8, <3.12")
    zlib explicit=true dev=["package-a", "package-b"] requested=Some(">=1.0, >=1.2, <1.3")
    "#);
}
