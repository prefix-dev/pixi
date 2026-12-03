//! ROS distribution metadata.
//!
//! Maps a ROS distribution name to the ROS version it belongs to. That version
//! selects the conda package names (`ros2-<name>` / `ros-<name>`), the distro
//! mutex package, the `ROS_VERSION` build environment variable, and whether
//! `ros_workspace` is added as a dependency.

/// The ROS 1 distributions.
///
/// ROS 1 reached end-of-life with noetic (EOSL May 2025), so this list is
/// closed and any distribution outside it is ROS 2.
///
/// Upstream `index-v4.yaml` only lists `groovy` onward; the earlier names are
/// included so the list covers every ROS 1 release.
const ROS1_DISTROS: &[&str] = &[
    "boxturtle",
    "cturtle",
    "diamondback",
    "electric",
    "fuerte",
    "groovy",
    "hydro",
    "indigo",
    "jade",
    "kinetic",
    "lunar",
    "melodic",
    "noetic",
];

/// The major ROS version a distribution belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosVersion {
    Ros1,
    Ros2,
}

impl RosVersion {
    /// The version the given distribution belongs to.
    fn for_distro(name: &str) -> Self {
        if ROS1_DISTROS.contains(&name) {
            Self::Ros1
        } else {
            Self::Ros2
        }
    }

    /// The mutex package that pins a build to a single ROS distribution.
    pub fn mutex_package_name(self) -> &'static str {
        match self {
            Self::Ros1 => "ros-distro-mutex",
            Self::Ros2 => "ros2-distro-mutex",
        }
    }

    /// The value of the `ROS_VERSION` environment variable.
    pub fn as_env_value(self) -> &'static str {
        match self {
            Self::Ros1 => "1",
            Self::Ros2 => "2",
        }
    }
}

/// Which of RoboStack's names ROS 2 packages get. ROS 1 packages only have
/// `ros-<distro>-<name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PackageNames {
    /// `ros2-<name>`, RoboStack's current names.
    #[default]
    New,
    /// `ros-<distro>-<name>`, RoboStack's earlier names, which it still
    /// publishes as compatibility packages.
    Legacy,
}

/// A ROS distribution, the ROS version it belongs to, and the names its
/// packages get.
#[derive(Debug, Clone)]
pub struct Distro {
    pub name: String,
    pub version: RosVersion,
    pub names: PackageNames,
}

impl Distro {
    /// The distribution with the given name.
    ///
    /// The name is lowercased and stripped of surrounding whitespace, matching
    /// the normalization conda applies to the package names derived from it.
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into().trim().to_lowercase();
        let version = RosVersion::for_distro(&name);
        Self {
            name,
            version,
            names: PackageNames::default(),
        }
    }

    /// This distribution with its ROS 2 packages named by `names`.
    pub fn with_names(self, names: PackageNames) -> Self {
        Self { names, ..self }
    }

    /// The prefix of the conda names of this distribution's ROS packages, as
    /// RoboStack names them: `ros2` for ROS 2 (the names don't say which
    /// distribution a package belongs to; the mutex does) and `ros-<distro>`
    /// for ROS 1, whose channels (robostack-noetic) only have those names, or
    /// for ROS 2 with [`PackageNames::Legacy`].
    pub fn package_prefix(&self) -> String {
        match (self.version, self.names) {
            (RosVersion::Ros1, _) | (RosVersion::Ros2, PackageNames::Legacy) => {
                format!("ros-{}", self.name)
            }
            (RosVersion::Ros2, PackageNames::New) => "ros2".to_string(),
        }
    }

    /// The conda name of the ROS package `ros_name`, e.g. `ros2-demo-nodes-cpp`.
    pub fn conda_name(&self, ros_name: &str) -> String {
        format!("{}-{}", self.package_prefix(), ros_name.replace('_', "-"))
    }

    /// The name the ROS 2 package `conda_name` has under RoboStack's other
    /// naming: `ros-<distro>-<name>` for `ros2-<name>` and the reverse. `None`
    /// for ROS 1 distributions, which only have one naming, and for names with
    /// neither prefix.
    pub fn twin_name(&self, conda_name: &str) -> Option<String> {
        if self.version != RosVersion::Ros2 {
            return None;
        }
        let legacy_prefix = format!("ros-{}-", self.name);
        if let Some(name) = conda_name.strip_prefix(&legacy_prefix) {
            Some(format!("ros2-{name}"))
        } else {
            conda_name
                .strip_prefix("ros2-")
                .map(|name| format!("{legacy_prefix}{name}"))
        }
    }

    /// The distro mutex pinned to this distribution: RoboStack builds the mutex
    /// of a distribution with the build string `<distribution>_<build number>`.
    pub fn mutex_spec(&self) -> String {
        format!("{} * {}_*", self.version.mutex_package_name(), self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ros1_distro() {
        let distro = Distro::new("noetic");
        assert_eq!(distro.name, "noetic");
        assert_eq!(distro.version, RosVersion::Ros1);
    }

    #[test]
    fn test_ros2_distro() {
        assert_eq!(Distro::new("jazzy").version, RosVersion::Ros2);
        assert_eq!(Distro::new("rolling").version, RosVersion::Ros2);
    }

    #[test]
    fn test_every_ros1_distro_is_recognized() {
        for name in ROS1_DISTROS {
            assert_eq!(Distro::new(*name).version, RosVersion::Ros1, "{name}");
        }
    }

    /// Distributions released after this code was written are ROS 2, so they
    /// need no changes here.
    #[test]
    fn test_distro_postdating_this_code_is_ros2() {
        assert_eq!(Distro::new("lyrical").version, RosVersion::Ros2);
    }

    /// Conda lowercases the package names derived from the distro, so the
    /// classification has to agree with that rather than with what was typed.
    #[test]
    fn test_name_is_normalized() {
        let distro = Distro::new("  Noetic  ");
        assert_eq!(distro.name, "noetic");
        assert_eq!(distro.version, RosVersion::Ros1);

        assert_eq!(Distro::new("JAZZY").name, "jazzy");
    }

    #[test]
    fn test_unknown_distro_is_ros2() {
        assert_eq!(Distro::new("not-a-distro").version, RosVersion::Ros2);
    }

    #[test]
    fn test_mutex_package_name() {
        assert_eq!(RosVersion::Ros1.mutex_package_name(), "ros-distro-mutex");
        assert_eq!(RosVersion::Ros2.mutex_package_name(), "ros2-distro-mutex");
    }

    #[test]
    fn test_conda_names() {
        assert_eq!(
            Distro::new("jazzy").conda_name("demo_nodes_cpp"),
            "ros2-demo-nodes-cpp"
        );
        assert_eq!(
            Distro::new("noetic").conda_name("roscpp"),
            "ros-noetic-roscpp"
        );
        assert_eq!(
            Distro::new("humble")
                .with_names(PackageNames::Legacy)
                .conda_name("demo_nodes_cpp"),
            "ros-humble-demo-nodes-cpp"
        );
        assert_eq!(
            Distro::new("humble").twin_name("ros2-demo-nodes-cpp"),
            Some("ros-humble-demo-nodes-cpp".to_string())
        );
        assert_eq!(
            Distro::new("humble").twin_name("ros-humble-demo-nodes-cpp"),
            Some("ros2-demo-nodes-cpp".to_string())
        );
        assert_eq!(Distro::new("humble").twin_name("ros-jazzy-rclcpp"), None);
        assert_eq!(Distro::new("humble").twin_name("cmake"), None);
        assert_eq!(Distro::new("noetic").twin_name("ros-noetic-roscpp"), None);
        assert_eq!(
            Distro::new("jazzy").mutex_spec(),
            "ros2-distro-mutex * jazzy_*"
        );
        assert_eq!(
            Distro::new("noetic").mutex_spec(),
            "ros-distro-mutex * noetic_*"
        );
    }

    #[test]
    fn test_env_value() {
        assert_eq!(RosVersion::Ros1.as_env_value(), "1");
        assert_eq!(RosVersion::Ros2.as_env_value(), "2");
    }
}
