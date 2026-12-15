use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use pixi_consts::consts;
use pixi_record::LockedGitUrl;
use pixi_uv_conversions::{
    ConversionError, to_parsed_git_url, to_uv_hash_digests, to_uv_normalize, to_uv_version,
    to_uv_version_specifiers,
};
use rattler_lock::{PackageHashes, UrlOrPath};
use url::Url;
use uv_distribution_filename::DistExtension;
use uv_distribution_filename::{ExtensionError, SourceDistExtension, WheelFilename};
use uv_distribution_types::{
    BuiltDist, CanonicalFileLocation, Dist, IndexLocations, IndexUrl, RegistryBuiltDist,
    RegistryBuiltWheel, RegistrySourceDist, SourceDist, UrlString,
};
use uv_pypi_types::{ParsedUrl, ParsedUrlError, VerbatimParsedUrl};

use crate::InstallablePypiRecord;

use super::utils::{is_direct_url, strip_direct_scheme};

/// Recover the index of a legacy record only when a single proxy can route it.
fn index_url_from_lock(
    index: Option<&Url>,
    artifact: &Url,
    indexes: &IndexLocations,
) -> Option<IndexUrl> {
    // Keep the original PyPI fallback when there are no active proxies.
    if index.is_some() || indexes.proxy_routes().next().is_none() {
        let url = index.unwrap_or(&consts::DEFAULT_PYPI_INDEX_URL);
        return Some(IndexUrl::from(uv_pep508::VerbatimUrl::from(
            uv_redacted::SafeUrl::from_url(url.clone()),
        )));
    }

    // Let uv check the canonical prefix. Unmatched or ambiguous URLs are fetched directly.
    let location = CanonicalFileLocation::from_lockfile(UrlString::from(
        uv_redacted::SafeUrl::from_url(artifact.clone()),
    ));
    let mut matches = indexes.fetch_indexes().filter(|index| {
        indexes
            .proxy_route_for(index.url())
            .is_some_and(|route| route.artifact_url_for_request(&location).is_ok())
    });
    let first = matches.next()?;
    matches.next().is_none().then(|| first.url().clone())
}

/// Converts our locked data to a file
pub fn locked_data_to_file(
    url: &Url,
    hash: Option<&PackageHashes>,
    filename: &str,
    requires_python: Option<pep440_rs::VersionSpecifiers>,
) -> Result<uv_distribution_types::File, ConversionError> {
    let location = CanonicalFileLocation::from_lockfile(UrlString::from(
        uv_redacted::SafeUrl::from_url(url.clone()),
    ));

    // Convert PackageHashes to uv hashes
    let hashes = hash.map(to_uv_hash_digests).unwrap_or_default();

    let uv_requires_python = requires_python
        .map(|inside| to_uv_version_specifiers(&inside))
        .transpose()?
        .map(Arc::new);

    Ok(uv_distribution_types::File {
        filename: filename.into(),
        dist_info_metadata: None,
        hashes: hashes.into(),
        requires_python: uv_requires_python,
        upload_time_utc_ms: None,
        yanked: None,
        size: None,
        location,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum ConvertToUvDistError {
    #[error("error creating ParsedUrl")]
    ParseUrl(#[from] Box<ParsedUrlError>),
    #[error("error creating uv Dist from url")]
    Uv(#[from] uv_distribution_types::Error),
    #[error("error constructing verbatim url")]
    VerbatimUrl(#[from] uv_pep508::VerbatimUrlError),
    #[error("error extracting extension from {1}")]
    Extension(#[source] ExtensionError, String),
    #[error("error parsing locked git url {0} {1}")]
    LockedUrl(String, String),
    #[error("invalid package name: {0}")]
    InvalidPackageName(String),

    #[error(transparent)]
    UvPepTypes(#[from] ConversionError),
}

/// Convert from an `UnresolvedPypiRecord` to a uv `distribution_types::Dist`.
pub fn convert_to_dist(
    record: &InstallablePypiRecord,
    lock_file_dir: &Path,
    indexes: &IndexLocations,
) -> Result<Dist, ConvertToUvDistError> {
    // Direct dependencies never participate in index routing.
    let index = match &record.location {
        UrlOrPath::Url(url) if !is_direct_url(url.scheme()) => {
            index_url_from_lock(record.index_url.as_ref(), url, indexes)
        }
        _ => None,
    };

    let dist = match (&record.location, index) {
        (UrlOrPath::Url(url), None) => {
            let url_without_direct = strip_direct_scheme(url);
            let pkg_name = to_uv_normalize(&record.name)?;

            if LockedGitUrl::is_locked_git_url(&url_without_direct) {
                let locked_git_url = LockedGitUrl::new(url_without_direct.clone().into_owned());
                let parsed_git_url = to_parsed_git_url(&locked_git_url).map_err(|err| {
                    ConvertToUvDistError::LockedUrl(
                        err.to_string(),
                        locked_git_url.to_url().to_string(),
                    )
                })?;

                Dist::from_url(
                    pkg_name,
                    VerbatimParsedUrl {
                        parsed_url: ParsedUrl::GitDirectory(parsed_git_url),
                        verbatim: uv_pep508::VerbatimUrl::from_url(uv_redacted::SafeUrl::from_url(
                            url_without_direct.into_owned(),
                        )),
                    },
                )?
            } else {
                Dist::from_url(
                    pkg_name,
                    VerbatimParsedUrl {
                        parsed_url: ParsedUrl::try_from(uv_redacted::SafeUrl::from_url(
                            url_without_direct.clone().into_owned(),
                        ))
                        .map_err(Box::new)?,
                        verbatim: uv_pep508::VerbatimUrl::from_url(uv_redacted::SafeUrl::from_url(
                            url_without_direct.into_owned(),
                        )),
                    },
                )?
            }
        }
        (UrlOrPath::Url(url), Some(index)) => {
            // We consider it to be a registry url
            // Extract last component from registry url
            // should be something like `package-0.1.0-py3-none-any.whl`
            let filename_raw = url
                .path_segments()
                .expect("url should have path segments")
                .next_back()
                .expect("url should have at least one path segment");

            // Decode the filename to avoid issues with the HTTP coding like `%2B` to `+`
            let filename_decoded =
                percent_encoding::percent_decode_str(filename_raw).decode_utf8_lossy();

            // Now we can convert the locked data to a [`distribution_types::File`]
            // which is essentially the file information for a wheel or sdist
            let file = locked_data_to_file(
                url,
                record.hash.as_ref(),
                filename_decoded.as_ref(),
                record.requires_python.clone(),
            )?;
            // Recreate the filename from the extracted last component
            // If this errors this is not a valid wheel filename
            // and we should consider it a sdist
            let filename = WheelFilename::from_str(filename_decoded.as_ref());
            if let Ok(filename) = filename {
                Dist::Built(BuiltDist::Registry(RegistryBuiltDist {
                    wheels: vec![RegistryBuiltWheel {
                        filename,
                        file: Box::new(file),
                        index,
                        size_is_authoritative: false,
                    }],
                    best_wheel_index: 0,
                    sdist: None,
                }))
            } else {
                let pkg_name = to_uv_normalize(&record.name)?;
                let pkg_version = to_uv_version(&record.version)?;
                Dist::Source(SourceDist::Registry(RegistrySourceDist {
                    name: pkg_name,
                    version: pkg_version,
                    file: Box::new(file),
                    index,
                    // I don't think this really matters for the install
                    wheels: vec![],
                    size_is_authoritative: false,
                    ext: SourceDistExtension::from_path(Path::new(filename_raw)).map_err(|e| {
                        ConvertToUvDistError::Extension(e, filename_raw.to_string())
                    })?,
                }))
            }
        }
        (UrlOrPath::Path(path), _) => {
            let native_path = Path::new(path.as_str());
            let abs_path = if path.is_absolute() {
                native_path.to_path_buf()
            } else {
                lock_file_dir.join(native_path)
            };

            let absolute_url = uv_pep508::VerbatimUrl::from_absolute_path(&abs_path)?;
            let pkg_name = uv_normalize::PackageName::from_str(record.name.as_ref())
                .expect("should be correct");
            if abs_path.is_dir() {
                Dist::from_directory_url(
                    pkg_name,
                    absolute_url,
                    &abs_path,
                    Some(record.manifest_data.editable),
                    Some(false),
                )?
            } else {
                Dist::from_file_url(
                    pkg_name,
                    absolute_url,
                    &abs_path,
                    DistExtension::from_path(&abs_path).map_err(|e| {
                        ConvertToUvDistError::Extension(e, abs_path.to_string_lossy().to_string())
                    })?,
                )?
            }
        }
    };

    Ok(dist)
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, str::FromStr};

    use pep440_rs::Version;
    use rattler_lock::{PypiDistributionData, UrlOrPath};
    use uv_distribution_types::RemoteSource;

    use super::convert_to_dist;

    #[test]
    /// Create locked pypi data, pass this into the convert_to_dist function
    fn convert_special_chars_wheelname_to_dist() {
        // Create url with special characters
        let wheel = "torch-2.3.0%2Bcu121-cp312-cp312-win_amd64.whl";
        let url = format!("https://example.com/{wheel}").parse().unwrap();
        let version = Version::from_str("2.3.0+cu121").unwrap();
        // Pass into locked data
        let locked = crate::InstallablePypiRecord::new(
            &PypiDistributionData {
                name: "torch".parse().unwrap(),
                version: version.clone(),
                location: UrlOrPath::Url(url).into(),
                hash: None,
                index_url: None,
                requires_dist: vec![],
                requires_python: None,
            },
            crate::ManifestData { editable: false },
            version,
        );

        // Convert the locked data to a uv dist
        // check if it does not panic
        let dist = convert_to_dist(&locked, &PathBuf::new(), &Default::default())
            .expect("could not convert wheel with special chars to dist");

        // Check if the dist is a built dist
        assert!(!dist.filename().unwrap().contains("%2B"));
    }
}
