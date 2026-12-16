"""Integration tests for the pixi-build-ros backend."""

import json
import tempfile
from pathlib import Path

import pytest
from rattler.package_streaming import extract

from ..common import CURRENT_PLATFORM
from .common import ExitCode, copytree_with_local_backend, package_files, verify_cli_command

ROS_WORKSPACE_NAME = "ros-workspace"
ROS_PACKAGE_DIRS = ["navigator", "navigator_py", "distro_less_package", "plain_cmake"]
ROS_IMPLICIT_PACKAGE_DIR = "navigator_implicit"
ROS_PACKAGE_OUTPUT_NAMES = {
    "navigator": "ros2-navigator",
    "navigator_py": "ros2-navigator-py",
    # The `humble` distro is automatically selected from the channels in the pixi.toml
    "distro_less_package": "ros2-distro-less-package",
    "plain_cmake": "ros2-plain-cmake",
}


def _prepare_ros_workspace(build_data: Path, tmp_pixi_workspace: Path) -> Path:
    workspace_src = build_data.joinpath(ROS_WORKSPACE_NAME)
    copytree_with_local_backend(workspace_src, tmp_pixi_workspace, dirs_exist_ok=True)
    return tmp_pixi_workspace


def _ros2_artifact(output_dir: Path) -> Path:
    """The single `ros2-<name>` artifact of a published ROS 2 package.

    The workspace's packages set `package-name-mode = "new"`, so each builds
    one package.
    """
    built_packages = list(output_dir.glob("*.conda"))
    assert len(built_packages) == 1 and built_packages[0].name.startswith("ros2-"), (
        f"expected a single ros2- artifact, got {built_packages}"
    )
    return built_packages[0]


def _publish(pixi: Path, manifest_path: Path, output_dir: Path) -> Path:
    """Publish the package and return its `ros2-<name>` artifact."""
    output_dir.mkdir(parents=True, exist_ok=True)
    verify_cli_command(
        [pixi, "publish", "--target-dir", str(output_dir), "--path", manifest_path],
    )
    return _ros2_artifact(output_dir)


@pytest.mark.slow
@pytest.mark.parametrize("package_dir", ROS_PACKAGE_DIRS, ids=ROS_PACKAGE_DIRS)
def test_ros_packages_build(
    package_dir: str, pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    output_dir = workspace.joinpath("dist")
    output_dir.mkdir(parents=True, exist_ok=True)

    # point to the concrete package manifest
    manifest_path = workspace.joinpath("src", package_dir, "pixi.toml")

    verify_cli_command(
        [pixi, "publish", "--target-dir", str(output_dir), "--path", manifest_path],
    )

    expected_name = ROS_PACKAGE_OUTPUT_NAMES[package_dir]
    built_packages = list(output_dir.glob("*.conda"))
    assert built_packages, f"no package artifacts produced for {expected_name}"
    assert any(expected_name in artifact.name for artifact in built_packages)
    if package_dir == "navigator_py":
        entrypoint = (
            "Library/lib/navigator_py/navigator.exe"
            if CURRENT_PLATFORM == "win-64"
            else "lib/navigator_py/navigator"
        )
        assert entrypoint in package_files(_ros2_artifact(output_dir))
    if package_dir == "plain_cmake":
        executable = (
            "Library/lib/plain_cmake/plain_cmake.exe"
            if CURRENT_PLATFORM == "win-64"
            else "lib/plain_cmake/plain_cmake"
        )
        assert executable in package_files(_ros2_artifact(output_dir))


@pytest.mark.slow
@pytest.mark.parametrize("package_dir", ROS_PACKAGE_DIRS, ids=ROS_PACKAGE_DIRS)
def test_ros_packages_build_point_to_package_xml(
    package_dir: str, pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    output_dir = workspace.joinpath("dist")
    output_dir.mkdir(parents=True, exist_ok=True)

    # point to the concrete package manifest
    manifest_path = workspace.joinpath("src", package_dir, "package.xml")

    verify_cli_command(
        [pixi, "publish", "--target-dir", str(output_dir), "--path", manifest_path],
    )

    expected_name = ROS_PACKAGE_OUTPUT_NAMES[package_dir]
    built_packages = list(output_dir.glob("*.conda"))
    assert built_packages, f"no package artifacts produced for {expected_name}"
    assert any(expected_name in artifact.name for artifact in built_packages)


@pytest.mark.slow
def test_ros_packages_build_point_to_package_xml_in_the_same_dir(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    output_dir = workspace.joinpath("dist")
    output_dir.mkdir(parents=True, exist_ok=True)

    # point to the concrete package manifest
    manifest_path = workspace.joinpath("src", ROS_IMPLICIT_PACKAGE_DIR)

    verify_cli_command(
        [pixi, "publish", "--target-dir", str(output_dir), "--path", "package.xml"],
        cwd=manifest_path,
    )

    # Without a pixi.toml the package uses the default `package-name-mode`,
    # `both`: the same package under both of RoboStack's names.
    built_names = sorted(p.name.split("-0.0.0-")[0] for p in output_dir.glob("*.conda"))
    assert built_names == ["ros-humble-navigator-implicit", "ros2-navigator-implicit"], built_names


@pytest.mark.slow
def test_ros_packages_build_point_to_implicit_package_xml_fails(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    output_dir = workspace.joinpath("dist")
    output_dir.mkdir(parents=True, exist_ok=True)

    # point to the concrete package manifest
    manifest_path = workspace.joinpath("src", ROS_IMPLICIT_PACKAGE_DIR)

    verify_cli_command(
        [pixi, "publish", "--target-dir", str(output_dir), "--path", manifest_path],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains=[
            "is a directory, please provide the path to the manifest file",
            "did you mean package.xml",
        ],
    )


@pytest.mark.slow
def test_ros_cmake_rebuild_omits_removed_file(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    package_dir = workspace.joinpath("src", "navigator")
    manifest_path = package_dir.joinpath("pixi.toml")
    cmakelists = package_dir.joinpath("CMakeLists.txt")
    original_cmakelists = cmakelists.read_text()
    stale_path = "share/navigator/stale.txt"

    # Install an extra file that the rebuild below takes away again.
    package_dir.joinpath("stale.txt").write_text("stale\n")
    cmakelists.write_text(
        original_cmakelists.replace(
            "ament_package()",
            "install(FILES stale.txt DESTINATION share/${PROJECT_NAME})\n\nament_package()",
        )
    )
    first_package = _publish(pixi, manifest_path, workspace.joinpath("dist-first"))
    # Windows installs into `%LIBRARY_PREFIX%`, so only the tail of the path is shared.
    assert any(path.endswith(stale_path) for path in package_files(first_package)), (
        "the file to remove was never packaged"
    )

    # `cmake --install` leaves the file behind in the reused prefix, so the second
    # package should only contain what this build installed.
    cmakelists.write_text(original_cmakelists)
    package_dir.joinpath("stale.txt").unlink()
    second_package = _publish(pixi, manifest_path, workspace.joinpath("dist-second"))
    assert not [path for path in package_files(second_package) if "stale" in path]


@pytest.mark.slow
def test_ros_distros_build_distinct_artifacts(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    """
    `ros2-<name>` doesn't say which distro a package belongs to, so the distro
    has to be part of the hash for its builds to share a channel.
    """
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    manifest_path = workspace.joinpath("src", "distro_less_package", "pixi.toml")

    humble_package = _publish(pixi, manifest_path, workspace.joinpath("dist-humble"))

    workspace_manifest = workspace.joinpath("pixi.toml")
    workspace_manifest.write_text(
        workspace_manifest.read_text().replace(
            '"https://prefix.dev/robostack-humble"', '"https://prefix.dev/robostack-jazzy"'
        )
    )
    jazzy_package = _publish(pixi, manifest_path, workspace.joinpath("dist-jazzy"))

    def build_hash(package: Path) -> str:
        """The hash in the build string `<prefix>h<hash>_<number>`."""
        with tempfile.TemporaryDirectory() as temp_dir:
            extract(package, Path(temp_dir))
            build = json.loads(Path(temp_dir, "info", "index.json").read_text())["build"]
        return build.rsplit("_", 1)[0]

    assert build_hash(humble_package) != build_hash(jazzy_package)


@pytest.mark.slow
def test_ros_python_rebuild_omits_removed_module(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    package_dir = workspace.joinpath("src", "navigator_py")
    manifest_path = package_dir.joinpath("pixi.toml")
    # `find_packages` picks this up without touching setup.py.
    stale_module = package_dir.joinpath("navigator_py", "stale.py")

    stale_module.write_text("STALE = True\n")
    first_package = _publish(pixi, manifest_path, workspace.joinpath("dist-first"))
    assert any(path.endswith("navigator_py/stale.py") for path in package_files(first_package)), (
        "the module to remove was never packaged"
    )

    # `setup.py install` leaves the module behind in the reused prefix, so the second
    # package should only contain what this build installed.
    stale_module.unlink()
    second_package = _publish(pixi, manifest_path, workspace.joinpath("dist-second"))
    assert not [path for path in package_files(second_package) if "stale" in path]


@pytest.mark.slow
@pytest.mark.skipif(
    CURRENT_PLATFORM != "linux-64", reason="cross-compiles from linux-64 to linux-aarch64"
)
def test_ros_python_package_cross_compiles(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    # No `python` build variant: the build environment's ros_environment makes
    # cross-python pick the distribution's Python.
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    manifest_path = workspace.joinpath("src", "navigator_py", "pixi.toml")
    output_dir = workspace.joinpath("dist")

    verify_cli_command(
        [
            pixi,
            "publish",
            "--target-platform",
            "linux-aarch64",
            "--target-dir",
            str(output_dir),
            "--path",
            manifest_path,
        ],
    )

    package = _ros2_artifact(output_dir)
    with tempfile.TemporaryDirectory() as temp_dir:
        extract(package, Path(temp_dir))
        index = json.loads(Path(temp_dir, "info", "index.json").read_text())
    assert index["subdir"] == "linux-aarch64"
    assert any(path.endswith("navigator_py/__init__.py") for path in package_files(package))


@pytest.mark.slow
@pytest.mark.skipif(
    CURRENT_PLATFORM != "linux-64", reason="cross-compiles from linux-64 to linux-aarch64"
)
def test_ros_message_package_cross_compiles(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    """The Python bindings of messages need the target's NumPy headers."""
    copytree_with_local_backend(
        build_data.joinpath("ros-message-package"), tmp_pixi_workspace, dirs_exist_ok=True
    )
    output_dir = tmp_pixi_workspace.joinpath("dist")

    verify_cli_command(
        [
            pixi,
            "publish",
            "--target-platform",
            "linux-aarch64",
            "--target-dir",
            str(output_dir),
            "--path",
            tmp_pixi_workspace.joinpath("pixi.toml"),
        ],
    )

    package = _ros2_artifact(output_dir)
    with tempfile.TemporaryDirectory() as temp_dir:
        extract(package, Path(temp_dir))
        index = json.loads(Path(temp_dir, "info", "index.json").read_text())
    assert index["subdir"] == "linux-aarch64"
    assert any(
        "/site-packages/array_msgs/array_msgs_s__rosidl_typesupport_c" in path
        for path in package_files(package)
    )


@pytest.mark.slow
@pytest.mark.skipif(
    CURRENT_PLATFORM.startswith("win"), reason="the Windows script installs with setup.py"
)
@pytest.mark.parametrize(
    ("verbosity_args", "pip_verbose_shown"),
    [([], False), (["-vvv"], True)],
    ids=["default", "verbose"],
)
def test_ros_pip_verbosity_follows_pixi(
    pixi: Path,
    build_data: Path,
    tmp_pixi_workspace: Path,
    verbosity_args: list[str],
    pip_verbose_shown: bool,
) -> None:
    """
    pip's verbose output only shows up when pixi's own verbosity asks for it.
    """
    workspace = _prepare_ros_workspace(build_data, tmp_pixi_workspace)
    package_dir = workspace.joinpath("src", "navigator_py")
    # Without `install_scripts` in setup.cfg the package installs with pip.
    package_dir.joinpath("setup.cfg").unlink()

    # pip prints its own version and location only in verbose mode.
    pip_verbose_line = "Using pip "
    verify_cli_command(
        [
            pixi,
            "publish",
            *verbosity_args,
            "--target-dir",
            workspace.joinpath("dist"),
            "--path",
            package_dir.joinpath("pixi.toml"),
        ],
        stderr_contains=pip_verbose_line if pip_verbose_shown else None,
        stderr_excludes=None if pip_verbose_shown else pip_verbose_line,
        strip_ansi=True,
    )
