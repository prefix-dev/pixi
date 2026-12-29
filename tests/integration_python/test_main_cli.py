import json
import os
import platform
import shlex
import shutil
import subprocess
from pathlib import Path

import pytest
import tomli
import tomli_w
from dirty_equals import AnyThing, IsDict, IsInstance, IsList, IsStr
from inline_snapshot import snapshot

from .common import (
    ALL_PLATFORMS,
    CONDA_FORGE_CHANNEL,
    CURRENT_PLATFORM,
    EMPTY_BOILERPLATE_PROJECT,
    PIXI_VERSION,
    ExitCode,
    find_commands_supporting_frozen_and_no_install,
    repo_root,
    verify_cli_command,
)


def test_pixi(pixi: Path) -> None:
    verify_cli_command(
        [pixi], ExitCode.INCORRECT_USAGE, stdout_excludes=f"[version {PIXI_VERSION}]"
    )
    verify_cli_command([pixi, "--version"], stdout_contains=PIXI_VERSION)


def test_pixi_broken_output_pipe(pixi: Path) -> None:
    read_fd, write_fd = os.pipe()
    os.close(read_fd)
    try:
        help_result = subprocess.run(
            [pixi, "--help"],
            stdout=write_fd,
            stderr=subprocess.DEVNULL,
            check=False,
        )
    finally:
        os.close(write_fd)
    assert help_result.returncode == ExitCode.SUCCESS

    read_fd, write_fd = os.pipe()
    os.close(read_fd)
    try:
        error_result = subprocess.run(
            [pixi, "--definitely-invalid"],
            stdout=subprocess.DEVNULL,
            stderr=write_fd,
            check=False,
        )
    finally:
        os.close(write_fd)
    assert error_result.returncode == ExitCode.INCORRECT_USAGE


@pytest.mark.skipif(not Path("/dev/full").exists(), reason="needs /dev/full")
@pytest.mark.parametrize(
    "args",
    [
        ["--list"],
        ["completion", "--shell", "bash"],
        ["workspace", "requires-pixi", "get"],
        ["workspace", "channel", "list"],
        ["workspace", "activation", "list"],
    ],
)
def test_stdout_write_failures(pixi: Path, tmp_pixi_workspace: Path, args: list[str]) -> None:
    """A closed pipe ends the output quietly; any other write failure is an error."""
    tmp_pixi_workspace.joinpath("pixi.toml").write_text(EMPTY_BOILERPLATE_PROJECT)

    read_fd, write_fd = os.pipe()
    os.close(read_fd)
    try:
        closed = subprocess.run(
            [pixi, *args],
            cwd=tmp_pixi_workspace,
            stdout=write_fd,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
    finally:
        os.close(write_fd)
    assert closed.returncode == ExitCode.SUCCESS, closed.stderr

    with open("/dev/full", "w") as full:
        result = subprocess.run(
            [pixi, *args],
            cwd=tmp_pixi_workspace,
            stdout=full,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
    assert result.returncode == ExitCode.FAILURE
    assert "failed to write to stdout" in result.stderr


@pytest.mark.slow
def test_project_commands(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    # Create a new project
    verify_cli_command([pixi, "init", tmp_pixi_workspace])

    # Channel commands
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "channel",
            "add",
            "https://prefix.dev/bioconda",
        ],
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "channel", "list"],
        stdout_contains="bioconda",
    )
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "channel",
            "remove",
            "https://prefix.dev/bioconda",
        ],
    )

    # Description commands
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "description",
            "set",
            "blabla",
        ],
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "description", "get"],
        stdout_contains="blabla",
    )

    # Environment commands
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "environment",
            "add",
            "test",
        ],
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "environment", "list"],
        stdout_contains="test",
    )
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "environment",
            "remove",
            "test",
        ],
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "environment", "list"],
        stdout_excludes="test",
    )

    # Platform commands
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "platform",
            "add",
            "linux-64",
            "osx-arm64",
            "wasi-wasm32",
        ],
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "platform", "list"],
        stdout_contains=["linux-64", "osx-arm64", "wasi-wasm32"],
    )
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "platform",
            "remove",
            "wasi-wasm32",
        ],
    )
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "platform",
            "remove",
            "wasi-wasm32",
        ],
        ExitCode.FAILURE,
        stderr_contains="wasi-wasm32",
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "platform", "list"],
        stdout_contains="osx-arm64",
        stdout_excludes="wasi-wasm32",
    )

    # Preview commands
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "preview",
            "add",
            "pixi-build",
        ],
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "preview", "list"],
        stdout_contains="pixi-build",
    )
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "preview",
            "add",
            "not-a-preview-feature",
        ],
        ExitCode.INCORRECT_USAGE,
        stderr_contains=["invalid value 'not-a-preview-feature'", "pixi-build"],
    )
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "preview",
            "remove",
            "pixi-build",
        ],
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "preview", "list"],
        stdout_excludes="pixi-build",
    )

    # Preview add works even when the manifest fails to load because the
    # feature is missing, e.g. a `[package]` section without `pixi-build`
    package_section = """
[package]
name = "test"
version = "0.1.0"

[package.build]
backend = { name = "pixi-build-python", version = "*" }
"""
    manifest_content = manifest_path.read_text()
    manifest_path.write_text(manifest_content + package_section)
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "preview", "list"],
        ExitCode.FAILURE,
        stderr_contains="pixi workspace preview add pixi-build",
    )
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "preview",
            "add",
            "pixi-build",
        ],
        stderr_contains="Added 'pixi-build'",
    )
    # Removing it fails because the manifest would no longer load
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "preview", "remove", "pixi-build"],
        ExitCode.FAILURE,
        stderr_contains=["no longer load", "--force"],
    )
    # With --force it works, with a warning that the manifest needs it
    verify_cli_command(
        [
            pixi,
            "workspace",
            "--manifest-path",
            manifest_path,
            "preview",
            "remove",
            "pixi-build",
            "--force",
        ],
        stderr_contains=["Removed 'pixi-build'", "no longer loads"],
    )
    manifest_path.write_text(manifest_content)

    # Version commands
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "version", "set", "1.2.3"],
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "version", "get"],
        stdout_contains="1.2.3",
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "version", "major"],
        stderr_contains="2.0.0",
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "version", "minor"],
        stderr_contains="2.1.0",
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "version", "patch"],
        stderr_contains="2.1.1",
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "name", "get"],
        stdout_contains=tmp_pixi_workspace.name,
    )
    verify_cli_command(
        [pixi, "workspace", "--manifest-path", manifest_path, "name", "set", "new-name"],
        stderr_contains="new-name",
    )


def test_broken_config(pixi: Path, tmp_pixi_workspace: Path) -> None:
    env = {"PIXI_HOME": str(tmp_pixi_workspace)}
    config = tmp_pixi_workspace.joinpath("config.toml")
    toml = """
    [repodata-config."https://prefix.dev/"]
    disable-sharded = false
    """
    config.write_text(toml)

    # Test basic commands
    verify_cli_command([pixi, "info"], env=env)

    toml_invalid = toml + "invalid"
    config.write_text(toml_invalid)
    verify_cli_command([pixi, "info"], env=env, stderr_contains="parse error")

    toml_unknown = "invalid-key = true" + toml
    config.write_text(toml_unknown)
    verify_cli_command([pixi, "info"], env=env, stderr_contains="Ignoring 'invalid-key'")


@pytest.mark.slow
def test_search(pixi: Path) -> None:
    verify_cli_command(
        [pixi, "search", "rattler-build", "-c", "https://prefix.dev/conda-forge"],
        stdout_contains="rattler-build",
    )


def test_search_wildcard(pixi: Path, dummy_channel_1: str) -> None:
    verify_cli_command(
        [pixi, "search", "this-will-not-be-found", "-c", dummy_channel_1],
        ExitCode.FAILURE,
        stderr_contains="no packages found matching",
    )

    verify_cli_command(
        [pixi, "search", "d*", "-c", dummy_channel_1],
        stdout_contains=["dummy-a"],
    )


def test_search_matchspec(pixi: Path, multiple_versions_channel_1: str) -> None:
    verify_cli_command(
        [pixi, "search", "package", "--channel", multiple_versions_channel_1],
        stdout_contains=["package"],
    )

    verify_cli_command(
        [pixi, "search", "package[build_number=0]", "--channel", multiple_versions_channel_1],
        stdout_contains=["package"],
    )

    verify_cli_command(
        [pixi, "search", "package 0.1.*", "-c", multiple_versions_channel_1],
        stdout_contains=["package-0.1.0"],
    )


@pytest.mark.slow
def test_simple_project_setup(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    conda_forge = "https://prefix.dev/conda-forge"
    # Create a new project
    verify_cli_command([pixi, "init", "-c", conda_forge, tmp_pixi_workspace])

    # Add package
    verify_cli_command(
        [pixi, "add", "--manifest-path", manifest_path, "_r-mutex"],
        stderr_contains="Added",
    )
    verify_cli_command(
        [
            pixi,
            "add",
            "--manifest-path",
            manifest_path,
            "--feature",
            "test",
            "_r-mutex==1.0.1",
        ],
        stderr_contains=["test", "==1.0.1"],
    )
    verify_cli_command(
        [
            pixi,
            "add",
            "--manifest-path",
            manifest_path,
            "--platform",
            "linux-64",
            f"{conda_forge}::_r-mutex",
        ],
        stderr_contains=["linux-64", "conda-forge"],
    )
    verify_cli_command(
        [
            pixi,
            "add",
            "--manifest-path",
            manifest_path,
            "-f",
            "test",
            "-p",
            "osx-arm64",
            "_r-mutex",
        ],
        stderr_contains=["osx-arm64", "test"],
    )

    # Remove package
    verify_cli_command(
        [pixi, "remove", "--manifest-path", manifest_path, "_r-mutex"],
        stderr_contains="Removed",
    )
    verify_cli_command(
        [
            pixi,
            "remove",
            "--manifest-path",
            manifest_path,
            "--feature",
            "test",
            "_r-mutex",
        ],
        stderr_contains=["test", "Removed"],
    )
    verify_cli_command(
        [
            pixi,
            "remove",
            "--manifest-path",
            manifest_path,
            "--platform",
            "linux-64",
            f"{conda_forge}::_r-mutex",
        ],
        stderr_contains=["linux-64", "conda-forge", "Removed"],
    )
    verify_cli_command(
        [
            pixi,
            "remove",
            "--manifest-path",
            manifest_path,
            "-f",
            "test",
            "-p",
            "osx-arm64",
            "_r-mutex",
        ],
        stderr_contains=["osx-arm64", "test", "Removed"],
    )


def test_concurrency_flags(
    pixi: Path, tmp_pixi_workspace: Path, multiple_versions_channel_1: str
) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    # Create a new project
    verify_cli_command([pixi, "init", "--channel", multiple_versions_channel_1, tmp_pixi_workspace])

    # Add package pinned to version 0.1.0
    verify_cli_command(
        [
            pixi,
            "add",
            "--concurrent-solves=12",
            "--concurrent-downloads=2",
            "--manifest-path",
            manifest_path,
            "package3",
        ]
    )


@pytest.mark.slow
def test_cli_config_options(
    pixi: Path, tmp_pixi_workspace: Path, multiple_versions_channel_1: str
) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    # Create a new project
    verify_cli_command([pixi, "init", "--channel", multiple_versions_channel_1, tmp_pixi_workspace])

    # Test --pinning-strategy flag
    verify_cli_command(
        [pixi, "add", "--pinning-strategy=semver", "--manifest-path", manifest_path, "package"]
    )
    verify_cli_command(
        [pixi, "add", "--pinning-strategy=minor", "--manifest-path", manifest_path, "package2"]
    )
    verify_cli_command(
        [pixi, "add", "--pinning-strategy=major", "--manifest-path", manifest_path, "package3"]
    )
    verify_cli_command(
        [
            pixi,
            "add",
            "--pinning-strategy=latest-up",
            "--manifest-path",
            manifest_path,
            "package==0.1.0",
        ]
    )

    # Test other CLI config flags
    verify_cli_command(
        [pixi, "install", "--run-post-link-scripts", "--manifest-path", manifest_path]
    )
    verify_cli_command([pixi, "install", "--tls-no-verify", "--manifest-path", manifest_path])
    verify_cli_command(
        [pixi, "install", "--use-environment-activation-cache", "--manifest-path", manifest_path]
    )
    verify_cli_command(
        [pixi, "install", "--pypi-keyring-provider=disabled", "--manifest-path", manifest_path]
    )
    verify_cli_command(
        [pixi, "install", "--pypi-keyring-provider=subprocess", "--manifest-path", manifest_path]
    )

    # Test --no-*-links flags
    verify_cli_command([pixi, "install", "--no-ref-links", "--manifest-path", manifest_path])
    verify_cli_command([pixi, "install", "--no-hard-links", "--manifest-path", manifest_path])
    verify_cli_command([pixi, "install", "--no-symbolic-links", "--manifest-path", manifest_path])

    # Test --auth-file flag
    auth_file = tmp_pixi_workspace / "auth.json"
    auth_file.write_text("{}")
    verify_cli_command(
        [pixi, "install", f"--auth-file={auth_file}", "--manifest-path", manifest_path]
    )


def isolated_config_env(tmp_path: Path) -> dict[str, str]:
    """Point every configuration search path at a private directory.

    The shared and pixi files are addressed through `RATTLER_HOME` and
    `PIXI_HOME`, the only locations that are env-driven on every platform;
    `dirs::config_dir` does not follow `XDG_CONFIG_HOME` on Windows. The
    remaining variables keep the developer's own files out of the run.
    """
    home = tmp_path / "home"
    rattler_home = home / ".rattler"
    pixi_home = home / ".pixi"
    xdg = home / "xdg"
    for directory in (rattler_home, pixi_home, xdg):
        directory.mkdir(parents=True, exist_ok=True)

    return {
        "HOME": str(home),
        "USERPROFILE": str(home),
        "XDG_CONFIG_HOME": str(xdg),
        "RATTLER_HOME": str(rattler_home),
        "PIXI_HOME": str(pixi_home),
    }


def test_config_shared_layer(pixi: Path, tmp_path: Path) -> None:
    """A shared config file is read, loses against a pixi file, and is never
    forked into one by `pixi config set`."""
    env = isolated_config_env(tmp_path)
    shared_config = Path(env["RATTLER_HOME"]) / "config.toml"
    pixi_config = Path(env["PIXI_HOME"]) / "config.toml"

    shared_config.write_text(
        'default-channels = ["shared-channel"]\ntls-no-verify = true\npinning-strategy = "no-pin"\n'
    )
    pixi_config.write_text('default-channels = ["pixi-channel"]\n')

    # The pixi file wins, keys only the shared file sets are still used, and a
    # pixi-only key in a shared file is ignored with a warning.
    verify_cli_command(
        [pixi, "config", "list"],
        env=env,
        stdout_contains=['default-channels = ["pixi-channel"]', "tls-no-verify = true"],
        stdout_excludes="shared-channel",
        stderr_contains="pinning-strategy",
    )

    # Setting an unrelated key must not copy the shared settings into the pixi
    # file, otherwise the user silently stops following the shared layer.
    verify_cli_command([pixi, "config", "set", "--global", "shell.change-ps1", "false"], env=env)
    written = tomli.loads(pixi_config.read_text())
    assert written == {"default-channels": ["pixi-channel"], "shell": {"change-ps1": False}}

    # Both layers are reported, and opting out skips the shared one as well.
    verify_cli_command(
        [pixi, "info"],
        env=env,
        stdout_contains=[str(shared_config), str(pixi_config)],
    )
    verify_cli_command(
        [pixi, "info", "--no-config"],
        env=env,
        stdout_excludes=[str(shared_config), str(pixi_config)],
    )


def test_invalid_config_is_a_hard_error(pixi: Path, tmp_path: Path) -> None:
    """A config file that fails to parse stops every command that loads it,
    instead of being skipped with its settings silently dropped."""
    env = isolated_config_env(tmp_path)
    config = Path(env["PIXI_HOME"]) / "config.toml"
    config.write_text("default-channels = 5\n")
    workspace = tmp_path / "workspace"
    workspace.mkdir()
    (workspace / "pixi.toml").write_text(
        '[workspace]\nname = "test"\nchannels = []\nplatforms = []\n'
    )

    def fails(command: list[Path | str], broken: Path = config) -> None:
        verify_cli_command(
            command,
            env=env,
            cwd=workspace,
            expected_exit_code=ExitCode.FAILURE,
            stderr_contains=[str(broken), "pixi config unset"],
        )

    new_workspace = tmp_path / "new"
    fails([pixi, "init", new_workspace])
    assert not (new_workspace / "pixi.toml").exists()
    fails([pixi, "exec", "python", "--version"])
    fails([pixi, "global", "list"])
    fails([pixi, "workspace", "name", "get"])
    # `--no-config` skips the broken file.
    verify_cli_command(
        [pixi, "workspace", "name", "--no-config", "get"],
        env=env,
        cwd=workspace,
        stdout_contains="test",
    )

    # So does a broken workspace config file.
    config.unlink()
    local_config = workspace / ".pixi" / "config.toml"
    local_config.parent.mkdir()
    local_config.write_text('tls-no-verify = "maybe"\n')
    fails([pixi, "workspace", "name", "get"], Path(".pixi", "config.toml"))


def test_invalid_config_can_be_repaired(pixi: Path, tmp_path: Path) -> None:
    """`pixi config` still loads a broken config file, so it can fix it."""
    env = isolated_config_env(tmp_path)
    config = Path(env["PIXI_HOME"]) / "config.toml"
    config.write_text("default-channels = 5\nshell.change-ps1 = false\n")
    workspace = tmp_path / "workspace"
    workspace.mkdir()
    (workspace / "pixi.toml").write_text(
        '[workspace]\nname = "test"\nchannels = []\nplatforms = []\n'
    )
    local_config = workspace / ".pixi" / "config.toml"
    local_config.parent.mkdir()
    local_config.write_text('tls-no-verify = "maybe"\n')

    verify_cli_command([pixi, "config", "list"], env=env, cwd=workspace)
    verify_cli_command(
        [pixi, "config", "unset", "--local", "tls-no-verify"], env=env, cwd=workspace
    )
    verify_cli_command(
        [pixi, "config", "unset", "--global", "default-channels"], env=env, cwd=workspace
    )
    assert tomli.loads(local_config.read_text()) == {}
    assert tomli.loads(config.read_text()) == {"shell": {"change-ps1": False}}
    verify_cli_command([pixi, "workspace", "name", "get"], env=env, cwd=workspace)


def test_config_list_honors_the_config_source_flags(pixi: Path, tmp_path: Path) -> None:
    """`config list` can be pointed at one file or told to skip discovery."""
    env = isolated_config_env(tmp_path)
    (Path(env["RATTLER_HOME"]) / "config.toml").write_text(
        'default-channels = ["shared-channel"]\n'
    )
    only = tmp_path / "only.toml"
    only.write_text('default-channels = ["only-channel"]\n')

    # Without a flag the discovered shared file shows up.
    verify_cli_command([pixi, "config", "list"], env=env, stdout_contains="shared-channel")
    # `--config-file` replaces the discovered layers with just that file.
    verify_cli_command(
        [pixi, "config", "list", "--config-file", only],
        env=env,
        stdout_contains="only-channel",
        stdout_excludes="shared-channel",
    )
    # `PIXI_CONFIG_FILE` is the same switch by environment variable.
    verify_cli_command(
        [pixi, "config", "list"],
        env=env | {"PIXI_CONFIG_FILE": str(only)},
        stdout_contains="only-channel",
        stdout_excludes="shared-channel",
    )
    # `--no-config` drops them all.
    verify_cli_command(
        [pixi, "config", "list", "--no-config"], env=env, stdout_excludes="shared-channel"
    )


def test_config_list_does_not_unconditionally_read_target_path(pixi: Path, tmp_path: Path) -> None:
    """Ensure write target path is not read unconditionally as an extra layer outside a workspace"""
    env = isolated_config_env(tmp_path)

    cwd = tmp_path / "empty_dir"
    cwd.mkdir()

    # Create an empty pixi.toml so it won't go up and find the one inside the repo
    (tmp_path / "pixi.toml").write_text("")

    (Path(env["PIXI_HOME"]) / "config.toml").write_text(
        'default-channels = ["global-channel"]\n'
        "[pypi-config]\n"
        'extra-index-urls = ["https://global.example/simple"]\n'
    )

    custom_config = tmp_path / "custom.toml"
    custom_config.write_text('default-channels = ["custom-channel"]\n')

    # Check that global is ignored when running with --no-config
    result = verify_cli_command(
        [pixi, "config", "list", "--no-config"],
        env=env,
        stdout_excludes="global-channel",
        cwd=cwd,
    )

    # config-file should override PIXI_HOME completely
    verify_cli_command(
        [pixi, "config", "list", "--config-file", custom_config],
        env=env,
        cwd=cwd,
        stdout_contains="custom-channel",
        stdout_excludes="global-channel",
    )

    # Check global is loaded only once
    result = verify_cli_command([pixi, "config", "list"], cwd=cwd, env=env)
    assert result.stdout.count("https://global.example/simple") == 1


def test_config_index_config_from_the_shared_layer(pixi: Path, tmp_path: Path) -> None:
    """`index-config` is a shared key, so a `rattler` file may set it."""
    env = isolated_config_env(tmp_path)
    (Path(env["RATTLER_HOME"]) / "config.toml").write_text(
        "[index-config]\nwrite-zst = false\n\n"
        '[index-config."s3://bucket/staging"]\nwrite-shards = false\n'
    )

    listed = verify_cli_command([pixi, "config", "list"], env=env).stdout
    config = tomli.loads(listed)
    assert config["index-config"]["write-zst"] is False
    assert config["index-config"]["s3://bucket/staging"]["write-shards"] is False


def test_config_append_extends_the_visible_list(pixi: Path, tmp_path: Path) -> None:
    """`config append` extends the list the user sees, exactly once, for both
    the keys that replace lower layers and the ones that concatenate."""
    env = isolated_config_env(tmp_path)
    workspace = tmp_path / "home" / "workspace"
    workspace.mkdir(parents=True)

    # `default-channels` replaces lower layers, `extra-index-urls` concatenates.
    (Path(env["RATTLER_HOME"]) / "config.toml").write_text(
        'default-channels = ["shared-channel"]\n'
    )
    (Path(env["PIXI_HOME"]) / "config.toml").write_text(
        '[pypi-config]\nextra-index-urls = ["https://global.example/simple"]\n'
    )
    manifest = workspace / "pixi.toml"
    manifest.write_text('[workspace]\nname = "p"\nchannels = []\nplatforms = ["linux-64"]\n')

    for key, added in [
        ("default-channels", "extra-channel"),
        ("pypi-config.extra-index-urls", "https://mine.example/simple"),
    ]:
        verify_cli_command(
            [pixi, "config", "append", "--local", "--manifest-path", manifest, key, added],
            env=env,
        )

    listed = verify_cli_command(
        [pixi, "config", "list", "--manifest-path", manifest], env=env
    ).stdout
    config = tomli.loads(listed)
    assert config["default-channels"] == ["shared-channel", "extra-channel"]
    assert config["pypi-config"]["extra-index-urls"] == [
        "https://global.example/simple",
        "https://mine.example/simple",
    ]


def test_config_append_respects_explicit_empty_default_channels(pixi: Path, tmp_path: Path) -> None:
    env = isolated_config_env(tmp_path)
    (Path(env["RATTLER_HOME"]) / "config.toml").write_text(
        'default-channels = ["shared-channel"]\n'
    )
    target = tmp_path / "target.toml"
    target.write_text("# deliberate empty override\ndefault-channels = []\n")

    verify_cli_command(
        [pixi, "config", "append", "--path", target, "default-channels", "added"],
        env=env,
    )

    assert tomli.loads(target.read_text())["default-channels"] == ["added"]
    assert "# deliberate empty override" in target.read_text()


def test_config_append_creates_explicit_path(pixi: Path, tmp_path: Path) -> None:
    env = isolated_config_env(tmp_path)
    (Path(env["RATTLER_HOME"]) / "config.toml").write_text(
        'default-channels = ["shared-channel"]\n'
    )
    target = tmp_path / "nested" / "target.toml"

    verify_cli_command(
        [pixi, "config", "append", "--path", target, "default-channels", "added"],
        env=env,
    )

    assert tomli.loads(target.read_text())["default-channels"] == [
        "shared-channel",
        "added",
    ]


def test_config_path_is_not_loaded_twice(pixi: Path, tmp_path: Path) -> None:
    env = isolated_config_env(tmp_path)
    target = tmp_path / "target.toml"
    target.write_text('[pypi-config]\nextra-index-urls = ["https://example.test/simple"]\n')

    listed = verify_cli_command(
        [pixi, "config", "list", "--path", target],
        env=env | {"PIXI_CONFIG_FILE": str(target)},
    ).stdout

    assert tomli.loads(listed)["pypi-config"]["extra-index-urls"] == ["https://example.test/simple"]


def test_config_allow_links(pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str) -> None:
    """Test that allow-*-links config keys can be set, read, and unset via the CLI."""
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    verify_cli_command([pixi, "init", "--channel", dummy_channel_1, tmp_pixi_workspace])

    # Set allow-ref-links to false via config set (local)
    verify_cli_command(
        [
            pixi,
            "config",
            "set",
            "--manifest-path",
            manifest_path,
            "--local",
            "allow-ref-links",
            "false",
        ]
    )

    # Verify the value is present in config list output
    verify_cli_command(
        [pixi, "config", "list", "--manifest-path", manifest_path],
        stdout_contains="allow-ref-links = false",
    )

    # Set allow-hard-links to false
    verify_cli_command(
        [
            pixi,
            "config",
            "set",
            "--manifest-path",
            manifest_path,
            "--local",
            "allow-hard-links",
            "false",
        ]
    )

    # Set allow-symbolic-links to false
    verify_cli_command(
        [
            pixi,
            "config",
            "set",
            "--manifest-path",
            manifest_path,
            "--local",
            "allow-symbolic-links",
            "false",
        ]
    )

    # Verify all three appear in config list
    verify_cli_command(
        [pixi, "config", "list", "--manifest-path", manifest_path],
        stdout_contains=[
            "allow-ref-links = false",
            "allow-hard-links = false",
            "allow-symbolic-links = false",
        ],
    )

    # Verify individual key listing works
    verify_cli_command(
        [pixi, "config", "list", "--manifest-path", manifest_path, "allow-ref-links"],
        stdout_contains="allow-ref-links = false",
    )

    # Verify the local config file was written correctly
    local_config = tmp_pixi_workspace / ".pixi" / "config.toml"
    config_content = tomli.loads(local_config.read_text())
    assert config_content["allow-ref-links"] is False
    assert config_content["allow-hard-links"] is False
    assert config_content["allow-symbolic-links"] is False

    # Unset allow-ref-links
    verify_cli_command(
        [
            pixi,
            "config",
            "unset",
            "--manifest-path",
            manifest_path,
            "--local",
            "allow-ref-links",
        ]
    )

    # Verify allow-ref-links is gone but others remain
    verify_cli_command(
        [pixi, "config", "list", "--manifest-path", manifest_path],
        stdout_contains=[
            "allow-hard-links = false",
            "allow-symbolic-links = false",
        ],
        stdout_excludes="allow-ref-links",
    )

    # Test that setting to true also works
    verify_cli_command(
        [
            pixi,
            "config",
            "set",
            "--manifest-path",
            manifest_path,
            "--local",
            "allow-ref-links",
            "true",
        ]
    )

    verify_cli_command(
        [pixi, "config", "list", "--manifest-path", manifest_path],
        stdout_contains="allow-ref-links = true",
    )


def test_config_describe(pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    verify_cli_command([pixi, "init", "--channel", dummy_channel_1, tmp_pixi_workspace])

    # The `tmp_pixi_workspace` fixture seeds a project-local config that sets
    # several of the keys asserted on below. Remove it, and pass `--no-config`,
    # so the output only reflects built-in defaults and what this test sets.
    (tmp_pixi_workspace / ".pixi" / "config.toml").unlink()

    verify_cli_command(
        [pixi, "config", "list", "--describe", "--no-config", "--manifest-path", manifest_path],
        stdout_contains=[
            "# Type: bool",
            "# Default: false",
            "# tls-no-verify = false",
            '# default-channels = ["conda-forge"]',
            "# concurrency.solves = (available parallelism)",
            "# s3-options.<bucket>.region = (unset)",
        ],
    )

    verify_cli_command(
        [
            pixi,
            "config",
            "list",
            "--describe",
            "--no-config",
            "tls-no-verify",
            "--manifest-path",
            manifest_path,
        ],
        stdout_contains=[
            "# Disable TLS certificate verification",
            "# Type: bool",
            "# tls-no-verify = false",
        ],
        stdout_excludes=["default-channels", "concurrency.solves"],
    )

    verify_cli_command(
        [
            pixi,
            "config",
            "set",
            "--manifest-path",
            manifest_path,
            "--local",
            "tls-no-verify",
            "true",
        ]
    )
    verify_cli_command(
        [
            pixi,
            "config",
            "list",
            "--describe",
            "--no-config",
            "tls-no-verify",
            "--manifest-path",
            manifest_path,
        ],
        stdout_contains=["tls-no-verify = true"],
        stdout_excludes=["# tls-no-verify ="],
    )

    result = verify_cli_command(
        [
            pixi,
            "config",
            "list",
            "--describe",
            "--no-config",
            "--json",
            "tls-no-verify",
            "--manifest-path",
            manifest_path,
        ]
    )
    parsed = json.loads(result.stdout)
    assert len(parsed) == 1
    assert parsed[0]["key"] == "tls-no-verify"
    assert parsed[0]["type"] == "bool"
    assert parsed[0]["default"] == "false"
    assert parsed[0]["value"] is True

    # Per-bucket keys can be described by a concrete bucket name or by the
    # placeholder shown in the listing, which expands to each configured bucket.
    verify_cli_command(
        [
            pixi,
            "config",
            "set",
            "--manifest-path",
            manifest_path,
            "--local",
            "s3-options",
            '{"my-bucket": {"endpoint-url": "https://s3.example.com", "region": "eu-west-1", "addressing-style": "path"}}',
        ]
    )
    verify_cli_command(
        [
            pixi,
            "config",
            "list",
            "--describe",
            "--no-config",
            "s3-options.my-bucket.region",
            "--manifest-path",
            manifest_path,
        ],
        stdout_contains=["# Region for the S3 bucket", 's3-options.my-bucket.region = "eu-west-1"'],
    )
    verify_cli_command(
        [
            pixi,
            "config",
            "list",
            "--describe",
            "--no-config",
            "s3-options.<bucket>.region",
            "--manifest-path",
            manifest_path,
        ],
        stdout_contains=['s3-options.my-bucket.region = "eu-west-1"'],
        stdout_excludes=["<bucket>.region ="],
    )

    # Every placeholder segment expands, not only the first one.
    verify_cli_command(
        [
            pixi,
            "config",
            "set",
            "--manifest-path",
            manifest_path,
            "--local",
            "exclude-newer",
            '{"cutoff": "7d", "exemptions": {"scipy": {"version": ">=1.0", "build": "py3*"}}}',
        ]
    )
    verify_cli_command(
        [
            pixi,
            "config",
            "list",
            "--describe",
            "--no-config",
            "exclude-newer.exemptions.<package>.<field>",
            "--manifest-path",
            manifest_path,
        ],
        stdout_contains=[
            'exclude-newer.exemptions.scipy.version = ">=1.0"',
            'exclude-newer.exemptions.scipy.build = "py3*"',
        ],
        stdout_excludes=["<field>"],
    )

    verify_cli_command(
        [
            pixi,
            "config",
            "list",
            "--describe",
            "--no-config",
            "not-a-real-key",
            "--manifest-path",
            manifest_path,
        ],
        ExitCode.FAILURE,
        stderr_contains="unknown configuration key",
    )


def test_dont_add_broken_dep(pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    # Create a new project
    verify_cli_command([pixi, "init", "--channel", dummy_channel_1, tmp_pixi_workspace])

    manifest_content = tmp_pixi_workspace.joinpath("pixi.toml").read_text()

    # Add a non existing package should error
    verify_cli_command(
        [pixi, "add", "--manifest-path", manifest_path, "dummy-a=1000000"],
        ExitCode.FAILURE,
    )

    # It should not have modified the manifest on failure
    assert manifest_content == tmp_pixi_workspace.joinpath("pixi.toml").read_text()


@pytest.mark.slow
def test_list_exits_unsuccessful_on_unknown_pkg(
    pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str
) -> None:
    # Create a new project
    verify_cli_command([pixi, "init", "--channel", dummy_channel_1, tmp_pixi_workspace])

    # Add a non existing package should error
    verify_cli_command(
        [pixi, "list", "asdfasdf"],
        ExitCode.FAILURE,
    )


def test_list_reports_why_the_regex_is_invalid(
    pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str
) -> None:
    verify_cli_command([pixi, "init", "--channel", dummy_channel_1, tmp_pixi_workspace])

    verify_cli_command(
        [pixi, "list", "--manifest-path", tmp_pixi_workspace, "["],
        ExitCode.FAILURE,
        stderr_contains=["invalid regex", "unclosed character class"],
    )


def test_list_empty_environment(
    pixi: Path,
    tmp_pixi_workspace: Path,
    dummy_channel_1: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    for var in (
        "PIXI_BUILD_BACKEND_OVERRIDE",
        "PIXI_BUILD_BACKEND_OVERRIDE_ALL",
        "RUST_LOG",
        "FORCE_COLOR",
        "CLICOLOR_FORCE",
        "PIXI_COLOR",
    ):
        monkeypatch.delenv(var, raising=False)

    manifest = tmp_pixi_workspace / "pixi.toml"
    manifest.write_text(
        f"""
[workspace]
name = "empty-env-test"
channels = ["{dummy_channel_1}"]
platforms = ["{CURRENT_PLATFORM}"]

[feature.empty]

[feature.populated.dependencies]
dummy-a = "*"

[environments]
empty = {{ features = ["empty"], no-default-feature = true }}
populated = {{ features = ["populated"], no-default-feature = true }}
"""
    )

    def normalize(text: str) -> str:
        return text.replace(CURRENT_PLATFORM, "<platform>").strip()

    verify_cli_command([pixi, "install", "--manifest-path", manifest])

    default_out = verify_cli_command([pixi, "list", "--manifest-path", manifest])
    assert default_out.stdout == ""
    assert normalize(default_out.stderr) == snapshot(
        "No packages found in 'default' environment for '<platform>' platform."
    )

    named_out = verify_cli_command([pixi, "list", "--manifest-path", manifest, "-e", "empty"])
    assert named_out.stdout == ""
    assert normalize(named_out.stderr) == snapshot(
        "No packages found in 'empty' environment for '<platform>' platform."
    )

    explicit_out = verify_cli_command([pixi, "list", "--manifest-path", manifest, "--explicit"])
    assert explicit_out.stdout == ""
    assert normalize(explicit_out.stderr) == snapshot(
        "No packages found in 'default' environment for '<platform>' platform."
    )

    for extra in ([], ["asdfasdf"]):
        json_out = verify_cli_command([pixi, "list", "--manifest-path", manifest, "--json", *extra])
        assert json.loads(json_out.stdout) == []
        assert json_out.stderr == ""

    for env_args, env_name in (([], "default"), (["-e", "populated"], "populated")):
        verify_cli_command(
            [pixi, "list", "--manifest-path", manifest, *env_args, "asdfasdf"],
            ExitCode.FAILURE,
            stderr_contains=(
                f"no packages matching 'asdfasdf' found in '{env_name}' environment "
                f"for '{CURRENT_PLATFORM}' platform"
            ),
        )


def test_pixi_manifest_path(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    # Create a new project
    verify_cli_command([pixi, "init", tmp_pixi_workspace])

    # Modify project without manifest path
    verify_cli_command(
        [
            pixi,
            "project",
            "description",
            "set",
            "blabla",
        ],
        cwd=tmp_pixi_workspace,
    )

    # Verify project by manifest path to 'pixi.toml'
    verify_cli_command(
        [pixi, "project", "--manifest-path", manifest_path, "description", "get"],
        stdout_contains="blabla",
    )

    # Verify project by manifest path to workspace
    verify_cli_command(
        [pixi, "project", "--manifest-path", tmp_pixi_workspace, "description", "get"],
        stdout_contains="blabla",
    )


def test_pixi_lock(pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    lock_file_path = tmp_pixi_workspace / "pixi.lock"

    # Create a new project
    verify_cli_command([pixi, "init", "--channel", dummy_channel_1, tmp_pixi_workspace])

    # Add a dependency
    verify_cli_command([pixi, "add", "--manifest-path", manifest_path, "dummy-a"])

    # Read the original lock file content
    original_lock_content = lock_file_path.read_text()

    # Remove the lock file
    lock_file_path.unlink()

    # Remove the .pixi folder
    dot_pixi = tmp_pixi_workspace / ".pixi"
    shutil.rmtree(dot_pixi)

    # --check reports the missing lock file with its diff and exits 1, but is read-only:
    # it must not create pixi.lock, so running it again fails the same way.
    for _ in range(2):
        verify_cli_command(
            [pixi, "lock", "--manifest-path", manifest_path, "--check"],
            expected_exit_code=ExitCode.FAILURE,
            stderr_contains=["+", "dummy-a"],
        )
        assert not lock_file_path.exists()

    # A plain `pixi lock` recreates the lock file, after which --check passes
    verify_cli_command([pixi, "lock", "--manifest-path", manifest_path])
    verify_cli_command(
        [pixi, "lock", "--manifest-path", manifest_path, "--check"],
    )

    # Read the recreated lock file content
    recreated_lock_content = lock_file_path.read_text()

    # Check if the recreated lock file is the same as the original
    assert original_lock_content == recreated_lock_content

    # Ensure the .pixi folder does not exist
    assert not dot_pixi.exists()


def test_pixi_lock_with_constraint(
    pixi: Path, tmp_pixi_workspace: Path, multiple_versions_channel_1: str
) -> None:
    """`--with-constraint` re-locks with a temporary constraint and reports it."""
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    manifest = f"""
[workspace]
name = "test"
channels = ["{multiple_versions_channel_1}"]
platforms = ["{CURRENT_PLATFORM}"]

[dependencies]
package = "*"
"""
    manifest_path.write_text(manifest)
    flags: list[str | Path] = ["--manifest-path", manifest_path]
    verify_cli_command([pixi, "lock", *flags])
    verify_cli_command([pixi, "list", *flags], stdout_contains="0.2.0")

    constraint = ["--with-constraint", "package<0.2"]
    verify_cli_command(
        [pixi, "lock", "--check", *constraint, *flags],
        expected_exit_code=ExitCode.FAILURE,
    )
    output = verify_cli_command([pixi, "lock", "--dry-run", "--json", *constraint, *flags])
    assert "Applying temporary constraints" not in output.stderr
    assert json.loads(output.stdout)["environment"]["default"]

    verify_cli_command([pixi, "lock", *constraint, *flags])
    verify_cli_command([pixi, "list", *flags], stdout_contains="0.1.0", stdout_excludes="0.2.0")
    assert manifest_path.read_text() == manifest

    verify_cli_command(
        [pixi, "lock", "--check", "--with-constraint", "missing-package<0.2", *flags],
        stderr_contains="the conda package 'missing-package' is absent from the resulting lock file",
    )


@pytest.mark.extra_slow
def test_pixi_auth(pixi: Path, tmp_path: Path) -> None:
    # `pixi auth` delegates to rattler, whose only storage override is the
    # `RATTLER_AUTH_FILE` env var. Point it at a temporary file so the test
    # uses a file backend instead of the OS keyring, which is unavailable on
    # headless CI runners (and otherwise fails listing with KeyringStorageError).
    env = {"RATTLER_AUTH_FILE": str(tmp_path / "auth.json")}

    verify_cli_command(
        [pixi, "auth", "login", "--token", "DUMMY_TOKEN", "https://prefix.dev/"],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="Unauthorized or invalid token",
        env=env,
    )
    verify_cli_command(
        [pixi, "auth", "login", "--token", "DUMMY_TOKEN", "https://repo.prefix.dev/"],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="Unauthorized or invalid token",
        env=env,
    )
    verify_cli_command(
        [pixi, "auth", "login", "--conda-token", "DUMMY_TOKEN", "https://conda.anaconda.org"],
        env=env,
    )
    verify_cli_command(
        [
            pixi,
            "auth",
            "login",
            "--username",
            "DUMMY_USER",
            "--password",
            "DUMMY_PASS",
            "https://host.org",
        ],
        env=env,
    )
    verify_cli_command(
        [
            pixi,
            "auth",
            "login",
            "--s3-access-key-id",
            "DUMMY_ID",
            "--s3-secret-access-key",
            "DUMMY_KEY",
            "--s3-session-token",
            "DUMMY_TOKEN",
            "s3://amazon-aws.com",
        ],
        env=env,
    )

    # The token logins above were rejected (invalid token, validated online), so
    # nothing was stored for these hosts and logging out reports no credentials.
    verify_cli_command(
        [pixi, "auth", "logout", "https://prefix.dev/"],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="No stored credentials found",
        env=env,
    )
    verify_cli_command(
        [pixi, "auth", "logout", "https://repo.prefix.dev/"],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="No stored credentials found",
        env=env,
    )
    verify_cli_command([pixi, "auth", "logout", "https://conda.anaconda.org"], env=env)
    verify_cli_command([pixi, "auth", "logout", "https://host.org"], env=env)
    verify_cli_command([pixi, "auth", "logout", "s3://amazon-aws.com"], env=env)


@pytest.mark.extra_slow
def test_adding_git_deps(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    lock_file = tmp_pixi_workspace / "pixi.lock"

    verify_cli_command([pixi, "init", tmp_pixi_workspace])

    # we want to add three kinds of pypi dependencies
    # branch
    # tag
    # revision
    # we will use the same package for all three
    verify_cli_command([pixi, "add", "--manifest-path", manifest_path, "python"])

    verify_cli_command(
        [
            pixi,
            "add",
            "--manifest-path",
            manifest_path,
            "--pypi",
            "--git",
            "https://github.com/mahmoud/boltons.git",
            "boltons",
            "--branch",
            "master",
        ]
    )

    # we want to make sure that the lock file contains the branch information
    assert "pypi: git+https://github.com/mahmoud/boltons.git?branch=master" in lock_file.read_text()
    # and that the manifest contains the branch information
    manifest = tomli.loads(manifest_path.read_text())
    assert manifest["pypi-dependencies"]["boltons"]["branch"] == "master"

    # now add a tag
    verify_cli_command(
        [
            pixi,
            "add",
            "--manifest-path",
            manifest_path,
            "--pypi",
            "--git",
            "https://github.com/mahmoud/boltons.git",
            "boltons",
            "--tag",
            "25.0.0",
        ]
    )

    # we want to make sure that the lock file contains the tag information
    assert "pypi: git+https://github.com/mahmoud/boltons.git?tag=25.0.0" in lock_file.read_text()
    # and that the manifest contains the tag information
    manifest = tomli.loads(manifest_path.read_text())
    assert manifest["pypi-dependencies"]["boltons"]["tag"] == "25.0.0"

    # now add a simple revision (a commit)
    verify_cli_command(
        [
            pixi,
            "add",
            "--manifest-path",
            manifest_path,
            "--pypi",
            "--git",
            "https://github.com/mahmoud/boltons.git",
            "boltons",
            "--rev",
            "d70669a",
        ]
    )

    # we want to make sure that the lock file contains the rev information
    assert "pypi: git+https://github.com/mahmoud/boltons.git?rev=d70669a" in lock_file.read_text()
    # and that the manifest contains the rev information
    manifest = tomli.loads(manifest_path.read_text())
    assert manifest["pypi-dependencies"]["boltons"]["rev"] == "d70669a"


def test_dont_error_on_missing_platform(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = f"""
        {EMPTY_BOILERPLATE_PROJECT}
        [feature.a.target.zos-z.tasks]
        nonsense = "echo nonsense"

        [target.zos-z.tasks]
        nonsense = "echo nonsense"
        """
    manifest.write_text(toml)
    # This should not error, but should spawn a warning with a helping message.
    verify_cli_command(
        [pixi, "install", "--manifest-path", manifest],
        stderr_contains=["pixi workspace platform add zos-z"],
    )


def test_shell_hook_autocompletion(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = f"""
        {EMPTY_BOILERPLATE_PROJECT}
        """
    manifest.write_text(toml)

    # PowerShell completions are handled via PowerShell profile, not shell hook
    verify_cli_command(
        [pixi, "shell-hook", "--manifest-path", manifest, "--shell", "powershell"],
        stdout_excludes=[
            "Scripts/_pixi.ps1"
        ],  # PowerShell doesn't source completions in shell hook
    )

    if platform.system() == "Windows":
        # Test cmd.exe completions (Windows-only)
        cmd_comp_dir = ".pixi/envs/default/Scripts"
        tmp_pixi_workspace.joinpath(cmd_comp_dir).mkdir(parents=True, exist_ok=True)
        tmp_pixi_workspace.joinpath(cmd_comp_dir, "pixi.cmd").touch()
        verify_cli_command(
            [pixi, "shell-hook", "--manifest-path", manifest, "--shell", "cmd"],
            stdout_contains=['@SET "Path=', "Scripts", "@PROMPT"],
        )
    else:
        # Test Unix shell completions
        bash_comp_dir = ".pixi/envs/default/share/bash-completion/completions"
        tmp_pixi_workspace.joinpath(bash_comp_dir).mkdir(parents=True, exist_ok=True)
        tmp_pixi_workspace.joinpath(bash_comp_dir, "pixi.sh").touch()
        verify_cli_command(
            [pixi, "shell-hook", "--manifest-path", manifest, "--shell", "bash"],
            stdout_contains=["_pixi_f", "share/bash-completion/completions"],
        )

        zsh_comp_dir = ".pixi/envs/default/share/zsh/site-functions"
        tmp_pixi_workspace.joinpath(zsh_comp_dir).mkdir(parents=True, exist_ok=True)
        tmp_pixi_workspace.joinpath(zsh_comp_dir, "_pixi").touch()
        verify_cli_command(
            [pixi, "shell-hook", "--manifest-path", manifest, "--shell", "zsh"],
            stdout_contains=["fpath+=", "share/zsh/site-functions", "autoload -Uz compinit"],
        )

        fish_comp_dir = ".pixi/envs/default/share/fish/vendor_completions.d"
        tmp_pixi_workspace.joinpath(fish_comp_dir).mkdir(parents=True, exist_ok=True)
        tmp_pixi_workspace.joinpath(fish_comp_dir, "pixi.fish").touch()
        verify_cli_command(
            [pixi, "shell-hook", "--manifest-path", manifest, "--shell", "fish"],
            stdout_contains=["for file in", "source", "share/fish/vendor_completions.d"],
        )


@pytest.mark.skipif(platform.system() == "Windows", reason="requires bash")
def test_bash_run_task_completion(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    # An explicit multi-platform list (always including the current platform)
    # keeps the platform-completion assertions deterministic across machines.
    toml = f"""
        [workspace]
        name = "test"
        channels = []
        platforms = {ALL_PLATFORMS}

        [tasks]
        hello = "echo hello"
        build = "echo build"

        [feature.test.tasks]
        run-tests = "echo testing"

        [environments]
        test = ["test"]
        """
    manifest.write_text(toml)

    def complete(command_line: list[str]) -> list[str]:
        """Simulate pressing <TAB> in bash with the given words on the command line."""
        words = " ".join(shlex.quote(word) for word in command_line)
        harness = "\n".join(
            [
                f'eval "$({shlex.quote(str(pixi))} completion --shell bash)"',
                f"COMP_WORDS=({words})",
                "COMP_CWORD=$((${#COMP_WORDS[@]} - 1))",
                "COMPREPLY=()",
                '_pixi pixi "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD - 1]}"',
                'echo "${COMPREPLY[@]:-}"',
            ]
        )
        # The completion script invokes bare `pixi task list` and
        # `pixi workspace environment list`, so the binary under test must be
        # first on PATH.
        output = verify_cli_command(
            ["bash", "-c", harness],
            env={"PATH": f"{pixi.parent.resolve()}{os.pathsep}{os.environ['PATH']}"},
            cwd=tmp_pixi_workspace,
        )
        return sorted(output.stdout.split())

    all_tasks = ["build", "hello", "run-tests"]
    assert complete(["pixi", "run", ""]) == all_tasks
    # Tasks must also complete after flags (https://github.com/prefix-dev/pixi/issues/6494).
    assert complete(["pixi", "run", "-e", "test", ""]) == all_tasks
    assert complete(["pixi", "run", "--frozen", ""]) == all_tasks
    assert complete(["pixi", "run", "-e", "test", "he"]) == ["hello"]
    # Flags still complete.
    assert complete(["pixi", "run", "--froz"]) == ["--frozen"]

    # `-e`/`--environment` complete environment names instead of file paths.
    all_environments = ["default", "test"]
    assert complete(["pixi", "run", "-e", ""]) == all_environments
    assert complete(["pixi", "run", "--environment", ""]) == all_environments
    assert complete(["pixi", "run", "-e", "te"]) == ["test"]

    # `-p`/`--platform` complete platform names instead of file paths.
    all_platforms = sorted(json.loads(ALL_PLATFORMS))
    assert complete(["pixi", "run", "-p", ""]) == all_platforms
    assert complete(["pixi", "run", "--platform", ""]) == all_platforms
    assert complete(["pixi", "run", "-p", "osx"]) == ["osx-64", "osx-arm64"]

    # Every subcommand taking a workspace environment or platform completes
    # them, not just `run` (https://github.com/prefix-dev/pixi/issues/6674).
    # `update` takes both as a repeated `Vec`, which only completes as long as
    # the args pin their `value_name` (clap would derive `ENVIRONMENTS`).
    for subcommand in (["shell"], ["shell-hook"], ["install"], ["task", "add"], ["update"]):
        assert complete(["pixi", *subcommand, "-e", ""]) == all_environments, subcommand
        assert complete(["pixi", *subcommand, "--environment", ""]) == all_environments, subcommand
    for subcommand in (["install"], ["add"], ["task", "add"], ["update"]):
        assert complete(["pixi", *subcommand, "-p", ""]) == all_platforms, subcommand
        assert complete(["pixi", *subcommand, "--platform", ""]) == all_platforms, subcommand
    assert complete(["pixi", "task", "add", "--default-environment", ""]) == all_environments

    # `--feature` completes feature names, `--depends-on` task names.
    all_features = ["default", "test"]
    for subcommand in (["add"], ["remove"], ["upgrade"], ["task", "add"]):
        assert complete(["pixi", *subcommand, "-f", ""]) == all_features, subcommand
        assert complete(["pixi", *subcommand, "--feature", ""]) == all_features, subcommand
    assert complete(["pixi", "task", "add", "t", "--depends-on", ""]) == all_tasks

    # `pixi global` has its own environment namespace and installs for conda
    # subdirs, so it must keep falling back to the default file completion.
    paths = complete(["pixi", "install", "--manifest-path", ""])
    assert complete(["pixi", "global", "install", "-e", ""]) == paths
    assert complete(["pixi", "global", "install", "-p", ""]) == paths

    # `pixi workspace register -p` is a path, not a platform.
    assert complete(["pixi", "workspace", "register", "-p", ""]) == paths

    # Options naming something the workspace does not have yet offer nothing at
    # all: `init` and `exec` resolve a platform without a workspace, and
    # `import` names the environment and feature it creates. There is no list to
    # draw on, and file paths would be pure noise, so they declare
    # `ValueHint::Other` and complete to nothing.
    assert complete(["pixi", "init", "-p", ""]) == []
    assert complete(["pixi", "exec", "-p", ""]) == []
    assert complete(["pixi", "import", "-e", ""]) == []
    assert complete(["pixi", "import", "-f", ""]) == []
    # `import -p` does take a declared platform name.
    assert complete(["pixi", "import", "-p", ""]) == all_platforms


def test_pixi_info_tasks(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", "win-64", "osx-64"]

        [tasks]
        foo = "echo foo"

        [target.unix.tasks]
        bar = "echo bar"

        [target.win.tasks]
        bar = "echo bar"
        """
    manifest.write_text(toml)
    verify_cli_command([pixi, "info", "--manifest-path", manifest], stdout_contains="foo, bar")


def test_pixi_task_list_platforms(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]

        [tasks]
        foo = "echo foo"

        [target.unix.tasks]
        bar = "echo bar"

        [target.win.tasks]
        bar = "echo bar"
        """
    manifest.write_text(toml)
    verify_cli_command(
        [pixi, "task", "list", "--manifest-path", manifest], stdout_contains=["foo", "bar"]
    )


def test_pixi_task_list_multiline_description(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """A description spanning several lines is collapsed onto its own row so the
    tasks sorted after it still show up."""
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]

        [tasks]
        aaa = { cmd = "echo aaa", description = "first\\nsecond" }
        zzz = { cmd = "echo zzz", description = "last task" }
        """
    manifest.write_text(toml)
    result = verify_cli_command(
        [pixi, "task", "list", "--manifest-path", manifest],
        stdout_contains=["aaa", "zzz"],
    )
    # Header plus one row per task, nothing swallowed or split.
    assert len(result.stdout.strip().splitlines()) == 3


def test_pixi_task_list_invalid_environment_name(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """An invalid environment name is reported instead of listing every environment."""
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]

        [tasks]
        foo = "echo foo"
        """
    manifest.write_text(toml)
    for extra in ([], ["--json"]):
        verify_cli_command(
            [pixi, "task", "list", "-e", "Bad_Name", *extra, "--manifest-path", manifest],
            expected_exit_code=ExitCode.FAILURE,
            stdout_excludes="foo",
            stderr_contains="Bad_Name",
        )


def test_pixi_task_list_json_environment(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """`--json` lists only the environment passed with `-e`."""
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]

        [feature.a.tasks]
        foo = "echo foo"

        [environments]
        a = ["a"]
        """
    manifest.write_text(toml)
    result = verify_cli_command(
        [pixi, "task", "list", "--json", "-e", "a", "--manifest-path", manifest]
    )
    assert [env["environment"] for env in json.loads(result.stdout)] == ["a"]
    verify_cli_command(
        [pixi, "task", "list", "--json", "-e", "nope", "--manifest-path", manifest],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="unknown environment 'nope'",
    )


def test_pixi_task_remove_missing_does_not_save(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Removing only tasks that don't exist leaves a read-only manifest alone."""
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]
        """
    manifest.write_text(toml)
    manifest.chmod(0o444)
    verify_cli_command(
        [pixi, "task", "remove", "nope", "--manifest-path", manifest],
        stderr_contains="does not exist",
        stderr_excludes="failed to save",
    )


def test_pixi_add_alias(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
[workspace]
name = "test"
channels = []
platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]
"""
    manifest.write_text(toml)

    # Test simple task alias
    verify_cli_command(
        [pixi, "task", "alias", "dummy-a", "dummy-b", "dummy-c", "--manifest-path", manifest]
    )

    # Test platform-specific task alias
    verify_cli_command(
        [
            pixi,
            "task",
            "alias",
            "--platform",
            "linux-64",
            "linux-alias",
            "dummy-b",
            "dummy-c",
            "--manifest-path",
            manifest,
        ]
    )

    assert manifest.read_text() == snapshot("""\

[workspace]
name = "test"
channels = []
platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]

[tasks]
dummy-a = [{ task = "dummy-b" }, { task = "dummy-c" }]

[target.linux-64.tasks]
linux-alias = [{ task = "dummy-b" }, { task = "dummy-c" }]
""")


def test_pixi_add_task(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
[workspace]
name = "test"
channels = []
platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]
"""
    manifest.write_text(toml)

    verify_cli_command(
        [
            pixi,
            "task",
            "add",
            "--arg",
            "name",
            "--manifest-path",
            manifest,
            "test",
            "echo 'Hello {{name | title}}'",
        ]
    )

    verify_cli_command(
        [pixi, "task", "add", "--depends-on", "test", "--manifest-path", manifest, "test-alias", ""]
    )

    assert manifest.read_text() == snapshot("""\

[workspace]
name = "test"
channels = []
platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]

[tasks]
test = { cmd = "echo 'Hello {{name | title}}'", args = ["name"] }
test-alias = [{ task = "test" }]
""")


def test_pixi_task_list_json(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
        [workspace]
        name = "test"
        channels = []
        platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]

        [tasks]
        test-task = { cmd = "echo 'Hello {{name | title}}'", args = [{arg = "name", default = "World"}] }
        """
    manifest.write_text(toml)

    result = verify_cli_command([pixi, "task", "list", "--json", "--manifest-path", manifest])

    task_data = json.loads(result.stdout)

    assert task_data == snapshot(
        [
            {
                "environment": "default",
                "tasks": [],
                "features": [
                    {
                        "name": "default",
                        "tasks": [
                            {
                                "name": "test-task",
                                "cmd": "echo 'Hello {{name | title}}'",
                                "description": None,
                                "depends_on": [],
                                "args": [{"name": "name", "default": "World", "choices": None}],
                                "cwd": None,
                                "default_environment": None,
                                "env": None,
                                "clean_env": False,
                                "inputs": None,
                                "outputs": None,
                            }
                        ],
                    }
                ],
            }
        ]
    )


@pytest.mark.slow
def test_info_output_extended(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = """
        [workspace]
        name = "test"
        channels = ["conda-forge"]
        platforms = ["linux-64", "win-64", "osx-64", "osx-arm64"]

        [feature.py312.dependencies]
        python = "~=3.12.0"

        [environments]
        py312 = ["py312"]
    """
    manifest.write_text(toml)

    verify_cli_command([pixi, "install", "--manifest-path", manifest, "--all"])

    result = verify_cli_command([pixi, "info", "--manifest-path", manifest, "--extended", "--json"])
    info_data = json.loads(result.stdout)

    # Stub out path, size and other dynamic data from snapshot()
    # samuelcolvin/dirty-equals#116
    IsAnyList = IsList(length=...)
    # The resolved and minimum supported platforms depend on the host that runs
    # this test, so only assert their structure instead of a hardcoded platform.
    IsPlatformInfo = IsDict(name=IsStr, subdir=IsStr, virtual_packages=IsAnyList)
    IsTlsRootCerts = IsDict(
        mode=IsStr,
        is_default=IsInstance(bool),
        env_sources=IsAnyList,
        env_replaces_mode=IsInstance(bool),
    )
    assert info_data == snapshot(
        {
            "platform": IsStr,
            "virtual_packages": IsAnyList,
            "virtual_package_detectors": IsAnyList,
            "version": IsStr,
            "cache_dir": IsStr,
            "cache_size": AnyThing,
            "auth_dir": IsStr,
            "tls_backend": IsStr,
            "global_info": {
                "bin_dir": IsStr,
                "env_dir": IsStr,
                "manifest": IsStr,
                "tls_root_certs": IsTlsRootCerts,
            },
            "project_info": {
                "name": "test",
                "manifest_path": IsStr,
                "last_updated": IsStr,
                "pixi_folder_size": IsStr,
                "version": None,
                "tls_root_certs": IsTlsRootCerts,
            },
            "environments_info": [
                {
                    "name": "default",
                    "features": ["default"],
                    "solve_group": None,
                    "environment_size": IsStr,
                    "dependencies": [],
                    "pypi_dependencies": [],
                    "platforms": IsAnyList,
                    "selected_platform": IsDict(
                        name=CURRENT_PLATFORM,
                        subdir=CURRENT_PLATFORM,
                        virtual_packages=IsAnyList,
                    ),
                    "selected_platform_source": "installed",
                    "skipped_platforms": [],
                    "resolved_platform": IsPlatformInfo,
                    "minimum_supported_platform": IsPlatformInfo,
                    "tasks": [],
                    "channels": ["conda-forge"],
                    "prefix": IsStr,
                },
                {
                    "name": "py312",
                    "features": ["py312", "default"],
                    "solve_group": None,
                    "environment_size": IsStr,
                    "dependencies": ["python"],
                    "pypi_dependencies": [],
                    "platforms": IsAnyList,
                    "selected_platform": IsDict(
                        name=CURRENT_PLATFORM,
                        subdir=CURRENT_PLATFORM,
                        virtual_packages=IsAnyList,
                    ),
                    "selected_platform_source": "installed",
                    "skipped_platforms": [],
                    "resolved_platform": IsPlatformInfo,
                    "minimum_supported_platform": IsPlatformInfo,
                    "tasks": [],
                    "channels": ["conda-forge"],
                    "prefix": IsStr,
                },
            ],
            "config_locations": IsAnyList,
        }
    )


def test_info_global_tls_root_certs_ignores_config_file(pixi: Path, tmp_path: Path) -> None:
    """`pixi global` doesn't read `PIXI_CONFIG_FILE`, so the global TLS root
    certs reported by `pixi info` must not follow it either."""
    env = isolated_config_env(tmp_path)
    (Path(env["PIXI_HOME"]) / "config.toml").write_text('tls-root-certs = "webpki"\n')
    config_file = tmp_path / "custom.toml"
    config_file.write_text('tls-root-certs = "system"\n')
    workspace = tmp_path / "workspace"
    workspace.mkdir()
    (workspace / "pixi.toml").write_text(
        '[workspace]\nname = "test"\nchannels = []\nplatforms = []\n'
    )

    result = verify_cli_command(
        [pixi, "info", "--json"],
        env=env | {"PIXI_CONFIG_FILE": str(config_file)},
        cwd=workspace,
    )
    info_data = json.loads(result.stdout)

    # Workspace commands read `PIXI_CONFIG_FILE` instead of the searched files.
    assert info_data["project_info"]["tls_root_certs"]["mode"] == "system"
    # `pixi global` only reads the searched files.
    assert info_data["global_info"]["tls_root_certs"]["mode"] == "webpki"


def test_info_tls_root_certs_env_overrides_workspace_config(pixi: Path, tmp_path: Path) -> None:
    """`PIXI_TLS_ROOT_CERTS` overrides a workspace's `.pixi/config.toml` for
    workspace commands, so `pixi info` must report it in the workspace too."""
    env = isolated_config_env(tmp_path)
    workspace = tmp_path / "workspace"
    workspace.joinpath(".pixi").mkdir(parents=True)
    (workspace / "pixi.toml").write_text(
        '[workspace]\nname = "test"\nchannels = []\nplatforms = []\n'
    )
    (workspace / ".pixi" / "config.toml").write_text('tls-root-certs = "webpki"\n')

    result = verify_cli_command(
        [pixi, "info", "--json"],
        env=env | {"PIXI_TLS_ROOT_CERTS": "system"},
        cwd=workspace,
    )
    info_data = json.loads(result.stdout)

    assert info_data["project_info"]["tls_root_certs"]["mode"] == "system"
    assert info_data["global_info"]["tls_root_certs"]["mode"] == "system"


@pytest.mark.skipif(
    platform.system() == "Windows",
    reason="fish, zsh and nushell are not available on Windows",
)
@pytest.mark.slow
@pytest.mark.parametrize(
    ("shell", "package", "parse_command"),
    [
        # `pixi completion` writes hand-rolled shell code for these three, so
        # each one has to at least parse in the shell it targets.
        ("fish", "fish", ["fish", "-c", "source {script}"]),
        ("zsh", "zsh", ["zsh", "-n", "{script}"]),
        ("nushell", "nushell", ["nu", "-c", "source {script}"]),
    ],
)
def test_completion_scripts_parse(
    pixi: Path,
    tmp_pixi_workspace: Path,
    shell: str,
    package: str,
    parse_command: list[str],
) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = f"""
[workspace]
name = "test"
channels = ["{CONDA_FORGE_CHANNEL}"]
platforms = ["{CURRENT_PLATFORM}"]
        """
    manifest.write_text(toml)
    verify_cli_command([pixi, "add", package, "--manifest-path", tmp_pixi_workspace])

    script = tmp_pixi_workspace / f"pixi-completion.{shell}"
    script.write_text(verify_cli_command([pixi, "completion", "--shell", shell]).stdout)

    verify_cli_command(
        [pixi, "run", "--manifest-path", tmp_pixi_workspace]
        + [word.format(script=script) for word in parse_command],
    )


def complete_in_zsh(pixi: Path, workspace: Path, line: str) -> str:
    """Type `line` in a real zsh with the generated completion loaded.

    Returns the resulting command line. `workspace` must already hold a
    manifest.

    Whether a candidate source is actually reached is invisible to the snapshot
    tests: a spec that names the helper the wrong way still looks right and just
    silently falls back to completing files.
    """
    # zsh autoloads the script by file name, from a directory on `fpath`.
    completion_dir = workspace / "completions"
    completion_dir.mkdir()
    completion_dir.joinpath("_pixi").write_text(
        verify_cli_command([pixi, "completion", "--shell", "zsh"]).stdout
    )

    probe = repo_root() / "tests" / "scripts" / "zsh-completion-probe.zsh"
    probe_arguments = [str(probe), str(completion_dir), str(workspace), line]
    command: list[Path | str]
    if platform.system() == "Darwin":
        # conda-forge's macOS zsh is built without loadable modules, so it
        # cannot `zmodload zsh/zpty`. The system zsh can, and the probe shell
        # needs nothing from the workspace.
        command = ["/bin/zsh", *probe_arguments]
    else:
        # Elsewhere the shell comes from the workspace, so the test does not
        # depend on the host having a zsh at all.
        verify_cli_command([pixi, "add", "zsh", "--manifest-path", workspace])
        command = [pixi, "run", "--manifest-path", workspace, "zsh", *probe_arguments]

    return verify_cli_command(
        command,
        # The completion script shells out to bare `pixi`.
        env={"PATH": f"{pixi.parent.resolve()}{os.pathsep}{os.environ['PATH']}"},
    ).stdout.strip()


@pytest.mark.slow
@pytest.mark.skipif(platform.system() == "Windows", reason="zsh and zpty are not available")
@pytest.mark.parametrize(
    ("line", "expected"),
    [
        # `--environment` and `--platform` reach the helper through `_arguments`,
        # which invokes an action with its own `compadd` options prepended --
        # something only a real shell exercises.
        ("pixi run -e te", "pixi run -e test"),
        ("pixi run -p osx-a", "pixi run -p osx-arm64"),
        ("pixi task add t --depends-on he", "pixi task add t --depends-on hello"),
        # Task names belong to the positional argument of `pixi run` -- there
        # they complete, and as the value of one of its options they must not:
        # `he` after `-e` matches no environment and so completes to nothing.
        ("pixi run he", "pixi run hello"),
        ("pixi run -e he", "pixi run -e he"),
        # `pixi init -p` names a platform the workspace does not have yet, so it
        # offers nothing -- not the `tea.txt` the shell default would find.
        ("pixi init -p tea", "pixi init -p tea"),
        # Below `pixi global` the helper has to defer to the default completion,
        # which here means the file `tea.txt` rather than the `test` environment.
        ("pixi global install -e tea", "pixi global install -e tea.txt"),
    ],
)
def test_zsh_completion_offers_workspace_names(
    pixi: Path, tmp_pixi_workspace: Path, line: str, expected: str
) -> None:
    # `osx-arm64` gives `-p` something to complete that is not the host, but on
    # an osx-arm64 host naming it twice is a duplicate platform and rejected.
    platforms = ", ".join(f'"{name}"' for name in sorted({CURRENT_PLATFORM, "osx-arm64"}))
    tmp_pixi_workspace.joinpath("pixi.toml").write_text(f"""
[workspace]
name = "test"
channels = ["{CONDA_FORGE_CHANNEL}"]
platforms = [{platforms}]

[tasks]
hello = "echo hello"

[environments]
test = []
""")
    # `tea.txt` is what the `pixi global` case must fall back to, and it also
    # keeps `te` from being a unique file prefix in the other cases.
    tmp_pixi_workspace.joinpath("tea.txt").touch()

    assert complete_in_zsh(pixi, tmp_pixi_workspace, line) == expected


@pytest.mark.slow
@pytest.mark.skipif(platform.system() == "Windows", reason="zsh and zpty are not available")
def test_zsh_completion_offers_run_flags_without_tasks(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """`pixi run` must keep completing its own flags when there are no tasks.

    Task completion is bolted onto the `run` arm by hand, so an empty task list
    must not cost the arm the option completion `_arguments` gives every other
    subcommand.
    """
    tmp_pixi_workspace.joinpath("pixi.toml").write_text(f"""
[workspace]
name = "test"
channels = ["{CONDA_FORGE_CHANNEL}"]
platforms = ["{CURRENT_PLATFORM}"]
""")

    assert complete_in_zsh(pixi, tmp_pixi_workspace, "pixi run --froz") == "pixi run --frozen"


@pytest.mark.slow
def test_frozen_no_install_invariant(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Test that --frozen --no-install maintains lock file invariant and keeps conda-meta empty.
    This test is made up out of two parts:

    1. This test verifies that when using --frozen --no-install flags together, the pixi.lock
    file does not change and the conda-meta directory stays empty across all commands that
    support these flags.
    2. It discovers all documented commands that support both --frozen and --no-install flags
    and checks that they are included in the test. If any command is missing, it fails
    with a message to add it to the test list.
    """
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    lock_file_path = tmp_pixi_workspace / "pixi.lock"
    conda_meta_path = tmp_pixi_workspace / ".pixi" / "envs" / "default" / "conda-meta"

    # Common flags for frozen no-install operations
    frozen_no_install_flags: list[str | Path] = [
        "--manifest-path",
        manifest_path,
        "--frozen",
        "--no-install",
    ]

    # Create a new project with bzip2 (lightweight package)
    verify_cli_command([pixi, "init", tmp_pixi_workspace])
    # Add bzip2 package to keep installation time low
    verify_cli_command([pixi, "add", "--manifest-path", manifest_path, "bzip2"])

    recipe_path = tmp_pixi_workspace / "recipe.yaml"
    recipe_path.write_text(
        """recipe:
  name: frozen_no_install_build
  version: "0.1.0"

outputs:
  - package:
      name: frozen_no_install_build
    build:
      script:
        - if: win
          then:
            - if not exist %PREFIX%\\bin mkdir %PREFIX%\\bin
            - echo @echo off > %PREFIX%\\bin\\frozen_no_install_build.bat
            - echo echo Hello from frozen_no_install_build >> %PREFIX%\\bin\\frozen_no_install_build.bat
          else:
            - mkdir -p $PREFIX/bin
            - echo "#!/usr/bin/env bash" > $PREFIX/bin/frozen_no_install_build
            - echo "echo Hello from frozen_no_install_build" >> $PREFIX/bin/frozen_no_install_build
            - chmod +x $PREFIX/bin/frozen_no_install_build
"""
    )

    manifest_data = tomli.loads(manifest_path.read_text())
    workspace_table = manifest_data.setdefault("workspace", {})
    preview_list = workspace_table.setdefault("preview", [])
    if "pixi-build" not in preview_list:
        preview_list.append("pixi-build")

    dependencies = manifest_data.setdefault("dependencies", {})
    dependencies.pop("frozen_no_install_build", None)

    package_table = manifest_data.setdefault("package", {})
    package_table["name"] = "frozen_no_install_build"
    package_table["version"] = "0.1.0"
    build_table = package_table.setdefault("build", {})
    backend_table = build_table.setdefault("backend", {})
    backend_table["name"] = "pixi-build-rattler-build"
    backend_table["version"] = "*"
    backend_table["channels"] = [
        "https://prefix.dev/pixi-build-backends",
        "https://prefix.dev/conda-forge",
    ]

    manifest_path.write_text(tomli_w.dumps(manifest_data))

    verify_cli_command([pixi, "lock", "--manifest-path", manifest_path])

    script_path = tmp_pixi_workspace / "frozen_no_install.py"
    script_path.write_text(
        f'''# /// script
# requires-python = ">=3.11"
# dependencies = []
#
# [tool.pixi.workspace]
# channels = ["{CONDA_FORGE_CHANNEL}"]
#
# [tool.pixi.dependencies]
# ///
print("script")
'''
    )
    verify_cli_command([pixi, "lock", "--script", script_path])
    verify_cli_command([pixi, "run", "--script", script_path], stdout_contains="script")
    script_lock_path = script_path.with_name(f"{script_path.name}.pixi.lock")
    original_script_lock_content = script_lock_path.read_text()

    # Create a simple environment.yml file for import testing
    simple_env_yml = tmp_pixi_workspace / "simple_env.yml"
    simple_env_yml.write_text("""name: simple-env
channels:
  - conda-forge
dependencies:
  - sdl2
""")

    # Store the original lock file content
    original_lock_content = lock_file_path.read_text()

    # Remove conda-meta folder to simulate something that would normally trigger an install
    if conda_meta_path.exists():
        shutil.rmtree(conda_meta_path)

    # Helper function to check if the invariants hold after a command execution
    def check_invariants(command_name: str) -> None:
        # Check that lock file hasn't changed
        current_lock_content = lock_file_path.read_text()
        assert current_lock_content == original_lock_content, (
            f"Lockfile changed after {command_name} with --frozen --no-install"
        )
        assert script_lock_path.read_text() == original_script_lock_content, (
            f"Script lockfile changed after {command_name} with --frozen --no-install"
        )

        # Check that conda-meta directory stays empty/non-existent
        assert not conda_meta_path.exists() or not any(conda_meta_path.iterdir()), (
            f"conda-meta directory not empty after {command_name} with --frozen --no-install"
        )

    # Test commands that properly respect --frozen --no-install
    # Define commands as (command_parts, additional_args, command_name_for_invariants)
    commands_to_test: list[tuple[list[str], list[str], str]] = [
        # Let's start with adding a workspace channel because that would trigger a re-solve in most cases
        # Don't move this!
        (
            ["workspace", "channel", "add"],
            ["https://prefix.dev/bioconda"],
            "pixi workspace channel add",
        ),
        (
            ["workspace", "channel", "prepend"],
            ["https://prefix.dev/bioconda"],
            "pixi workspace channel prepend",
        ),
    ]
    commands_to_test += [
        (["list"], [], "pixi list"),
        (["tree"], [], "pixi tree"),
        (["shell-hook"], [], "pixi shell-hook"),
        # Special case: pixi shell uses --locked instead of --frozen and expects failure
        (["shell"], [], "pixi shell"),
        # Test manifest modifications with --frozen --no-install (these should work)
        # Note: These modify manifest but not lock file due to --frozen
        (["add"], ["python"], "pixi add"),
        (["remove"], ["python"], "pixi remove"),
        (["run"], ["echo", "test"], "pixi run"),
        (["run", "--script", str(script_path)], [], "pixi run --script"),
        (["add", "--script", str(script_path)], ["bzip2"], "pixi add --script"),
        (["remove", "--script", str(script_path)], ["bzip2"], "pixi remove --script"),
        # Export commands - use temporary directory
        (
            ["workspace", "export", "conda-explicit-spec"],
            [str(tmp_pixi_workspace / "export_test")],
            "pixi workspace export conda-explicit-spec",
        ),
        (
            ["workspace", "export", "conda-explicit-spec", "--sha256"],
            [str(tmp_pixi_workspace / "export_test_sha256")],
            "pixi workspace export conda-explicit-spec --sha256",
        ),
        (
            ["workspace", "exclude-newer", "set"],
            ["7d"],
            "pixi workspace exclude-newer set",
        ),
        (
            ["workspace", "exclude-newer", "exempt"],
            ["python"],
            "pixi workspace exclude-newer exempt",
        ),
        (
            ["workspace", "exclude-newer", "unexempt"],
            ["python"],
            "pixi workspace exclude-newer unexempt",
        ),
        (
            ["workspace", "exclude-newer", "unset"],
            [],
            "pixi workspace exclude-newer unset",
        ),
        # Upgrade commands
        (["upgrade"], [], "pixi upgrade"),
        # Pixi publish (builds and uploads)
        (["publish", "--target-channel", "https://prefix.dev/test-channel"], [], "pixi publish"),
        # pixi build has been removed; the stub still accepts --frozen/--no-install
        (["build"], [], "pixi build"),
    ]
    # This command needs to stay last so we always have something that requires a re-solve
    # Dont move this!
    commands_to_test.append(
        (
            ["workspace", "channel", "remove"],
            ["https://prefix.dev/bioconda"],
            "pixi workspace channel remove",
        )
    )

    # Execute all commands and check invariants
    for command_parts, additional_args, command_name in commands_to_test:
        if command_name == "pixi shell":
            # Special case: shell uses --locked instead of --frozen and expects failure
            verify_cli_command(
                [pixi, "shell", "--manifest-path", manifest_path, "--locked", "--no-install"],
                expected_exit_code=ExitCode.FAILURE,
            )
        elif command_name == "pixi build":
            # pixi build is a deprecation shim that delegates to pixi publish
            # with target_dir=".". It builds into the workspace directory and
            # uses ephemeral environments, so it does not touch the workspace
            # lock file or conda-meta -- the invariants still hold.
            verify_cli_command(
                [pixi, "build", "--path", manifest_path, "--frozen", "--no-install"],
            )
        elif command_name == "pixi publish":
            # Special case: publish uses --path instead of --manifest-path
            verify_cli_command(
                [
                    pixi,
                    "publish",
                    "--path",
                    manifest_path,
                    "--target-channel",
                    "https://prefix.dev/test-channel",
                ],
                expected_exit_code=ExitCode.FAILURE,
            )
        elif "--script" in command_parts:
            # Script commands operate on inline metadata rather than a workspace
            # manifest, so --manifest-path does not apply.
            verify_cli_command([pixi, *command_parts, "--frozen", "--no-install", *additional_args])
        else:
            verify_cli_command([pixi, *command_parts, *frozen_no_install_flags, *additional_args])
        check_invariants(command_name)

    # Discover all commands that support --frozen and --no-install flags
    supported_commands = find_commands_supporting_frozen_and_no_install()

    # Extract commands being tested from the test list
    tested_commands = {command_name for _, _, command_name in commands_to_test}

    # Find commands that support the flags but aren't being tested
    missing_commands = set(supported_commands) - tested_commands

    if missing_commands:
        missing_list = "\n  - ".join(sorted(missing_commands))
        pytest.fail(
            f"""Found {len(missing_commands)} command(s) that support --frozen --no-install\
but are not included in the test:\n  - {missing_list}\n
Please add these commands to the commands_to_test list in test_frozen_no_install_invariant\
to ensure comprehensive coverage.
If you get here you know all commands that *are* supported correctly listen to --frozen and --no-install flags."""
        )


@pytest.mark.slow
def test_quiet_flag_with_rust_log_env(
    pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str
) -> None:
    """
    Test that the --quiet flag works correctly even when RUST_LOG environment
    variable is set. This ensures CLI flags take precedence over env vars.
    """
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    # Create a new project
    verify_cli_command([pixi, "init", "--channel", dummy_channel_1, tmp_pixi_workspace])

    # Run pixi add with --quiet and RUST_LOG=info set
    # With --quiet, we should NOT see INFO level logs even though RUST_LOG=info is set
    verify_cli_command(
        [pixi, "add", "--manifest-path", manifest_path, "--no-install", "--quiet", "dummy-a"],
        env={"RUST_LOG": "info"},
        stderr_excludes="INFO",  # Should not see INFO logs with --quiet
    )


@pytest.mark.slow
def test_add_url_no_channel(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """
    Check that a helpful error message is raised when attempting to
    add a `url::pkg` where `url` is not a channel of the workspace.
    """

    verify_cli_command([pixi, "init", tmp_pixi_workspace])

    # helpful error for missing channel
    verify_cli_command(
        [
            pixi,
            "add",
            "https://repo.prefix.dev/bioconda::snakemake-minimal",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="pixi workspace channel add https://repo.prefix.dev/bioconda",
    )

    verify_cli_command(
        [
            pixi,
            "workspace",
            "channel",
            "add",
            "https://repo.prefix.dev/bioconda",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
    )
    # successful after adding the channel
    verify_cli_command(
        [
            pixi,
            "add",
            "https://repo.prefix.dev/bioconda::snakemake-minimal",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
        stderr_contains="Added https://repo.prefix.dev/bioconda::snakemake-minimal",
    )

    # no message for initially unused feature...
    verify_cli_command(
        [
            pixi,
            "add",
            "https://conda.anaconda.org/conda-forge::xz",
            "--feature=prefix",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
    )
    verify_cli_command(
        [
            pixi,
            "workspace",
            "environment",
            "add",
            "prefix",
            "--feature=prefix",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
    )
    # ...but decent message on install:
    verify_cli_command(
        [
            pixi,
            "install",
            "--environment=prefix",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="unavailable channel 'https://conda.anaconda.org/conda-forge/'",
    )
    # and helpful message now feature is used:
    verify_cli_command(
        [
            pixi,
            "add",
            "https://conda.anaconda.org/conda-forge::libzlib",
            "--feature=prefix",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="pixi workspace channel add https://conda.anaconda.org/conda-forge",
    )

    verify_cli_command(
        [
            pixi,
            "workspace",
            "channel",
            "add",
            "--feature=prefix",
            "https://conda.anaconda.org/conda-forge",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
    )
    # successful after adding the channel
    verify_cli_command(
        [
            pixi,
            "install",
            "--environment=prefix",
            "--manifest-path",
            tmp_pixi_workspace,
        ],
        stderr_contains="The prefix environment has been installed",
    )


def test_add_to_unused_feature_warns(
    pixi: Path, tmp_pixi_workspace: Path, multiple_versions_channel_1: str
) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    verify_cli_command([pixi, "init", "--channel", multiple_versions_channel_1, tmp_pixi_workspace])

    # The feature is not part of any environment, so the dependency cannot be
    # pinned to a solved version and stays `*`.
    verify_cli_command(
        [pixi, "add", "--manifest-path", manifest_path, "--feature", "test", "package"],
        stderr_contains=[
            "not used in any environment",
            "pixi workspace environment add <environment> --feature test",
            "pixi upgrade --feature test package",
        ],
    )
    parsed_manifest = tomli.loads(manifest_path.read_text())
    assert parsed_manifest["feature"]["test"]["dependencies"]["package"] == "*"

    # Once the feature is part of an environment, the dependency is pinned and
    # no warning is shown.
    verify_cli_command(
        [
            pixi,
            "workspace",
            "environment",
            "add",
            "--manifest-path",
            manifest_path,
            "test-env",
            "--feature",
            "test",
        ],
    )
    verify_cli_command(
        [pixi, "add", "--manifest-path", manifest_path, "--feature", "test", "package2"],
        stderr_excludes="not used in any environment",
    )
    parsed_manifest = tomli.loads(manifest_path.read_text())
    assert parsed_manifest["feature"]["test"]["dependencies"]["package2"] == ">=0.2.0,<0.3"

    # Following the suggested upgrade command pins the wildcard dependency.
    verify_cli_command(
        [pixi, "upgrade", "--manifest-path", manifest_path, "--feature", "test", "package"],
    )
    parsed_manifest = tomli.loads(manifest_path.read_text())
    assert parsed_manifest["feature"]["test"]["dependencies"]["package"] == ">=0.2.0,<0.3"


def test_workspace_environment_add_skips_unused_feature_warning(
    pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str
) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    verify_cli_command([pixi, "init", "--channel", dummy_channel_1, tmp_pixi_workspace])
    manifest_path.write_text(
        manifest_path.read_text()
        + """
[feature.test.dependencies]
dummy-a = "*"
"""
    )

    # Other commands warn about the unused feature...
    verify_cli_command(
        [pixi, "workspace", "environment", "list", "--manifest-path", manifest_path],
        stderr_contains="not used in any environment",
    )

    # ...but the command that puts the feature into an environment does not.
    verify_cli_command(
        [
            pixi,
            "workspace",
            "environment",
            "add",
            "--manifest-path",
            manifest_path,
            "test-env",
            "--feature",
            "test",
        ],
        stderr_excludes="not used in any environment",
    )
    parsed_manifest = tomli.loads(manifest_path.read_text())
    assert parsed_manifest["environments"]["test-env"] == ["test"]


def test_workspace_feature_remove_missing(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    verify_cli_command([pixi, "init", tmp_pixi_workspace])
    before = manifest_path.read_text()

    verify_cli_command(
        [pixi, "workspace", "feature", "remove", "--manifest-path", manifest_path, "nosuch"],
        ExitCode.FAILURE,
        stderr_contains="feature 'nosuch' does not exist",
        stderr_excludes="Removed feature",
    )
    assert manifest_path.read_text() == before


def test_workspace_activation(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    manifest_path.write_text(EMPTY_BOILERPLATE_PROJECT)
    (tmp_pixi_workspace / "setup.sh").write_text("")

    def manifest() -> dict:
        return tomli.loads(manifest_path.read_text())

    def activation(*args: str | Path) -> list[str | Path]:
        return [pixi, "workspace", "--manifest-path", manifest_path, "activation", *args]

    # Add activation scripts; re-adding an existing one is a no-op.
    verify_cli_command(
        activation("script", "add", "setup.sh"),
        stderr_contains="Added activation script 'setup.sh'",
    )
    # `scripts` is an alias for `script`.
    verify_cli_command(activation("scripts", "add", "other.sh", "setup.sh"))
    assert manifest()["activation"]["scripts"] == ["setup.sh", "other.sh"]

    # Prepend moves an existing script to the front.
    verify_cli_command(
        activation("script", "prepend", "other.sh"),
        stderr_contains="Moved activation script 'other.sh' to the front",
    )
    assert manifest()["activation"]["scripts"] == ["other.sh", "setup.sh"]

    # Feature and target selectors, including globs and platform families.
    verify_cli_command(
        activation("script", "add", "cuda.sh", "--feature", "cuda", "--target", "cuda-*")
    )
    assert manifest()["feature"]["cuda"]["target"]["cuda-*"]["activation"]["scripts"] == ["cuda.sh"]
    verify_cli_command(activation("script", "add", "posix.sh", "--target", "unix"))
    assert manifest()["target"]["unix"]["activation"]["scripts"] == ["posix.sh"]

    # Environment variables; the value may contain `=`.
    verify_cli_command(
        activation("env", "set", "FOO=bar", "MY_VAR=with=equals"),
        stderr_contains='Set activation environment variable FOO="bar"',
    )
    assert manifest()["activation"]["env"] == {"FOO": "bar", "MY_VAR": "with=equals"}

    # Overwriting an existing variable.
    verify_cli_command(activation("env", "set", "FOO=baz"))
    assert manifest()["activation"]["env"]["FOO"] == "baz"

    # An `--environment` edit is written inline on the environment.
    verify_cli_command(activation("env", "set", "DEV=1", "--environment", "dev"))
    assert manifest()["environments"]["dev"]["activation"]["env"]["DEV"] == "1"

    # Listing, including filters.
    verify_cli_command(
        activation("list"),
        stdout_contains=["setup.sh", "cuda.sh", "FOO", "DEV"],
    )
    verify_cli_command(
        activation("script", "list", "--feature", "cuda"),
        stdout_contains="cuda.sh",
        stdout_excludes=["setup.sh", "FOO"],
    )
    verify_cli_command(
        activation("env", "list", "--environment", "dev"),
        stdout_contains="DEV",
        stdout_excludes="cuda.sh",
    )
    verify_cli_command(
        activation("list", "--target", "unix"),
        stdout_contains="posix.sh",
        stdout_excludes="setup.sh",
    )

    # Removing an entry that does not exist fails with a clear error.
    verify_cli_command(
        activation("env", "remove", "MISSING"),
        ExitCode.FAILURE,
        stderr_contains="'MISSING' was not found",
    )
    verify_cli_command(
        activation("script", "remove", "missing.sh", "--feature", "cuda", "--target", "cuda-*"),
        ExitCode.FAILURE,
        stderr_contains="'missing.sh' was not found",
    )

    # Removing the last entries cleans up the emptied activation tables.
    verify_cli_command(activation("env", "remove", "FOO", "MY_VAR"))
    verify_cli_command(activation("script", "remove", "other.sh", "setup.sh"))
    assert "activation" not in manifest()
    verify_cli_command(
        activation("script", "remove", "cuda.sh", "--feature", "cuda", "--target", "cuda-*")
    )
    assert "activation" not in manifest().get("feature", {}).get("cuda", {}).get("target", {}).get(
        "cuda-*", {}
    )


def test_workspace_activation_cleanup_safety(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Removal cleanup must never leave a manifest pixi cannot load."""
    manifest_path = tmp_pixi_workspace / "pixi.toml"

    def manifest() -> dict:
        return tomli.loads(manifest_path.read_text())

    def activation(*args: str | Path) -> list[str | Path]:
        return [pixi, "workspace", "--manifest-path", manifest_path, "activation", *args]

    # A feature that is still referenced by an environment must stay declared
    # after its last activation entry is removed.
    manifest_path.write_text(
        EMPTY_BOILERPLATE_PROJECT
        + '\n[feature.f.activation]\nscripts = ["s.sh"]\n\n[environments]\ne = ["f"]\n'
    )
    verify_cli_command(activation("script", "remove", "s.sh", "--feature", "f"))
    assert manifest()["feature"]["f"] == {}
    assert manifest()["environments"]["e"] == ["f"]
    verify_cli_command(activation("list"))  # the workspace still loads

    # An unreferenced feature is dropped entirely, so add-then-remove round
    # trips without leaving a stub.
    manifest_path.write_text(EMPTY_BOILERPLATE_PROJECT)
    verify_cli_command(activation("script", "add", "x.sh", "--feature", "tmp"))
    verify_cli_command(activation("script", "remove", "x.sh", "--feature", "tmp"))
    assert "feature" not in manifest()

    # An environment table with only `no-default-feature` left would be
    # rejected by the manifest parser; the cleanup adds `features = []`.
    manifest_path.write_text(
        EMPTY_BOILERPLATE_PROJECT
        + '\n[environments.dev]\nno-default-feature = true\n\n[environments.dev.activation]\nscripts = ["d.sh"]\n'
    )
    verify_cli_command(activation("script", "remove", "d.sh", "--environment", "dev"))
    assert manifest()["environments"]["dev"] == {"no-default-feature": True, "features": []}
    verify_cli_command(activation("list"))

    # An environment declared as `prod = []` survives a set/remove round trip.
    manifest_path.write_text(EMPTY_BOILERPLATE_PROJECT + "\n[environments]\nprod = []\n")
    verify_cli_command(activation("env", "set", "X=1", "--environment", "prod"))
    verify_cli_command(activation("env", "remove", "X", "--environment", "prod"))
    assert manifest()["environments"]["prod"] == {"features": []}

    # The same holds for an environment `env set -e` created implicitly: the
    # activation entry is removed but the environment itself stays declared —
    # deleting it as a whole is `pixi workspace environment remove`'s job.
    manifest_path.write_text(EMPTY_BOILERPLATE_PROJECT)
    verify_cli_command(activation("env", "set", "bla=1", "--environment", "yes"))
    verify_cli_command(activation("env", "remove", "bla", "--environment", "yes"))
    assert manifest()["environments"]["yes"] == {"features": []}
    verify_cli_command(activation("list"))

    # An environment whose only content was its activation keeps a declaration.
    manifest_path.write_text(
        EMPTY_BOILERPLATE_PROJECT + '\n[environments.dev.activation.env]\nA = "1"\n'
    )
    verify_cli_command(activation("env", "remove", "A", "--environment", "dev"))
    assert manifest()["environments"]["dev"] == {"features": []}
    verify_cli_command(activation("list"))


def test_workspace_activation_input_validation(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    manifest_path.write_text(
        EMPTY_BOILERPLATE_PROJECT + '\n[activation.env]\nOK = "1"\n\n[environments]\ndev = []\n'
    )

    def activation(*args: str | Path) -> list[str | Path]:
        return [pixi, "workspace", "--manifest-path", manifest_path, "activation", *args]

    # Keys that are not valid environment variable names are rejected:
    # activation `export`s them under the platform shell, where they error or
    # silently set a different variable.
    for bad in ["MY VAR=x", "MY-VAR=x", "1BAD=x"]:
        verify_cli_command(
            activation("env", "set", bad),
            ExitCode.INCORRECT_USAGE,
            stderr_contains="not a valid environment variable name",
        )
    verify_cli_command(activation("env", "set", "GOOD_1=x"))

    # Empty script paths and feature names are rejected.
    verify_cli_command(
        activation("script", "add", ""),
        ExitCode.INCORRECT_USAGE,
        stderr_contains="may not be empty",
    )
    verify_cli_command(
        activation("script", "add", "x.sh", "--feature", ""),
        ExitCode.INCORRECT_USAGE,
        stderr_contains="may not be empty",
    )

    # Removal errors are phrased in terms of what the user passed.
    verify_cli_command(
        activation("env", "remove", "K", "--environment", "nosuchenv"),
        ExitCode.FAILURE,
        stderr_contains="the environment 'nosuchenv' does not exist",
    )
    verify_cli_command(
        activation("env", "remove", "K", "--environment", "dev"),
        ExitCode.FAILURE,
        stderr_contains="no activation environment variables are defined for environment 'dev'",
    )
    verify_cli_command(
        activation("script", "remove", "x.sh", "--feature", "nosuchfeat"),
        ExitCode.FAILURE,
        stderr_contains="the feature 'nosuchfeat' does not exist",
    )

    # The list filters validate the feature name and scope the empty message.
    verify_cli_command(
        activation("list", "--feature", "nope"),
        ExitCode.FAILURE,
        stderr_contains="the feature 'nope' does not exist",
    )
    verify_cli_command(
        activation("env", "list", "--target", "win"),
        stdout_contains="for the given filter",
    )
