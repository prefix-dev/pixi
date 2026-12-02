//! Build variants provided by conda packages (`build-variants-files` entries
//! with a `package`).
//!
//! A variants package is resolved per platform from the default environment's
//! channels, locked in the lock file's `build-variants` section and extracted
//! into the package cache, where its `conda_build_config.yaml` (or
//! `variants.yaml`) is read like any other variants file.

use std::{
    cmp::Ordering,
    collections::HashMap,
    path::{Path, PathBuf},
};

use miette::Diagnostic;
use pixi_manifest::{BuildVariantPackage, BuildVariantSource, FeaturesExt};
use pixi_spec::ResolvedExcludeNewer;
use rattler::package_cache::PackageCache;
use rattler_conda_types::{
    Channel, ChannelUrl, MatchSpec, Matches, PackageNameMatcher, RepoDataRecord, Subdir,
};
use rattler_lock::{CondaPackageData, LockFile};
use rattler_repodata_gateway::Gateway;
use thiserror::Error;

use super::Workspace;

/// The files a variants package may provide, in order of preference.
pub const VARIANT_FILE_NAMES: [&str; 2] = ["variants.yaml", "conda_build_config.yaml"];

/// The resolved variants packages of each platform (by platform name), in the
/// order of the `package` entries of `build-variants-files`.
pub type VariantPackageRecords = HashMap<String, Vec<RepoDataRecord>>;

/// Errors from resolving or extracting variants packages.
#[derive(Debug, Error, Diagnostic)]
pub enum VariantPackagesError {
    #[error("failed to fetch the repodata of the build variants packages")]
    Repodata(#[source] rattler_repodata_gateway::GatewayError),

    #[error("no package matching `{package}` for {platform} in the workspace channels")]
    #[diagnostic(help(
        "build variants packages are resolved from the channels of the default environment"
    ))]
    NotFound { package: String, platform: String },

    #[error("failed to download the build variants package `{package}`")]
    Fetch {
        package: String,
        #[source]
        source: rattler::package_cache::PackageCacheError,
    },

    #[error(
        "the build variants package `{package}` has neither a `variants.yaml` nor a `conda_build_config.yaml` at its root"
    )]
    NoVariantsFile { package: String },

    #[error("the locked build variants package `{0}` is not a binary conda package")]
    NotBinary(String),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Channel(#[from] pixi_manifest::ExcludeNewerError),

    #[error(transparent)]
    ChannelUrl(#[from] rattler_conda_types::ParseChannelError),

    #[error(transparent)]
    Client(#[from] pixi_utils::reqwest::ReqwestClientError),
}

impl Workspace {
    /// The `package` entries of `build-variants-files`, in order.
    pub fn build_variant_packages(&self) -> Vec<&BuildVariantPackage> {
        self.workspace
            .value
            .workspace
            .build_variant_files
            .iter()
            .filter_map(|source| match source {
                BuildVariantSource::Package(package) => Some(package),
                BuildVariantSource::File(_) => None,
            })
            .collect()
    }

    /// The names and subdirs of all the platforms the environments use.
    fn variant_package_platforms(&self) -> Vec<(String, Subdir)> {
        let manifest = &self.workspace.value.workspace;
        let mut platforms: Vec<(String, Subdir)> = self
            .environments()
            .into_iter()
            .flat_map(|environment| environment.platforms())
            .filter_map(|name| {
                let platform = manifest.platform_by_name(&name)?;
                Some((name.to_string(), platform.subdir()))
            })
            .collect();
        platforms.sort();
        platforms.dedup();
        platforms
    }

    /// The variants packages locked in `lock_file`, if they still satisfy the
    /// manifest for every platform: one locked package per `package` entry, in
    /// order, each matching its entry.
    pub fn locked_variant_packages(
        &self,
        lock_file: &LockFile,
    ) -> Result<Option<VariantPackageRecords>, VariantPackagesError> {
        let packages = self.build_variant_packages();
        let mut locked = VariantPackageRecords::new();
        for (name, _) in self.variant_package_platforms() {
            let records: Vec<RepoDataRecord> = match lock_file.platform(&name) {
                Some(platform) => lock_file
                    .build_variant_packages(platform)
                    .map(|package| match package {
                        CondaPackageData::Binary(binary) => {
                            RepoDataRecord::try_from(binary.as_ref().clone()).map_err(|_| {
                                VariantPackagesError::NotBinary(package.name().as_source().into())
                            })
                        }
                        CondaPackageData::Source(_) => Err(VariantPackagesError::NotBinary(
                            package.name().as_source().into(),
                        )),
                    })
                    .collect::<Result<_, _>>()?,
                None => Vec::new(),
            };
            let satisfied = records.len() == packages.len()
                && records
                    .iter()
                    .zip(&packages)
                    .all(|(record, package)| package.matches(&record.package_record));
            if !satisfied {
                return Ok(None);
            }
            locked.insert(name, records);
        }
        Ok(Some(locked))
    }

    /// Resolves the variants packages for every platform: from each entry, the
    /// highest version (then build number, then timestamp) that the first
    /// channel with a match offers, respecting `exclude-newer`.
    pub async fn resolve_variant_packages(
        &self,
        gateway: &Gateway,
    ) -> Result<VariantPackageRecords, VariantPackagesError> {
        let packages = self.build_variant_packages();
        let mut resolved = VariantPackageRecords::new();
        if packages.is_empty() {
            return Ok(resolved);
        }

        let channel_config = self.channel_config();
        let environment = self.default_environment();
        let channels = environment
            .channels()
            .into_iter()
            .map(|channel| channel.clone().into_base_url(&channel_config))
            .collect::<Result<Vec<ChannelUrl>, _>>()?;
        let exclude_newer = environment.exclude_newer_config_resolved(&channel_config)?;

        let specs: Vec<MatchSpec> = packages
            .iter()
            .map(|package| MatchSpec {
                name: PackageNameMatcher::Exact(package.name.clone()),
                ..MatchSpec::default()
            })
            .collect();

        for (name, subdir) in self.variant_package_platforms() {
            let repodata = gateway
                .query(
                    channels.iter().cloned().map(Channel::from_url),
                    [subdir, Subdir::NoArch],
                    specs.clone(),
                )
                .recursive(false)
                .await
                .map_err(VariantPackagesError::Repodata)?;

            let records = packages
                .iter()
                .map(|package| {
                    repodata
                        .iter()
                        .find_map(|channel_repodata| {
                            channel_repodata
                                .iter()
                                .filter(|record| package.matches(&record.package_record))
                                .filter(|record| allowed(record, exclude_newer.as_ref()))
                                .max_by(|a, b| compare(a, b))
                        })
                        .cloned()
                        .ok_or_else(|| VariantPackagesError::NotFound {
                            package: package.to_string(),
                            platform: name.clone(),
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            resolved.insert(name, records);
        }
        Ok(resolved)
    }

    /// Downloads the variants packages into the package cache and returns the
    /// variants file of each, per platform, in the order of `records`.
    pub async fn fetch_variant_files(
        &self,
        package_cache: &PackageCache,
        records: &VariantPackageRecords,
    ) -> Result<HashMap<String, Vec<PathBuf>>, VariantPackagesError> {
        let client = self.authenticated_client()?.clone();
        let mut files = HashMap::with_capacity(records.len());
        for (platform, records) in records {
            let mut platform_files = Vec::with_capacity(records.len());
            for record in records {
                let package = record.package_record.name.as_source().to_string();
                let cached = package_cache
                    .get_or_fetch_from_url_with_retry(
                        &record.package_record,
                        record.url.clone(),
                        client.clone(),
                        pixi_utils::reqwest::default_retry_policy(),
                        None,
                        None,
                    )
                    .await
                    .map_err(|source| VariantPackagesError::Fetch {
                        package: package.clone(),
                        source,
                    })?;
                let file = variants_file_in(cached.path())
                    .ok_or(VariantPackagesError::NoVariantsFile { package })?;
                platform_files.push(file);
            }
            files.insert(platform.clone(), platform_files);
        }
        Ok(files)
    }
}

/// The variants file at the root of an extracted package.
fn variants_file_in(package_dir: &Path) -> Option<PathBuf> {
    VARIANT_FILE_NAMES
        .iter()
        .map(|name| package_dir.join(name))
        .find(|path| path.is_file())
}

/// Whether `exclude-newer` lets the record through.
fn allowed(record: &RepoDataRecord, exclude_newer: Option<&ResolvedExcludeNewer>) -> bool {
    let (Some(exclude_newer), Some(timestamp)) = (exclude_newer, record.package_record.timestamp)
    else {
        return true;
    };
    let Ok(channel) = record
        .channel
        .as_deref()
        .unwrap_or_default()
        .parse::<url::Url>()
        .map(ChannelUrl::from)
    else {
        return true;
    };
    let published = pixi_spec::from_jiff_timestamp(timestamp.jiff_timestamp());
    published <= exclude_newer.cutoff_for(&record.package_record.name, &channel)
        || exclude_newer.exemptions().iter().any(|exemption| {
            exemption.spec.matches(&record.package_record)
                && exemption.cutoff.is_none_or(|cutoff| published <= cutoff)
        })
}

/// Orders records by version, build number and timestamp.
fn compare(a: &RepoDataRecord, b: &RepoDataRecord) -> Ordering {
    let (a, b) = (&a.package_record, &b.package_record);
    a.version
        .cmp(&b.version)
        .then(a.build_number.cmp(&b.build_number))
        .then(a.timestamp.cmp(&b.timestamp))
}

/// How [`Workspace::update_variant_packages`] treats the locked packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantPackagesMode {
    /// Use what the lock file records, without checking it (`--frozen`).
    Frozen,
    /// Keep the locked packages while they satisfy the manifest; if they don't,
    /// report a change without resolving (`--locked`).
    Locked,
    /// Keep the locked packages while they satisfy the manifest, resolve them
    /// otherwise.
    Update,
    /// Resolve the packages again (`pixi update`).
    Resolve,
}

/// The outcome of [`Workspace::update_variant_packages`].
#[derive(Debug, Default)]
pub struct VariantPackagesUpdate {
    /// The variants packages to use and to lock.
    pub records: VariantPackageRecords,
    /// Whether they differ from the locked ones: every environment then has
    /// to be solved again, since its source packages may build differently.
    pub changed: bool,
}

impl Workspace {
    /// Determines the variants packages for an update of `lock_file` and makes
    /// their variants files available to [`Self::variants`].
    pub async fn update_variant_packages(
        &self,
        lock_file: &LockFile,
        gateway: &Gateway,
        package_cache: &PackageCache,
        mode: VariantPackagesMode,
    ) -> Result<VariantPackagesUpdate, VariantPackagesError> {
        let update = if mode == VariantPackagesMode::Frozen {
            VariantPackagesUpdate {
                records: all_locked_variant_packages(lock_file)?,
                changed: false,
            }
        } else {
            let locked = self.locked_variant_packages(lock_file)?;
            match locked {
                Some(records) if mode != VariantPackagesMode::Resolve => VariantPackagesUpdate {
                    records,
                    changed: false,
                },
                _ if mode == VariantPackagesMode::Locked => VariantPackagesUpdate {
                    records: VariantPackageRecords::new(),
                    changed: true,
                },
                locked => {
                    let records = self.resolve_variant_packages(gateway).await?;
                    let changed = !same_packages(locked.as_ref(), &records)
                        || (records.is_empty() && lock_file.has_build_variant_packages());
                    VariantPackagesUpdate { records, changed }
                }
            }
        };
        let files = self
            .fetch_variant_files(package_cache, &update.records)
            .await?;
        self.set_variant_package_files(files);
        Ok(update)
    }
}

/// The build variant packages of every platform of `lock_file`, as locked.
fn all_locked_variant_packages(
    lock_file: &LockFile,
) -> Result<VariantPackageRecords, VariantPackagesError> {
    lock_file
        .platforms()
        .map(|platform| {
            let records = lock_file
                .build_variant_packages(platform)
                .map(|package| {
                    package
                        .as_binary()
                        .and_then(|binary| RepoDataRecord::try_from(binary.clone()).ok())
                        .ok_or_else(|| {
                            VariantPackagesError::NotBinary(package.name().as_source().into())
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((platform.name().to_string(), records))
        })
        .filter(|result| !matches!(result, Ok((_, records)) if records.is_empty()))
        .collect()
}

/// Whether two sets of variants packages are the same packages.
fn same_packages(locked: Option<&VariantPackageRecords>, records: &VariantPackageRecords) -> bool {
    let Some(locked) = locked else {
        return records.values().all(Vec::is_empty);
    };
    let urls = |records: &VariantPackageRecords| {
        records
            .iter()
            .filter(|(_, records)| !records.is_empty())
            .map(|(platform, records)| {
                (
                    platform.clone(),
                    records.iter().map(|r| r.url.clone()).collect::<Vec<_>>(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    urls(locked) == urls(records)
}

/// Records `records` as the build variant packages of `builder`.
pub fn lock_variant_packages(
    builder: &mut rattler_lock::LockFileBuilder,
    records: &VariantPackageRecords,
) {
    for (platform, records) in records {
        if records.is_empty() {
            continue;
        }
        builder
            .set_build_variant_packages(
                platform,
                records.iter().cloned().map(CondaPackageData::from),
            )
            .expect("the variants packages' platforms are lock file platforms");
    }
}

/// Copies the build variant packages of `lock_file` into `builder`, whose
/// platforms are `lock_file`'s renamed by `rename`.
pub fn copy_variant_packages(
    lock_file: &LockFile,
    builder: &mut rattler_lock::LockFileBuilder,
    rename: impl Fn(&str) -> String,
) {
    for platform in lock_file.platforms() {
        let packages: Vec<CondaPackageData> = lock_file
            .build_variant_packages(platform)
            .cloned()
            .collect();
        if packages.is_empty() {
            continue;
        }
        builder
            .set_build_variant_packages(&rename(platform.name().as_str()), packages)
            .expect("the copied platforms are the builder's platforms");
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rattler_conda_types::{PackageName, PackageRecord, Version, package::BuildString};

    use super::*;

    fn record(version: &str, build_number: u64, timestamp_ms: i64) -> RepoDataRecord {
        let mut package_record = PackageRecord::new(
            PackageName::new_unchecked("corp-variants"),
            Version::from_str(version).unwrap(),
            BuildString::from_str(&format!("h0_{build_number}")).unwrap(),
        );
        package_record.build_number = build_number;
        package_record.timestamp = Some(
            rattler_conda_types::utils::TimestampMs::from_timestamp_millis(
                jiff::Timestamp::from_millisecond(timestamp_ms).unwrap(),
            ),
        );
        RepoDataRecord {
            url: url::Url::parse(&format!(
                "https://prefix.dev/corp/noarch/corp-variants-{version}-h0_{build_number}.conda"
            ))
            .unwrap(),
            channel: Some("https://prefix.dev/corp/".to_string()),
            package_record,
            identifier: format!("corp-variants-{version}-h0_{build_number}.conda")
                .parse()
                .unwrap(),
        }
    }

    #[test]
    fn test_compare_prefers_version_then_build_number_then_timestamp() {
        let candidates = [
            record("1.0", 3, 3),
            record("2.0", 0, 1),
            record("2.0", 1, 0),
            record("2.0", 1, 2),
        ];
        let best = candidates.iter().max_by(|a, b| compare(a, b)).unwrap();
        assert_eq!(best.package_record.version.as_str(), "2.0");
        assert_eq!(best.package_record.build_number, 1);
        assert_eq!(best.package_record.timestamp.unwrap().timestamp_millis(), 2);
    }

    #[test]
    fn test_exclude_newer() {
        let cutoff = pixi_spec::from_jiff_timestamp(jiff::Timestamp::from_millisecond(10).unwrap());
        let exclude_newer = ResolvedExcludeNewer::from_datetime(cutoff);
        assert!(allowed(&record("1.0", 0, 5), Some(&exclude_newer)));
        assert!(!allowed(&record("1.0", 0, 15), Some(&exclude_newer)));
        assert!(allowed(&record("1.0", 0, 15), None));
    }

    #[test]
    fn test_same_packages() {
        let locked =
            VariantPackageRecords::from([("linux-64".to_string(), vec![record("1.0", 0, 0)])]);
        assert!(same_packages(Some(&locked), &locked.clone()));
        let newer =
            VariantPackageRecords::from([("linux-64".to_string(), vec![record("2.0", 0, 0)])]);
        assert!(!same_packages(Some(&locked), &newer));
        assert!(same_packages(None, &VariantPackageRecords::new()));
        assert!(!same_packages(None, &locked));
    }

    #[test]
    fn test_variants_file_in_package() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(variants_file_in(dir.path()), None);
        fs_err::write(
            dir.path().join("conda_build_config.yaml"),
            "python: ['3.12']",
        )
        .unwrap();
        assert_eq!(
            variants_file_in(dir.path()),
            Some(dir.path().join("conda_build_config.yaml"))
        );
        fs_err::write(dir.path().join("variants.yaml"), "python: ['3.12']").unwrap();
        assert_eq!(
            variants_file_in(dir.path()),
            Some(dir.path().join("variants.yaml"))
        );
    }
}
