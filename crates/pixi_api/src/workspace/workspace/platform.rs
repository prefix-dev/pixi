use miette::Diagnostic;
use pixi_manifest::{
    EnvironmentName, FeatureName, HasWorkspaceManifest, LoadManifestsError, PixiPlatform,
    PixiPlatformName, PlatformAddOutcome, PlatformEdit, PlatformEditError, PlatformMove,
    format_platform_definition,
};
use std::collections::HashMap;
use thiserror::Error;

use pixi_core::{Workspace, workspace::WorkspaceMut};
use pixi_manifest::FeaturesExt;

use pixi_core::{
    UpdateLockFileOptions,
    environment::{LockFileAndPrefixesError, LockFileUsage, update_lock_file_after_edit},
};

use crate::Interface;
use crate::workspace::workspace::{SaveManifestError, save};

#[derive(Debug, Error, Diagnostic)]
pub enum PlatformError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    LoadWorkspace(#[from] LoadManifestsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Edit(#[from] PlatformEditError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LockFileAndPrefixes(#[from] LockFileAndPrefixesError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Save(#[from] SaveManifestError),
}

pub async fn list(workspace: &Workspace) -> HashMap<EnvironmentName, Vec<PixiPlatformName>> {
    workspace
        .environments()
        .iter()
        .map(|e| (e.name().clone(), e.platforms().into_iter().collect()))
        .collect()
}

/// Look up the full [`PixiPlatform`] for `name` in the workspace manifest, or
/// `None` if no platform with that name is declared.
pub async fn get_workspace_platform(
    workspace: &Workspace,
    name: &PixiPlatformName,
) -> Option<PixiPlatform> {
    workspace
        .workspace_manifest()
        .workspace
        .platforms
        .iter()
        .find(|p| p.name() == name)
        .cloned()
}

/// Helper to update the lock file and environment prefix for platform commands.
async fn update_platform_lock_file_and_prefix(
    workspace: &Workspace,
    progress: Option<std::sync::Arc<pixi_reporters::TopLevelProgress>>,
    no_install: bool,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformError> {
    update_lock_file_after_edit(
        workspace,
        progress,
        UpdateLockFileOptions {
            lock_file_usage,
            no_install,
            max_concurrent_solves: workspace.config().max_concurrent_solves(),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// Apply an edit to an existing workspace platform identified by `name`.
/// Updates the lockfile and saves the manifest.
pub async fn edit<I: Interface>(
    interface: &I,
    mut workspace: WorkspaceMut,
    name: PixiPlatformName,
    edit: PlatformEdit,
    no_install: bool,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformError> {
    workspace.manifest().edit_workspace_platform(&name, edit)?;

    update_platform_lock_file_and_prefix(
        workspace.workspace(),
        workspace.progress().cloned(),
        no_install,
        lock_file_usage,
    )
    .await?;
    save(workspace).await?;

    interface.success(&format!("Updated platform {name}")).await;
    Ok(())
}

/// Reorder the workspace platform `name` relative to the others. Updates the
/// lockfile and saves the manifest.
pub async fn move_platform<I: Interface>(
    interface: &I,
    mut workspace: WorkspaceMut,
    name: PixiPlatformName,
    target: PlatformMove,
    no_install: bool,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformError> {
    workspace
        .manifest()
        .move_workspace_platform(&name, &target)?;

    update_platform_lock_file_and_prefix(
        workspace.workspace(),
        workspace.progress().cloned(),
        no_install,
        lock_file_usage,
    )
    .await?;
    save(workspace).await?;

    interface.success(&format!("Moved platform {name}")).await;
    Ok(())
}

/// Outcome of [`add_auto_detected`], picked to tailor the report.
enum AutoDetectedOutcome {
    /// A new platform was added.
    Added,
    /// An existing platform with the same definition was reused.
    Adopted,
    /// The detected definition replaced a stale entry with the same name.
    Replaced { previous: PixiPlatform },
}

/// Add the auto-detected platform for this machine, placed first so it wins
/// platform selection. `candidate` is the already-built detected platform
/// (name synthesised or user-given); `explicit_name` is whether the user
/// supplied a name, which decides whether a same-definition entry under
/// a different name is adopted or added as a separate named entry.
/// Updates the lockfile and saves the manifest.
pub async fn add_auto_detected<I: Interface>(
    interface: &I,
    mut workspace: WorkspaceMut,
    candidate: PixiPlatform,
    explicit_name: bool,
    no_install: bool,
    feature_name: FeatureName,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformError> {
    // A script's implicit platforms are pixi's own guess, not a declaration,
    // so deduplicating against them would make this a guaranteed no-op.
    workspace.forget_implicit_script_platforms();

    // Content-based dedup when no explicit name is given:
    // an existing platform with the same definition *is*
    // this machine, regardless of name.
    let existing = (!explicit_name)
        .then(|| {
            workspace
                .workspace()
                .workspace_manifest()
                .workspace
                .platforms
                .iter()
                .find(|p| p.has_same_definition(&candidate))
                .cloned()
        })
        .flatten();

    let (name, outcome) = match existing {
        // Bare form: adopt the existing entry.
        // Re-adding it is a workspace no-op (deduped by name)
        // but still registers feature membership when `--feature` is given.
        Some(existing) => {
            workspace
                .manifest()
                .add_platforms(std::iter::once(&existing), &feature_name)?;
            (existing.name().clone(), AutoDetectedOutcome::Adopted)
        }
        // No content match, or an explicit name given
        // -- `add_platforms` will add, adopt, or replace it by name as needed.
        None => {
            let mut outcomes = workspace
                .manifest()
                .add_platforms(std::iter::once(&candidate), &feature_name)?;
            let name = candidate.name().clone();
            let outcome = match outcomes
                .shift_remove(&candidate)
                .expect("the requested platform has an outcome")
            {
                PlatformAddOutcome::Added => AutoDetectedOutcome::Added,
                PlatformAddOutcome::Replaced { previous } => {
                    AutoDetectedOutcome::Replaced { previous }
                }
                PlatformAddOutcome::Unchanged => AutoDetectedOutcome::Adopted,
            };
            (name, outcome)
        }
    };

    // Order is selection priority: put the detected platform first.
    workspace
        .manifest()
        .move_workspace_platform(&name, &PlatformMove::ToTop)?;

    update_platform_lock_file_and_prefix(
        workspace.workspace(),
        workspace.progress().cloned(),
        no_install,
        lock_file_usage,
    )
    .await?;
    save(workspace).await?;

    match outcome {
        AutoDetectedOutcome::Added => {
            interface
                .success(&format!(
                    "Added platform {name} (detected from this machine)"
                ))
                .await;
            interface.info(&auto_detected_hint(&name)).await;
        }
        AutoDetectedOutcome::Adopted => {
            interface
                .success(&format!(
                    "Platform {name} already matches this machine; moved it to the front"
                ))
                .await;
        }
        AutoDetectedOutcome::Replaced { previous } => {
            interface
                .success(&format!(
                    "Replaced platform {name} (was: {}); detected from this machine and moved to the front",
                    format_platform_definition(&previous)
                ))
                .await;
        }
    }

    Ok(())
}

/// Pointers shown after adding a fresh auto-detected platform: it is shared via
/// the manifest, it is usually more specific than needed, and `pixi info`
/// reveals what the installed packages actually require.
fn auto_detected_hint(name: &PixiPlatformName) -> String {
    format!(
        "\n  This platform is written to pixi.toml and shared with everyone using the workspace.\n  \
         Auto-detection captures your machine exactly, which is often more specific than needed.\n\n  \
         After installing, `pixi info` shows each environment's \"Minimum platform\" -- what the\n  \
         installed packages actually require -- so you can see which ones are safe to drop.\n\n  \
         Refine it:\n    \
         pixi workspace platform edit {name} ...   # rename / drop virtual packages\n    \
         pixi workspace platform move {name} ...   # change its priority"
    )
}

pub async fn add<I: Interface>(
    interface: &I,
    mut workspace: WorkspaceMut,
    platforms: Vec<PixiPlatform>,
    no_install: bool,
    feature_name: FeatureName,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformError> {
    let outcomes = workspace
        .manifest()
        .add_platforms(platforms.iter(), &feature_name)?;

    // Update the lock file for the new platform definitions.
    update_platform_lock_file_and_prefix(
        workspace.workspace(),
        workspace.progress().cloned(),
        no_install,
        lock_file_usage,
    )
    .await?;
    save(workspace).await?;

    // Report back to the user
    for (platform, outcome) in outcomes {
        let message = match outcome {
            PlatformAddOutcome::Added => format!(
                "Added {}",
                if feature_name.is_default() {
                    platform.to_string()
                } else {
                    format!("{platform} to {}", feature_name.user_facing())
                }
            ),
            PlatformAddOutcome::Replaced { previous } => format!(
                "Replaced platform {} (was: {})",
                platform.name(),
                format_platform_definition(&previous)
            ),
            PlatformAddOutcome::Unchanged => format!(
                "Platform {} is already present; nothing to do",
                if feature_name.is_default() {
                    platform.to_string()
                } else {
                    format!("{platform} in {}", feature_name.user_facing())
                }
            ),
        };
        interface.success(&message).await;
    }

    Ok(())
}

pub async fn remove<I: Interface>(
    interface: &I,
    mut workspace: WorkspaceMut,
    platforms: Vec<PixiPlatform>,
    no_install: bool,
    feature_name: FeatureName,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformError> {
    // Remove the platform(s) from the manifest
    workspace
        .manifest()
        .remove_platforms(platforms.iter(), &feature_name)?;

    update_platform_lock_file_and_prefix(
        workspace.workspace(),
        workspace.progress().cloned(),
        no_install,
        lock_file_usage,
    )
    .await?;
    save(workspace).await?;

    // Report back to the user
    for platform in platforms {
        interface
            .success(&format!(
                "Removed {}",
                if feature_name.is_default() {
                    platform.to_string()
                } else {
                    format!("{platform} from {}", feature_name.user_facing())
                }
            ))
            .await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;
    use pixi_core::{Workspace, environment::LockFileUsage};
    use pixi_manifest::{FeatureName, PixiPlatform};
    use rattler_conda_types::{ParseStrictness, Subdir, Version, package::BuildString};

    use super::*;
    use crate::InterfaceError;

    struct MockInterface;

    impl Interface for MockInterface {
        async fn is_cli(&self) -> bool {
            false
        }
        async fn confirm(&self, _msg: &str) -> Result<bool, InterfaceError> {
            Ok(true)
        }
        async fn select(
            &self,
            _msg: &str,
            _options: &[String],
        ) -> Result<Option<usize>, InterfaceError> {
            Ok(None)
        }
        async fn error(&self, _msg: &str) {}
        async fn info(&self, _msg: &str) {}
        async fn success(&self, _msg: &str) {}
        async fn warning(&self, _msg: &str) {}
    }

    fn workspace_from(toml: &str) -> (tempfile::TempDir, Workspace) {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("pixi.toml");
        fs_err::write(&path, toml).unwrap();
        let ws = Workspace::from_path(&path).expect("failed to load workspace");
        (tmp, ws)
    }

    fn gvp(name: &str, version: &str) -> rattler_conda_types::GenericVirtualPackage {
        rattler_conda_types::GenericVirtualPackage {
            name: rattler_conda_types::PackageName::try_from(name).unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    #[tokio::test]
    async fn test_remove_host_platform_without_no_install() {
        let current_platform = Subdir::current().unwrap_or(Subdir::NoArch);
        let host = current_platform.as_str();
        let (_tmp, workspace) = workspace_from(&format!(
            r#"
[workspace]
name = "test-remove-host"
channels = []
platforms = ["{host}"]
"#
        ));
        let platform = PixiPlatform::from_subdir(current_platform);
        let result = remove(
            &MockInterface,
            workspace.modify().unwrap(),
            vec![platform],
            false,
            FeatureName::Default,
            LockFileUsage::Update,
        )
        .await;

        assert!(
            result.is_ok(),
            "remove host platform failed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn test_remove_sole_foreign_platform_without_no_install() {
        let (_tmp, workspace) = workspace_from(
            r#"
[workspace]
name = "test-platform-remove"
channels = []
platforms = ["win-64"]
"#,
        );
        let platform = PixiPlatform::from_subdir(Subdir::Win64);
        let result = remove(
            &MockInterface,
            workspace.modify().unwrap(),
            vec![platform],
            false,
            FeatureName::Default,
            LockFileUsage::Update,
        )
        .await;

        assert!(
            result.is_ok(),
            "remove foreign platform failed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn test_add_foreign_platform_without_no_install() {
        let (_tmp, workspace) = workspace_from(
            r#"
[workspace]
name = "test-platform-add"
channels = []
platforms = ["linux-64"]
"#,
        );
        let platform = PixiPlatform::from_subdir(Subdir::Win64);
        let result = add(
            &MockInterface,
            workspace.modify().unwrap(),
            vec![platform],
            false,
            FeatureName::Default,
            LockFileUsage::Update,
        )
        .await;

        assert!(
            result.is_ok(),
            "add foreign platform failed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn test_auto_detected_with_explicit_name_creates_duplicate() {
        let toml = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    { subdir = "linux-64", glibc="2.42", "linux"="7.0.8" },
]
"#;

        let (tmp, workspace) = workspace_from(toml);

        let customised = vec![gvp("__glibc", "2.42"), gvp("__linux", "7.0.8")];
        let candidate = PixiPlatform::from_detection(
            PixiPlatformName::try_from("my-platform").ok(),
            Subdir::Linux64,
            customised,
        )
        .unwrap();

        add_auto_detected(
            &MockInterface,
            workspace.modify().unwrap(),
            candidate,
            true,
            true,
            FeatureName::Default,
            LockFileUsage::Update,
        )
        .await
        .unwrap();

        let path = tmp.path().join("pixi.toml");
        let actual_toml = fs_err::read_to_string(&path).unwrap();
        assert_snapshot!(actual_toml, @r#"

        [workspace]
        name = "foo"
        channels = []
        platforms = [
            { name = "my-platform", subdir = "linux-64", glibc = "2.42", linux = "7.0.8" },
            { subdir = "linux-64", glibc="2.42", "linux"="7.0.8" },
        ]
        "#);
    }

    #[tokio::test]
    async fn test_auto_detected_without_explicit_name_adopts_existing() {
        let toml = r#"
[workspace]
name = "foo"
channels = []
platforms = [
    "win-64",
    { name="existing-machine", subdir = "linux-64", glibc="2.42", "linux"="7.0.8" },
]
"#;

        let (tmp, workspace) = workspace_from(toml);

        let customised = vec![gvp("__glibc", "2.42"), gvp("__linux", "7.0.8")];
        let candidate = PixiPlatform::from_detection(None, Subdir::Linux64, customised).unwrap();

        add_auto_detected(
            &MockInterface,
            workspace.modify().unwrap(),
            candidate,
            false,
            true,
            FeatureName::Default,
            LockFileUsage::Update,
        )
        .await
        .unwrap();

        let path = tmp.path().join("pixi.toml");
        let actual_toml = fs_err::read_to_string(&path).unwrap();
        assert_snapshot!(actual_toml, @r#"

        [workspace]
        name = "foo"
        channels = []
        platforms = [
            { name="existing-machine", subdir = "linux-64", glibc="2.42", "linux"="7.0.8" },
            "win-64",
        ]
        "#);
    }
}
