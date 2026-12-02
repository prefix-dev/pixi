import hashlib
import platform
from abc import ABC, abstractmethod
from dataclasses import dataclass
from pathlib import Path
from typing import override

import pytest
import tomli
import tomli_w

from ..common import CURRENT_PLATFORM, ExitCode, verify_cli_command


@dataclass
class SetupData:
    pixi_home: Path
    data_home: Path
    env: dict[str, str]


@pytest.fixture
def setup_data(tmp_path: Path) -> SetupData:
    pixi_home = tmp_path / "pixi_home"
    data_home = tmp_path / "data_home"
    env = {
        "PIXI_HOME": str(pixi_home),
        "HOME": str(data_home),  # Used for macOS and Linux
        # menuinst follows XDG on Linux and falls back to $HOME/.local/share only when
        # XDG_DATA_HOME is unset, so override it explicitly to keep the shortcut inside
        # the per-test data_home.
        "XDG_DATA_HOME": str(data_home / ".local" / "share"),
        # The freedesktop platform writes to `$XDG_CONFIG_HOME/environment.d`
        "XDG_CONFIG_HOME": str(data_home / ".config"),
        "MENUINST_FAKE_DIRECTORIES": str(data_home),  # Used for Windows
    }
    return SetupData(pixi_home=pixi_home, data_home=data_home, env=env)


class PlatformConfig(ABC):
    @abstractmethod
    def shortcut_path(self, data_home: Path, name: str) -> Path:
        pass

    @abstractmethod
    def shortcut_exists(self, data_home: Path, name: str) -> bool:
        """Given the name of a shortcut, return whether it exists or not."""

    @abstractmethod
    def get_shortcut_content_hash(self, data_home: Path, name: str) -> str:
        """Get a hash of the shortcut content for comparison. Raises FileNotFoundError if shortcut doesn't exist."""


class LinuxConfig(PlatformConfig):
    @override
    def shortcut_path(self, data_home: Path, name: str) -> Path:
        return data_home / ".local" / "share" / "applications" / f"{name}_{name}.desktop"

    @override
    def shortcut_exists(self, data_home: Path, name: str) -> bool:
        return self.shortcut_path(data_home, name).is_file()

    @override
    def get_shortcut_content_hash(self, data_home: Path, name: str) -> str:
        shortcut_file = self.shortcut_path(data_home, name)
        if not shortcut_file.is_file():
            raise FileNotFoundError(
                f"Shortcut file {shortcut_file} does not exist or is not a file"
            )
        return hashlib.sha256(shortcut_file.read_bytes()).hexdigest()


class MacOSConfig(PlatformConfig):
    @override
    def shortcut_path(self, data_home: Path, name: str) -> Path:
        return data_home / "Applications" / f"{name}.app"

    @override
    def shortcut_exists(self, data_home: Path, name: str) -> bool:
        return self.shortcut_path(data_home, name).is_dir()

    @override
    def get_shortcut_content_hash(self, data_home: Path, name: str) -> str:
        shortcut_dir = self.shortcut_path(data_home, name)
        if not shortcut_dir.is_dir():
            raise FileNotFoundError(
                f"Shortcut directory {shortcut_dir} does not exist or is not a directory"
            )

        # Hash all files in the .app directory recursively
        hash_md5 = hashlib.sha256()
        for file_path in sorted(shortcut_dir.rglob("*")):
            if file_path.is_file():
                hash_md5.update(file_path.read_bytes())
        return hash_md5.hexdigest()


class WindowsConfig(PlatformConfig):
    @override
    def shortcut_path(self, data_home: Path, name: str) -> Path:
        return data_home / "Desktop" / f"{name}.lnk"

    @override
    def shortcut_exists(self, data_home: Path, name: str) -> bool:
        return self.shortcut_path(data_home, name).is_file()

    @override
    def get_shortcut_content_hash(self, data_home: Path, name: str) -> str:
        shortcut_file = self.shortcut_path(data_home, name)
        if not shortcut_file.is_file():
            raise FileNotFoundError(
                f"Shortcut file {shortcut_file} does not exist or is not a file"
            )
        return hashlib.sha256(shortcut_file.read_bytes()).hexdigest()


def get_platform_config(platform: str) -> PlatformConfig:
    if platform.startswith("linux-"):
        return LinuxConfig()
    elif platform in {"osx-arm64", "osx64"}:
        return MacOSConfig()
    elif platform == "win-64":
        return WindowsConfig()
    else:
        raise ValueError(f"Unsupported platform: {platform}")


def verify_shortcuts_exist(
    data_home: Path,
    shortcut_names: list[str],
    expected_exists: bool,
) -> None:
    """Verify if the specified shortcuts exist or not on the given system."""
    # Using the key to get the platform-specific configuration, to force a KeyError if the key is not found
    system = CURRENT_PLATFORM
    config = get_platform_config(system)
    for name in shortcut_names:
        assert config.shortcut_exists(data_home, name) == expected_exists, (
            f"Shortcut '{name}' {'should' if expected_exists else 'should not'} exist on {system}"
        )


def get_shortcut_content_hash(data_home: Path, name: str) -> str:
    """Get the hash of a shortcut's content for the current platform."""
    system = CURRENT_PLATFORM
    config = get_platform_config(system)
    return config.get_shortcut_content_hash(data_home, name)


def test_sync_creation_and_removal(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    """Test shortcut creation and removal with sync."""

    # Setup manifest with given shortcuts
    manifests = setup_data.pixi_home.joinpath("manifests")
    manifests.mkdir(parents=True)
    manifest = manifests.joinpath("pixi-global.toml")
    toml = f"""
    [envs.test]
    channels = ["{shortcuts_channel_1}"]
    dependencies = {{ pixi-editor = "*" }}
    """
    manifest.write_text(toml)

    # Verify no shortcuts exist after sync
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=False)

    parsed_toml = tomli.loads(toml)
    parsed_toml["envs"]["test"]["shortcuts"] = ["pixi-editor"]
    manifest.write_text(tomli_w.dumps(parsed_toml))

    # # Run sync and verify
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)

    # test removal of shortcuts
    del parsed_toml["envs"]["test"]["shortcuts"]
    manifest.write_text(tomli_w.dumps(parsed_toml))
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=False)


def test_sync_empty_shortcut_list(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    # Setup manifest with given shortcuts
    manifests = setup_data.pixi_home.joinpath("manifests")
    manifests.mkdir(parents=True)
    manifest = manifests.joinpath("pixi-global.toml")
    toml = f"""
    [envs.test]
    channels = ["{shortcuts_channel_1}"]
    dependencies = {{ pixi-editor = "*" }}
    shortcuts = ["pixi-editor"]
    """
    manifest.write_text(toml)

    # Run sync and verify
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)

    # Set shortcuts to empty list
    parsed_toml = tomli.loads(toml)
    parsed_toml["envs"]["test"]["shortcuts"] = []
    manifest.write_text(tomli_w.dumps(parsed_toml))
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=False)


def test_sync_removing_environment(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    # Setup manifest with given shortcuts
    manifests = setup_data.pixi_home.joinpath("manifests")
    manifests.mkdir(parents=True)
    manifest = manifests.joinpath("pixi-global.toml")
    toml = f"""
    [envs.test]
    channels = ["{shortcuts_channel_1}"]
    dependencies = {{ pixi-editor = "*" }}
    shortcuts = ["pixi-editor"]
    """
    manifest.write_text(toml)

    # Run sync and verify
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)

    # Remove environment
    parsed_toml = tomli.loads(toml)
    del parsed_toml["envs"]["test"]
    manifest.write_text(tomli_w.dumps(parsed_toml))
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=False)


def test_sync_duplicate_shortcuts(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    """Test shortcut creation and removal with sync."""

    # Setup manifest with given shortcuts
    manifests = setup_data.pixi_home.joinpath("manifests")
    manifests.mkdir(parents=True)
    manifest = manifests.joinpath("pixi-global.toml")
    toml = f"""
    [envs.test1]
    channels = ["{shortcuts_channel_1}"]
    dependencies = {{ pixi-editor = "*" }}
    shortcuts = ["pixi-editor"]

    [envs.test2]
    channels = ["{shortcuts_channel_1}"]
    dependencies = {{ pixi-editor = "*" }}
    shortcuts = ["pixi-editor"]
    """
    manifest.write_text(toml)

    # Verify no shortcuts exist after sync
    verify_cli_command(
        [pixi, "global", "sync"],
        ExitCode.FAILURE,
        env=setup_data.env,
        stderr_contains="Duplicated shortcut names found: pixi-editor",
    )


def test_sync_unavailable_shortcuts(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    """Test shortcut creation and removal with sync."""

    # Setup manifest with given shortcuts
    manifests = setup_data.pixi_home.joinpath("manifests")
    manifests.mkdir(parents=True)
    manifest = manifests.joinpath("pixi-global.toml")
    toml = f"""
    [envs.test1]
    channels = ["{shortcuts_channel_1}"]
    dependencies = {{ pixi-editor = "*" }}
    shortcuts = ["unavailable-shortcut"]
    """
    manifest.write_text(toml)

    # Verify no shortcuts exist after sync
    verify_cli_command(
        [pixi, "global", "sync"],
        ExitCode.FAILURE,
        env=setup_data.env,
        stderr_contains="the following shortcuts are requested but not available: unavailable-shortcut",
    )


def test_install_simple(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    """Test shortcut creation with install."""

    # Verify no shortcuts exist after sync
    verify_cli_command(
        [pixi, "global", "install", "--channel", shortcuts_channel_1, "pixi-editor"],
        env=setup_data.env,
    )

    # Verify manifest
    manifest = setup_data.pixi_home.joinpath("manifests", "pixi-global.toml")
    parsed_toml = tomli.loads(manifest.read_text())
    assert parsed_toml["envs"]["pixi-editor"]["shortcuts"] == ["pixi-editor"]

    # Verify shortcut exists
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)


def test_install_no_shortcut(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    """Test shortcut creation with install where `--no-shortcut` was passed."""

    # Verify no shortcuts exist after sync
    verify_cli_command(
        [
            pixi,
            "global",
            "install",
            "--channel",
            shortcuts_channel_1,
            "--no-shortcut",
            "pixi-editor",
        ],
        env=setup_data.env,
    )

    # Verify manifest
    manifest = setup_data.pixi_home.joinpath("manifests", "pixi-global.toml")
    parsed_toml = tomli.loads(manifest.read_text())
    assert "shortcuts" not in parsed_toml["envs"]["pixi-editor"]

    # Verify shortcut does not exist
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=False)


def test_remove_shortcut(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    # Verify no shortcuts exist after sync
    verify_cli_command(
        [pixi, "global", "install", "--channel", shortcuts_channel_1, "pixi-editor"],
        env=setup_data.env,
    )

    # Verify manifest
    manifest = setup_data.pixi_home.joinpath("manifests", "pixi-global.toml")
    parsed_toml = tomli.loads(manifest.read_text())
    assert parsed_toml["envs"]["pixi-editor"]["shortcuts"] == ["pixi-editor"]

    # Verify shortcut exists
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)

    # Remove shortcut
    verify_cli_command(
        [pixi, "global", "shortcut", "remove", "pixi-editor"],
        env=setup_data.env,
    )

    # Verify removal from manifest
    parsed_toml = tomli.loads(manifest.read_text())
    assert parsed_toml["envs"]["pixi-editor"]["shortcuts"] != ["pixi-editor"]

    # Verify shortcut does not exist
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=False)


def test_add_shortcut(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    verify_cli_command(
        [
            pixi,
            "global",
            "install",
            "--no-shortcuts",
            "--channel",
            shortcuts_channel_1,
            "pixi-editor",
        ],
        env=setup_data.env,
    )

    # Verify manifest
    manifest = setup_data.pixi_home.joinpath("manifests", "pixi-global.toml")
    parsed_toml = tomli.loads(manifest.read_text())
    assert parsed_toml["envs"]["pixi-editor"].get("shortcuts") is None

    # Verify shortcut exists
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=False)

    # Add shortcut
    verify_cli_command(
        [pixi, "global", "shortcut", "add", "pixi-editor", "--environment", "pixi-editor"],
        env=setup_data.env,
    )

    # Verify addition to manifest
    parsed_toml = tomli.loads(manifest.read_text())
    assert parsed_toml["envs"]["pixi-editor"]["shortcuts"] == ["pixi-editor"]

    # Verify shortcut exists
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)


def test_update_installs_new_shortcuts(
    pixi: Path,
    setup_data: SetupData,
    shortcuts_channel_1: str,
) -> None:
    # Verify shortcuts exist after sync
    verify_cli_command(
        [
            pixi,
            "global",
            "install",
            "--channel",
            shortcuts_channel_1,
            "pixi-editor=1.0.0",
        ],
        env=setup_data.env,
    )
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)

    # Change version requirement to '*'
    manifests = setup_data.pixi_home.joinpath("manifests")
    manifest = manifests.joinpath("pixi-global.toml")
    manifest_dict = tomli.loads(manifest.read_text())
    manifest_dict["envs"]["pixi-editor"]["dependencies"]["pixi-editor"] = "*"
    manifest.write_text(tomli_w.dumps(manifest_dict))

    # Get initial hash before sync
    initial_hash = get_shortcut_content_hash(setup_data.data_home, "pixi-editor")

    # Run pixi sync (nothing should be updated here)
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)

    # Verify shortcut content is unchanged
    current_hash = get_shortcut_content_hash(setup_data.data_home, "pixi-editor")
    assert current_hash == initial_hash, "Shortcut content should remain unchanged after sync"

    # Run pixi update
    verify_cli_command([pixi, "global", "update"], env=setup_data.env)
    verify_shortcuts_exist(setup_data.data_home, ["pixi-editor"], expected_exists=True)

    # Verify shortcut content has changed after update
    updated_hash = get_shortcut_content_hash(setup_data.data_home, "pixi-editor")
    assert updated_hash != initial_hash, "Shortcut content should be updated after update command"


FREEDESKTOP_APP_ID = "dev.prefix.PixiApp"


def freedesktop_manifest(channel: str, env_names: list[str]) -> str:
    return "".join(
        f"""
[envs.{env_name}]
channels = ["{channel}"]
dependencies = {{ pixi-freedesktop-app = "*" }}
shortcuts = ["pixi-freedesktop-app"]
"""
        for env_name in env_names
    )


def freedesktop_export_dir(data_home: Path) -> Path:
    """The directory that freedesktop menu items are exported into in user mode."""
    return data_home / ".local" / "share" / "menuinst" / "exports" / "share"


def freedesktop_marker(path: Path) -> str | None:
    """Return the prefix named by the `X-Menuinst-Prefix` marker of an exported file."""
    if not path.is_file():
        return None
    for line in path.read_text().splitlines():
        line = line.removeprefix("# ")
        if line.startswith("X-Menuinst-Prefix="):
            return line.removeprefix("X-Menuinst-Prefix=")
    return None


@pytest.mark.skipif(platform.system() != "Linux", reason="freedesktop is only used on Linux")
def test_freedesktop_export_and_removal(
    pixi: Path,
    setup_data: SetupData,
    freedesktop_channel: str,
) -> None:
    """The desktop file shipped by the package is exported together with the
    files that belong to its app ID, and removed again with the shortcut."""
    manifests = setup_data.pixi_home.joinpath("manifests")
    manifests.mkdir(parents=True)
    manifest = manifests.joinpath("pixi-global.toml")
    manifest.write_text(freedesktop_manifest(freedesktop_channel, ["app"]))

    # The export directory is new in `XDG_DATA_DIRS`
    verify_cli_command(
        [pixi, "global", "sync"],
        env=setup_data.env,
        stderr_contains="appear after the next login",
    )

    prefix = setup_data.pixi_home / "envs" / "app"
    share = freedesktop_export_dir(setup_data.data_home)
    applications = share / "applications"

    # The export directory is added to `XDG_DATA_DIRS`
    environment_d = setup_data.data_home / ".config" / "environment.d" / "60-rattler-menuinst.conf"
    assert (
        'XDG_DATA_DIRS="${XDG_DATA_HOME:-$HOME/.local/share}/menuinst/exports/share:'
        in environment_d.read_text()
    )

    # Only the shipped desktop file is exported, the `linux` platform is ignored
    desktop_file = applications / f"{FREEDESKTOP_APP_ID}.desktop"
    assert sorted(p.name for p in applications.glob("*.desktop")) == [desktop_file.name]
    assert not list((setup_data.data_home / ".local" / "share" / "applications").glob("*.desktop"))
    assert not desktop_file.is_symlink()
    desktop = desktop_file.read_text()
    # `activate` is false and there is no precommand, so `Exec=` is kept
    assert "Exec=pixi-freedesktop-app %U" in desktop
    assert "Exec=pixi-freedesktop-app --new-window" in desktop
    assert "TryExec" not in desktop
    assert "Name[de]=Pixi-Anwendung" in desktop
    assert freedesktop_marker(desktop_file) == str(prefix)

    # The D-Bus service is rewritten after prefix replacement
    service = share / "dbus-1" / "services" / f"{FREEDESKTOP_APP_ID}.service"
    assert not service.is_symlink()
    assert f"{prefix}/bin/pixi-freedesktop-app --gapplication-service" in service.read_text()
    assert "SystemdService" not in service.read_text()
    assert freedesktop_marker(service) == str(prefix)

    # Linked files point into the prefix
    icons = share / "icons" / "hicolor" / "scalable" / "apps"
    icon = icons / f"{FREEDESKTOP_APP_ID}.svg"
    metainfo = share / "metainfo" / f"{FREEDESKTOP_APP_ID}.metainfo.xml"
    for path in [icon, metainfo]:
        assert path.is_symlink()
        assert path.resolve().is_relative_to(prefix.resolve())

    # Files of dependencies are not exported, even if they match the app ID
    assert not (icons / f"{FREEDESKTOP_APP_ID}-dependency.svg").exists()
    assert (
        prefix
        / "share"
        / "icons"
        / "hicolor"
        / "scalable"
        / "apps"
        / f"{FREEDESKTOP_APP_ID}-dependency.svg"
    ).is_file()

    # Removing the shortcut removes all exported files
    parsed_toml = tomli.loads(manifest.read_text())
    del parsed_toml["envs"]["app"]["shortcuts"]
    manifest.write_text(tomli_w.dumps(parsed_toml))
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    for path in [desktop_file, service, icon, metainfo]:
        assert not path.exists() and not path.is_symlink(), f"{path} was not removed"


@pytest.mark.skipif(platform.system() != "Linux", reason="freedesktop is only used on Linux")
def test_freedesktop_one_environment_per_app_id(
    pixi: Path,
    setup_data: SetupData,
    freedesktop_channel: str,
    tmp_path: Path,
) -> None:
    """An app ID is exported from only one environment at a time."""
    applications = freedesktop_export_dir(setup_data.data_home) / "applications"
    desktop_file = applications / f"{FREEDESKTOP_APP_ID}.desktop"

    # Another environment (e.g. a conda environment) already exports the app ID
    other_prefix = tmp_path / "other-env"
    other_source = other_prefix / "share" / "applications" / desktop_file.name
    other_source.parent.mkdir(parents=True)
    other_source.write_text("[Desktop Entry]\n")
    applications.mkdir(parents=True)
    desktop_file.write_text(f"[Desktop Entry]\nX-Menuinst-Prefix={other_prefix}\n")

    manifests = setup_data.pixi_home.joinpath("manifests")
    manifests.mkdir(parents=True)
    manifest = manifests.joinpath("pixi-global.toml")
    manifest.write_text(freedesktop_manifest(freedesktop_channel, ["first"]))
    verify_cli_command(
        [pixi, "global", "sync"],
        env=setup_data.env,
        stderr_contains="is already exported from",
    )
    assert freedesktop_marker(desktop_file) == str(other_prefix)

    # Once the other environment is gone, its export is stale and replaced.
    # The shortcut is retried, because nothing was installed before.
    other_source.unlink()
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    envs = setup_data.pixi_home / "envs"
    assert freedesktop_marker(desktop_file) == str(envs / "first")

    # Switching to another pixi environment: remove the shortcut from the
    # environment that exports it, then add it to the other one
    parsed_toml = tomli.loads(freedesktop_manifest(freedesktop_channel, ["first", "second"]))
    del parsed_toml["envs"]["first"]["shortcuts"]
    del parsed_toml["envs"]["second"]["shortcuts"]
    manifest.write_text(tomli_w.dumps(parsed_toml))
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    assert not desktop_file.exists()

    parsed_toml["envs"]["second"]["shortcuts"] = ["pixi-freedesktop-app"]
    manifest.write_text(tomli_w.dumps(parsed_toml))
    verify_cli_command([pixi, "global", "sync"], env=setup_data.env)
    assert freedesktop_marker(desktop_file) == str(envs / "second")
