use rattler_conda_types::ParseStrictness;
use std::borrow::Cow;
use std::fmt::{self, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::str::FromStr;

use archspec::cpu::Microarchitecture;
use rattler_conda_types::{
    GenericVirtualPackage, PackageName, Subdir, Version, package::BuildString,
};
use rattler_virtual_packages::amdgpu::AmdGpuArchInfo;
use rattler_virtual_packages::defaults::{
    default_glibc_version, default_linux_version, default_mac_os_version, default_windows_version,
};
use rattler_virtual_packages::{
    AmdGpu, AmdGpuArch, Archspec, Cuda, CudaArch, LibC, Linux, Osx, VirtualPackage,
};

use crate::TargetSelector;

pub mod host;

#[derive(thiserror::Error, Clone, Debug)]
pub enum PixiPlatformNameError {
    #[error("a platform name can not be empty")]
    Empty,
    #[error("a platform name can not contain '{character}' at position {position}")]
    InvalidCharacter { character: char, position: usize },
    #[error("'{0}' is a reserved platform name")]
    ReservedName(String),
    #[error("a platform name can not be longer than {max} bytes (got {actual})")]
    TooLong { max: usize, actual: usize },
}

/// Cap names so attacker-controlled manifests can't pass unbounded keys.
/// Longest real conda subdir is 17 bytes, and descriptive custom names like
/// `gpu-linux-cuda12-glibc228` sit well under this. The binding case is an
/// auto-detected name, which spells out every virtual package the machine
/// reports: a loaded `linux-aarch64` box with CUDA, a compute capability, a
/// microarchitecture, glibc and a kernel version runs to about 95 bytes.
///
/// The number is set well above that rather than snug against it. The set of
/// virtual packages grows over time, a name spells out every one of them, and
/// a machine that grows one package too many would otherwise lose its name
/// with no way for the user to see why. Nothing gets faster or safer from a
/// tighter number here, so the bound is only there to stay finite.
const MAX_PLATFORM_NAME_BYTES: usize = 256;

/// Bytes allowed in the body of a platform name and as the literal parts of a
/// [`PlatformGlob`]: ASCII alphanumerics and `-`.
fn is_platform_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}

/// Render `byte` for an `InvalidCharacter` error, substituting U+FFFD for
/// control or non-ASCII bytes so the message stays printable.
fn byte_for_error_display(byte: u8) -> char {
    if byte.is_ascii() && !byte.is_ascii_control() {
        byte as char
    } else {
        char::REPLACEMENT_CHARACTER
    }
}

// `Deserialize` is implemented by hand (below) to route through `TryFrom` so
// the name validation can't be bypassed; the derive would accept any string.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct PixiPlatformName(String);

impl<'de> serde::Deserialize<'de> for PixiPlatformName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = <String as serde::Deserialize>::deserialize(deserializer)?;
        PixiPlatformName::try_from(raw.as_str()).map_err(serde::de::Error::custom)
    }
}

impl Display for PixiPlatformName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl PixiPlatformName {
    pub(crate) fn valid_pixi_platform_name(input: &str) -> Result<String, PixiPlatformNameError> {
        let bytes = input.as_bytes();
        let input_len = bytes.len();
        if bytes.is_empty() {
            return Err(PixiPlatformNameError::Empty);
        }
        if input_len > MAX_PLATFORM_NAME_BYTES {
            return Err(PixiPlatformNameError::TooLong {
                max: MAX_PLATFORM_NAME_BYTES,
                actual: input_len,
            });
        }
        for (pos, c) in bytes.iter().enumerate() {
            let character = byte_for_error_display(*c);
            let is_first = pos == 0;
            let is_last = pos + 1 == input_len;

            let ok = if is_first {
                // Alphabetic only -- no leading digit or dash.
                c.is_ascii_alphabetic()
            } else if is_last {
                // Trailing `-` is not allowed.
                c.is_ascii_alphanumeric()
            } else {
                is_platform_name_byte(*c)
            };

            if !ok {
                return Err(PixiPlatformNameError::InvalidCharacter {
                    character,
                    position: pos,
                });
            }
        }
        Ok(input.to_string())
    }
}

impl TryFrom<&str> for PixiPlatformName {
    type Error = PixiPlatformNameError;

    fn try_from(input: &str) -> Result<Self, Self::Error> {
        let validated = Self::valid_pixi_platform_name(input)?;
        // Family selectors (`linux`/`unix`/`win`/`osx`/`macos`) double as
        // `target.<family>.*` keys; a platform named after one would shadow them.
        if crate::target::family_name_to_selector(&validated).is_some() {
            return Err(PixiPlatformNameError::ReservedName(validated));
        }
        Ok(PixiPlatformName(validated))
    }
}

impl From<Subdir> for PixiPlatformName {
    fn from(subdir: Subdir) -> Self {
        PixiPlatformName(subdir.to_string())
    }
}

impl std::str::FromStr for PixiPlatformName {
    type Err = PixiPlatformNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        PixiPlatformName::try_from(s)
    }
}

impl Deref for PixiPlatformName {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(thiserror::Error, Clone, Debug)]
pub enum PlatformGlobError {
    #[error("a platform glob can not be empty")]
    Empty,
    #[error("a platform glob must contain at least one `*` wildcard")]
    NoWildcard,
    #[error(
        "a platform glob can not contain '{character}' at position {position} (`*` is the only supported wildcard)"
    )]
    InvalidCharacter { character: char, position: usize },
    #[error("a platform glob can not be longer than {max} bytes (got {actual})")]
    TooLong { max: usize, actual: usize },
    #[error("'{glob}' is not a valid glob: {message}")]
    InvalidPattern { glob: String, message: String },
}

/// Characters the [`glob`] crate treats as the start of a wildcard construct.
/// `PlatformGlob` only *supports* `*`, but a target key containing any of
/// these is routed through glob validation -- see [`PlatformGlob::looks_like_glob`].
const GLOB_METACHARACTERS: [char; 3] = ['*', '?', '['];

/// A glob pattern matched against workspace platform names in a target
/// selector, e.g. `cuda-*`. The only metacharacter is `*`, which matches zero
/// or more name-legal characters. Matching is anchored and case-sensitive.
///
/// Matching is delegated to the [`glob`] crate to stay consistent with the
/// rest of the ecosystem. The input is validated to contain only `*` and
/// name-legal bytes *before* it reaches the glob engine, so the crate's other
/// metacharacters (`?`, `[...]`, `**`) can never change how a pattern matches.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PlatformGlob(glob::Pattern);

impl PlatformGlob {
    /// Returns true if `name` matches this pattern in full.
    pub fn matches(&self, name: &str) -> bool {
        self.0.matches(name)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Returns true if `input` should be parsed as a glob rather than an exact
    /// platform name. Any of the [`glob`] crate's metacharacters counts, even
    /// the ones `PlatformGlob` rejects, so that e.g. `cuda?` reports a
    /// glob-specific error instead of being mistaken for a malformed platform
    /// name.
    pub fn looks_like_glob(input: &str) -> bool {
        input.contains(GLOB_METACHARACTERS)
    }
}

impl TryFrom<&str> for PlatformGlob {
    type Error = PlatformGlobError;

    fn try_from(input: &str) -> Result<Self, Self::Error> {
        let bytes = input.as_bytes();
        if bytes.is_empty() {
            return Err(PlatformGlobError::Empty);
        }
        if bytes.len() > MAX_PLATFORM_NAME_BYTES {
            return Err(PlatformGlobError::TooLong {
                max: MAX_PLATFORM_NAME_BYTES,
                actual: bytes.len(),
            });
        }
        // Restrict the input to `*` and name-legal bytes so the glob engine
        // below only ever interprets `*` as a wildcard; `?`, `[`, `]` and any
        // other metacharacter is reported as an invalid character.
        for (position, byte) in bytes.iter().enumerate() {
            if *byte != b'*' && !is_platform_name_byte(*byte) {
                return Err(PlatformGlobError::InvalidCharacter {
                    character: byte_for_error_display(*byte),
                    position,
                });
            }
        }
        if !bytes.contains(&b'*') {
            return Err(PlatformGlobError::NoWildcard);
        }
        // Collapse runs of `*` into a single `*`. `*` stays the only wildcard,
        // and the glob engine never sees its recursive `**` form, which is
        // meaningless for separator-free platform names and would otherwise be
        // rejected mid-pattern.
        let collapsed = collapse_consecutive_stars(input);
        // The validation above guarantees a valid pattern, but the glob engine
        // is the final authority; surface any error rather than panicking.
        let pattern =
            glob::Pattern::new(&collapsed).map_err(|error| PlatformGlobError::InvalidPattern {
                glob: input.to_string(),
                message: error.to_string(),
            })?;
        Ok(PlatformGlob(pattern))
    }
}

impl Display for PlatformGlob {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Collapse runs of `*` into a single `*`, leaving every other character
/// untouched.
fn collapse_consecutive_stars(input: &str) -> String {
    let mut collapsed = String::with_capacity(input.len());
    let mut previous_was_star = false;
    for character in input.chars() {
        let is_star = character == '*';
        if !(is_star && previous_was_star) {
            collapsed.push(character);
        }
        previous_was_star = is_star;
    }
    collapsed
}

#[derive(thiserror::Error, Clone, Debug)]
pub enum PixiPlatformError {
    #[error("cannot assign custom virtual packages to a platform named after a subdir")]
    IsSubdirPlatform,
    #[error("Cannot name a platform '{name}' (a conda subdir) while targeting subdir '{subdir}'")]
    SubdirNameMismatch {
        name: PixiPlatformName,
        subdir: Subdir,
    },
    #[error("virtual package '{}' cannot be used with subdir '{subdir}'", vp.as_normalized())]
    VirtualPackageSubdirMismatch { vp: PackageName, subdir: Subdir },
    #[error("`__cuda_arch` requires `__cuda` to be declared as well")]
    CudaArchRequiresCuda,
    #[error("`__amdgpu_arch` requires `__amdgpu` to be declared as well")]
    AmdGpuArchRequiresAmdGpu,
    #[error(transparent)]
    Name(#[from] PixiPlatformNameError),
}

/// The name a platform takes when it has none of its own: the subdir plus its
/// customised virtual packages, spelled out by
/// [`crate::toml::platform::synthesize_name_string`].
///
/// Synthesis is not total. It sanitises each segment, so the result is always
/// shaped like a platform name, but its length grows with the number of
/// virtual packages and the input is not always pixi's own: a lock file's
/// platform row carries whatever names and versions were written into it. A
/// set that spells out past [`MAX_PLATFORM_NAME_BYTES`] has no name, and that
/// is an error rather than a platform pixi cannot read back.
fn synthesized_name(
    subdir: Subdir,
    declared: &[GenericVirtualPackage],
) -> Result<PixiPlatformName, PixiPlatformError> {
    let name = crate::toml::platform::synthesize_name_string(subdir, declared);
    Ok(PixiPlatformName::try_from(name.as_str())?)
}

/// Reject a declared set that names a GPU architecture without the GPU it
/// belongs to. Conda's CEPs couple `__cuda_arch` to `__cuda` and
/// `__amdgpu_arch` to `__amdgpu`: an architecture is meaningless without the
/// device, so these combinations are rejected wherever a platform is built.
fn check_gpu_arch_coupling(declared: &[GenericVirtualPackage]) -> Result<(), PixiPlatformError> {
    let has = |name: &str| declared.iter().any(|gvp| gvp.name.as_normalized() == name);
    if has("__cuda_arch") && !has("__cuda") {
        return Err(PixiPlatformError::CudaArchRequiresCuda);
    }
    if has("__amdgpu_arch") && !has("__amdgpu") {
        return Err(PixiPlatformError::AmdGpuArchRequiresAmdGpu);
    }
    Ok(())
}

/// Rejects any subdir name unless it matches the platform's own subdir.
fn reject_mismatched_subdir_name(
    name: &PixiPlatformName,
    subdir: Subdir,
) -> Result<(), PixiPlatformError> {
    let name_is_subdir = Subdir::from_str(name.as_str()).is_ok();
    if name_is_subdir && name.as_str() != subdir.as_str() {
        return Err(PixiPlatformError::SubdirNameMismatch {
            name: name.clone(),
            subdir,
        });
    }

    Ok(())
}

/// Validate compatibility of virtual packages for subdir
fn check_virtual_packages_subdir_compatibility(
    subdir: Subdir,
    virtual_packages: &[GenericVirtualPackage],
) -> Result<(), PixiPlatformError> {
    if let Some(vp) = virtual_packages.iter().find(|vp| {
        SubdirFamily::required_subdir_family(vp.name.as_normalized())
            .is_some_and(|family| !family.matches(subdir))
    }) {
        return Err(PixiPlatformError::VirtualPackageSubdirMismatch {
            vp: vp.name.clone(),
            subdir,
        });
    }

    Ok(())
}

/// Complete records in their source spelling.
#[derive(Debug, Clone)]
pub enum VirtualPackageRecords {
    /// Manifest declarations, including explicit versions and builds.
    Manifest(Vec<GenericVirtualPackage>),
    /// Detector records, preserved without shorthand normalization.
    Detected(Vec<GenericVirtualPackage>),
}

impl VirtualPackageRecords {
    fn as_slice(&self) -> &[GenericVirtualPackage] {
        match self {
            Self::Manifest(records) | Self::Detected(records) => records,
        }
    }

    fn manifest_records_mut(&mut self) -> &mut Vec<GenericVirtualPackage> {
        if let Self::Detected(records) = self {
            let mut records = std::mem::take(records);
            records.iter_mut().for_each(normalize_manifest_record);
            *self = Self::Manifest(records);
        }
        match self {
            Self::Manifest(records) => records,
            Self::Detected(_) => unreachable!(),
        }
    }
}

/// An enum describing subdir families and their compatibility logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubdirFamily {
    Linux,
    Osx,
    Windows,
}

impl SubdirFamily {
    pub(crate) fn required_subdir_family(vp_name: &str) -> Option<SubdirFamily> {
        match vp_name {
            "__glibc" | "__linux" => Some(SubdirFamily::Linux),
            "__osx" => Some(SubdirFamily::Osx),
            "__win" => Some(SubdirFamily::Windows),
            _ => None,
        }
    }

    pub(crate) fn matches(self, subdir: Subdir) -> bool {
        match self {
            SubdirFamily::Linux => subdir.is_linux(),
            SubdirFamily::Osx => subdir.is_osx(),
            SubdirFamily::Windows => subdir.is_windows(),
        }
    }
}

impl fmt::Display for SubdirFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            SubdirFamily::Linux => "Linux",
            SubdirFamily::Osx => "macOS",
            SubdirFamily::Windows => "Windows",
        };

        f.write_str(label)
    }
}

/// A platform declared by the workspace.
///
/// A workspace platform is a named view onto a conda subdir, optionally
/// extended with a set of virtual-package specs that the platform guarantees.
/// The combination of subdir + virtual packages lets a workspace target
/// e.g. `linux-64` "twice" -- once with `__cuda` available and once without --
/// and have each variant produce its own solved environment in the lockfile.
///
/// The `name` is a workspace-scoped label (alphanumeric, `_`, `-`). Features
/// reference workspace platforms by this name. The name is also what gets
/// written into `pixi.lock` as the platform identifier.
#[derive(Debug, Clone)]
pub struct PixiPlatform {
    /// The workspace-unique name of this platform.
    name: PixiPlatformName,
    /// The conda subdir for this platform (e.g. `linux-64`).
    subdir: Subdir,
    /// Source records; missing detected packages are not filled from subdir defaults.
    virtual_packages: VirtualPackageRecords,
}

impl PixiPlatform {
    /// Build a subdir `PixiPlatform`.
    ///
    /// The name equals the subdir string, and the declared virtual-package
    /// list is set to the subdir's defaults (`__unix`/`__linux`/`__glibc`/
    /// `__win`/`__osx`/`__archspec` -- whichever apply). The defaults are
    /// load-bearing: a subdir platform represents what pixi assumes about
    /// `subdir` with no customisation, and the rest of the platform API
    /// makes it impossible to mutate them away. To transition off the
    /// subdir baseline a caller must build a platform with custom virtual packages
    /// via [`Self::new_with_defaults`] or run an `apply_edit` that adds a
    /// non-default virtual package.
    pub fn from_subdir(subdir: Subdir) -> Self {
        Self {
            name: subdir.into(),
            subdir,
            virtual_packages: VirtualPackageRecords::Manifest(subdir_default_virtual_packages(
                subdir,
            )),
        }
    }

    pub fn name(&self) -> &PixiPlatformName {
        &self.name
    }

    pub fn set_name(&mut self, name: PixiPlatformName) -> Result<(), PixiPlatformError> {
        reject_mismatched_subdir_name(&name, self.subdir)?;

        // A platform without virtual packages must always be named after its
        // subdir, so a bare subdir-platform can't be renamed, and a VP-bearing
        // one can't be renamed onto its own subdir name.
        if self.is_subdir_platform()
            || (name.as_str() == self.subdir.as_str()
                && !self.virtual_packages.as_slice().is_empty())
        {
            Err(PixiPlatformError::IsSubdirPlatform)
        } else {
            self.name = name;
            Ok(())
        }
    }

    pub fn subdir(&self) -> Subdir {
        self.subdir
    }

    pub fn set_subdir(&mut self, subdir: Subdir) -> Result<(), PixiPlatformError> {
        if self.is_subdir_platform() {
            Err(PixiPlatformError::IsSubdirPlatform)
        } else {
            self.subdir = subdir;
            Ok(())
        }
    }

    pub fn is_subdir_platform(&self) -> bool {
        self.subdir.as_str() == self.name.as_str()
    }

    /// True when this entry has no `name` of its own and its name was derived
    /// from the subdir plus its virtual packages. Also decides whether a
    /// `name` key is written back out.
    ///
    /// Names are synthesised from manifest spelling, so detector records
    /// (`__archspec 1=zen2`) must be normalised before the comparison.
    pub fn has_derived_name(&self) -> bool {
        self.has_name_derived_from(&self.manifest_virtual_package_records())
    }

    /// [`Self::has_derived_name`] for callers that already hold
    /// [`Self::manifest_virtual_package_records`].
    pub(crate) fn has_name_derived_from(&self, manifest_records: &[GenericVirtualPackage]) -> bool {
        self.name.as_str()
            == crate::toml::platform::synthesize_name_string(self.subdir, manifest_records)
    }

    /// Returns true if a feature's `platforms` reference `name` selects this
    /// platform. A reference matches by exact name or by bare subdir, so a
    /// feature constrained to `linux-64` also applies to a synthesised
    /// `linux-64-cuda-13-0` of the same subdir.
    pub fn matches_reference(&self, name: &PixiPlatformName) -> bool {
        self.name.as_str() == name.as_str() || self.subdir.as_str() == name.as_str()
    }

    /// Build a new `PixiPlatform`.
    ///
    /// Enforces the workspace invariant that a subdir-platform (entry where
    /// `name == subdir`) carries exactly the subdir defaults, no more and
    /// no less. A subdir-named entry with a custom virtual-package list has
    /// no syntactic shape in `pixi.toml` (bare-string form has no slot for
    /// customisations) and the target-selector machinery treats it as the
    /// bare subdir alias; allowing one in memory would make the model
    /// inconsistent with what can be written to disk and read back.
    ///
    /// To accept user input that the caller hasn't pre-loaded with the
    /// subdir defaults, use [`Self::new_with_defaults`] instead -- it merges
    /// the defaults under the user's overrides and routes the
    /// `name == subdir` case through [`Self::from_subdir`].
    pub fn new(
        name: PixiPlatformName,
        subdir: Subdir,
        declared_virtual_packages: Vec<GenericVirtualPackage>,
    ) -> Result<Self, PixiPlatformError> {
        reject_mismatched_subdir_name(&name, subdir)?;
        check_virtual_packages_subdir_compatibility(subdir, &declared_virtual_packages)?;
        if name.as_str() == subdir.as_str()
            && declared_virtual_packages != subdir_default_virtual_packages(subdir)
        {
            return Err(PixiPlatformError::IsSubdirPlatform);
        }
        check_gpu_arch_coupling(&declared_virtual_packages)?;
        Ok(Self {
            name,
            subdir,
            virtual_packages: VirtualPackageRecords::Manifest(declared_virtual_packages),
        })
    }

    /// Build a new `PixiPlatform`, materialising the subdir's default virtual
    /// packages alongside `user_declared`. Entries the user supplied win over
    /// the default by virtual-package name, so a `__glibc = "2.31"` in
    /// `user_declared` keeps that version even though the subdir defaults
    /// would otherwise inject `__glibc = "2.28"`.
    ///
    /// When `name == subdir` and `user_declared` is empty, this returns the
    /// subdir platform produced by [`Self::from_subdir`] (which carries the
    /// subdir defaults). Customising a subdir-named entry is rejected with
    /// [`PixiPlatformError::IsSubdirPlatform`] -- the subdir baseline is
    /// fixed, callers that want to customise must give the platform a
    /// name distinct from its subdir.
    pub fn new_with_defaults(
        name: PixiPlatformName,
        subdir: Subdir,
        user_declared: Vec<GenericVirtualPackage>,
    ) -> Result<Self, PixiPlatformError> {
        if name.as_str() == subdir.as_str() {
            if !user_declared.is_empty() {
                return Err(PixiPlatformError::IsSubdirPlatform);
            }
            return Ok(Self::from_subdir(subdir));
        }
        let mut declared = user_declared;
        merge_subdir_defaults(&mut declared, subdir);
        Self::new(name, subdir, declared)
    }

    /// Build a workspace-registrable platform from a subdir and non-default virtual packages
    /// (either from auto-detection or explicit user input).
    /// With `name` `None`, a name is synthesised from the contents; an empty or
    /// default-matching set collapses to the bare subdir platform. The result is a
    /// normal workspace platform (subdir defaults materialised, invariants
    /// enforced), safe to register and write to disk.
    pub fn from_detection(
        name: Option<PixiPlatformName>,
        subdir: Subdir,
        customised_virtual_packages: Vec<GenericVirtualPackage>,
    ) -> Result<Self, PixiPlatformError> {
        let name = match name {
            Some(name) => name,
            None => {
                let synth_name = synthesized_name(subdir, &customised_virtual_packages)?;
                if synth_name.as_str() == subdir.as_str() {
                    return Ok(Self::from_subdir(subdir));
                }
                synth_name
            }
        };
        Self::new_with_defaults(name, subdir, customised_virtual_packages)
    }

    pub fn as_target_selector(&self) -> TargetSelector {
        if self.subdir.as_str() == *self.name {
            TargetSelector::Subdir(self.subdir)
        } else {
            TargetSelector::Platform(self.name.clone())
        }
    }

    /// Source-tagged records for consumers that must preserve exact stored fields.
    /// Use [`Self::solver_virtual_package_records`] for solving and
    /// [`Self::manifest_virtual_package_records`] for rendering.
    pub fn records(&self) -> &VirtualPackageRecords {
        &self.virtual_packages
    }

    /// Complete conda virtual-package records for solving. Detector records pass
    /// through unchanged; manifest shorthand expands to build `0` and archspec version 1.
    pub fn solver_virtual_package_records(&self) -> Cow<'_, [GenericVirtualPackage]> {
        match &self.virtual_packages {
            VirtualPackageRecords::Manifest(records) => {
                Cow::Owned(records.iter().map(solver_record).collect())
            }
            VirtualPackageRecords::Detected(records) => Cow::Borrowed(records),
        }
    }

    /// Complete conda virtual-package records for manifest rendering. Explicit manifest
    /// versions and builds are preserved; detector records use shorthand where available.
    pub fn manifest_virtual_package_records(&self) -> Cow<'_, [GenericVirtualPackage]> {
        match &self.virtual_packages {
            VirtualPackageRecords::Manifest(records) => Cow::Borrowed(records),
            VirtualPackageRecords::Detected(records) => {
                Cow::Owned(records.iter().map(manifest_record).collect())
            }
        }
    }

    /// Customised records in canonical manifest spelling, excluding subdir defaults.
    pub fn customised_virtual_packages(&self) -> Vec<GenericVirtualPackage> {
        self.virtual_packages
            .as_slice()
            .iter()
            .filter(|gvp| !is_subdir_default(gvp, self.subdir))
            .map(manifest_record)
            .collect()
    }

    /// Two platforms share a definition when they target the same subdir and
    /// provide the same complete solver records, regardless of their names.
    pub fn has_same_definition(&self, other: &PixiPlatform) -> bool {
        if self.subdir != other.subdir {
            return false;
        }
        let mut a = self.solver_virtual_package_records().into_owned();
        let mut b = other.solver_virtual_package_records().into_owned();
        a.sort();
        b.sort();
        a == b
    }

    /// Apply an in-place edit to this platform.
    ///
    /// Operations are applied in this order so the result is independent of
    /// argument ordering: clear the VP list (if requested), then for each entry
    /// in `insert_or_update_virtual_packages` replace an existing VP with the
    /// same name or push it if absent, then remove any VPs whose name is in
    /// `remove_virtual_packages`, then set the subdir if provided.
    ///
    /// Subdir platforms (entries where `name == subdir`) carry an immutable
    /// set of defaults. An edit on a subdir platform is rejected unless its
    /// upsert list contains at least one virtual package that differs from
    /// the subdir defaults -- adding custom virtual packages is the only
    /// legal "change" to a subdir platform.
    /// Anything else (removing or re-stating a default, changing the
    /// subdir, clearing the VP list) is rejected with
    /// [`PixiPlatformError::IsSubdirPlatform`].
    ///
    /// On platforms with custom virtual packages:
    /// - the synthesised auto-name is recomputed from the new subdir/VPs;
    /// - an edit that strips every virtual package collapses the platform
    ///   back to a subdir platform (the defaults are re-materialised from
    ///   the subdir);
    /// - the subdir defaults are always re-merged after the edit so a
    ///   `--remove-virtual-package` pass that strips a default value
    ///   leaves it re-seeded from the subdir rather than absent.
    pub fn apply_edit(&mut self, edit: PlatformEdit) -> Result<(), PixiPlatformError> {
        let target_subdir = edit.set_subdir.unwrap_or(self.subdir);
        let was_subdir = self.is_subdir_platform();
        if was_subdir {
            // Subdir platforms can only be changed by adding custom virtual packages.
            // The single signal that the caller wants that transformation
            // is an upsert whose virtual package differs from the subdir
            // defaults. Without it the edit either restates a default
            // (no effect after the defaults re-merge), or tries to mutate
            // the immutable subdir baseline -- both are rejected.
            let has_customisation = edit
                .insert_or_update_virtual_packages
                .iter()
                .any(|gvp| !is_subdir_default(gvp, target_subdir));
            if !has_customisation {
                return Err(PixiPlatformError::IsSubdirPlatform);
            }
        }
        // A subdir platform and a synthesised platform both carry the
        // auto-derived name; only an explicit custom name differs from it, and
        // such a name is preserved across the edit.
        let was_auto = self.has_derived_name();
        // The subdir might be about to change. Capture it so we can strip
        // the old subdir's defaults from `declared` before merging the new
        // subdir's defaults -- otherwise a Linux64 → Osx64 set_subdir
        // would leave `__linux` and `__glibc` materialised on an osx
        // entry where they don't belong.
        let old_subdir = self.subdir;
        check_virtual_packages_subdir_compatibility(
            target_subdir,
            &edit.insert_or_update_virtual_packages,
        )?;

        let declared = self.virtual_packages.manifest_records_mut();
        if edit.clear_virtual_packages {
            declared.clear();
        }

        for upsert in edit.insert_or_update_virtual_packages {
            if let Some(existing) = declared.iter_mut().find(|gvp| gvp.name == upsert.name) {
                *existing = upsert;
            } else {
                declared.push(upsert);
            }
        }

        if !edit.remove_virtual_packages.is_empty() {
            declared.retain(|gvp| !edit.remove_virtual_packages.contains(&gvp.name));
        }

        if let Some(subdir) = edit.set_subdir {
            self.subdir = subdir;
        }

        if self.subdir != old_subdir {
            // Strip the previous subdir's defaults so they don't leak onto
            // the new subdir. Custom values the user explicitly set (a
            // non-default version) survive -- only entries that match the
            // old subdir's default exactly are stripped.
            declared.retain(|gvp| !is_subdir_default(gvp, old_subdir));
        }

        if declared.is_empty() {
            // Dropping the last virtual package collapses the platform
            // back to a subdir platform: the name resets to the subdir,
            // and the subdir defaults are re-materialised so the
            // subdir-platform invariant holds.
            *self = Self::from_subdir(self.subdir);
            return Ok(());
        }
        check_virtual_packages_subdir_compatibility(self.subdir, declared)?;

        // The platform has custom virtual packages after the edit; make sure
        // the subdir defaults are materialised alongside whatever the edit
        // produced. Any user entry with the same name wins, so an
        // `--remove-virtual-package` pass that strips a default value will be
        // re-seeded from the subdir default rather than left absent.
        merge_subdir_defaults(declared, self.subdir);

        check_gpu_arch_coupling(declared)?;

        if was_auto {
            // Recompute the synthesised name from the new subdir + VPs.
            self.name = synthesized_name(self.subdir, declared)?;
        }

        Ok(())
    }
}

/// A set of changes to apply to an existing [`PixiPlatform`].
///
/// Used by [`PixiPlatform::apply_edit`] and the manifest-level platform editor.
/// Default value is a no-op.
#[derive(Debug, Default, Clone)]
pub struct PlatformEdit {
    /// New value for `subdir`. Unset means "leave alone".
    pub set_subdir: Option<Subdir>,
    /// When `true`, drop the existing virtual-package list before applying
    /// the insert-or-update list below. Used by `--clear-virtual-packages`.
    pub clear_virtual_packages: bool,
    /// Virtual packages to add or, when a package with the same name already
    /// exists, replace.
    pub insert_or_update_virtual_packages: Vec<GenericVirtualPackage>,
    /// Virtual packages to remove by name (no-op if not present).
    pub remove_virtual_packages: Vec<PackageName>,
}

/// Where to move a platform within the workspace `platforms` list, relative to
/// the others. Order is load-bearing: platform selection picks the first
/// declared platform the current machine can run, so list position is priority.
#[derive(Debug, Clone)]
pub enum PlatformMove {
    /// Move to the front of the list (highest selection priority).
    ToTop,
    /// Move to the back of the list (lowest selection priority).
    ToBottom,
    /// Move so it directly precedes the named platform.
    Before(PixiPlatformName),
    /// Move so it directly follows the named platform.
    After(PixiPlatformName),
}

impl PlatformEdit {
    pub fn is_noop(&self) -> bool {
        self.set_subdir.is_none()
            && !self.clear_virtual_packages
            && self.insert_or_update_virtual_packages.is_empty()
            && self.remove_virtual_packages.is_empty()
    }
}

/// Return the set of virtual packages pixi treats as defaults for `subdir`.
///
/// Mirrors the subdir-driven entries that `pixi_core`'s
/// `get_minimal_virtual_packages` produces (the conda-lock-compatible minimal
/// set): `__unix` on unix subdirs, `__linux` + `__glibc` on linux, `__win` on
/// windows, `__osx` on osx, and `__archspec` wherever rattler knows the
/// minimum microarchitecture. `__cuda` is never a default -- it's opt-in.
///
/// Exposed so renderers can pass it as the `baseline` to filter the defaults
/// out of a platform's declared virtual packages.
pub fn subdir_default_virtual_packages(subdir: Subdir) -> Vec<GenericVirtualPackage> {
    fn version_pkg(name: &str, version: Version) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: PackageName::try_from(name).expect("static virtual-package name"),
            version,
            build_string: BuildString::new_unchecked("0"),
        }
    }

    let mut defaults = Vec::new();

    if subdir.is_unix() {
        defaults.push(GenericVirtualPackage {
            name: PackageName::try_from("__unix").expect("static virtual-package name"),
            version: Version::major(0),
            build_string: BuildString::new_unchecked("0"),
        });
    }
    if subdir.is_linux() {
        defaults.push(version_pkg("__linux", default_linux_version()));
        defaults.push(version_pkg("__glibc", default_glibc_version(subdir)));
    }
    if subdir.is_windows() {
        defaults.push(version_pkg("__win", default_windows_version()));
    }
    if let Some(version) = default_mac_os_version(subdir) {
        defaults.push(version_pkg("__osx", version));
    }
    if let Some(spec) = Archspec::from_platform(subdir) {
        defaults.push(GenericVirtualPackage {
            name: PackageName::try_from("__archspec").expect("static virtual-package name"),
            version: Version::major(0),
            build_string: BuildString::from_str(spec.as_str())
                .expect("archspec microarchitecture names are valid build strings"),
        });
    }

    defaults
}

/// Returns `true` if `gvp` reaches the solver as the same record
/// `subdir_default_virtual_packages` would emit for `subdir`, so detector
/// spelling (`"0"` builds, `__archspec` version 1) matches the defaults too.
/// Used by the TOML layer to elide default-matching virtual packages from
/// synthesized names and on-disk serialization.
pub fn is_subdir_default(gvp: &GenericVirtualPackage, subdir: Subdir) -> bool {
    let gvp = solver_record(gvp);
    subdir_default_virtual_packages(subdir)
        .iter()
        .any(|d| solver_record(d) == gvp)
}

/// The declared virtual packages rattler has a typed slot for.
///
/// This typed view is useful for consumers such as Python platform tags, but
/// cannot represent arbitrary detector build strings or archspec versions.
/// Solvers must use [`PixiPlatform::solver_virtual_package_records`] for complete records.
pub fn solver_virtual_packages(platform: &PixiPlatform) -> Vec<VirtualPackage> {
    platform
        .virtual_packages
        .as_slice()
        .iter()
        .filter_map(generic_to_virtual_package)
        .collect()
}

/// A solver record in manifest spelling.
pub(crate) fn manifest_record(gvp: &GenericVirtualPackage) -> GenericVirtualPackage {
    let mut gvp = gvp.clone();
    normalize_manifest_record(&mut gvp);
    gvp
}

fn normalize_manifest_record(gvp: &mut GenericVirtualPackage) {
    if gvp.name.as_normalized() == "__archspec" {
        if gvp.version == Version::major(1) {
            gvp.version = Version::major(0);
        }
    } else if gvp.build_string.is_empty() {
        gvp.build_string = BuildString::new_unchecked("0");
    }
}

/// A manifest record in the spelling a solve is given.
pub(crate) fn solver_record(gvp: &GenericVirtualPackage) -> GenericVirtualPackage {
    GenericVirtualPackage {
        name: gvp.name.clone(),
        version: if gvp.name.as_normalized() == "__archspec" && gvp.version == Version::major(0) {
            Version::major(1)
        } else {
            gvp.version.clone()
        },
        build_string: gvp.build_string.clone(),
    }
}

fn generic_to_virtual_package(gvp: &GenericVirtualPackage) -> Option<VirtualPackage> {
    match gvp.name.as_normalized() {
        "__unix" => Some(VirtualPackage::Unix),
        "__linux" => Some(VirtualPackage::Linux(Linux {
            version: gvp.version.clone(),
        })),
        family @ ("__glibc" | "__musl" | "__eglibc") => Some(VirtualPackage::LibC(LibC {
            family: family.trim_start_matches('_').to_string(),
            version: gvp.version.clone(),
        })),
        "__win" => Some(VirtualPackage::Win(rattler_virtual_packages::Windows {
            version: Some(gvp.version.clone()),
        })),
        "__osx" => Some(VirtualPackage::Osx(Osx {
            version: gvp.version.clone(),
        })),
        "__cuda" => Some(VirtualPackage::Cuda(Cuda {
            version: gvp.version.clone(),
        })),
        "__cuda_arch" => Some(VirtualPackage::CudaArch(CudaArch {
            version: gvp.version.clone(),
        })),
        "__amdgpu" => Some(VirtualPackage::AmdGpu(AmdGpu)),
        "__amdgpu_arch" => Some(VirtualPackage::AmdGpuArch(AmdGpuArch {
            version: gvp.version.clone(),
        })),
        "__archspec" => Some(VirtualPackage::Archspec(archspec_from_build_string(
            gvp.build_string.as_str(),
        ))),
        _ => None,
    }
}

/// The subdirs a machine running `current` can execute packages from.
///
/// A machine runs its own subdir, and the architecture fallbacks on top: any
/// macOS runs `osx-64` through Rosetta, any Windows runs `win-64`, and
/// `win-64` runs `win-32`. There is no such fallback across Linux
/// architectures.
///
/// This is both "which declared platforms may this host select" and "which
/// subdirs can this host meaningfully report virtual packages for", so
/// selection and detection stay in agreement.
pub fn candidate_subdirs(current: Subdir) -> Vec<Subdir> {
    let mut candidate_subdirs: Vec<Subdir> = vec![current];
    if current.is_osx() && current != Subdir::Osx64 {
        candidate_subdirs.push(Subdir::Osx64);
    }
    if current.is_windows() && current != Subdir::Win64 {
        candidate_subdirs.push(Subdir::Win64);
    }
    if current == Subdir::Win64 {
        candidate_subdirs.push(Subdir::Win32);
    }
    candidate_subdirs
}

/// Virtual packages whose meaning Pixi defines and compares with the host
/// before checking locked requirements.
pub fn is_builtin_virtual_package(name: &str) -> bool {
    matches!(
        name,
        "__unix"
            | "__linux"
            | "__osx"
            | "__win"
            | "__ios"
            | "__android"
            | "__glibc"
            | "__musl"
            | "__eglibc"
            | "__cuda"
            | "__cuda_arch"
            | "__amdgpu"
            | "__amdgpu_arch"
            | "__archspec"
    )
}

/// Returns `true` when `system` provides the capability `required` names.
///
/// Versioned virtual packages are satisfied by the same name and build string
/// at a version at least as high. An empty build string, which only appears
/// in data written before CEP26, is the same default build as `"0"`.
/// `__archspec` compares microarchitectures through the archspec database.
pub fn capability_satisfied_by(
    required: &GenericVirtualPackage,
    system: &[GenericVirtualPackage],
) -> bool {
    if required.name.as_normalized() == "__archspec" {
        return archspec_capability_satisfied_by(required, system);
    }
    system.iter().any(|provided| {
        provided.name == required.name
            && provided.version >= required.version
            && (provided.build_string == required.build_string
                || is_default_build_string(provided.build_string.as_str())
                    && is_default_build_string(required.build_string.as_str()))
    })
}

/// Whether a build string is the default build `"0"`, or the empty spelling
/// pixi used for it before CEP26.
pub fn is_default_build_string(build_string: &str) -> bool {
    build_string.is_empty() || build_string == "0"
}

/// The `__archspec` half of [`capability_satisfied_by`].
///
/// A requirement that names no microarchitecture (the `0` sentinel) constrains
/// nothing. Otherwise the system must carry an `__archspec` covering it. A
/// system whose own microarchitecture is unknown is accepted: pixi cannot prove
/// it covers the requirement, but it cannot prove it doesn't either, and
/// rejecting would strand every host whose detection came back unknown. A
/// system carrying no `__archspec` at all is not accepted, so a failed
/// detection still fails closed.
fn archspec_capability_satisfied_by(
    required: &GenericVirtualPackage,
    system: &[GenericVirtualPackage],
) -> bool {
    let Some(required_name) = archspec_microarchitecture(required.build_string.as_str()) else {
        return true;
    };
    system
        .iter()
        .filter(|provided| provided.name == required.name)
        .any(
            |provided| match archspec_microarchitecture(provided.build_string.as_str()) {
                None => true,
                Some(provided_name) => archspec_covers(provided_name, required_name),
            },
        )
}

/// Whether the microarchitecture `provided` has at least the features of
/// `required`, per the bundled archspec database. Names the database doesn't
/// know only ever match themselves -- pixi rejects unknown names at parse time,
/// so this is the belt-and-braces path for a lock file written by a pixi with a
/// newer database.
fn archspec_covers(provided: &str, required: &str) -> bool {
    if provided == required {
        return true;
    }
    let known = Microarchitecture::known_targets();
    match (known.get(provided), known.get(required)) {
        (Some(provided), Some(required)) => provided.is_strict_superset(required),
        _ => false,
    }
}

/// The entries of `required` that `system` does not provide, in order.
pub fn unsatisfied_capabilities(
    required: &[GenericVirtualPackage],
    system: &[GenericVirtualPackage],
) -> Vec<GenericVirtualPackage> {
    required
        .iter()
        .filter(|required| !capability_satisfied_by(required, system))
        .cloned()
        .collect()
}

/// The microarchitecture named by an `__archspec` build string, or `None` when
/// it encodes "unknown microarchitecture" (empty, or the `"0"` sentinel rattler
/// serializes `Archspec::Unknown` as).
pub fn archspec_microarchitecture(build_string: &str) -> Option<&str> {
    (!is_default_build_string(build_string)).then_some(build_string)
}

/// Map an `__archspec` build string to rattler's typed [`Archspec`]. A name the
/// archspec database doesn't know maps to [`Archspec::Unknown`].
pub fn archspec_from_build_string(build_string: &str) -> Archspec {
    archspec_microarchitecture(build_string)
        .and_then(Archspec::from_known_name)
        .unwrap_or(Archspec::Unknown)
}

/// Validate a declared `__archspec` microarchitecture name against the archspec
/// database. An unknown name yields a platform no real host can ever match, so
/// manifests and the CLI reject it up front; the error suggests the closest
/// known name when there is a plausible one.
pub fn validate_archspec_name(name: &str) -> Result<(), String> {
    if name == "0" || is_known_archspec_name(name) {
        return Ok(());
    }
    match closest_archspec_name(name) {
        Some(suggestion) => Err(format!(
            "'{name}' is not a known archspec microarchitecture, did you mean '{suggestion}'?"
        )),
        None => Err(format!(
            "'{name}' is not a known archspec microarchitecture"
        )),
    }
}

/// Validate a declared `__archspec` microarchitecture name like
/// [`validate_archspec_name`] and return it as the `__archspec` build string.
pub fn parse_archspec_build_string(name: &str) -> Result<BuildString, String> {
    validate_archspec_name(name)?;
    BuildString::from_str(name).map_err(|e| format!("'{name}' is not a valid build string: {e}"))
}

/// Validate the value of a raw `__name = "version[=build]"` entry. Every
/// user-facing parser routes through this, so the CLI and the manifest accept
/// exactly the same values. `version` is the version as the user wrote it.
///
/// Only the virtual packages whose value has a fixed shape are constrained:
/// `__archspec` must name a known microarchitecture, `__amdgpu` is
/// presence-only (version `0`), and `__amdgpu_arch` is an AMDGPU ISA version
/// (`major.minor.stepping`).
pub fn validate_virtual_package(
    name: &PackageName,
    version: &str,
    build_string: &str,
) -> Result<(), String> {
    match name.as_normalized() {
        "__archspec" => {
            if let Some(microarchitecture) = archspec_microarchitecture(build_string) {
                validate_archspec_name(microarchitecture)?;
            }
        }
        "__amdgpu" => validate_amdgpu_presence(version)?,
        "__amdgpu_arch" => validate_amdgpu_arch(version)?,
        _ => {}
    }
    Ok(())
}

/// `__amdgpu` only says that an AMD GPU is present; its version is always `0`.
fn validate_amdgpu_presence(version: &str) -> Result<(), String> {
    if version == "0" {
        Ok(())
    } else {
        Err(format!(
            "'{version}' is not a valid `__amdgpu` version: `__amdgpu` only declares that an AMD GPU is present, so its version is always '0'"
        ))
    }
}

/// Validate an AMDGPU ISA version (`major.minor.stepping`, e.g. `9.0.10` for
/// `gfx90a`) as declared for `__amdgpu_arch`.
fn validate_amdgpu_arch(version: &str) -> Result<(), String> {
    AmdGpuArchInfo::from_str(version)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// Parse an AMDGPU target name (`gfx90a`, `gfx1100`) into the `__amdgpu_arch`
/// ISA version it stands for (`9.0.10`, `11.0.0`).
///
/// Target features (`gfx90a:xnack-`) are rejected: `__amdgpu_arch` has no way
/// to express them, so accepting them would silently drop part of the input.
pub fn amdgpu_arch_from_target_name(name: &str) -> Result<Version, String> {
    if name.is_ascii()
        && !name.contains(':')
        && let Some(arch_info) = AmdGpuArchInfo::from_target_id(name)
    {
        return Ok(arch_info.to_version());
    }
    match AmdGpuArchInfo::from_str(name)
        .ok()
        .and_then(|arch_info| amdgpu_target_name(&arch_info.to_string()))
    {
        Some(target_name) => Err(format!(
            "'{name}' is not an AMDGPU target name, write it as '{target_name}'"
        )),
        None => Err(format!(
            "'{name}' is not an AMDGPU target name, expected something like 'gfx90a' or 'gfx1100'"
        )),
    }
}

/// The AMDGPU target name (`gfx90a`) for an `__amdgpu_arch` ISA version
/// (`9.0.10`). `None` when `isa_version` is not an ISA version, or when its
/// minor or stepping is too large for the single hex digit a target name
/// spends on each.
pub fn amdgpu_target_name(isa_version: &str) -> Option<String> {
    let arch_info = AmdGpuArchInfo::from_str(isa_version).ok()?;
    (arch_info.minor < 16 && arch_info.stepping < 16).then(|| {
        format!(
            "gfx{}{:x}{:x}",
            arch_info.major, arch_info.minor, arch_info.stepping
        )
    })
}

/// Parse a `"version[=build_string]"` virtual-package value.
pub fn parse_versioned_virtual_package(
    name: PackageName,
    value: &str,
) -> Result<GenericVirtualPackage, String> {
    let (version_str, build_string) = value.split_once('=').unwrap_or((value, "0"));
    let version = Version::from_str(version_str, ParseStrictness::Lenient)
        .map_err(|e| format!("'{value}' is not a valid version and build string: {e}"))?;
    validate_virtual_package(&name, version_str, build_string)?;
    let build_string = BuildString::from_str(build_string)
        .map_err(|e| format!("'{build_string}' is not a valid build string: {e}"))?;
    Ok(GenericVirtualPackage {
        name,
        version,
        build_string,
    })
}

/// The best did-you-mean candidate for an unknown microarchitecture name: the
/// underscore spelling when that is what was meant (conda build strings cannot
/// contain `-`), otherwise the most similar database entry.
fn closest_archspec_name(name: &str) -> Option<String> {
    let underscored = name.replace('-', "_");
    if is_known_archspec_name(&underscored) {
        return Some(underscored);
    }
    Microarchitecture::known_targets()
        .keys()
        .map(|known| (strsim::jaro(known, name), known))
        .filter(|(similarity, _)| *similarity > 0.8)
        // Tie-break by name so the suggestion is stable despite the database
        // being a HashMap.
        .max_by(|(similarity_a, name_a), (similarity_b, name_b)| {
            similarity_a
                .partial_cmp(similarity_b)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| name_b.cmp(name_a))
        })
        .map(|(_, known)| known.clone())
}

/// Returns true if `name` is a microarchitecture the archspec database knows.
/// Generic (invented) nodes are not part of the DAG, so they don't count.
fn is_known_archspec_name(name: &str) -> bool {
    Microarchitecture::known_targets().contains_key(name)
}

/// Format a virtual package for display, omitting the default build `"0"`.
pub fn format_virtual_package(gvp: &GenericVirtualPackage) -> String {
    if is_default_build_string(gvp.build_string.as_str()) {
        format!("{}={}", gvp.name.as_normalized(), gvp.version)
    } else {
        format!(
            "{}={}={}",
            gvp.name.as_normalized(),
            gvp.version,
            gvp.build_string
        )
    }
}

/// Format a v7 lock entry. Pixi 0.81 expects an explicit `0` build for
/// `__unix`, but an omitted default build for version-only packages like `__linux`.
pub fn format_locked_virtual_package(gvp: &GenericVirtualPackage) -> String {
    if gvp.name.as_normalized() == "__unix" && is_default_build_string(gvp.build_string.as_str()) {
        format!("__unix={}=0", gvp.version)
    } else {
        format_virtual_package(gvp)
    }
}

/// Parse a virtual-package entry the way it's stored in `pixi.lock` -- either
/// `__name=version` or `__name=version=build_string` -- back into a
/// [`GenericVirtualPackage`]. An omitted or empty build string is the default
/// build `"0"`, so `__unix=0` and `__unix=0=0` parse to the same record. The
/// lock-file serializer writes the same shape through
/// [`format_locked_virtual_package`]. Returns `None` if the input doesn't have the
/// expected `=`-separated form (we don't trust pixi to repair a malformed
/// lock-file entry from the satisfiability path).
pub fn parse_locked_virtual_package(raw: &str) -> Option<GenericVirtualPackage> {
    let mut parts = raw.splitn(3, '=');
    let name_str = parts.next()?;
    let version_str = parts.next()?;
    // Like rattler's deserializer, keep recorded build strings unvalidated:
    // they were accepted when written.
    let build_string = match parts.next() {
        None | Some("") => BuildString::new_unchecked("0"),
        Some(build) => BuildString::new_unchecked(build),
    };
    let name = PackageName::try_from(name_str).ok()?;
    let version = Version::from_str(version_str, ParseStrictness::Strict).ok()?;
    Some(GenericVirtualPackage {
        name,
        version,
        build_string,
    })
}

/// Insert any subdir default that is not already present in `declared` (by
/// virtual-package name). Entries already in `declared` win, so a user-set
/// `__linux = "5.10"` is preserved untouched. The conda-libc family is
/// special-cased: a user-supplied `__musl`/`__eglibc` replaces the default
/// `__glibc` (rattler models all three as the same `libc` override slot).
pub(crate) fn merge_subdir_defaults(declared: &mut Vec<GenericVirtualPackage>, subdir: Subdir) {
    let has_libc = declared
        .iter()
        .any(|gvp| matches!(gvp.name.as_normalized(), "__glibc" | "__musl" | "__eglibc"));
    for default in subdir_default_virtual_packages(subdir) {
        if default.name.as_normalized() == "__glibc" && has_libc {
            continue;
        }
        if declared.iter().any(|gvp| gvp.name == default.name) {
            continue;
        }
        declared.push(default);
    }
}

impl From<Subdir> for PixiPlatform {
    fn from(subdir: Subdir) -> Self {
        Self::from_subdir(subdir)
    }
}

impl PartialOrd for PixiPlatform {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PixiPlatform {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.name.cmp(&other.name)
    }
}

impl PartialEq for PixiPlatform {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for PixiPlatform {}

impl Hash for PixiPlatform {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl fmt::Display for PixiPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name.0.as_str())
    }
}

#[cfg(test)]
mod tests {
    use rattler_conda_types::ParseStrictness;

    use rattler_conda_types::{PackageName, Version};

    use super::*;

    fn make_platform(name: &str, subdir: Subdir, vps: Vec<GenericVirtualPackage>) -> PixiPlatform {
        PixiPlatform::new(
            PixiPlatformName::try_from(name).expect("valid name"),
            subdir,
            vps,
        )
        .expect("platform with name != subdir")
    }

    fn gvp(name: &str, version: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: PackageName::try_from(name).unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    /// Extract `(name, version)` pairs for entries whose virtual-package
    /// name is in `names`. Used by the apply-edit tests to assert what
    /// happened to the entries the test specifically operates on, without
    /// having to spell out every materialised subdir default.
    fn declared_by_name(platform: &PixiPlatform, names: &[&str]) -> Vec<(String, String)> {
        platform
            .manifest_virtual_package_records()
            .iter()
            .filter(|gvp| names.contains(&gvp.name.as_normalized()))
            .map(|gvp| {
                (
                    gvp.name.as_normalized().to_string(),
                    gvp.version.to_string(),
                )
            })
            .collect()
    }

    fn archspec(microarchitecture: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: PackageName::try_from("__archspec").unwrap(),
            version: Version::major(0),
            build_string: BuildString::new_unchecked(microarchitecture),
        }
    }

    #[test]
    fn amdgpu_arch_capability_is_a_lower_bound() {
        let required = gvp("__amdgpu_arch", "9.0.10");
        for version in ["9.0.10", "10.0.10", "9.1.10", "9.0.11"] {
            assert!(
                capability_satisfied_by(&required, &[gvp("__amdgpu_arch", version)]),
                "ISA version {version} must satisfy {required}"
            );
        }
        for version in ["8.0.10", "9.0.9"] {
            assert!(
                !capability_satisfied_by(&required, &[gvp("__amdgpu_arch", version)]),
                "ISA version {version} must not satisfy {required}"
            );
        }
        assert!(!capability_satisfied_by(&required, &[]));
        assert!(!capability_satisfied_by(&required, &[gvp("__amdgpu", "0")]));
    }

    #[test]
    fn amdgpu_presence_capability_does_not_require_an_architecture() {
        let required = gvp("__amdgpu", "0");
        assert!(capability_satisfied_by(&required, &[gvp("__amdgpu", "0")]));
        assert!(!capability_satisfied_by(&required, &[]));
        assert!(!capability_satisfied_by(
            &required,
            &[gvp("__amdgpu_arch", "9.0.10")]
        ));
    }

    #[test]
    fn cuda_capabilities_remain_lower_bounds() {
        for name in ["__cuda", "__cuda_arch"] {
            let required = gvp(name, "12");
            assert!(capability_satisfied_by(&required, &[gvp(name, "12")]));
            assert!(capability_satisfied_by(&required, &[gvp(name, "13")]));
            assert!(!capability_satisfied_by(&required, &[gvp(name, "11")]));
            assert!(!capability_satisfied_by(&required, &[]));
        }
    }

    #[test]
    fn amdgpu_target_parser_rejects_unicode_without_panicking() {
        for name in ["gfx9éa", "gfx9💥", "gfx９0a"] {
            assert!(amdgpu_arch_from_target_name(name).is_err(), "{name}");
        }
        for (name, version) in [("gfx90a", "9.0.10"), ("gfx1100", "11.0.0")] {
            assert_eq!(
                amdgpu_arch_from_target_name(name).unwrap(),
                Version::from_str(version, ParseStrictness::Strict).unwrap()
            );
        }
    }

    /// A machine runs its own subdir plus the architecture fallbacks, and
    /// nothing across Linux architectures. Detection leans on this to decide
    /// whether a reading taken for a subdir describes a machine that could
    /// actually execute it.
    #[test]
    fn candidate_subdirs_covers_the_architecture_fallbacks() {
        assert_eq!(candidate_subdirs(Subdir::Linux64), [Subdir::Linux64]);
        assert!(!candidate_subdirs(Subdir::Linux64).contains(&Subdir::LinuxAarch64));

        assert!(candidate_subdirs(Subdir::OsxArm64).contains(&Subdir::Osx64));
        assert!(candidate_subdirs(Subdir::Win64).contains(&Subdir::Win32));
        assert!(candidate_subdirs(Subdir::WinArm64).contains(&Subdir::Win64));
    }

    /// `__archspec` carries its microarchitecture in the build string, so
    /// comparing it by version (as every other virtual package is compared)
    /// would wave through any host at all.
    #[test]
    fn archspec_capability_compares_microarchitectures() {
        // A host is covered by its own microarchitecture and by anything it
        // is a strict superset of.
        assert!(capability_satisfied_by(
            &archspec("x86_64_v3"),
            &[archspec("zen2")]
        ));
        assert!(capability_satisfied_by(
            &archspec("zen2"),
            &[archspec("zen2")]
        ));

        // ... but not by a sibling that lacks the features.
        assert!(!capability_satisfied_by(
            &archspec("zen2"),
            &[archspec("haswell")]
        ));

        // The `0` sentinel means "microarchitecture unknown". As a
        // requirement it constrains nothing; as the host's answer it cannot
        // be disproven, so it is accepted.
        assert!(capability_satisfied_by(
            &archspec("0"),
            &[archspec("haswell")]
        ));
        assert!(capability_satisfied_by(&archspec("zen2"), &[archspec("0")]));

        // A host that reports no `__archspec` at all fails closed, so a
        // failed detection cannot silently satisfy a requirement.
        assert!(!capability_satisfied_by(&archspec("zen2"), &[]));
    }

    /// Returns `true` if the platform declares any virtual package whose
    /// name matches `name`. The default-merging policy guarantees the
    /// subdir defaults are always present on a platform, so the
    /// apply-edit tests use this to assert that removing a non-default
    /// VP actually strips it while removing a default-named VP gets
    /// re-seeded from the subdir defaults.
    fn declares(platform: &PixiPlatform, name: &str) -> bool {
        platform
            .manifest_virtual_package_records()
            .iter()
            .any(|gvp| gvp.name.as_normalized() == name)
    }

    #[test]
    fn raw_virtual_packages_reach_the_solver() {
        let platform = PixiPlatform::new_with_defaults(
            PixiPlatformName::try_from("hpc").unwrap(),
            Subdir::Linux64,
            vec![
                GenericVirtualPackage {
                    name: PackageName::try_from("__conda_forge_openmpi").unwrap(),
                    version: Version::from_str("5.0.10", ParseStrictness::Strict).unwrap(),
                    build_string: BuildString::new_unchecked("0"),
                },
                GenericVirtualPackage {
                    name: PackageName::try_from("__site_service").unwrap(),
                    version: Version::from_str("2", ParseStrictness::Strict).unwrap(),
                    build_string: BuildString::new_unchecked("h1"),
                },
            ],
        )
        .unwrap();

        // The typed list has no slot for the raw names.
        assert!(
            solver_virtual_packages(&platform)
                .iter()
                .all(|vp| !matches!(vp, VirtualPackage::Cuda(_)))
        );
        let generic = platform.solver_virtual_package_records();
        let raw: Vec<String> = generic
            .iter()
            .filter(|gvp| !gvp.name.as_normalized().starts_with("__glibc"))
            .filter(|gvp| {
                !matches!(
                    gvp.name.as_normalized(),
                    "__unix" | "__linux" | "__archspec"
                )
            })
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            raw,
            ["__conda_forge_openmpi=5.0.10=0", "__site_service=2=h1"]
        );
        // The subdir defaults are still there, in rattler's spelling.
        assert!(
            generic
                .iter()
                .any(|gvp| gvp.name.as_normalized() == "__glibc")
        );
    }

    #[test]
    fn manifest_archspec_shorthand_reaches_the_solver_as_version_one() {
        let platform = PixiPlatform::new_with_defaults(
            PixiPlatformName::try_from("zen-host").unwrap(),
            Subdir::Linux64,
            vec![archspec("zen2")],
        )
        .unwrap();
        assert_eq!(
            platform
                .manifest_virtual_package_records()
                .iter()
                .find(|package| package.name.as_normalized() == "__archspec")
                .unwrap(),
            &archspec("zen2")
        );
        let solver = platform.solver_virtual_package_records();
        let package = solver
            .iter()
            .find(|package| package.name.as_normalized() == "__archspec")
            .unwrap();
        assert_eq!(package.version, Version::major(1));
        assert_eq!(package.build_string, "zen2");
    }

    #[test]
    fn record_source_controls_solver_shorthand_and_identity() {
        let raw = vec![gvp("__site", "2"), archspec("zen2")];
        let manifest = PixiPlatform::new(
            PixiPlatformName::try_from("declared").unwrap(),
            Subdir::Linux64,
            raw.clone(),
        )
        .unwrap();
        let detected = host::platform_from_detected(Subdir::Linux64, raw.clone()).unwrap();
        assert_eq!(
            manifest.manifest_virtual_package_records().as_ref(),
            raw.as_slice()
        );
        assert_eq!(
            detected.solver_virtual_package_records().as_ref(),
            raw.as_slice()
        );
        let solver = manifest.solver_virtual_package_records();
        assert_eq!(solver[0].build_string, "0");
        assert_eq!(solver[1].version, Version::major(1));
        assert!(!manifest.has_same_definition(&detected));

        let normalized =
            host::platform_from_detected(Subdir::Linux64, solver.into_owned()).unwrap();
        assert!(manifest.has_same_definition(&normalized));
        assert_eq!(
            normalized.manifest_virtual_package_records().as_ref(),
            raw.as_slice()
        );
    }

    #[test]
    fn manifest_records_preserve_explicit_versions_and_builds() {
        let mut architecture = archspec("zen2");
        architecture.version = Version::major(1);
        let mut site = gvp("__site", "2");
        site.build_string = BuildString::new_unchecked("0");
        let records = vec![architecture, site];
        let platform = PixiPlatform::new(
            PixiPlatformName::try_from("declared").unwrap(),
            Subdir::Linux64,
            records.clone(),
        )
        .unwrap();
        assert_eq!(
            platform.manifest_virtual_package_records().as_ref(),
            records.as_slice()
        );
        assert_eq!(
            platform.solver_virtual_package_records().as_ref(),
            records.as_slice()
        );
    }

    #[test]
    fn editing_detected_records_transitions_to_manifest_spelling() {
        let declared = PixiPlatform::new_with_defaults(
            PixiPlatformName::try_from("declared").unwrap(),
            Subdir::Linux64,
            vec![archspec("zen2"), gvp("__cuda", "12.4")],
        )
        .unwrap();
        let mut detected = host::platform_from_detected(
            Subdir::Linux64,
            declared.solver_virtual_package_records().into_owned(),
        )
        .unwrap();
        assert!(detected.has_derived_name());
        let detected_name = detected.name().clone();
        detected
            .apply_edit(PlatformEdit {
                insert_or_update_virtual_packages: vec![gvp("__site", "2")],
                ..Default::default()
            })
            .unwrap();
        // The derived name follows the edit instead of going stale.
        assert!(detected.has_derived_name());
        assert_ne!(detected.name(), &detected_name);
        let mut expected = declared;
        expected
            .apply_edit(PlatformEdit {
                insert_or_update_virtual_packages: vec![gvp("__site", "2")],
                ..Default::default()
            })
            .unwrap();
        let records = detected.manifest_virtual_package_records();
        let architecture = records
            .iter()
            .find(|record| record.name.as_normalized() == "__archspec")
            .unwrap();
        assert_eq!(architecture.version, Version::major(0));
        let cuda = records
            .iter()
            .find(|record| record.name.as_normalized() == "__cuda")
            .unwrap();
        assert_eq!(cuda.build_string, "0");
        assert!(detected.has_same_definition(&expected));
    }

    #[test]
    fn manifest_explicit_standardized_records_reach_the_solver() {
        let packages = vec![
            GenericVirtualPackage {
                build_string: BuildString::new_unchecked("custom_build"),
                ..gvp("__linux", "6.8")
            },
            GenericVirtualPackage {
                version: Version::major(7),
                ..archspec("zen2")
            },
            GenericVirtualPackage {
                build_string: BuildString::new_unchecked("custom_unix"),
                ..gvp("__unix", "3")
            },
        ];
        let platform = make_platform("explicit", Subdir::Linux64, packages.clone());
        assert_eq!(
            platform.solver_virtual_package_records().as_ref(),
            packages.as_slice()
        );
    }

    #[test]
    fn validate_archspec_name_rejects_unknown_names() {
        assert_eq!(validate_archspec_name("x86_64_v3"), Ok(()));
        assert_eq!(validate_archspec_name("m1"), Ok(()));
        // The unknown-microarchitecture sentinel is a legal declaration.
        assert_eq!(validate_archspec_name("0"), Ok(()));

        // Conda build strings can't contain '-', so the dashed spelling of a
        // known name is the likeliest mistake and gets the direct hint.
        let error = validate_archspec_name("x86-64-v3").unwrap_err();
        assert!(error.contains("did you mean 'x86_64_v3'"), "{error}");
        let error = validate_archspec_name("Skylake").unwrap_err();
        assert!(error.contains("did you mean 'skylake'"), "{error}");
        // `armv8-a` is what pixi's own docs used to suggest, so a near-miss
        // must still point at a real database entry.
        let error = validate_archspec_name("armv8-a").unwrap_err();
        assert!(
            error.contains("'armv8-a' is not a known archspec microarchitecture, did you mean "),
            "{error}"
        );
        // Nothing plausible: rejected without a misleading suggestion.
        let error = validate_archspec_name("totally-bogus").unwrap_err();
        assert!(!error.contains("did you mean"), "{error}");
    }

    #[test]
    fn parse_versioned_virtual_package_follows_cep26() {
        let cuda = || PackageName::try_from("__cuda").unwrap();
        let package = parse_versioned_virtual_package(cuda(), "12").unwrap();
        assert_eq!(package.build_string, "0");
        let package = parse_versioned_virtual_package(cuda(), "12=h1_2.x+y").unwrap();
        assert_eq!(package.build_string, "h1_2.x+y");
        for invalid in ["12=", "12=a b", "12=a-b", "12=a=b"] {
            let error = parse_versioned_virtual_package(cuda(), invalid).unwrap_err();
            assert!(error.contains("build string"), "{invalid}: {error}");
        }
    }

    #[test]
    fn locked_virtual_packages_round_trip_with_default_build() {
        let parsed = parse_locked_virtual_package("__cuda=12").unwrap();
        assert_eq!(parsed.build_string, "0");
        for raw in ["__cuda=12=0", "__cuda=12="] {
            assert_eq!(parse_locked_virtual_package(raw).unwrap(), parsed, "{raw}");
        }
        assert_eq!(format_virtual_package(&parsed), "__cuda=12");

        let archspec = parse_locked_virtual_package("__archspec=0=zen2").unwrap();
        assert_eq!(format_virtual_package(&archspec), "__archspec=0=zen2");
    }

    #[test]
    fn validate_virtual_package_constrains_fixed_shape_values() {
        let archspec = PackageName::try_from("__archspec").unwrap();
        let other = PackageName::try_from("__cuda").unwrap();
        // An unknown-microarchitecture build string is accepted in both of
        // its encodings, and only `__archspec` checks its build string at all.
        assert_eq!(validate_virtual_package(&archspec, "0", "skylake"), Ok(()));
        assert_eq!(validate_virtual_package(&archspec, "0", ""), Ok(()));
        assert_eq!(validate_virtual_package(&archspec, "0", "0"), Ok(()));
        assert!(validate_virtual_package(&archspec, "0", "nonsense").is_err());
        assert_eq!(validate_virtual_package(&other, "12", "nonsense"), Ok(()));

        // `__amdgpu` is presence-only and `__amdgpu_arch` is an ISA version.
        let amdgpu = PackageName::try_from("__amdgpu").unwrap();
        let amdgpu_arch = PackageName::try_from("__amdgpu_arch").unwrap();
        assert_eq!(validate_virtual_package(&amdgpu, "0", ""), Ok(()));
        assert!(validate_virtual_package(&amdgpu, "1", "").is_err());
        assert_eq!(validate_virtual_package(&amdgpu_arch, "9.0.10", ""), Ok(()));
        for invalid in ["9.0", "gfx90a", "9.0.10.0"] {
            assert!(
                validate_virtual_package(&amdgpu_arch, invalid, "").is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn from_detection_synthesises_name_collapses_and_keeps_explicit_name() {
        // Bare: the name is synthesised from the customised set.
        let synthesised =
            PixiPlatform::from_detection(None, Subdir::Linux64, vec![gvp("__cuda", "12")]).unwrap();
        assert_eq!(synthesised.name().as_str(), "linux-64-cuda-12");
        assert!(!synthesised.is_subdir_platform());

        // Bare with no customised packages collapses to the bare subdir platform.
        let collapsed = PixiPlatform::from_detection(None, Subdir::Linux64, vec![]).unwrap();
        assert!(collapsed.is_subdir_platform());
        assert_eq!(collapsed.name().as_str(), "linux-64");

        // An explicit name is kept verbatim.
        let named = PixiPlatform::from_detection(
            Some(PixiPlatformName::try_from("laptop").unwrap()),
            Subdir::Linux64,
            vec![gvp("__cuda", "12")],
        )
        .unwrap();
        assert_eq!(named.name().as_str(), "laptop");
    }

    #[test]
    fn from_detection_collapses_on_default_matching_virtual_packages() {
        // Unnamed with default packages collapses to the bare subdir platform.
        let collapsed =
            PixiPlatform::from_detection(None, Subdir::Linux64, vec![gvp("__glibc", "2.28")])
                .unwrap();
        assert!(collapsed.is_subdir_platform());
        assert_eq!(collapsed.name().as_str(), "linux-64");
    }

    #[test]
    fn unsatisfied_capabilities_reports_missing_and_lower() {
        let required = [gvp("__cuda", "12")];

        assert!(unsatisfied_capabilities(&required, &[gvp("__cuda", "12")]).is_empty());
        assert!(unsatisfied_capabilities(&required, &[gvp("__cuda", "12.4")]).is_empty());

        let unmet = unsatisfied_capabilities(&required, &[gvp("__cuda", "11")]);
        assert_eq!(unmet, vec![gvp("__cuda", "12")]);
        // A machine reporting nothing for the name leaves it unmet too.
        assert_eq!(
            unsatisfied_capabilities(&required, &[gvp("__glibc", "2.28")]),
            vec![gvp("__cuda", "12")]
        );
        assert_eq!(unsatisfied_capabilities(&required, &[]).len(), 1);
    }

    #[test]
    fn capability_matching_requires_the_declared_build_string() {
        let mut required = gvp("__site_service", "2");
        required.build_string = BuildString::new_unchecked("h1");

        let mut matching = gvp("__site_service", "3");
        matching.build_string = BuildString::new_unchecked("h1");
        assert!(capability_satisfied_by(&required, &[matching]));

        let mut other_build = gvp("__site_service", "3");
        other_build.build_string = BuildString::new_unchecked("h2");
        assert!(!capability_satisfied_by(&required, &[other_build]));

        let required_default = gvp("__amdgpu", "0");
        let mut provided_default = gvp("__amdgpu", "0");
        provided_default.build_string = BuildString::new_unchecked("0");
        assert!(capability_satisfied_by(
            &required_default,
            &[provided_default]
        ));
    }

    #[test]
    fn apply_edit_upserts_replace_by_name() {
        let mut p = make_platform(
            "gpu-linux",
            Subdir::Linux64,
            vec![gvp("__cuda", "12.0"), gvp("__glibc", "2.28")],
        );

        p.apply_edit(PlatformEdit {
            insert_or_update_virtual_packages: vec![gvp("__cuda", "12.4")],
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            declared_by_name(&p, &["__cuda", "__glibc"]),
            vec![
                ("__cuda".to_string(), "12.4".to_string()),
                ("__glibc".to_string(), "2.28".to_string()),
            ],
        );
    }

    #[test]
    fn apply_edit_clear_then_upsert_drops_old() {
        let mut p = make_platform(
            "gpu-linux",
            Subdir::Linux64,
            vec![gvp("__cuda", "12.0"), gvp("__glibc", "2.28")],
        );

        p.apply_edit(PlatformEdit {
            clear_virtual_packages: true,
            insert_or_update_virtual_packages: vec![gvp("__archspec", "0")],
            ..Default::default()
        })
        .unwrap();

        // The clear+upsert drops the user's `__cuda`; `__glibc` is a subdir
        // default for linux-64 so it's re-seeded by the merge.
        assert!(!declares(&p, "__cuda"));
        assert!(declares(&p, "__archspec"));
        assert!(declares(&p, "__glibc"));
    }

    #[test]
    fn apply_edit_remove_by_name_removes_only_matches() {
        let mut p = make_platform(
            "gpu-linux",
            Subdir::Linux64,
            vec![gvp("__cuda", "12.0"), gvp("__glibc", "2.28")],
        );

        p.apply_edit(PlatformEdit {
            remove_virtual_packages: vec![PackageName::try_from("__cuda").unwrap()],
            ..Default::default()
        })
        .unwrap();

        // `__cuda` has no subdir default, so the remove sticks; `__glibc`
        // would survive the remove regardless because the default-merge
        // re-seeds it.
        assert!(!declares(&p, "__cuda"));
        assert!(declares(&p, "__glibc"));
    }

    #[test]
    fn apply_edit_adding_vp_to_subdir_platform_renames_it() {
        // Adding a VP to a bare subdir-platform must move it off the subdir
        // name: a platform with VPs can never be named after its subdir.
        let mut p = PixiPlatform::from_subdir(Subdir::Linux64);
        assert!(p.is_subdir_platform());
        p.apply_edit(PlatformEdit {
            insert_or_update_virtual_packages: vec![gvp("__cuda", "12.0")],
            ..Default::default()
        })
        .unwrap();
        assert!(!p.is_subdir_platform());
        assert_eq!(p.name().as_str(), "linux-64-cuda-12-0");
        assert_eq!(p.subdir(), Subdir::Linux64);
    }

    /// Combine all four ops in one `PlatformEdit`. Documented order is
    /// clear → insert-or-update → remove → set_subdir, so the result is
    /// independent of how the caller orders the fields.
    #[test]
    fn apply_edit_combined_runs_in_documented_order() {
        let mut p = make_platform(
            "gpu-linux",
            Subdir::Linux64,
            vec![
                gvp("__cuda", "11.0"),
                gvp("__archspec", "0"),
                gvp("__glibc", "2.17"),
            ],
        );

        p.apply_edit(PlatformEdit {
            clear_virtual_packages: false,
            insert_or_update_virtual_packages: vec![
                // Existing entry -> update in place.
                gvp("__cuda", "12.4"),
                // New entry -> push.
                gvp("__future_pkg", "1.2"),
            ],
            remove_virtual_packages: vec![
                PackageName::try_from("__archspec").unwrap(),
                // Removing a name we just inserted-or-updated must still
                // win because remove runs after the insert-or-update pass.
                PackageName::try_from("__future_pkg").unwrap(),
            ],
            set_subdir: Some(Subdir::LinuxAarch64),
        })
        .unwrap();

        // `__cuda` was updated, `__future_pkg` is gone, and the user's
        // `__glibc = "2.17"` survives because it pre-empts the subdir
        // default. `__archspec` is a subdir default for linux-aarch64, so
        // even though the edit removed it, the merge re-seeds it.
        assert_eq!(
            declared_by_name(&p, &["__cuda", "__glibc"]),
            vec![
                ("__cuda".to_string(), "12.4".to_string()),
                ("__glibc".to_string(), "2.17".to_string()),
            ],
        );
        assert!(!declares(&p, "__future_pkg"));
        assert!(declares(&p, "__archspec"));
        assert_eq!(p.subdir(), Subdir::LinuxAarch64);
        assert_eq!(p.name().as_str(), "gpu-linux");
    }

    #[test]
    fn apply_edit_dropping_last_vp_collapses_to_subdir() {
        // Removing the only non-default VP collapses the platform back
        // to a subdir platform. The subdir defaults are re-materialised so
        // the result is identical to `PixiPlatform::from_subdir`.
        let mut p = make_platform("gpu-linux", Subdir::Linux64, vec![gvp("__cuda", "12.0")]);
        p.apply_edit(PlatformEdit {
            remove_virtual_packages: vec![PackageName::try_from("__cuda").unwrap()],
            ..Default::default()
        })
        .unwrap();
        assert!(p.is_subdir_platform());
        assert_eq!(p.name().as_str(), "linux-64");
        assert_eq!(
            p.manifest_virtual_package_records(),
            PixiPlatform::from_subdir(Subdir::Linux64).manifest_virtual_package_records(),
        );
    }

    #[test]
    fn apply_edit_set_subdir_changes_only_subdir() {
        let mut p = make_platform("gpu-linux", Subdir::Linux64, vec![gvp("__cuda", "12.0")]);
        p.apply_edit(PlatformEdit {
            set_subdir: Some(Subdir::LinuxAarch64),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(p.subdir(), Subdir::LinuxAarch64);
        assert_eq!(p.name().as_str(), "gpu-linux");
        // `__cuda` is preserved verbatim, and the linux-aarch64 defaults are
        // materialised on top: `__unix`, `__linux`, `__glibc`, `__archspec`.
        assert_eq!(
            declared_by_name(&p, &["__cuda"]),
            vec![("__cuda".to_string(), "12.0".to_string())],
        );
        assert!(declares(&p, "__unix"));
        assert!(declares(&p, "__linux"));
        assert!(declares(&p, "__glibc"));
        assert!(declares(&p, "__archspec"));
    }

    #[test]
    fn set_name_rejected_on_subdir_platform() {
        // A bare subdir-platform is an alias for its subdir and can't be renamed.
        let mut p = PixiPlatform::from_subdir(Subdir::Linux64);
        let err = p
            .set_name(PixiPlatformName::try_from("custom").unwrap())
            .unwrap_err();
        assert!(matches!(err, PixiPlatformError::IsSubdirPlatform));
    }

    #[test]
    fn set_name_to_subdir_name_rejected_when_vps_present() {
        // A VP-bearing platform may not be renamed onto its own subdir name.
        let mut p = make_platform("gpu", Subdir::Linux64, vec![gvp("__cuda", "12.0")]);
        let err = p
            .set_name(PixiPlatformName::try_from("linux-64").unwrap())
            .unwrap_err();
        assert!(matches!(err, PixiPlatformError::IsSubdirPlatform));
    }

    #[test]
    fn set_name_rejected_on_subdir_name_mismatch() {
        let mut p = make_platform("custom", Subdir::Linux64, vec![]);
        let err = p
            .set_name(PixiPlatformName::try_from("win-64").unwrap())
            .unwrap_err();
        assert!(
            matches!(err, PixiPlatformError::SubdirNameMismatch { name, subdir } if name.as_str() == "win-64" && subdir == Subdir::Linux64)
        );
    }

    #[test]
    fn name_rejects_reserved_family_names() {
        for reserved in ["linux", "unix", "win", "osx", "macos"] {
            let err = PixiPlatformName::try_from(reserved).unwrap_err();
            assert!(
                matches!(err, PixiPlatformNameError::ReservedName(ref n) if n == reserved),
                "expected ReservedName({reserved}), got {err:?}",
            );
        }
    }

    #[test]
    fn name_rejects_empty() {
        let err = PixiPlatformName::try_from("").unwrap_err();
        assert!(
            matches!(err, PixiPlatformNameError::Empty),
            "expected Empty, got {err:?}",
        );
    }

    /// Deserialization must enforce the same validation as `try_from`; the
    /// hand-written impl exists precisely so a derived one can't wave through
    /// empty, reserved, or malformed names.
    #[test]
    fn deserialize_enforces_name_validation() {
        let ok = serde_json::from_str::<PixiPlatformName>("\"linux-64\"").unwrap();
        assert_eq!(ok.as_str(), "linux-64");

        for invalid in ["\"\"", "\"linux\"", "\"bad name\"", "\"1linux\""] {
            assert!(
                serde_json::from_str::<PixiPlatformName>(invalid).is_err(),
                "deserializing {invalid} should fail validation",
            );
        }
    }

    #[test]
    fn name_rejects_invalid_characters() {
        let cases: &[(&str, char, usize)] = &[
            ("1linux", '1', 0),
            ("-linux", '-', 0),
            ("_linux", '_', 0),
            ("linux 64", ' ', 5),
            ("linux/64", '/', 5),
            ("linux.64", '.', 5),
            ("linux@64", '@', 5),
            ("linux+64", '+', 5),
            // Tab is a control byte; the validator renders it as U+FFFD.
            ("linux\t64", '\u{FFFD}', 5),
            // Trailing `-` was silently accepted before -- name must end
            // in an alphanumeric character.
            ("linux-", '-', 5),
            ("a-", '-', 1),
            ("ab-c-", '-', 4),
        ];
        for (input, expected_char, expected_pos) in cases {
            let err = PixiPlatformName::try_from(*input)
                .err()
                .unwrap_or_else(|| panic!("expected error for '{input}'"));
            assert!(
                matches!(
                    err,
                    PixiPlatformNameError::InvalidCharacter { character, position }
                        if character == *expected_char && position == *expected_pos
                ),
                "input '{input}': expected InvalidCharacter({expected_char:?}, {expected_pos}), got {err:?}",
            );
        }
    }

    #[test]
    fn name_rejects_too_long() {
        let long = "a".repeat(MAX_PLATFORM_NAME_BYTES + 1);
        let err = PixiPlatformName::try_from(long.as_str()).unwrap_err();
        assert!(
            matches!(err, PixiPlatformNameError::TooLong { .. }),
            "expected TooLong, got {err:?}",
        );
    }

    #[test]
    fn new_rejects_subdir_name_mismatch() {
        let res = PixiPlatform::new("linux-64".try_into().unwrap(), Subdir::Win64, vec![]);
        let err = res.unwrap_err();
        assert!(
            matches!(err, PixiPlatformError::SubdirNameMismatch { name, subdir} if name.as_str() == "linux-64" && subdir == Subdir::Win64)
        );

        let res =
            PixiPlatform::new_with_defaults("linux-64".try_into().unwrap(), Subdir::Win64, vec![]);
        let err = res.unwrap_err();
        assert!(
            matches!(err, PixiPlatformError::SubdirNameMismatch { name, subdir} if name.as_str() == "linux-64" && subdir == Subdir::Win64)
        );
    }

    /// A name-equals-subdir entry carrying virtual packages has no on-disk
    /// shape and would alias the bare subdir target selector, so
    /// `PixiPlatform::new` must reject it for every conda subdir; the only
    /// legal way to build `name == subdir` is via `from_subdir`. This is the
    /// invariant the legacy-sysreqs migration relies on.
    #[test]
    fn new_rejects_subdir_name_with_arbitrary_virtual_packages() {
        use strum::IntoEnumIterator;

        for subdir in Subdir::iter() {
            if subdir == Subdir::NoArch {
                continue;
            }
            let name = PixiPlatformName::try_from(subdir.as_str()).unwrap_or_else(|e| {
                panic!(
                    "rattler subdir '{}' must be a valid name: {e:?}",
                    subdir.as_str()
                )
            });
            // A subdir-named entry with a virtual package that isn't a
            // subdir default has no on-disk shape and must be rejected.
            let err =
                PixiPlatform::new(name.clone(), subdir, vec![gvp("__cuda", "12.0")]).unwrap_err();
            assert!(
                matches!(err, PixiPlatformError::IsSubdirPlatform),
                "subdir '{}' + non-default VPs should be rejected, got {err:?}",
                subdir.as_str(),
            );

            // Exactly the subdir defaults (which is the only legal shape
            // for a subdir-named entry) must succeed.
            PixiPlatform::new(
                name.clone(),
                subdir,
                subdir_default_virtual_packages(subdir),
            )
            .unwrap_or_else(|e| {
                panic!(
                    "subdir '{}' + subdir defaults must construct: {e:?}",
                    subdir.as_str()
                )
            });
        }
    }

    #[test]
    fn new_accepts_subdir_and_compatible_vp() {
        let cases = [
            (
                Subdir::Linux64,
                vec![
                    gvp("__linux", "6.1"),
                    gvp("__glibc", "2.34"),
                    gvp("__cuda", "13.0"),
                ],
            ),
            (Subdir::Win64, vec![gvp("__win", "11.0")]),
            (
                Subdir::Osx64,
                vec![gvp("__osx", "24"), gvp("__cuda", "13.0")],
            ),
        ];

        for (subdir, vps) in cases {
            let platform = PixiPlatform::new(
                PixiPlatformName::try_from("custom").unwrap(),
                subdir,
                vps.clone(),
            )
            .unwrap_or_else(|err| {
                panic!("expected {subdir} with {vps:?} to succeed, got: {err:?}")
            });
            assert_eq!(platform.subdir, subdir);
        }
    }

    #[test]
    fn new_rejects_subdir_and_vp_incompatibility() {
        let cases = [
            (
                Subdir::Win64,
                "__linux",
                vec![gvp("__linux", "6.1"), gvp("__cuda", "13.0")],
            ),
            (Subdir::Osx64, "__win", vec![gvp("__win", "11.0")]),
            (
                Subdir::Linux64,
                "__osx",
                vec![gvp("__osx", "24"), gvp("__cuda", "13.0")],
            ),
        ];

        for (sub, expected_vp, vps) in cases {
            let err = PixiPlatform::new(PixiPlatformName::try_from("custom").unwrap(), sub, vps)
                .unwrap_err();
            assert!(
                matches!(&err, PixiPlatformError::VirtualPackageSubdirMismatch { vp, subdir } if vp.as_normalized() == expected_vp && *subdir == sub),
                "expected SpecOsMismatch for {expected_vp} on {sub}, got {err:?}"
            );
        }
    }

    /// Family selectors (`linux`/`unix`/`win`/`osx`/`macos`) double as
    /// `target.<family>.*` keys; a `PixiPlatformName` carrying any of them
    /// would shadow that selector. The name validator must reject them
    /// before we ever get a chance to call `PixiPlatform::new` with such a
    /// name, so no platform can end up family-named.
    #[test]
    fn name_validator_blocks_target_selector_family_names() {
        for family in ["linux", "unix", "win", "osx", "macos"] {
            let err = PixiPlatformName::try_from(family).unwrap_err();
            assert!(
                matches!(err, PixiPlatformNameError::ReservedName(ref n) if n == family),
                "family '{family}' should be rejected as ReservedName, got {err:?}",
            );
            assert!(
                crate::target::family_name_to_selector(family).is_some(),
                "family '{family}' must round-trip to a TargetSelector",
            );
        }
    }

    /// Every real conda subdir must round-trip through `PixiPlatformName`
    /// and `from_subdir` must produce a locked-down subdir-platform that
    /// carries exactly the subdir defaults.
    #[test]
    fn every_rattler_platform_round_trips_and_is_locked() {
        use strum::IntoEnumIterator;

        for subdir in Subdir::iter() {
            if subdir == Subdir::NoArch {
                continue;
            }

            let subdir_str = subdir.as_str();

            let parsed = PixiPlatformName::try_from(subdir_str).unwrap_or_else(|e| {
                panic!("rattler subdir '{subdir_str}' rejected by validator: {e:?}")
            });
            assert_eq!(parsed.as_str(), subdir_str);

            let via_from: PixiPlatformName = subdir.into();
            assert_eq!(via_from, parsed);

            let mut platform = PixiPlatform::from_subdir(subdir);
            assert!(
                platform.is_subdir_platform(),
                "from_subdir({subdir_str}) should be a subdir-platform",
            );
            assert_eq!(platform.name().as_str(), subdir_str);
            assert_eq!(platform.subdir(), subdir);
            assert_eq!(
                platform.manifest_virtual_package_records().as_ref(),
                subdir_default_virtual_packages(subdir).as_slice(),
                "from_subdir({subdir_str}) must materialise the subdir defaults",
            );

            let some_other_subdir = if subdir == Subdir::Linux64 {
                Subdir::Osx64
            } else {
                Subdir::Linux64
            };
            let alt_name = PixiPlatformName::try_from("custom").unwrap();
            assert!(matches!(
                platform.set_name(alt_name),
                Err(PixiPlatformError::IsSubdirPlatform)
            ));
            assert!(matches!(
                platform.set_subdir(some_other_subdir),
                Err(PixiPlatformError::IsSubdirPlatform)
            ));
            // set_subdir-only edits are blocked: the subdir baseline is
            // immutable, so changing the subdir on a subdir platform is
            // not allowed (the caller must build a new subdir platform).
            assert!(matches!(
                platform.apply_edit(PlatformEdit {
                    set_subdir: Some(some_other_subdir),
                    ..Default::default()
                }),
                Err(PixiPlatformError::IsSubdirPlatform)
            ));
            // Clearing the materialised defaults is also blocked.
            assert!(matches!(
                platform.apply_edit(PlatformEdit {
                    clear_virtual_packages: true,
                    ..Default::default()
                }),
                Err(PixiPlatformError::IsSubdirPlatform)
            ));
            // Removing a default by name is a no-op after the re-merge,
            // so the edit is rejected as "nothing changed".
            assert!(matches!(
                platform.apply_edit(PlatformEdit {
                    remove_virtual_packages: vec![PackageName::try_from("__linux").unwrap(),],
                    ..Default::default()
                }),
                Err(PixiPlatformError::IsSubdirPlatform)
            ));
        }
    }

    /// A subdir platform can only be transformed by adding a virtual package
    /// whose value differs from the subdir defaults. That transition turns
    /// it into a platform with custom virtual packages and a synthesised name.
    #[test]
    fn apply_edit_adds_custom_virtual_packages_to_subdir_platform() {
        let mut p = PixiPlatform::from_subdir(Subdir::Linux64);
        assert!(p.is_subdir_platform());
        p.apply_edit(PlatformEdit {
            insert_or_update_virtual_packages: vec![gvp("__cuda", "12.0")],
            ..Default::default()
        })
        .unwrap();
        assert!(!p.is_subdir_platform());
        assert_eq!(p.name().as_str(), "linux-64-cuda-12-0");
        assert_eq!(p.subdir(), Subdir::Linux64);
        // The defaults survive the transition.
        assert!(declares(&p, "__linux"));
        assert!(declares(&p, "__glibc"));
        assert!(declares(&p, "__archspec"));
    }

    #[test]
    fn apply_edit_invalid_virtual_package_for_os_rejected() {
        let mut p = PixiPlatform::from_subdir(Subdir::Linux64);
        let res = p.apply_edit(PlatformEdit {
            insert_or_update_virtual_packages: vec![gvp("__osx", "14")],
            ..Default::default()
        });

        assert!(
            matches!(&res, Err(PixiPlatformError::VirtualPackageSubdirMismatch { vp, subdir }) if vp.as_normalized() == "__osx" && *subdir == Subdir::Linux64),
            "{res:?}"
        );
    }

    #[test]
    fn apply_edit_change_subdir_mismatch_existing_vp_rejected() {
        let mut p = PixiPlatform::new(
            "custom".try_into().unwrap(),
            Subdir::Linux64,
            vec![gvp("__glibc", "2.34")],
        )
        .unwrap();
        let res = p.apply_edit(PlatformEdit {
            set_subdir: Some(Subdir::Win64),
            ..Default::default()
        });

        assert!(
            matches!(&res, Err(PixiPlatformError::VirtualPackageSubdirMismatch { vp, subdir }) if vp.as_normalized() == "__glibc" && *subdir == Subdir::Win64),
            "{res:?}"
        );
    }

    #[test]
    fn apply_edit_change_subdir_mismatch_explicit_default_vp_rejected() {
        let mut p = make_platform("gpu", Subdir::Linux64, vec![gvp("__cuda", "12")]);
        let res = p.apply_edit(PlatformEdit {
            set_subdir: Some(Subdir::Win64),
            insert_or_update_virtual_packages: vec![gvp("__glibc", "2.28")],
            ..Default::default()
        });

        assert!(
            matches!(&res, Err(PixiPlatformError::VirtualPackageSubdirMismatch { vp, subdir }) if vp.as_normalized() == "__glibc" && *subdir == Subdir::Win64),
            "{res:?}"
        );
    }

    fn with_defaults(name: &str, subdir: Subdir, vps: Vec<GenericVirtualPackage>) -> PixiPlatform {
        PixiPlatform::new_with_defaults(
            PixiPlatformName::try_from(name).expect("valid name"),
            subdir,
            vps,
        )
        .expect("platform with name != subdir")
    }

    /// A linux platform declaring `__musl` must not get the default `__glibc`
    /// merged on top: exactly one libc family applies, and rattler models all
    /// three as the same override slot.
    #[test]
    fn declared_musl_suppresses_default_glibc() {
        let p = with_defaults("alpine", Subdir::Linux64, vec![gvp("__musl", "1.2.4")]);
        assert!(declares(&p, "__musl"));
        assert!(!declares(&p, "__glibc"));
    }

    /// Same guard for `__eglibc`.
    #[test]
    fn declared_eglibc_suppresses_default_glibc() {
        let p = with_defaults("embedded", Subdir::Linux64, vec![gvp("__eglibc", "2.30")]);
        assert!(declares(&p, "__eglibc"));
        assert!(!declares(&p, "__glibc"));
    }

    fn glob(pattern: &str) -> PlatformGlob {
        PlatformGlob::try_from(pattern).expect("valid glob")
    }

    #[test]
    fn glob_matches_prefix_suffix_and_infix() {
        // Trailing `*` (literal prefix).
        assert!(glob("cuda-*").matches("cuda-win-64"));
        assert!(glob("cuda-*").matches("cuda-linux-64"));
        assert!(!glob("cuda-*").matches("win-64"));
        // Leading `*` (literal suffix).
        assert!(glob("*-64").matches("linux-64"));
        assert!(glob("*-64").matches("cuda-win-64"));
        assert!(!glob("*-64").matches("linux-aarch64"));
        // `*` between two literals (`foo*bar`).
        assert!(glob("cuda-*-64").matches("cuda-win-64"));
        // The inner `*` may match the empty span.
        assert!(glob("cuda-*-64").matches("cuda--64"));
        // A wrong prefix, a wrong suffix, and a name missing the trailing
        // literal each fail the infix pattern.
        assert!(!glob("cuda-*-64").matches("rocm-win-64"));
        assert!(!glob("cuda-*-64").matches("cuda-win-65"));
        assert!(!glob("cuda-*-64").matches("cuda-64"));
        // Literal surrounded by `*` on both sides.
        assert!(glob("*cuda*").matches("my-cuda-build"));
        assert!(glob("*cuda*").matches("cuda"));
        assert!(!glob("*cuda*").matches("rocm-64"));
    }

    #[test]
    fn glob_star_matches_everything() {
        assert!(glob("*").matches("linux-64"));
        assert!(glob("*").matches("cuda-win-64"));
        assert!(glob("*").matches(""));
    }

    #[test]
    fn glob_handles_tricky_wildcard_placements() {
        // Adjacent stars behave like a single star.
        assert!(glob("cuda**").matches("cuda-12"));
        // Empty span between two stars.
        assert!(glob("a**b").matches("ab"));
        assert!(glob("a**b").matches("axyzb"));
        // Backtracking with repeated literals.
        assert!(glob("*a*a").matches("xaya"));
        assert!(!glob("*a*a").matches("xayb"));
        assert!(glob("*a*a").matches("aa"));
        // Leading and trailing stars around a literal.
        assert!(glob("*mid*").matches("mid"));
        assert!(glob("*mid*").matches("xmidy"));
    }

    #[test]
    fn glob_matching_is_case_sensitive() {
        assert!(!glob("CUDA-*").matches("cuda-win-64"));
        assert!(glob("CUDA-*").matches("CUDA-win-64"));
    }

    #[test]
    fn glob_rejects_invalid_patterns() {
        assert!(matches!(
            PlatformGlob::try_from(""),
            Err(PlatformGlobError::Empty)
        ));
        // A pattern without a wildcard is not a glob.
        assert!(matches!(
            PlatformGlob::try_from("cuda-win-64"),
            Err(PlatformGlobError::NoWildcard)
        ));
        assert!(matches!(
            PlatformGlob::try_from("cuda-*!"),
            Err(PlatformGlobError::InvalidCharacter { character: '!', .. })
        ));
        assert!(matches!(
            PlatformGlob::try_from("cuda *"),
            Err(PlatformGlobError::InvalidCharacter { character: ' ', .. })
        ));
    }

    /// `*` is the only supported metacharacter, so the glob crate's other
    /// wildcards are rejected as invalid characters rather than silently
    /// interpreted.
    #[test]
    fn glob_rejects_other_glob_metacharacters() {
        for (input, expected) in [("cuda-?", '?'), ("cuda-[abc]*", '[')] {
            assert!(
                matches!(
                    PlatformGlob::try_from(input),
                    Err(PlatformGlobError::InvalidCharacter { character, .. }) if character == expected
                ),
                "expected InvalidCharacter({expected:?}) for {input:?}",
            );
        }
    }

    /// Detection of glob keys must recognise every metacharacter the glob crate
    /// treats specially, even the ones `PlatformGlob` rejects, so they are
    /// routed to glob validation instead of exact-platform parsing.
    #[test]
    fn looks_like_glob_spots_every_metacharacter() {
        assert!(PlatformGlob::looks_like_glob("cuda-*"));
        assert!(PlatformGlob::looks_like_glob("cuda-?"));
        assert!(PlatformGlob::looks_like_glob("cuda-[abc]"));
        assert!(!PlatformGlob::looks_like_glob("cuda-win-64"));
    }

    /// Runs of `*` collapse to a single wildcard so the glob crate never sees
    /// its recursive `**` form; matching still behaves like a single `*`.
    #[test]
    fn glob_collapses_consecutive_stars() {
        let collapsed = glob("cuda**-*");
        assert_eq!(collapsed.as_str(), "cuda*-*");
        assert!(collapsed.matches("cuda-12-64"));
    }
}
