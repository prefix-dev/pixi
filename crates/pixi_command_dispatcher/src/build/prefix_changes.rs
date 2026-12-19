//! Keeps the build and host prefixes of a reused source build directory equal
//! to the packages they were installed with.
//!
//! The build directory of a source package is reused between builds to keep
//! them incremental, and so are its build and host prefixes. A build writes
//! into these prefixes, most notably by installing the package into
//! `$PREFIX`, and the installer only knows about the files of the packages it
//! installed. Without cleaning up, the next build of the package would see the
//! files of the previous build in its host prefix (and package any of them its
//! own install no longer writes).
//!
//! The prefixes are snapshotted after they are installed and compared with
//! the snapshot after the build. What the build added is recorded next to the
//! prefixes and removed before the next build, so that the prefixes stay
//! available for inspecting a failed build. If the build changed or removed
//! anything that was installed, or did not finish, the prefixes are recreated
//! instead. So are prefixes without a record: they were last used by a pixi
//! version that did not track the changes of its builds.
//!
//! Snapshotting and comparing read the metadata of every entry of both
//! prefixes, so their cost grows with the number of installed files.
//!
//! Like most build tools, this compares file size and modification time only,
//! so a build that overwrites an installed file and restores both goes
//! unnoticed. The permissions of directories are compared too, as a build
//! that makes one read-only would break the install of the next build. The change time is not used: it also changes whenever the
//! package cache links the same file into another environment. Writes after
//! the build returned, such as by a server the build started, go unnoticed
//! too.

use std::{
    collections::HashMap,
    fs::Metadata,
    io,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

use serde::{Deserialize, Serialize};

/// Name of the file, in the build directory, that records the changes a build
/// made to its prefixes.
const PREFIX_CHANGES_FILE: &str = "prefix-changes.json";

/// The state of an entry of a prefix, as far as it is needed to tell whether
/// a build changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryState {
    Directory {
        mode: u32,
    },
    File {
        len: u64,
        modified: Option<SystemTime>,
    },
    Symlink {
        target: PathBuf,
    },
    Other,
}

impl EntryState {
    fn read(path: &Path, metadata: &Metadata) -> io::Result<Self> {
        let file_type = metadata.file_type();
        Ok(if file_type.is_symlink() {
            EntryState::Symlink {
                target: fs_err::read_link(path)?,
            }
        } else if file_type.is_dir() {
            EntryState::Directory {
                mode: directory_mode(metadata),
            }
        } else if file_type.is_file() {
            EntryState::File {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        } else {
            EntryState::Other
        })
    }
}

#[cfg(unix)]
fn directory_mode(metadata: &Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

/// Windows ignores the read-only attribute of directories.
#[cfg(not(unix))]
fn directory_mode(_metadata: &Metadata) -> u32 {
    0
}

/// The entries of a prefix, by their path relative to the prefix.
#[derive(Debug)]
pub struct PrefixSnapshot {
    root: PathBuf,
    entries: HashMap<PathBuf, EntryState>,
}

impl PrefixSnapshot {
    /// Records every entry below `root`, without following symlinks.
    pub fn capture(root: &Path) -> io::Result<Self> {
        let started = Instant::now();
        let mut entries = HashMap::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(relative) = pending.pop() {
            for entry in fs_err::read_dir(root.join(&relative))? {
                let entry = entry?;
                let path = entry.path();
                let state = EntryState::read(&path, &fs_err::symlink_metadata(&path)?)?;
                let relative = relative.join(entry.file_name());
                if matches!(state, EntryState::Directory { .. }) {
                    pending.push(relative.clone());
                }
                entries.insert(relative, state);
            }
        }
        tracing::debug!(
            "snapshotted {} entries of {} in {:?}",
            entries.len(),
            root.display(),
            started.elapsed()
        );
        Ok(Self {
            root: root.to_path_buf(),
            entries,
        })
    }

    /// Compares the prefix with the snapshot.
    pub fn diff(&self) -> io::Result<PrefixDiff> {
        let started = Instant::now();
        let diff = self.diff_entries()?;
        tracing::debug!(
            "compared {} with its snapshot in {:?}",
            self.root.display(),
            started.elapsed()
        );
        Ok(diff)
    }

    fn diff_entries(&self) -> io::Result<PrefixDiff> {
        let mut added = Vec::new();
        let mut seen = 0;
        let mut pending = vec![PathBuf::new()];
        while let Some(relative) = pending.pop() {
            for entry in fs_err::read_dir(self.root.join(&relative))? {
                let entry = entry?;
                let relative = relative.join(entry.file_name());
                let Some(expected) = self.entries.get(&relative) else {
                    added.push(relative);
                    continue;
                };
                let path = entry.path();
                let state = EntryState::read(&path, &fs_err::symlink_metadata(&path)?)?;
                if &state != expected {
                    return Ok(PrefixDiff::Changed(relative));
                }
                seen += 1;
                if matches!(state, EntryState::Directory { .. }) {
                    pending.push(relative);
                }
            }
        }
        if seen != self.entries.len() {
            return Ok(PrefixDiff::Changed(self.removed_entry()));
        }
        added.sort();
        Ok(PrefixDiff::Added(added))
    }

    /// The outermost entry of the snapshot that no longer exists.
    fn removed_entry(&self) -> PathBuf {
        self.entries
            .keys()
            .filter(|relative| {
                matches!(
                    fs_err::symlink_metadata(self.root.join(relative)),
                    Err(err) if err.kind() == io::ErrorKind::NotFound
                )
            })
            .min_by_key(|relative| (relative.components().count(), relative.as_path()))
            .cloned()
            .unwrap_or_default()
    }
}

/// How a prefix differs from its snapshot.
#[derive(Debug, PartialEq, Eq)]
pub enum PrefixDiff {
    /// Entries were only added: these paths, relative to the prefix and
    /// without the contents of added directories.
    Added(Vec<PathBuf>),
    /// This entry of the snapshot, relative to the prefix, was changed or
    /// removed.
    Changed(PathBuf),
}

/// What the last build did to the prefixes, as recorded in
/// [`PREFIX_CHANGES_FILE`].
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "state")]
enum PrefixChanges {
    /// A build is running or did not finish.
    Unknown,
    /// The build changed or removed the installed `path` of `prefix`.
    Changed { prefix: PathBuf, path: PathBuf },
    /// The build only added these paths, relative to their prefix.
    Added { prefixes: Vec<AddedPaths> },
}

/// Why [`TrackedPrefixes::reset`] removed the prefixes.
#[derive(Debug, PartialEq, Eq)]
pub enum RecreateReason {
    /// The last build changed or removed the installed `path` of `prefix`.
    Changed { prefix: PathBuf, path: PathBuf },
    /// The last build did not finish, or what it did could not be recorded.
    Interrupted,
    /// The prefixes were last used by a pixi version that did not record
    /// what its builds did, or the record could not be read.
    Untracked,
    /// The paths the last build added could not be removed.
    RemoveFailed,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct AddedPaths {
    prefix: PathBuf,
    paths: Vec<PathBuf>,
}

/// The prefixes of a build directory whose changes are tracked across
/// builds.
pub struct TrackedPrefixes {
    changes_file: PathBuf,
    prefixes: Vec<PathBuf>,
}

impl TrackedPrefixes {
    /// Tracks `prefixes`, recording their changes in `build_directory`.
    pub fn new(build_directory: &Path, prefixes: Vec<PathBuf>) -> Self {
        Self {
            changes_file: build_directory.join(PREFIX_CHANGES_FILE),
            prefixes,
        }
    }

    /// Removes the paths the previous build added, or the prefixes entirely if
    /// that does not undo what it did. Returns why the prefixes were removed,
    /// if they were.
    pub fn reset(&self) -> io::Result<Option<RecreateReason>> {
        let changes = match fs_err::read(&self.changes_file) {
            Ok(content) => serde_json::from_slice(&content).ok(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !self.any_prefix_exists()? {
                    // A new build directory, nothing to undo.
                    self.write(&PrefixChanges::Unknown)?;
                    return Ok(None);
                }
                None
            }
            Err(err) => return Err(err),
        };
        // The content is unknown until the build records what it did:
        // removing files, the install or the build may fail half-way.
        self.write(&PrefixChanges::Unknown)?;
        let reason = match changes {
            Some(PrefixChanges::Added { prefixes }) => match self.remove_added(&prefixes) {
                Ok(()) => None,
                Err(err) => {
                    tracing::debug!("failed to remove the files of the previous build: {err}");
                    Some(RecreateReason::RemoveFailed)
                }
            },
            Some(PrefixChanges::Changed { prefix, path }) => {
                Some(RecreateReason::Changed { prefix, path })
            }
            Some(PrefixChanges::Unknown) => Some(RecreateReason::Interrupted),
            None => Some(RecreateReason::Untracked),
        };
        if reason.is_some() {
            for prefix in &self.prefixes {
                tracing::debug!("removing {}, to install it again", prefix.display());
                remove_path(prefix, prefix)?;
            }
        }
        Ok(reason)
    }

    fn any_prefix_exists(&self) -> io::Result<bool> {
        for prefix in &self.prefixes {
            match fs_err::symlink_metadata(prefix) {
                Ok(_) => return Ok(true),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(false)
    }

    fn remove_added(&self, added: &[AddedPaths]) -> io::Result<()> {
        // The prefixes are the ones recorded, or the paths are not ours.
        if added.len() != self.prefixes.len()
            || added
                .iter()
                .zip(&self.prefixes)
                .any(|(added, prefix)| &added.prefix != prefix)
        {
            return Err(io::Error::other("the prefixes changed"));
        }
        for AddedPaths { prefix, paths } in added {
            for path in paths {
                if path.is_absolute()
                    || path
                        .components()
                        .any(|component| !matches!(component, std::path::Component::Normal(_)))
                {
                    return Err(io::Error::other(format!(
                        "invalid path '{}'",
                        path.display()
                    )));
                }
                remove_path(&prefix.join(path), prefix)?;
            }
        }
        Ok(())
    }

    /// Snapshots the installed prefixes right before the build. Returns `None`
    /// if that fails; the prefixes are then recreated for the next build.
    pub fn begin_build(&self) -> Option<Vec<PrefixSnapshot>> {
        let snapshots = self
            .prefixes
            .iter()
            .map(|prefix| PrefixSnapshot::capture(prefix))
            .collect::<io::Result<Vec<_>>>();
        match snapshots {
            Ok(snapshots) => Some(snapshots),
            Err(err) => {
                tracing::debug!("failed to snapshot the build prefixes: {err}");
                None
            }
        }
    }

    /// Records what the build, successful or not, did to the prefixes since
    /// [`Self::begin_build`], for [`Self::reset`] to undo.
    pub fn finish_build(&self, snapshots: &[PrefixSnapshot]) -> io::Result<()> {
        let mut prefixes = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            match snapshot.diff()? {
                PrefixDiff::Added(paths) => prefixes.push(AddedPaths {
                    prefix: snapshot.root.clone(),
                    paths,
                }),
                PrefixDiff::Changed(path) => {
                    return self.write(&PrefixChanges::Changed {
                        prefix: snapshot.root.clone(),
                        path,
                    });
                }
            }
        }
        self.write(&PrefixChanges::Added { prefixes })
    }

    fn write(&self, changes: &PrefixChanges) -> io::Result<()> {
        let content = serde_json::to_string(changes).map_err(io::Error::other)?;
        // A torn write must not be taken for a valid record.
        let temporary = self.changes_file.with_extension("json.tmp");
        fs_err::write(&temporary, content)?;
        fs_err::rename(&temporary, &self.changes_file)
    }
}

/// Whether `metadata` is of a (possibly dangling) symlink or junction to a
/// directory.
#[cfg(windows)]
fn is_directory_link(metadata: &Metadata) -> bool {
    use std::os::windows::fs::FileTypeExt;
    metadata.file_type().is_symlink_dir()
}

#[cfg(not(windows))]
fn is_directory_link(_metadata: &Metadata) -> bool {
    false
}

/// Removes a file, symlink or directory tree in `prefix`. Succeeds if it does
/// not exist.
#[cfg_attr(not(unix), expect(unused_variables))]
fn remove_path(path: &Path, prefix: &Path) -> io::Result<()> {
    let result = match remove_entry(path) {
        // A build can leave directories that cannot be removed from, or
        // listed, such as a read-only copy of its sources.
        #[cfg(unix)]
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            if let Some(parent) = path.parent().filter(|parent| parent.starts_with(prefix)) {
                make_directory_removable(parent)?;
            }
            make_directories_removable(path)?;
            remove_entry(path)
        }
        result => result,
    };
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn remove_entry(path: &Path) -> io::Result<()> {
    match fs_err::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs_err::remove_dir_all(path),
        // Removes the link only, not what it points to.
        Ok(metadata) if is_directory_link(&metadata) => fs_err::remove_dir(path),
        Ok(_) => fs_err::remove_file(path),
        Err(err) => Err(err),
    }
}

/// Lets the owner list and remove the entries of the directories in the tree
/// at `path`, without following symlinks. Files need no permissions to be
/// removed, so they are left alone.
#[cfg(unix)]
fn make_directories_removable(path: &Path) -> io::Result<()> {
    if !fs_err::symlink_metadata(path)?.is_dir() {
        return Ok(());
    }
    make_directory_removable(path)?;
    for entry in fs_err::read_dir(path)? {
        make_directories_removable(&entry?.path())?;
    }
    Ok(())
}

#[cfg(unix)]
fn make_directory_removable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs_err::symlink_metadata(path)?.permissions();
    let mode = permissions.mode();
    if mode & 0o700 != 0o700 {
        permissions.set_mode(mode | 0o700);
        fs_err::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        build_directory: PathBuf,
        host: PathBuf,
        build: PathBuf,
    }

    impl Fixture {
        /// A build directory with prefixes holding an "installed" package.
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let build_directory = tmp.path().to_path_buf();
            let host = build_directory.join("host");
            let build = build_directory.join("bld");
            for prefix in [&host, &build] {
                fs_err::create_dir_all(prefix.join("conda-meta")).unwrap();
                fs_err::create_dir_all(prefix.join("lib")).unwrap();
                fs_err::write(prefix.join("conda-meta/dep-1-0.json"), "{}").unwrap();
                fs_err::write(prefix.join("lib/libdep.so"), "dep").unwrap();
            }
            Self {
                _tmp: tmp,
                build_directory,
                host,
                build,
            }
        }

        fn prefixes(&self) -> TrackedPrefixes {
            TrackedPrefixes::new(
                &self.build_directory,
                vec![self.build.clone(), self.host.clone()],
            )
        }

        fn changes(&self) -> Option<PrefixChanges> {
            fs_err::read_to_string(self.build_directory.join(PREFIX_CHANGES_FILE))
                .ok()
                .map(|content| serde_json::from_str(&content).unwrap())
        }
    }

    /// Lets the temporary directory be removed after a failed test too.
    #[cfg(unix)]
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = make_directories_removable(&self.build_directory);
        }
    }

    /// What a build installing the package into `$PREFIX` leaves behind.
    fn install_package(prefix: &Path) {
        fs_err::create_dir_all(prefix.join("include/pkg")).unwrap();
        fs_err::write(prefix.join("include/pkg/pkg.h"), "pkg").unwrap();
        fs_err::write(prefix.join("lib/libpkg.so"), "pkg").unwrap();
    }

    #[test]
    fn files_added_by_a_build_are_removed_before_the_next_build() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.begin_build().unwrap();
        install_package(&fixture.host);
        prefixes.finish_build(&snapshots).unwrap();

        // Kept until the next build, to inspect the build.
        assert!(fixture.host.join("lib/libpkg.so").exists());
        assert_eq!(
            fixture.changes(),
            Some(PrefixChanges::Added {
                prefixes: vec![
                    AddedPaths {
                        prefix: fixture.build.clone(),
                        paths: vec![],
                    },
                    AddedPaths {
                        prefix: fixture.host.clone(),
                        paths: vec![PathBuf::from("include"), PathBuf::from("lib/libpkg.so")],
                    },
                ],
            })
        );

        assert_eq!(prefixes.reset().unwrap(), None);
        assert!(!fixture.host.join("include").exists());
        assert!(!fixture.host.join("lib/libpkg.so").exists());
        // The installed package is kept.
        assert!(fixture.host.join("lib/libdep.so").exists());
        assert!(fixture.host.join("conda-meta/dep-1-0.json").exists());
        assert!(fixture.build.join("lib/libdep.so").exists());
        assert_eq!(fixture.changes(), Some(PrefixChanges::Unknown));
    }

    /// Sets the mode of the directory at `path`.
    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs_err::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn read_only_directories_added_by_a_build_are_removed() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.begin_build().unwrap();
        install_package(&fixture.host);
        let sources = fixture.host.join("share/pkg/src");
        fs_err::create_dir_all(sources.join("unlisted")).unwrap();
        fs_err::write(sources.join("unlisted/file.c"), "pkg").unwrap();
        fs_err::write(sources.join("file.c"), "pkg").unwrap();
        set_mode(&sources.join("unlisted"), 0o000);
        set_mode(&sources, 0o555);
        prefixes.finish_build(&snapshots).unwrap();

        assert_eq!(prefixes.reset().unwrap(), None);
        assert!(!fixture.host.join("share").exists());
        assert!(fixture.host.join("lib/libdep.so").exists());
    }

    #[cfg(unix)]
    #[test]
    fn prefixes_are_recreated_if_a_build_made_an_installed_directory_read_only() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.begin_build().unwrap();
        set_mode(&fixture.host.join("lib"), 0o555);
        prefixes.finish_build(&snapshots).unwrap();

        assert_eq!(
            prefixes.reset().unwrap(),
            Some(RecreateReason::Changed {
                prefix: fixture.host.clone(),
                path: PathBuf::from("lib"),
            })
        );
        assert!(!fixture.host.exists());
    }

    #[cfg(unix)]
    #[test]
    fn prefixes_with_read_only_directories_are_recreated() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.begin_build().unwrap();
        fs_err::write(fixture.host.join("lib/libdep.so"), "overwritten").unwrap();
        set_mode(&fixture.host.join("lib"), 0o555);
        set_mode(&fixture.host, 0o555);
        prefixes.finish_build(&snapshots).unwrap();

        assert!(matches!(
            prefixes.reset().unwrap(),
            Some(RecreateReason::Changed { .. })
        ));
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
    }

    #[test]
    fn prefixes_are_recreated_if_a_build_changed_an_installed_file() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.begin_build().unwrap();
        install_package(&fixture.host);
        fs_err::write(fixture.build.join("lib/libdep.so"), "overwritten").unwrap();
        prefixes.finish_build(&snapshots).unwrap();
        let changed = PrefixChanges::Changed {
            prefix: fixture.build.clone(),
            path: PathBuf::from("lib/libdep.so"),
        };
        assert_eq!(fixture.changes(), Some(changed));

        assert_eq!(
            prefixes.reset().unwrap(),
            Some(RecreateReason::Changed {
                prefix: fixture.build.clone(),
                path: PathBuf::from("lib/libdep.so"),
            })
        );
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
        assert_eq!(fixture.changes(), Some(PrefixChanges::Unknown));
    }

    #[test]
    fn prefixes_are_recreated_if_a_build_removed_an_installed_file() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.begin_build().unwrap();
        fs_err::remove_file(fixture.host.join("lib/libdep.so")).unwrap();
        prefixes.finish_build(&snapshots).unwrap();

        assert_eq!(
            prefixes.reset().unwrap(),
            Some(RecreateReason::Changed {
                prefix: fixture.host.clone(),
                path: PathBuf::from("lib/libdep.so"),
            })
        );
        assert!(!fixture.host.exists());
    }

    #[test]
    fn diff_reports_the_changed_or_removed_entry() {
        let fixture = Fixture::new();
        let changed = PrefixSnapshot::capture(&fixture.host).unwrap();
        let removed = PrefixSnapshot::capture(&fixture.build).unwrap();

        install_package(&fixture.host);
        fs_err::write(fixture.host.join("lib/libdep.so"), "overwritten").unwrap();
        fs_err::remove_dir_all(fixture.build.join("lib")).unwrap();

        assert_eq!(
            changed.diff().unwrap(),
            PrefixDiff::Changed(PathBuf::from("lib/libdep.so"))
        );
        assert_eq!(
            removed.diff().unwrap(),
            PrefixDiff::Changed(PathBuf::from("lib"))
        );
    }

    #[test]
    fn prefixes_are_recreated_after_an_interrupted_build() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        // A first build that finished.
        let snapshots = prefixes.begin_build().unwrap();
        prefixes.finish_build(&snapshots).unwrap();

        // The next one never got to record its changes.
        assert_eq!(prefixes.reset().unwrap(), None);
        prefixes.begin_build().unwrap();
        install_package(&fixture.host);

        assert_eq!(prefixes.reset().unwrap(), Some(RecreateReason::Interrupted));
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
    }

    #[test]
    fn prefixes_without_recorded_changes_are_recreated() {
        // A build directory of a pixi version that did not track the
        // changes: its prefixes may hold the files of earlier builds.
        let fixture = Fixture::new();
        install_package(&fixture.host);
        assert_eq!(
            fixture.prefixes().reset().unwrap(),
            Some(RecreateReason::Untracked)
        );
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
        assert_eq!(fixture.changes(), Some(PrefixChanges::Unknown));
    }

    #[test]
    fn new_build_directory_is_left_alone() {
        let fixture = Fixture::new();
        fs_err::remove_dir_all(&fixture.host).unwrap();
        fs_err::remove_dir_all(&fixture.build).unwrap();
        let prefixes = fixture.prefixes();
        assert_eq!(prefixes.reset().unwrap(), None);
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
        assert_eq!(fixture.changes(), Some(PrefixChanges::Unknown));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_compared_without_following_them() {
        let fixture = Fixture::new();
        std::os::unix::fs::symlink("libdep.so", fixture.host.join("lib/libdep.so.1")).unwrap();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.begin_build().unwrap();
        // A symlink added by the build that points into the prefix.
        std::os::unix::fs::symlink("libdep.so", fixture.host.join("lib/libpkg.so")).unwrap();
        prefixes.finish_build(&snapshots).unwrap();

        assert_eq!(prefixes.reset().unwrap(), None);
        assert!(fixture.host.join("lib/libdep.so").exists());
        assert!(fixture.host.join("lib/libdep.so.1").exists());
        assert!(!fixture.host.join("lib/libpkg.so").exists());
    }
}
