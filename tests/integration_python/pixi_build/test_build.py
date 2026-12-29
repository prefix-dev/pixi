import json
from pathlib import Path

import pytest
import tomli
import tomli_w

from .common import (
    CURRENT_PLATFORM,
    ExitCode,
    Workspace,
    copy_manifest,
    copytree_with_local_backend,
    verify_cli_command,
)

BUILD_RUNNING_STRING = "Running build for recipe:"


@pytest.mark.slow
def test_build_conda_package(
    pixi: Path,
    simple_workspace: Workspace,
) -> None:
    simple_workspace.write_files()
    verify_cli_command(
        [
            pixi,
            "publish",
            "--target-dir",
            str(simple_workspace.workspace_dir),
            "--path",
            simple_workspace.package_dir,
        ],
    )

    # Ensure that we don't create directories we don't need
    assert not simple_workspace.workspace_dir.joinpath("noarch").exists()
    assert not simple_workspace.workspace_dir.joinpath(CURRENT_PLATFORM).exists()

    # Ensure that exactly one conda package has been built
    built_packages = list(simple_workspace.workspace_dir.glob("*.conda"))
    assert len(built_packages) == 1


@pytest.mark.slow
@pytest.mark.skipif(
    CURRENT_PLATFORM not in {"linux-64", "win-64"},
    reason="virtual_packages channel ships the cuda package only for linux-64 and win-64",
)
def test_build_honors_cuda_override(
    pixi: Path,
    simple_workspace: Workspace,
    test_data: Path,
) -> None:
    """`CONDA_OVERRIDE_CUDA` must reach the host solve, so a machine without a
    GPU can build a package whose host requirements need `__cuda`."""
    channel = test_data.joinpath("channels", "channels", "virtual_packages").as_uri()
    simple_workspace.workspace_manifest["workspace"]["channels"].insert(0, channel)
    simple_workspace.recipe["requirements"] = {"host": ["cuda"]}
    simple_workspace.write_files()

    command = [
        pixi,
        "publish",
        "--target-dir",
        str(simple_workspace.workspace_dir),
        "--path",
        simple_workspace.package_dir,
    ]

    # An empty override disables `__cuda`, so this fails on a GPU machine too.
    verify_cli_command(
        command,
        expected_exit_code=ExitCode.FAILURE,
        env={"CONDA_OVERRIDE_CUDA": ""},
        stderr_contains="__cuda",
    )
    verify_cli_command(command, env={"CONDA_OVERRIDE_CUDA": "12.0"})


@pytest.mark.slow
def test_publish_honors_exclude_newer(
    pixi: Path,
    simple_workspace: Workspace,
    dummy_channel_1: str,
) -> None:
    """`pixi publish` builds with the `exclude-newer` of the workspace, like
    the build of a source dependency does."""
    simple_workspace.recipe["requirements"] = {"host": ["dummy-b"]}
    command = [
        pixi,
        "publish",
        "--target-dir",
        str(simple_workspace.workspace_dir),
        "--path",
        simple_workspace.package_dir,
    ]

    # Every package in dummy_channel_1 was uploaded in 2025. The cutoff is set
    # on that channel only, so it doesn't affect the build backend.
    channels = simple_workspace.workspace_manifest["workspace"]["channels"]
    channels.insert(0, {"channel": dummy_channel_1, "exclude-newer": "2020-01-01"})
    simple_workspace.write_files()
    verify_cli_command(
        command,
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="uploaded after the cutoff date",
    )

    channels[0] = dummy_channel_1
    simple_workspace.write_files()
    verify_cli_command(command)


@pytest.mark.slow
def test_publish_resolves_staging_output_from_workspace_channels(
    pixi: Path,
    simple_workspace: Workspace,
    dummy_channel_1: str,
) -> None:
    """The build environment of a `staging` output is solved by the backend
    rather than by pixi, so it must get the workspace channels too."""
    name = simple_workspace.recipe["package"]["name"]
    simple_workspace.recipe = {
        "recipe": {"name": name, "version": "1.0.0"},
        "outputs": [
            {
                "staging": {"name": f"{name}-staging"},
                "requirements": {"build": ["dummy-b"]},
            },
            {"package": {"name": name}, "inherit": f"{name}-staging"},
        ],
    }
    simple_workspace.package_manifest["package"]["build"]["config"] = {"experimental": True}
    simple_workspace.workspace_manifest["workspace"]["channels"].insert(0, dummy_channel_1)
    simple_workspace.write_files()

    verify_cli_command(
        [
            pixi,
            "publish",
            "--target-dir",
            str(simple_workspace.workspace_dir),
            "--path",
            simple_workspace.package_dir,
        ],
    )

    assert len(list(simple_workspace.workspace_dir.glob("*.conda"))) == 1


@pytest.mark.slow
def test_no_change_should_be_fully_cached(pixi: Path, simple_workspace: Workspace) -> None:
    simple_workspace.write_files()
    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            simple_workspace.workspace_dir,
        ],
        stderr_contains=BUILD_RUNNING_STRING,
    )

    conda_build_params = simple_workspace.find_debug_file("conda_build_v1_params.json")

    assert conda_build_params is not None

    # Remove the files to get a clean state
    conda_build_params.unlink()

    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            simple_workspace.workspace_dir,
        ],
        stderr_excludes=BUILD_RUNNING_STRING,
    )

    # Everything should be cached, so no build call,
    assert simple_workspace.find_debug_file("conda_build_v1_params.json") is None


def conda_artifact_mtimes(workspace: Workspace) -> dict[Path, int]:
    """The mtimes of every `.conda` pixi built for this workspace, keyed by path."""
    return {
        path: path.stat().st_mtime_ns
        for path in sorted(workspace.workspace_dir.joinpath(".pixi").rglob("*.conda"))
    }


def install(pixi: Path, workspace: Workspace, expect_build: bool) -> None:
    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            workspace.workspace_dir,
        ],
        stderr_contains=BUILD_RUNNING_STRING if expect_build else None,
        stderr_excludes=None if expect_build else BUILD_RUNNING_STRING,
    )


@pytest.mark.slow
def test_touching_recipe_does_not_trigger_rebuild(pixi: Path, simple_workspace: Workspace) -> None:
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)
    artifacts = conda_artifact_mtimes(simple_workspace)
    assert artifacts, "the first install must have built a package"

    simple_workspace.recipe_path.touch()

    install(pixi, simple_workspace, expect_build=False)

    # The cached artifacts are served as they are, not written again.
    assert conda_artifact_mtimes(simple_workspace) == artifacts


@pytest.mark.slow
def test_same_size_recipe_edit_triggers_rebuild(pixi: Path, simple_workspace: Workspace) -> None:
    """The counterpart to touching the recipe. Both a touch and this edit
    change only the mtime and leave the size alone, so the hash is the only
    thing that separates them. A wrong hash wiring here would silently serve
    the previous artifact."""
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)

    original = simple_workspace.recipe_path.read_text()
    assert "version: 1.0.0" in original
    edited = original.replace("version: 1.0.0", "version: 1.0.1")
    assert len(edited) == len(original), "the edit must not change the file size"
    simple_workspace.recipe_path.write_text(edited)

    install(pixi, simple_workspace, expect_build=True)


def prefix_changes_record(workspace: Workspace) -> Path:
    """The record of what the last build of the workspace's only package
    wrote into its build and host prefixes."""
    (record,) = workspace.workspace_dir.joinpath(".pixi", "bld").glob("*/*/prefix-changes.json")
    return record


def assert_build_only_added_files(workspace: Workspace) -> None:
    """The last build left the installed files of its prefixes alone, so
    the next build removes the files it added instead of recreating the
    prefixes. A build that changes an installed file makes every build
    recreate them, which does not fail any build but makes each one slower."""
    record = json.loads(prefix_changes_record(workspace).read_text())
    assert record["state"] == "added", record


@pytest.mark.slow
@pytest.mark.skipif(CURRENT_PLATFORM.startswith("win"), reason="the build script is a bash script")
def test_rebuild_does_not_see_files_of_previous_build(
    pixi: Path, simple_workspace: Workspace
) -> None:
    """The build directory, and with it the host prefix, is reused when a
    package is rebuilt. The host prefix must still hold only the host
    dependencies, not the files the previous build installed into it: these
    would shadow the files of the new build and end up in its package."""
    name = simple_workspace.recipe["package"]["name"]
    share = f"$PREFIX/share/{name}"

    def build_script(file_name: str) -> list[str]:
        return [
            f'if [ -e "{share}" ]; then echo "stale files in the host prefix"; exit 1; fi',
            f'mkdir -p "{share}"',
            f'echo built > "{share}/{file_name}"',
        ]

    simple_workspace.recipe["build"] = {"script": build_script("first.txt")}
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)
    assert_build_only_added_files(simple_workspace)

    simple_workspace.recipe["build"] = {"script": build_script("second.txt")}
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)
    assert_build_only_added_files(simple_workspace)

    installed = simple_workspace.workspace_dir.joinpath(".pixi", "envs", "default", "share", name)
    assert sorted(path.name for path in installed.iterdir()) == ["second.txt"]


@pytest.mark.slow
@pytest.mark.skipif(CURRENT_PLATFORM.startswith("win"), reason="the build script is a bash script")
def test_rebuild_removes_read_only_directories_of_previous_build(
    pixi: Path, simple_workspace: Workspace
) -> None:
    """A build can leave a directory in the host prefix that its files
    cannot be removed from. The next build still starts without them."""
    name = simple_workspace.recipe["package"]["name"]
    share = f"$PREFIX/share/{name}"

    def build_script(file_name: str) -> list[str]:
        return [
            f'if [ -e "{share}" ]; then echo "stale files in the host prefix"; exit 1; fi',
            f'mkdir -p "{share}"',
            f'echo built > "{share}/{file_name}"',
            f'chmod a-w "{share}"',
        ]

    simple_workspace.recipe["build"] = {"script": build_script("first.txt")}
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)
    assert_build_only_added_files(simple_workspace)

    simple_workspace.recipe["build"] = {"script": build_script("second.txt")}
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)
    assert_build_only_added_files(simple_workspace)

    installed = simple_workspace.workspace_dir.joinpath(".pixi", "envs", "default", "share", name)
    assert sorted(path.name for path in installed.iterdir()) == ["second.txt"]


@pytest.mark.slow
@pytest.mark.skipif(CURRENT_PLATFORM.startswith("win"), reason="the build script is a bash script")
def test_rebuild_resets_host_prefix_of_untracked_build_directory(
    pixi: Path, simple_workspace: Workspace
) -> None:
    """A build directory last used by a pixi version that did not record
    what its builds wrote into the prefixes may hold stale files in its host
    prefix. Its prefixes are recreated, with their packages installed again,
    before the next build."""
    name = simple_workspace.recipe["package"]["name"]
    stray = f"$PREFIX/share/{name}/stray.txt"
    installed = "$PREFIX/ssl/cacert.pem"

    def build_script(file_name: str) -> list[str]:
        return [
            f'if [ -e "{stray}" ]; then echo "stale files in the host prefix"; exit 1; fi',
            f'if [ ! -e "{installed}" ]; then echo "host dependency not installed"; exit 1; fi',
            f'mkdir -p "$PREFIX/share/{name}"',
            f'echo built > "$PREFIX/share/{name}/{file_name}"',
        ]

    simple_workspace.recipe["requirements"] = {"host": ["ca-certificates"]}
    simple_workspace.recipe["build"] = {"script": build_script("first.txt")}
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)
    # With a host dependency installed, which the build must leave alone.
    assert_build_only_added_files(simple_workspace)

    # Turn the build directory into one of an older pixi: no record of what
    # the build did, and a file of an earlier build in the host prefix.
    record = prefix_changes_record(simple_workspace)
    work_dir = record.parent
    record.unlink()
    (host_prefix,) = (
        path
        for path in work_dir.iterdir()
        if path.name.startswith("host") and path.joinpath("conda-meta").is_dir()
    )
    host_prefix.joinpath("share", name).mkdir(parents=True, exist_ok=True)
    host_prefix.joinpath("share", name, "stray.txt").write_text("stale")

    simple_workspace.recipe["build"] = {"script": build_script("second.txt")}
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)

    share = simple_workspace.workspace_dir.joinpath(".pixi", "envs", "default", "share", name)
    assert sorted(path.name for path in share.iterdir()) == ["second.txt"]


@pytest.mark.slow
@pytest.mark.skipif(CURRENT_PLATFORM.startswith("win"), reason="the build script is a bash script")
def test_rebuild_recreates_prefixes_after_build_removed_installed_file(
    pixi: Path, simple_workspace: Workspace
) -> None:
    """A build that removes a file of a host dependency cannot be undone by
    removing what it added: the prefixes are installed again before the next
    build, with a warning naming the file."""
    name = simple_workspace.recipe["package"]["name"]
    installed = "$PREFIX/ssl/cacert.pem"

    def build_script(file_name: str) -> list[str]:
        return [
            f'if [ ! -e "{installed}" ]; then echo "host dependency not installed"; exit 1; fi',
            f'rm "{installed}"',
            f'mkdir -p "$PREFIX/share/{name}"',
            f'echo built > "$PREFIX/share/{name}/{file_name}"',
        ]

    simple_workspace.recipe["requirements"] = {"host": ["ca-certificates"]}
    simple_workspace.recipe["build"] = {"script": build_script("first.txt")}
    simple_workspace.write_files()
    install(pixi, simple_workspace, expect_build=True)
    record = json.loads(prefix_changes_record(simple_workspace).read_text())
    assert record["state"] == "changed", record
    assert Path(record["path"]) == Path("ssl", "cacert.pem"), record

    simple_workspace.recipe["build"] = {"script": build_script("second.txt")}
    simple_workspace.write_files()
    verify_cli_command(
        [pixi, "install", "-v", "--manifest-path", simple_workspace.workspace_dir],
        stderr_contains=[
            BUILD_RUNNING_STRING,
            "changed or removed 'ssl/cacert.pem', which was installed in the host prefix",
        ],
    )

    share = simple_workspace.workspace_dir.joinpath(".pixi", "envs", "default", "share", name)
    assert sorted(path.name for path in share.iterdir()) == ["second.txt"]


@pytest.mark.slow
def test_project_model_change_trigger_rebuild(pixi: Path, simple_workspace: Workspace) -> None:
    simple_workspace.write_files()
    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            simple_workspace.workspace_dir,
        ],
        stderr_contains=BUILD_RUNNING_STRING,
    )

    conda_build_params = simple_workspace.find_debug_file("conda_build_v1_params.json")
    assert conda_build_params is not None

    # Remove the conda build params to get a clean state
    conda_build_params.unlink()

    # modify extra-input-globs
    simple_workspace.package_manifest["package"]["build"].setdefault(
        "configuration", {}
    ).setdefault("extra-input-globs", ["*.md"])
    simple_workspace.write_files()
    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            simple_workspace.workspace_dir,
        ],
        stderr_contains=BUILD_RUNNING_STRING,
    )

    # modifying the project model should trigger a rebuild and therefore create a file
    assert simple_workspace.find_debug_file("conda_build_v1_params.json") is not None


@pytest.mark.slow
def test_editable_pyproject(pixi: Path, build_data: Path, tmp_pixi_workspace: Path) -> None:
    """
    This one tries to run the Python based rich example project,
    installed as a normal package by overriding with an environment variable.
    """
    project = "editable-pyproject"
    test_data = build_data.joinpath(project)

    target_dir = tmp_pixi_workspace.joinpath(project)
    copytree_with_local_backend(test_data, target_dir)
    manifest_path = target_dir.joinpath("pyproject.toml")

    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            manifest_path,
        ],
    )

    # Verify that package is installed as editable
    verify_cli_command(
        [
            pixi,
            "run",
            "-v",
            "--manifest-path",
            manifest_path,
            "check-editable",
        ],
        stdout_contains="The package is installed as editable.",
    )


@pytest.mark.slow
@pytest.mark.parametrize(
    ("verbosity_args", "installer_debug_shown"),
    [([], False), (["-vvv"], True)],
    ids=["default", "verbose"],
)
def test_python_installer_verbosity_follows_pixi(
    pixi: Path,
    build_data: Path,
    tmp_pixi_workspace: Path,
    verbosity_args: list[str],
    installer_debug_shown: bool,
) -> None:
    """
    The installer's debug output only shows up when pixi's own verbosity asks for it.
    """
    project = "editable-pyproject"
    target_dir = tmp_pixi_workspace.joinpath(project)
    copytree_with_local_backend(build_data.joinpath(project), target_dir)

    uv_debug_line = "DEBUG uv "
    verify_cli_command(
        [pixi, "install", *verbosity_args, "--manifest-path", target_dir / "pyproject.toml"],
        stderr_contains=[BUILD_RUNNING_STRING, uv_debug_line]
        if installer_debug_shown
        else BUILD_RUNNING_STRING,
        stderr_excludes=None if installer_debug_shown else uv_debug_line,
        strip_ansi=True,
    )


@pytest.mark.slow
@pytest.mark.xdist_group("serial")
def test_non_editable_pyproject(pixi: Path, build_data: Path, tmp_pixi_workspace: Path) -> None:
    """
    This one tries to run the Python based rich example project,
    installed as a normal package by overriding with an environment variable.
    """
    project = "editable-pyproject"
    test_data = build_data.joinpath(project)

    target_dir = tmp_pixi_workspace.joinpath(project)
    copytree_with_local_backend(test_data, target_dir)
    manifest_path = target_dir.joinpath("pyproject.toml")

    env = {
        "BUILD_EDITABLE_PYTHON": "false",
    }

    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            manifest_path,
        ],
        env=env,
    )

    # Verify that package is installed as editable
    verify_cli_command(
        [
            pixi,
            "run",
            "-v",
            "--manifest-path",
            manifest_path,
            "check-editable",
        ],
        ExitCode.FAILURE,
        env=env,
        stdout_contains="The package is not installed as editable.",
    )


@pytest.mark.slow
def test_build_using_rattler_build_backend(
    pixi: Path,
    tmp_pixi_workspace: Path,
    build_data: Path,
) -> None:
    test_data = build_data.joinpath("rattler-build-backend")
    copytree_with_local_backend(
        test_data / "array-api-extra", tmp_pixi_workspace, dirs_exist_ok=True
    )

    manifest_path = tmp_pixi_workspace / "pixi.toml"

    # Running pixi publish should build the recipe.yaml and copy the package
    verify_cli_command(
        [pixi, "publish", "-v", "--target-dir", str(tmp_pixi_workspace), "--path", manifest_path],
    )

    # really make sure that conda package was built
    package_to_be_built = next(tmp_pixi_workspace.glob("*.conda"))

    assert "array-api-extra" in package_to_be_built.name
    assert package_to_be_built.exists()

    # check that immediately repeating the build also works (prefix-dev/pixi-build-backends#287)
    verify_cli_command(
        [pixi, "publish", "-v", "--target-dir", str(tmp_pixi_workspace), "--path", manifest_path],
    )


@pytest.mark.slow
@pytest.mark.parametrize(
    ("backend", "non_incremental_evidence"),
    [("pixi-build-rust", "Compiling simple-app"), ("pixi-build-cmake", "Configuring done")],
)
def test_incremental_builds(
    pixi: Path,
    tmp_pixi_workspace: Path,
    build_data: Path,
    backend: str,
    non_incremental_evidence: str,
) -> None:
    test_workspace = build_data / "minimal-backend-workspaces" / backend
    copytree_with_local_backend(test_workspace, tmp_pixi_workspace, dirs_exist_ok=True)
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    verify_cli_command(
        [pixi, "publish", "-v", "--target-dir", str(tmp_pixi_workspace), "--path", manifest_path],
        stderr_contains=non_incremental_evidence,
        strip_ansi=True,
    )

    # immediately repeating the build should give evidence of incremental compilation
    verify_cli_command(
        [pixi, "publish", "-v", "--target-dir", str(tmp_pixi_workspace), "--path", manifest_path],
        stderr_excludes=non_incremental_evidence,
        strip_ansi=True,
    )


@pytest.mark.slow
@pytest.mark.parametrize("verbose", [False, True], ids=["default", "verbose"])
@pytest.mark.parametrize(
    ("backend", "tool_verbose_evidence"),
    [
        # cargo prints the rustc command lines it runs only in verbose mode.
        ("pixi-build-rust", "Running `"),
        # ninja prints the compiler command lines only in verbose mode.
        # spellchecker:off
        (
            "pixi-build-cmake",
            "/FoCMakeFiles" if CURRENT_PLATFORM.startswith("win") else "-o CMakeFiles/",
        ),
        # spellchecker:on
    ],
)
def test_build_tool_verbosity_follows_pixi(
    pixi: Path,
    tmp_pixi_workspace: Path,
    build_data: Path,
    backend: str,
    tool_verbose_evidence: str,
    verbose: bool,
) -> None:
    """
    The build tool's verbose output only shows up when pixi's own verbosity asks for it.
    """
    test_workspace = build_data / "minimal-backend-workspaces" / backend
    copytree_with_local_backend(test_workspace, tmp_pixi_workspace, dirs_exist_ok=True)
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    verify_cli_command(
        [
            pixi,
            "publish",
            *(["-vvv"] if verbose else []),
            "--target-dir",
            str(tmp_pixi_workspace),
            "--path",
            manifest_path,
        ],
        stderr_contains=tool_verbose_evidence if verbose else None,
        stderr_excludes=None if verbose else tool_verbose_evidence,
        strip_ansi=True,
    )


@pytest.mark.slow
def test_error_manifest_deps(pixi: Path, build_data: Path, tmp_pixi_workspace: Path) -> None:
    test_data = build_data.joinpath("rattler-build-backend")
    # copy the whole smokey project to the tmp_pixi_workspace
    copytree_with_local_backend(test_data / "smokey", tmp_pixi_workspace / "smokey")
    manifest_path = tmp_pixi_workspace / "smokey" / "pixi.toml"

    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            manifest_path,
        ],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="Please specify all binary dependencies in the recipe",
    )


@pytest.mark.slow
def test_error_manifest_deps_no_default(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    test_data = build_data.joinpath("rattler-build-backend")
    # copy the whole smokey2 project to the tmp_pixi_workspace
    copytree_with_local_backend(test_data / "smokey2", tmp_pixi_workspace / "smokey2")
    manifest_path = tmp_pixi_workspace / "smokey2" / "pixi.toml"

    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            manifest_path,
        ],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="Please specify all binary dependencies in the recipe",
    )


@pytest.mark.slow
def test_rattler_build_source_dependency(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    test_data = build_data.joinpath("rattler-build-backend")
    # copy the whole smokey2 project to the tmp_pixi_workspace
    copytree_with_local_backend(
        test_data / "source-dependency", tmp_pixi_workspace / "source-dependency"
    )
    manifest_path = tmp_pixi_workspace / "source-dependency" / "b" / "pixi.toml"

    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            manifest_path,
        ],
        expected_exit_code=ExitCode.SUCCESS,
        stderr_contains="hello from package a!",
    )


@pytest.mark.slow
def test_rattler_build_point_to_recipe(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    test_data = build_data.joinpath("rattler-build-backend")
    # copy the whole smokey2 project to the tmp_pixi_workspace
    copytree_with_local_backend(
        test_data / "source-dependency", tmp_pixi_workspace / "source-dependency"
    )
    manifest_path = tmp_pixi_workspace / "source-dependency" / "c" / "recipe.yaml"

    output_dir = tmp_pixi_workspace.joinpath("dist")
    output_dir.mkdir(parents=True, exist_ok=True)

    verify_cli_command(
        [pixi, "publish", "-v", "--target-dir", str(output_dir), "--path", manifest_path],
        expected_exit_code=ExitCode.SUCCESS,
    )

    built_packages = list(output_dir.glob("*.conda"))
    assert built_packages, "no package artifacts produced"


@pytest.mark.slow
def test_rattler_build_autodiscovery(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    test_data = build_data.joinpath("rattler-build-backend")
    # copy the whole smokey2 project to the tmp_pixi_workspace
    copytree_with_local_backend(
        test_data / "source-dependency", tmp_pixi_workspace / "source-dependency"
    )
    # don-t point to recipe.yaml, but to the directory containing it
    manifest_path = tmp_pixi_workspace / "source-dependency" / "c"

    output_dir = tmp_pixi_workspace.joinpath("dist")
    output_dir.mkdir(parents=True, exist_ok=True)

    verify_cli_command(
        [pixi, "publish", "-v", "--target-dir", str(output_dir), "--path", manifest_path],
        expected_exit_code=ExitCode.SUCCESS,
    )

    built_packages = list(output_dir.glob("*.conda"))
    assert built_packages, "no package artifacts produced"


def test_suggest_what_manifest_file_should_be(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    test_data = build_data.joinpath("rattler-build-backend")
    # copy the whole smokey2 project to the tmp_pixi_workspace
    copytree_with_local_backend(
        test_data / "source-dependency", tmp_pixi_workspace / "source-dependency"
    )
    # don-t point to recipe.yaml, but to the directory containing it
    manifest_path = tmp_pixi_workspace / "source-dependency" / "empty-dir"

    manifest_path.mkdir(parents=True, exist_ok=True)

    verify_cli_command(
        [pixi, "publish", "-v", "--path", manifest_path],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="Ensure that the source directory contains a valid manifest file: package.xml, recipe.yaml, recipe.yml, pixi.toml, pyproject.toml, mojoproject.toml",
    )


@pytest.mark.slow
def test_recursive_source_run_dependencies(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    """
    Test whether recursive source dependencies work properly if
    they are specified in the `run-dependencies` section
    """
    project = "recursive_source_run_dep"
    test_data = build_data.joinpath(project)

    copytree_with_local_backend(test_data, tmp_pixi_workspace, dirs_exist_ok=True)
    manifest_path = tmp_pixi_workspace.joinpath("pixi.toml")

    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            manifest_path,
        ],
    )

    # Package B is a dependency of Package A
    # Check that it is properly installed
    verify_cli_command(
        [
            pixi,
            "run",
            "-v",
            "--manifest-path",
            manifest_path,
            "package-b",
        ],
        stdout_contains="hello from package-b",
    )


@pytest.mark.slow
def test_conditional_run_exports(pixi: Path, build_data: Path, tmp_pixi_workspace: Path) -> None:
    """A conditional `[package.run-exports.*."if(...)"]` bucket propagates.

    `package_b` noarch-exports itself behind an `if(unix or win)` condition
    that rattler-build evaluates while rendering the recipe, and declares a
    nonexistent package behind an `if(unix and win)` condition that never
    holds. `package_a` only host-depends on `package_b`, so finding it in the
    run environment proves the true branch applied; the solve succeeding at
    all proves the false branch did not.
    """
    project = "run_export_conditional"
    test_data = build_data.joinpath(project)

    copytree_with_local_backend(test_data, tmp_pixi_workspace, dirs_exist_ok=True)
    manifest_path = tmp_pixi_workspace.joinpath("pixi.toml")

    verify_cli_command(
        [
            pixi,
            "install",
            "--manifest-path",
            manifest_path,
        ],
    )

    verify_cli_command(
        [
            pixi,
            "run",
            "--manifest-path",
            manifest_path,
            "package-b",
        ],
        stdout_contains="hello from package-b",
    )


@pytest.mark.slow
def test_recursive_source_build_dependencies(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path
) -> None:
    """
    Test whether recursive source dependencies work properly if
    they are specified in the `host-dependencies` section
    """
    project = "recursive_source_build_dep"
    test_data = build_data.joinpath(project)

    copytree_with_local_backend(test_data, tmp_pixi_workspace, dirs_exist_ok=True)
    manifest_path = tmp_pixi_workspace.joinpath("pixi.toml")

    verify_cli_command(
        [
            pixi,
            "lock",
            "--manifest-path",
            manifest_path,
        ],
    )

    # Package B is a dependency of Package A
    # Check that Package A works properly and that the output is valid
    verify_cli_command(
        [
            pixi,
            "run",
            "--frozen",
            "--manifest-path",
            manifest_path,
            "start",
        ],
        stdout_contains=["Package A application starting", "5 + 3 = 8"],
    )


@pytest.mark.slow
def test_source_path(pixi: Path, build_data: Path, tmp_pixi_workspace: Path) -> None:
    """
    Test path in `[package.build.source]`
    """
    test_data = build_data.joinpath("minimal-backend-workspaces", "pixi-build-cmake")

    copytree_with_local_backend(
        test_data, tmp_pixi_workspace, dirs_exist_ok=True, copy_function=copy_manifest
    )

    manifest_path = tmp_pixi_workspace.joinpath("pixi.toml")
    manifest = tomli.loads(manifest_path.read_text())
    manifest.setdefault("package", {}).setdefault("build", {})["source"] = {"path": "."}
    manifest_path.write_text(tomli_w.dumps(manifest))

    verify_cli_command(
        [pixi, "publish", "--target-dir", str(tmp_pixi_workspace), "--path", tmp_pixi_workspace],
    )

    # Ensure that exactly one conda package has been built
    built_packages = list(tmp_pixi_workspace.glob("*.conda"))
    assert len(built_packages) == 1


@pytest.mark.slow
def test_extra_args(pixi: Path, build_data: Path, tmp_pixi_workspace: Path) -> None:
    """
    Check that `package.build.config.extra-args` are picked up,
    and can be used to alter the build directory for meson-python.
    """
    project = "python-builddir"
    test_data = build_data.joinpath(project)

    target_dir = tmp_pixi_workspace.joinpath(project)
    copytree_with_local_backend(test_data, target_dir)
    manifest_path = target_dir.joinpath("pixi.toml")

    verify_cli_command(
        [
            pixi,
            "install",
            "-v",
            "--manifest-path",
            manifest_path,
        ],
    )
    assert target_dir.joinpath("src", "mybuilddir", "build.ninja").is_file()


@pytest.mark.slow
def test_target_specific_dependency(
    pixi: Path, build_data: Path, tmp_pixi_workspace: Path, target_specific_channel_1: str
) -> None:
    """
    Check that target-specific dependencies are not solved for on other targets.
    """
    project = "target-specific"
    test_data = build_data.joinpath(project)

    target_dir = tmp_pixi_workspace.joinpath(project)
    copytree_with_local_backend(test_data, target_dir)
    manifest_path = target_dir.joinpath("pixi.toml")

    manifest = tomli.loads(manifest_path.read_text())
    manifest["workspace"]["channels"] += [target_specific_channel_1]
    manifest_path.write_text(tomli_w.dumps(manifest))

    verify_cli_command(
        [pixi, "publish", "--target-dir", str(tmp_pixi_workspace), "--path", manifest_path],
    )


@pytest.mark.slow
@pytest.mark.parametrize(
    ("workspace_dirname", "package_name"),
    [
        ("build-variant-manifest-rattler-build", "variant-manifest"),
        ("build-variant-manifest-python", "variant-manifest-python"),
    ],
)
def test_workspace_variants_separate_work_directories(
    pixi: Path,
    tmp_pixi_workspace: Path,
    build_data: Path,
    multiple_versions_channel_1: str,
    workspace_dirname: str,
    package_name: str,
) -> None:
    """Test that building with multiple variants creates separate work directories.

    This test verifies the fix for issue #4878 where build artifacts from different
    variants would accumulate in the same work directory, causing package sizes to
    grow progressively.

    The fix ensures that each variant combination gets its own work directory by
    including variants in the work directory key hash.
    """
    test_workspace = build_data.joinpath(workspace_dirname)
    copytree_with_local_backend(test_workspace, tmp_pixi_workspace, dirs_exist_ok=True)

    manifest_path = tmp_pixi_workspace.joinpath("pixi.toml")
    manifest = tomli.loads(manifest_path.read_text())
    manifest["workspace"]["channels"].append(multiple_versions_channel_1)
    manifest_path.write_text(tomli_w.dumps(manifest))

    # Build all variants and copy them into the dist directory (no channel indexing).
    verify_cli_command(
        [
            pixi,
            "publish",
            "--path",
            manifest_path,
            "--target-dir",
            str(tmp_pixi_workspace.joinpath("dist")),
        ],
    )

    # Check that the package's bld root exists.
    # Layout: .pixi/bld/<pkg>/<workspace_key>/ (one workspace_key per variant).
    package_bld_dir = tmp_pixi_workspace / ".pixi" / "bld" / package_name
    assert package_bld_dir.exists(), "Package build directory should exist"

    # Should have at least 2 workspace directories (one per package3 variant).
    workspace_dirs = [d for d in package_bld_dir.iterdir() if d.is_dir()]
    assert len(workspace_dirs) >= 2, (
        f"Expected at least 2 workspace directories for different variants, "
        f"found {len(workspace_dirs)}: {[d.name for d in workspace_dirs]}"
    )
