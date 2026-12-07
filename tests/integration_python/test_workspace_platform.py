"""Surface-area tests for `pixi workspace platform`.

These tests exercise the platform CLI and support for custom virtual packages.
Heavy install/publish flows that don't fit pytest live in
`~/Downloads/platform_test.py`; this module focuses on:

- argument parsing for add/edit/list/remove/show
- TOML round-trip of bare-string vs inline-table platforms
- virtual-package upsert / remove / clear semantics
- lockfile invariants that are observable without a real solve (the platforms
  block at the top of `pixi.lock` is rewritten regardless of `--no-install`)

To keep the suite fast everything uses `--no-install` and a manifest with no
channels/dependencies so no network is involved. The one exception is the
`--locked` legacy-alias test, which installs an empty environment (still
offline) because `--locked` satisfiability is exactly what it verifies.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest
import tomli
import yaml
from inline_snapshot import snapshot
from rattler.lock import LockFile

from .common import CURRENT_PLATFORM, ExitCode, verify_cli_command

# ----------------------------------------------------------------------------
# helpers
# ----------------------------------------------------------------------------


def _seed_workspace(path: Path, platforms: list[str] | None = None) -> Path:
    """Write a minimal `pixi.toml` and return its path.

    Uses no channels and no dependencies so `--no-install` solves trivially
    and never hits the network.
    """
    if platforms is None:
        platforms = [CURRENT_PLATFORM]
    platforms_inline = ", ".join(f'"{p}"' for p in platforms)
    manifest = path / "pixi.toml"
    manifest.write_text(
        f"""\
[workspace]
name = "platform-test"
channels = []
platforms = [{platforms_inline}]
"""
    )
    return manifest


def _platforms_from_toml(manifest: Path) -> list[str | dict[str, Any]]:
    """Parse `[workspace].platforms` and return entries as Python data.

    Bare-string entries come back as `str`, inline-table entries as `dict`.
    """
    data = tomli.loads(manifest.read_text())
    return data["workspace"]["platforms"]


def _lockfile_platforms(workspace_dir: Path) -> list[str | dict[str, Any]]:
    """Read the `platforms:` block at the top of `pixi.lock`."""
    lock = workspace_dir / "pixi.lock"
    assert lock.exists(), f"expected lockfile at {lock}"
    data = yaml.safe_load(lock.read_text())
    return data.get("platforms", [])


def _alias_platform_in_lockfile(workspace_dir: Path, real_name: str, alias: str) -> None:
    """Rewrite `pixi.lock` so the platform row named `real_name` is keyed by
    `alias` instead, mimicking the short `pN` aliases older pixi versions
    wrote to disk for platforms with custom virtual packages."""
    lock_path = workspace_dir / "pixi.lock"
    data = yaml.safe_load(lock_path.read_text())
    for platform in data.get("platforms", []):
        if isinstance(platform, dict) and platform.get("name") == real_name:
            platform["name"] = alias
    for env in (data.get("environments") or {}).values():
        packages = env.get("packages") or {}
        if real_name in packages:
            packages[alias] = packages.pop(real_name)
    lock_path.write_text(yaml.safe_dump(data))


def _run_platform(
    pixi: Path,
    workspace: Path,
    *args: str,
    expected_exit_code: ExitCode = ExitCode.SUCCESS,
    stdout_contains: list[str] | str | None = None,
    stderr_contains: list[str] | str | None = None,
    stdout_excludes: list[str] | str | None = None,
    stderr_excludes: list[str] | str | None = None,
    env: dict[str, str] | None = None,
):
    """Run `pixi workspace platform <args>` against a temp workspace."""
    return verify_cli_command(
        [
            str(pixi),
            "workspace",
            "--manifest-path",
            str(workspace / "pixi.toml"),
            "platform",
            *args,
        ],
        expected_exit_code=expected_exit_code,
        stdout_contains=stdout_contains,
        stderr_contains=stderr_contains,
        stdout_excludes=stdout_excludes,
        stderr_excludes=stderr_excludes,
        env=env,
        # Strip ANSI so we can match against the actual text without colour
        # codes interfering. The CLI emits colour by default.
        strip_ansi=True,
    )


@pytest.mark.parametrize("manifest_name", ["pixi.toml", "pyproject.toml"])
def test_legacy_platform_key_migrates_only_rewritten_entries(
    pixi: Path, tmp_pixi_workspace: Path, manifest_name: str
) -> None:
    manifest = tmp_pixi_workspace / manifest_name
    table = "tool.pixi.workspace" if manifest_name == "pyproject.toml" else "workspace"
    original = f"""\
[{table}]
name = "platform-test"
channels = []
platforms = [
  {{ name = 'gpu', platform = 'linux-64', cuda = '12.0' }}, # keep gpu
  {{ name = 'cpu', platform = 'linux-64' }}, # keep cpu
]
"""
    if manifest_name == "pyproject.toml":
        original += """
[tool.pixi.environments]
default = { features = [], no-default-feature = true }
"""
    manifest.write_text(original)
    command = [str(pixi), "workspace", "--manifest-path", str(manifest), "platform"]
    verify_cli_command([*command, "list"])
    assert manifest.read_text() == original
    verify_cli_command([*command, "add", "gpu=linux-64", "--cuda", "12.0", "--no-install"])
    assert manifest.read_text() == original

    verify_cli_command([*command, "move", "cpu", "--to-top", "--no-install"])
    moved = tomli.loads(manifest.read_text())
    if manifest_name == "pyproject.toml":
        moved = moved["tool"]["pixi"]
    assert moved["workspace"]["platforms"] == snapshot(
        [
            {"name": "cpu", "platform": "linux-64"},
            {"name": "gpu", "platform": "linux-64", "cuda": "12.0"},
        ]
    )

    verify_cli_command([*command, "edit", "gpu", "--cuda", "13.0", "--no-install"])
    edited = tomli.loads(manifest.read_text())
    if manifest_name == "pyproject.toml":
        edited = edited["tool"]["pixi"]
    assert edited["workspace"]["platforms"] == snapshot(
        [
            {"name": "cpu", "platform": "linux-64"},
            {"name": "gpu", "subdir": "linux-64", "cuda": "13.0"},
        ]
    )
    locked_gpu = next(
        platform
        for platform in _lockfile_platforms(tmp_pixi_workspace)
        if isinstance(platform, dict) and platform["name"] == "gpu"
    )
    assert locked_gpu["subdir"] == "linux-64"


@pytest.mark.parametrize("manifest_name", ["pixi.toml", "pyproject.toml"])
@pytest.mark.parametrize("legacy_subdir", ["linux-64", "osx-arm64"])
@pytest.mark.parametrize("legacy_first", [False, True])
def test_platform_subdir_alias_duplicates_rejected(
    pixi: Path,
    tmp_pixi_workspace: Path,
    manifest_name: str,
    legacy_subdir: str,
    legacy_first: bool,
) -> None:
    manifest = tmp_pixi_workspace / manifest_name
    table = "tool.pixi.workspace" if manifest_name == "pyproject.toml" else "workspace"
    keys = ['subdir = "linux-64"', f'platform = "{legacy_subdir}"']
    if legacy_first:
        keys.reverse()
    original = f"""\
[{table}]
name = "platform-test"
channels = []
platforms = [{{ name = "gpu", {", ".join(keys)}, cuda = "12.0" }}]
"""
    manifest.write_text(original)
    verify_cli_command(
        [str(pixi), "workspace", "--manifest-path", str(manifest), "platform", "list"],
        expected_exit_code=ExitCode.FAILURE,
    )
    assert manifest.read_text() == original


# ----------------------------------------------------------------------------
# add
# ----------------------------------------------------------------------------


def test_add_single_bare_subdir(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "--no-install")
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    # Bare subdir should round-trip as a string, not an inline table.
    assert "linux-64" in platforms
    assert all(isinstance(p, str) or p.get("name") != "linux-64" for p in platforms)


def test_add_multiple_bare_subdirs(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "linux-64",
        "osx-arm64",
        "win-64",
        "--no-install",
    )
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    for name in ("linux-64", "osx-arm64", "win-64"):
        assert name in platforms


def test_add_alias_a_works(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "a", "osx-64", "--no-install")
    assert "osx-64" in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")


def test_add_custom_name_with_subdir(pixi: Path, tmp_pixi_workspace: Path) -> None:
    # Seed a different subdir so the custom-named `linux-64` entry isn't a
    # duplicate definition of an already-declared `linux-64` (which the host
    # would supply via CURRENT_PLATFORM on a linux runner).
    _seed_workspace(tmp_pixi_workspace, ["win-64"])
    _run_platform(pixi, tmp_pixi_workspace, "add", "gpu-linux=linux-64", "--no-install")
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    entry = next(p for p in platforms if isinstance(p, dict) and p["name"] == "gpu-linux")
    assert entry["subdir"] == "linux-64"
    # No virtual-package shortcut keys should leak in when none were requested.
    for vp_key in ("cuda", "archspec", "glibc", "linux", "macos", "windows"):
        assert vp_key not in entry


def test_add_custom_name_with_cuda(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    entry = next(p for p in platforms if isinstance(p, dict) and p["name"] == "gpu-linux")
    assert entry["subdir"] == "linux-64"
    assert entry["cuda"] == "12.0"


def test_add_custom_name_with_glibc_on_linux(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "modern-linux=linux-64",
        "--glibc",
        "2.40",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "modern-linux"
    )
    # `--glibc` shortcut writes the `glibc` key (mapped to `__glibc` internally).
    # Use a non-default value (the linux-64 default `__glibc` is elided).
    assert entry["glibc"] == "2.40"


def test_add_glibc_on_windows_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "weird-win=win-64",
        "--glibc",
        "2.28",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="virtual package '__glibc' cannot be used with subdir 'win-64'",
    )


def test_add_linux_macos_windows_friendly_flags(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """The three subdir-family flags (`--linux`, `--macos`, `--windows`) each
    declare their `__linux`/`__osx`/`__win` virtual package and write the
    friendly key into TOML on the right subdir family."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi, tmp_pixi_workspace, "add", "modern-linux=linux-64", "--linux", "5.10", "--no-install"
    )
    _run_platform(
        pixi, tmp_pixi_workspace, "add", "modern-mac=osx-arm64", "--macos", "14.0", "--no-install"
    )
    _run_platform(
        pixi, tmp_pixi_workspace, "add", "modern-win=win-64", "--windows", "11", "--no-install"
    )
    entries = {
        p["name"]: p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict)
    }
    assert entries["modern-linux"]["linux"] == "5.10"
    assert entries["modern-mac"]["macos"] == "14.0"
    assert entries["modern-win"]["windows"] == "11"


@pytest.mark.parametrize(
    ("flag", "value", "wrong_subdir", "vp_name"),
    [
        ("--linux", "5.10", "win-64", "__linux"),
        ("--macos", "14.0", "linux-64", "__osx"),
        ("--windows", "10", "linux-64", "__win"),
    ],
)
def test_add_family_flag_subdir_restriction(
    pixi: Path,
    tmp_pixi_workspace: Path,
    flag: str,
    value: str,
    wrong_subdir: str,
    vp_name: str,
) -> None:
    """Each OS family flag rejects subdirs outside its family."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"wrong={wrong_subdir}",
        flag,
        value,
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains=f"virtual package '{vp_name}' cannot be used with subdir '{wrong_subdir}'",
    )


def test_add_archspec_build_string(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "v3-linux=linux-64",
        "--archspec",
        "x86_64_v3",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "v3-linux"
    )
    # archspec carries the microarchitecture string.
    assert entry["archspec"] == "x86_64_v3"


def test_add_custom_virtual_package_repeated(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Canonical virtual-package specs are accepted as trailing positionals."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "__cuda=12.0",
        "__glibc=2.40",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "gpu-linux"
    )
    assert entry["cuda"] == "12.0"
    assert entry["glibc"] == "2.40"


def test_add_cuda_table_via_flags(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """`--cuda` + `--cuda-arch` declare the coupled CUDA packages, which
    serialize as the grouped `cuda = { driver, arch }` table and reach the
    lockfile as the two underlying virtual packages."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"gpu={CURRENT_PLATFORM}",
        "--cuda",
        "12.0",
        "--cuda-arch",
        "8.6",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "gpu"
    )
    assert entry["cuda"] == {"driver": "12.0", "arch": "8.6"}
    # Both underlying VPs reach the lockfile's platform block.
    lock_entry = next(
        p
        for p in _lockfile_platforms(tmp_pixi_workspace)
        if isinstance(p, dict) and "__cuda_arch=8.6" in p.get("virtual-packages", [])
    )
    assert lock_entry["subdir"] == CURRENT_PLATFORM
    assert "__cuda=12.0" in lock_entry["virtual-packages"]


def test_add_cuda_table_via_toml_round_trips(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """A `cuda = { driver, arch }` table written by hand survives a CLI rewrite
    unchanged (e.g. a no-op `list` is read-only, but an `edit` re-serializes)."""
    manifest = _seed_workspace(tmp_pixi_workspace)
    manifest.write_text(
        manifest.read_text().replace(
            "platforms = [",
            'platforms = [\n  { name = "gpu", subdir = "'
            + CURRENT_PLATFORM
            + '", cuda = { driver = "12.0", arch = "8.6" } },',
        )
    )
    # An edit elsewhere triggers re-serialization of the whole array.
    _run_platform(pixi, tmp_pixi_workspace, "edit", "gpu", "--cuda-arch", "9.0", "--no-install")
    entry = next(
        p for p in _platforms_from_toml(manifest) if isinstance(p, dict) and p["name"] == "gpu"
    )
    assert entry["cuda"] == {"driver": "12.0", "arch": "9.0"}


def test_add_cuda_arch_without_cuda_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """The CEP coupling is enforced at input: `--cuda-arch` without `--cuda`
    (and no existing `__cuda`) is rejected rather than declaring a lone
    `__cuda_arch`."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"gpu={CURRENT_PLATFORM}",
        "--cuda-arch",
        "8.6",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="`__cuda_arch` requires `__cuda`",
    )


def test_edit_removing_cuda_strands_cuda_arch_rejected(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """Removing `cuda` from a platform that still declares `__cuda_arch`
    would strand the arch package; the edit is rejected."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"gpu={CURRENT_PLATFORM}",
        "--cuda",
        "12.0",
        "--cuda-arch",
        "8.6",
        "--no-install",
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu",
        "--remove-virtual-package",
        "__cuda",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="`__cuda_arch` requires `__cuda`",
    )


def test_add_duplicate_virtual_package_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """`--cuda` and a `__cuda=...` positional together should error."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "__cuda=11.0",
        "--cuda",
        "12.0",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="more than once",
    )


def test_add_duplicate_platform_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """The same platform passed twice should error rather than silently collapse."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "osx-arm64",
        "osx-arm64",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="more than once",
    )


def test_add_invalid_subdir(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "bogus-subdir",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="bogus-subdir",
    )


def test_add_unnamed_subdir_plus_vp_accepted(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Adding unnamed virtual packages without a name is allowed, the name will be auto synthesized."""
    manifest = _seed_workspace(tmp_pixi_workspace, ["linux-64"])
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    assert _platforms_from_toml(manifest) == snapshot(
        [
            "linux-64",
            {"subdir": "linux-64", "cuda": "12.0"},
        ]
    )

    before = manifest.read_text()
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "linux-64",
        "--cuda",
        "12.0",
        "--no-install",
        stderr_contains="already present; nothing to do",
    )
    assert manifest.read_text() == before


def test_add_unnamed_subdir_plus_default_vp_collapses_to_bare(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """Adding an unnamed subdir with default-matching virtual packages collapses to the bare subdir."""
    manifest = _seed_workspace(tmp_pixi_workspace, ["win-64"])
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "linux-64",
        "--glibc",
        "2.28",
        "--no-install",
        stderr_contains="Added linux-64",
    )
    assert _platforms_from_toml(manifest) == snapshot(
        [
            "win-64",
            "linux-64",
        ]
    )


def test_add_subdir_named_platform_plus_vp_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Reject assigning custom virtual packages to a platform explicitly named after a subdir."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "linux-64=linux-64",
        "--cuda",
        "12.0",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="cannot assign custom virtual packages to a platform named after a subdir",
    )


def test_add_vp_with_multiple_positionals_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "linux-64",
        "osx-64",
        "--cuda",
        "12.0",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="exactly one platform",
    )


@pytest.mark.parametrize("reserved", ["linux", "unix", "win", "osx"])
def test_add_reserved_family_name_rejected(
    pixi: Path, tmp_pixi_workspace: Path, reserved: str
) -> None:
    """Family target selectors can't be used as platform names."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"{reserved}=linux-64",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="reserved",
    )


def test_add_invalid_platform_name_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "bad name=linux-64",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="invalid platform name",
    )


def test_add_to_named_feature(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """`--feature gpu` should write into `[feature.gpu] platforms`, not workspace."""
    manifest = _seed_workspace(tmp_pixi_workspace, [CURRENT_PLATFORM])
    # Seed an empty feature so the toml has a place to land.
    manifest.write_text(
        manifest.read_text() + '\n[feature.gpu]\nplatforms = []\n[environments]\ngpu = ["gpu"]\n'
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "linux-64",
        "--feature",
        "gpu",
        "--no-install",
    )
    data = tomli.loads(manifest.read_text())
    assert "linux-64" in data["feature"]["gpu"]["platforms"]


def test_add_platform_with_cuda_to_named_feature(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """`--feature` and a virtual-package flag compose: the platform
    lands in both the workspace's platforms list (as an inline table) and
    the feature's platforms list (as a bare name reference)."""
    manifest = _seed_workspace(tmp_pixi_workspace, [CURRENT_PLATFORM])
    manifest.write_text(
        manifest.read_text() + '\n[feature.gpu]\nplatforms = []\n[environments]\ngpu = ["gpu"]\n'
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "12.0",
        "--feature",
        "gpu",
        "--no-install",
    )
    data = tomli.loads(manifest.read_text())
    # Feature lists the platform by name.
    assert "gpu-linux" in data["feature"]["gpu"]["platforms"]
    # Workspace got the inline-table entry with the declared VP.
    gpu_platform = next(
        p
        for p in _platforms_from_toml(manifest)
        if isinstance(p, dict) and p.get("name") == "gpu-linux"
    )
    assert gpu_platform["subdir"] == "linux-64"
    assert gpu_platform["cuda"] == "12.0"


@pytest.mark.parametrize("feature", [False, True])
def test_add_replaces_definition(pixi: Path, tmp_pixi_workspace: Path, feature: bool) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["win-64"])
    _run_platform(pixi, tmp_pixi_workspace, "add", "gpu=linux-64", "--cuda", "12.0", "--no-install")
    if feature:
        manifest.write_text(manifest.read_text() + "\n[feature.cuda]\nplatforms = []\n")
    args = ["--feature", "cuda"] if feature else []
    result = _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu=linux-64",
        "--cuda",
        "13.0",
        "--no-install",
        *args,
    )
    message = next(
        line[line.index("Replaced platform") :]
        for line in result.stderr.splitlines()
        if "Replaced platform" in line
    )
    assert message == snapshot(
        "Replaced platform gpu (was: subdir 'linux-64' with virtual packages __cuda=12.0)"
    )
    assert _platforms_from_toml(manifest) == snapshot(
        ["win-64", {"name": "gpu", "subdir": "linux-64", "cuda": "13.0"}]
    )
    if feature:
        assert tomli.loads(manifest.read_text())["feature"]["cuda"] == snapshot(
            {"platforms": ["gpu"]}
        )
    before = manifest.read_text()
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu=linux-64",
        "--cuda",
        "13.0",
        "--no-install",
        *args,
        stderr_contains="already present; nothing to do",
    )
    assert manifest.read_text() == before
    # duplicate platform definitions after a different name are allowed
    result = _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "other=linux-64",
        "--cuda",
        "13.0",
        "--no-install",
        stderr_contains="Added other",
    )
    assert _platforms_from_toml(manifest) == snapshot(
        [
            "win-64",
            {"name": "gpu", "subdir": "linux-64", "cuda": "13.0"},
            {"name": "other", "subdir": "linux-64", "cuda": "13.0"},
        ]
    )


def test_add_definition_to_feature_drops_omitted_virtual_packages(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["win-64"])
    _run_platform(pixi, tmp_pixi_workspace, "add", "gpu=linux-64", "--cuda", "12.0", "--no-install")
    manifest.write_text(manifest.read_text() + "\n[feature.cuda]\nplatforms = []\n")
    _run_platform(
        pixi, tmp_pixi_workspace, "add", "gpu=linux-64", "--feature", "cuda", "--no-install"
    )
    assert _platforms_from_toml(manifest) == snapshot(
        ["win-64", {"name": "gpu", "subdir": "linux-64"}]
    )
    assert tomli.loads(manifest.read_text())["feature"]["cuda"] == snapshot({"platforms": ["gpu"]})


def test_add_reference_to_feature_preserves_definition(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["win-64"])
    _run_platform(pixi, tmp_pixi_workspace, "add", "gpu=linux-64", "--cuda", "12.0", "--no-install")
    manifest.write_text(manifest.read_text() + "\n[feature.cuda]\nplatforms = []\n")
    before = _platforms_from_toml(manifest)
    _run_platform(pixi, tmp_pixi_workspace, "add", "gpu", "--feature", "cuda", "--no-install")
    assert _platforms_from_toml(manifest) == before
    assert tomli.loads(manifest.read_text())["feature"]["cuda"] == snapshot({"platforms": ["gpu"]})
    text = manifest.read_text()
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu",
        "--no-install",
        stderr_contains="already present; nothing to do",
    )
    assert manifest.read_text() == text


@pytest.mark.parametrize("vp", [["--cuda", "13.0"], ["__cuda=13.0"]])
def test_add_reference_with_virtual_packages_rejected(
    pixi: Path, tmp_pixi_workspace: Path, vp: list[str]
) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["win-64"])
    _run_platform(pixi, tmp_pixi_workspace, "add", "gpu=linux-64", "--cuda", "12.0", "--no-install")
    before = manifest.read_text()
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu",
        *vp,
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains=[
            "'gpu' is already defined as a platform in this workspace",
            "use `pixi workspace platform edit gpu` to modify it, or `<name>=<subdir>` to define a platform",
        ],
    )
    assert manifest.read_text() == before


def test_dependency_add_preserves_declared_legacy_platform(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["linux-64"])
    manifest.write_text(manifest.read_text() + '\n[system-requirements]\nlibc = "2.28"\n')
    before = tomli.loads(manifest.read_text())
    verify_cli_command(
        [
            pixi,
            "add",
            "--manifest-path",
            manifest,
            "--platform",
            "linux-64",
            "--frozen",
            "zlib",
        ]
    )
    after = tomli.loads(manifest.read_text())
    assert after["workspace"] == before["workspace"]
    assert after["system-requirements"] == before["system-requirements"]
    assert "zlib" in after["target"]["linux-64"]["dependencies"]


# ----------------------------------------------------------------------------
# lockfile invalidation: adding/removing platforms must rewrite pixi.lock
# ----------------------------------------------------------------------------


def test_lockfile_gets_new_platform(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "--no-install")
    lock_platforms = _lockfile_platforms(tmp_pixi_workspace)
    # Lockfile lists either bare strings or {name, subdir, ...} dicts.
    names = [p if isinstance(p, str) else p["name"] for p in lock_platforms]
    assert "linux-64" in names


def test_lockfile_records_custom_platform_and_vps(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    lock_platforms = _lockfile_platforms(tmp_pixi_workspace)
    # Platforms are written under their manifest name so that lockfile
    # consumers (e.g. pixi-pack) can look a platform up by the same name the
    # manifest uses.
    entry = next(
        p
        for p in lock_platforms
        if isinstance(p, dict) and "__cuda=12.0" in p.get("virtual-packages", [])
    )
    assert entry["subdir"] == "linux-64"
    assert entry["name"] == "gpu-linux"
    assert "__unix=0=0" in entry["virtual-packages"]


def test_install_locked_succeeds_with_legacy_platform_aliases(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """A lockfile written by an older pixi keys platforms with custom virtual packages by short
    aliases (`p1`). Such a lockfile is still satisfiable -- the alias is
    matched back to the manifest platform by identity (subdir + virtual
    packages) -- so `pixi install --locked` succeeds and, because `--locked`
    never writes, leaves the file byte-for-byte untouched."""
    manifest = _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    _alias_platform_in_lockfile(tmp_pixi_workspace, "gpu-linux", "p1")
    lock_path = tmp_pixi_workspace / "pixi.lock"
    before = lock_path.read_text()

    verify_cli_command(
        [str(pixi), "install", "--locked", "--manifest-path", str(manifest)],
    )

    assert lock_path.read_text() == before, "--locked must not rewrite the lock file"


def test_lock_rewrites_legacy_platform_aliases(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """`pixi lock` on an otherwise up-to-date lockfile that still uses the
    legacy short aliases rewrites the platform names to the manifest names
    without re-solving anything."""
    manifest = _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    _alias_platform_in_lockfile(tmp_pixi_workspace, "gpu-linux", "p1")

    verify_cli_command([str(pixi), "lock", "--manifest-path", str(manifest)])

    names = [
        p if isinstance(p, str) else p["name"] for p in _lockfile_platforms(tmp_pixi_workspace)
    ]
    assert "gpu-linux" in names
    assert "p1" not in names


def test_lock_rewrites_renamed_platform_without_resolve(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """Renaming a platform in `pixi.toml` must not require a re-solve: the
    locked row is matched by identity, and `pixi lock` persists the new name."""
    manifest = _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    manifest.write_text(manifest.read_text().replace('"gpu-linux"', '"cuda-linux"'))

    verify_cli_command([str(pixi), "lock", "--manifest-path", str(manifest)])

    names = [
        p if isinstance(p, str) else p["name"] for p in _lockfile_platforms(tmp_pixi_workspace)
    ]
    assert "cuda-linux" in names
    assert "gpu-linux" not in names


def test_lockfile_records_removed_platform_lazy_pruning(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """`platform remove --no-install` updates pixi.toml but leaves the
    top-level `platforms:` block of `pixi.lock` alone -- pruning happens
    lazily on the next satisfiability divergence (an env that actually
    references the removed platform). The manifest must still reflect the
    removal."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "osx-64", "--no-install")
    _run_platform(pixi, tmp_pixi_workspace, "remove", "osx-64", "--no-install")

    # Manifest is the source of truth -- removed platform must be gone.
    names_in_manifest = [
        p if isinstance(p, str) else p["name"]
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    ]
    assert "osx-64" not in names_in_manifest
    assert "linux-64" in names_in_manifest

    # Lockfile still lists both platforms; this is the documented lazy-prune
    # behavior also present in pixi 0.68.1, not a regression of the new CLI.
    lock_names = [
        p if isinstance(p, str) else p["name"] for p in _lockfile_platforms(tmp_pixi_workspace)
    ]
    assert "linux-64" in lock_names


# ----------------------------------------------------------------------------
# edit
# ----------------------------------------------------------------------------


def _seed_with_cuda_platform(workspace: Path, pixi: Path) -> None:
    """Helper: workspace with a custom `gpu-linux` platform carrying __cuda=11.0."""
    _seed_workspace(workspace)
    _run_platform(
        pixi,
        workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "11.0",
        "--no-install",
    )


def test_edit_replaces_vp_version(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu-linux",
        "--cuda",
        "12.4",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "gpu-linux"
    )
    assert entry["cuda"] == "12.4"


def test_edit_add_second_vp(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu-linux",
        "--glibc",
        "2.40",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "gpu-linux"
    )
    assert entry["cuda"] == "11.0"
    assert entry["glibc"] == "2.40"


def test_edit_remove_named_vp(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu-linux",
        "--glibc",
        "2.40",
        "--no-install",
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu-linux",
        "--remove-virtual-package",
        "__cuda",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "gpu-linux"
    )
    assert entry["glibc"] == "2.40"
    assert "cuda" not in entry


def test_edit_clear_then_upsert(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu-linux",
        "--clear-virtual-packages",
        "--archspec",
        "x86_64_v3",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "gpu-linux"
    )
    assert entry["archspec"] == "x86_64_v3"
    assert "cuda" not in entry


def test_edit_set_subdir(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu-linux",
        "--subdir",
        "linux-aarch64",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p["name"] == "gpu-linux"
    )
    assert entry["subdir"] == "linux-aarch64"
    # VP declaration survives an unrelated subdir change.
    assert entry["cuda"] == "11.0"


def test_edit_noop_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu-linux",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="nothing to do",
    )


def test_edit_subdir_platform_adds_cuda(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Adding a virtual package to a subdir platform automatically renames it
    away from the bare subdir form."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "--no-install")
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    # The `linux-64` string entry is now an inline-table entry
    # carrying the requested `__cuda`.
    assert "linux-64" not in platforms
    entry = next(p for p in platforms if isinstance(p, dict) and p["subdir"] == "linux-64")
    assert entry["cuda"] == "12.0"


def test_edit_unknown_platform_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "does-not-exist",
        "--cuda",
        "12.0",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="does-not-exist",
    )


def test_edit_named_into_duplicate_definition_accepted(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["linux-64"])
    _run_platform(
        pixi, tmp_pixi_workspace, "add", "first=linux-64", "--cuda", "12.0", "--no-install"
    )
    _run_platform(
        pixi, tmp_pixi_workspace, "add", "second=linux-64", "--cuda", "13.0", "--no-install"
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "second",
        "--cuda",
        "12.0",
        "--no-install",
        stderr_contains="Updated platform second",
    )
    assert _platforms_from_toml(manifest) == snapshot(
        [
            "linux-64",
            {"name": "first", "subdir": "linux-64", "cuda": "12.0"},
            {"name": "second", "subdir": "linux-64", "cuda": "12.0"},
        ]
    )


def test_edit_unnamed_into_duplicate_definition_rejected(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "--cuda", "12.0", "--no-install")
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "--cuda", "13.0", "--no-install")
    before = manifest.read_text()
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "linux-64-cuda-13-0",
        "--cuda",
        "12.0",
        "--no-install",
        stderr_contains=[
            "editing platform 'linux-64-cuda-13-0' would rename it to 'linux-64-cuda-12-0', which is already declared",
            "help: remove 'linux-64-cuda-12-0' first, or edit 'linux-64-cuda-13-0' so its definition differs from 'linux-64-cuda-12-0'",
        ],
        expected_exit_code=ExitCode.FAILURE,
    )
    # Manifest is left without change
    assert before == manifest.read_text()


def test_edit_incompatible_virtual_package_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi, tmp_pixi_workspace, "add", "some=linux-64", "--glibc", "2.34", "--no-install"
    )
    before = manifest.read_text()
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "some",
        "--macos",
        "14.0",
        "--no-install",
        stderr_contains=["virtual package '__osx' cannot be used with subdir 'linux-64'"],
        expected_exit_code=ExitCode.FAILURE,
    )
    # Manifest is left without change
    assert before == manifest.read_text()

    # Checking raw virtual package names as well
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "some",
        "__osx=14.0",
        "--no-install",
        stderr_contains=["virtual package '__osx' cannot be used with subdir 'linux-64'"],
        expected_exit_code=ExitCode.FAILURE,
    )
    # Manifest is left without change
    assert before == manifest.read_text()


# ----------------------------------------------------------------------------
# move
# ----------------------------------------------------------------------------


def _names(manifest: Path) -> list[str]:
    """Platform names in declaration order (bare strings or table `name`s)."""
    return [p if isinstance(p, str) else p["name"] for p in _platforms_from_toml(manifest)]


def test_move_to_top(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["linux-64", "osx-64", "win-64"])
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "move",
        "win-64",
        "--to-top",
        "--no-install",
        stderr_contains="Moved platform win-64",
    )
    assert _names(manifest) == ["win-64", "linux-64", "osx-64"]


def test_move_before_and_after(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["linux-64", "osx-64", "win-64"])
    _run_platform(pixi, tmp_pixi_workspace, "move", "win-64", "--before", "osx-64", "--no-install")
    assert _names(manifest) == ["linux-64", "win-64", "osx-64"]
    _run_platform(pixi, tmp_pixi_workspace, "move", "linux-64", "--after", "osx-64", "--no-install")
    assert _names(manifest) == ["win-64", "osx-64", "linux-64"]


def test_move_alias_mv_to_bottom(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["linux-64", "osx-64", "win-64"])
    _run_platform(pixi, tmp_pixi_workspace, "mv", "linux-64", "--to-bottom", "--no-install")
    assert _names(manifest) == ["osx-64", "win-64", "linux-64"]


def test_move_requires_an_anchor(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace, ["linux-64", "osx-64"])
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "move",
        "linux-64",
        "--no-install",
        expected_exit_code=ExitCode.INCORRECT_USAGE,
        stderr_contains="--before",
    )


def test_move_anchors_are_mutually_exclusive(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace, ["linux-64", "osx-64"])
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "move",
        "linux-64",
        "--to-top",
        "--to-bottom",
        "--no-install",
        expected_exit_code=ExitCode.INCORRECT_USAGE,
    )


def test_move_unknown_platform_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace, ["linux-64", "osx-64"])
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "move",
        "win-64",
        "--to-top",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="win-64",
    )


# ----------------------------------------------------------------------------
# add auto-detected
#
# Detection depends on the host machine, so these assert host-independent
# behaviour (the detected subdir, idempotency, errors, overrides) rather than
# exact virtual-package values or synthesised names.
# ----------------------------------------------------------------------------


def _subdir(entry: str | dict[str, Any]) -> str:
    """The conda subdir of a `platforms` entry (bare string or inline table)."""
    return entry if isinstance(entry, str) else entry["subdir"]


def test_add_auto_detected_lands_first_for_this_machine(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "--auto-detect",
        "--no-install",
        stderr_contains="detected from this machine",
    )
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    # The detected platform targets this machine's subdir and is first so it
    # wins selection.
    assert _subdir(platforms[0]) == CURRENT_PLATFORM


def test_add_auto_detected_is_idempotent(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "--auto-detect", "--no-install")
    before = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    # Re-running on the same machine finds the existing definition: no new
    # entry, and the hint is suppressed. Uses the `--auto-detected` alias.
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "--auto-detected",
        "--no-install",
        stderr_contains="already matches this machine",
        stderr_excludes="detected from this machine",
    )
    assert _platforms_from_toml(tmp_pixi_workspace / "pixi.toml") == before


def test_add_auto_detected_duplicate_definition_creates_duplicate(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace)
    (seeded_platform,) = _platforms_from_toml(manifest)
    _run_platform(pixi, tmp_pixi_workspace, "add", "first", "--auto-detect", "--no-install")
    # Same machine, same definition, different explicit name -> creates a duplicate.
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "second",
        "--auto-detect",
        "--no-install",
        stderr_contains="Added platform second (detected from this machine)",
    )
    platforms = _platforms_from_toml(manifest)
    assert len(platforms) == 3
    assert isinstance(platforms[0], dict) and isinstance(platforms[1], dict)
    assert platforms[0]["name"] == "second"
    assert platforms[1]["name"] == "first"
    assert platforms[0]["subdir"] == seeded_platform
    assert platforms[2] == seeded_platform
    assert {k: v for k, v in platforms[0].items() if k != "name"} == {
        k: v for k, v in platforms[1].items() if k != "name"
    }

    # Calling auto-detected without a name won't add another duplicate
    before = _platforms_from_toml(manifest)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "--auto-detect",
        "--no-install",
        stderr_contains="Platform second already matches this machine; moved it to the front",
    )
    assert _platforms_from_toml(tmp_pixi_workspace / "pixi.toml") == before


def test_add_auto_detected_rejects_explicit_subdir(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    # `<name>=<subdir>` conflicts with detection: the subdir comes from the
    # machine, so only a bare `<name>` is allowed alongside `--auto-detect`.
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"gpu={CURRENT_PLATFORM}",
        "--auto-detect",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="not `<name>=<subdir>`",
    )


def test_add_auto_detected_override_writes_virtual_package(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    _seed_workspace(tmp_pixi_workspace)
    # A virtual-package flag overrides detection, so `cuda` is written
    # regardless of the host's actual capabilities.
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu",
        "--auto-detect",
        "--cuda",
        "99.0",
        "--no-install",
    )
    entry = next(
        p
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
        if isinstance(p, dict) and p.get("name") == "gpu"
    )
    assert entry["subdir"] == CURRENT_PLATFORM
    assert entry["cuda"] == "99.0"


def test_add_auto_detected_to_feature(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace)
    manifest.write_text(
        manifest.read_text() + '\n[feature.gpu]\nplatforms = []\n[environments]\ngpu = ["gpu"]\n'
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "machine",
        "--auto-detect",
        "--feature",
        "gpu",
        "--no-install",
    )
    data = tomli.loads(manifest.read_text())
    assert "machine" in data["feature"]["gpu"]["platforms"]


@pytest.mark.parametrize("feature", [False, True])
def test_add_auto_detected_replaces_stale_definition(
    pixi: Path, tmp_pixi_workspace: Path, feature: bool
) -> None:
    manifest = _seed_workspace(tmp_pixi_workspace, ["win-64"])
    # A custom virtual package cannot be supplied by host detection.
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "my-laptop=linux-64",
        "__pixi_stale=1",
        "--no-install",
    )
    if feature:
        manifest.write_text(manifest.read_text() + "\n[feature.machine]\nplatforms = []\n")
    args = ["--feature", "machine"] if feature else []
    result = _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "my-laptop",
        "--auto-detect",
        "--no-install",
        *args,
    )
    message = next(
        line[line.index("Replaced platform") :]
        for line in result.stderr.splitlines()
        if "Replaced platform" in line
    )
    assert message == snapshot(
        "Replaced platform my-laptop (was: subdir 'linux-64' with virtual packages "
        "__pixi_stale=1); detected from this machine and moved to the front"
    )
    platforms = _platforms_from_toml(manifest)
    assert _names(manifest) == snapshot(["my-laptop", "win-64"])
    assert _subdir(platforms[0]) == CURRENT_PLATFORM
    assert "pixi_stale" not in str(platforms[0])
    if feature:
        assert tomli.loads(manifest.read_text())["feature"]["machine"] == snapshot(
            {"platforms": ["my-laptop"]}
        )


# ----------------------------------------------------------------------------
# PEP 723 scripts
#
# A script keeps its workspace in an inline metadata block and its lock file in
# an adjacent `<script>.pixi.lock`, which need not exist yet. A PEP 723 script
# always depends on python, so these point at a local channel holding a
# stand-in for it rather than reaching out to conda-forge.
# ----------------------------------------------------------------------------


def _write_script(workspace: Path, channel: str) -> Path:
    """Write `analysis.py` with an inline metadata block and return its path."""
    script = workspace / "analysis.py"
    script.write_text(
        f'''# /// script
# requires-python = ">=3.11"
# dependencies = []
#
# [tool.pixi.workspace]
# channels = ["{channel}"]
# ///
print("hello")
'''
    )
    return script


def _platforms_from_script(script: Path) -> list[str | dict[str, Any]]:
    """Parse `[tool.pixi.workspace].platforms` from a script's PEP 723 block."""
    lines = script.read_text().splitlines()
    start = lines.index("# /// script")
    end = lines.index("# ///", start + 1)
    block = "\n".join(line.removeprefix("#").removeprefix(" ") for line in lines[start + 1 : end])
    return tomli.loads(block)["tool"]["pixi"]["workspace"]["platforms"]


def test_implicit_script_lock_preserves_solver_records(
    pixi: Path, tmp_pixi_workspace: Path, dummy_python_channel: str
) -> None:
    script = _write_script(tmp_pixi_workspace, dummy_python_channel)
    lock = script.with_name("analysis.py.pixi.lock")
    env = {
        "CONDA_OVERRIDE_ARCHSPEC": "x86_64_v3",
        "CONDA_OVERRIDE_CUDA": "12.4",
    }
    command = [str(pixi), "lock", "--no-config", "--script", str(script)]
    verify_cli_command(command, env=env)

    rows = yaml.safe_load(lock.read_text())["platforms"]
    records = {record for row in rows for record in row["virtual-packages"]}
    assert "__archspec=1=x86_64_v3" in records
    assert "__cuda=12.4" in records

    original = lock.read_bytes()
    verify_cli_command([*command, "--check", "--dry-run"], env=env)
    verify_cli_command(command, env=env)
    assert lock.read_bytes() == original


def test_add_auto_detected_to_script_without_lock_file(
    pixi: Path, tmp_pixi_workspace: Path, dummy_python_channel: str
) -> None:
    """A script whose adjacent lock file doesn't exist yet still resolves.

    Installing consults the lock file, so a policy that neither solves nor
    checks staleness leaves the install step with nothing to read.
    """
    script = _write_script(tmp_pixi_workspace, dummy_python_channel)

    verify_cli_command(
        [
            str(pixi),
            "workspace",
            "platform",
            "add",
            "--script",
            str(script),
            "--auto-detect",
        ],
        stderr_contains="detected from this machine",
        strip_ansi=True,
    )

    assert _subdir(_platforms_from_script(script)[0]) == CURRENT_PLATFORM
    # Resolving a lockless script happens in memory; it must not start
    # persisting a lock file the user never asked for.
    assert not script.with_name("analysis.py.pixi.lock").exists()
    assert not (tmp_pixi_workspace / "pixi.lock").exists()


def test_add_auto_detected_to_script_updates_existing_lock_file(
    pixi: Path, tmp_pixi_workspace: Path, dummy_python_channel: str
) -> None:
    """With a lock file already on disk the platform lands in it as usual."""
    script = _write_script(tmp_pixi_workspace, dummy_python_channel)
    lock = script.with_name("analysis.py.pixi.lock")

    verify_cli_command([str(pixi), "lock", "--script", str(script)], strip_ansi=True)
    assert lock.exists()

    verify_cli_command(
        [
            str(pixi),
            "workspace",
            "platform",
            "add",
            "--script",
            str(script),
            "--auto-detect",
        ],
        stderr_contains="detected from this machine",
        strip_ansi=True,
    )

    assert _subdir(_platforms_from_script(script)[0]) == CURRENT_PLATFORM
    # Match the detected platform by conda subdir rather than manifest name.
    assert any(str(p.subdir) == CURRENT_PLATFORM for p in LockFile.from_path(lock).platforms())
    assert not (tmp_pixi_workspace / "pixi.lock").exists()


# ----------------------------------------------------------------------------
# list
# ----------------------------------------------------------------------------


def test_list_default_human(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "osx-64", "--no-install")
    # The host detection appears as a labelled "Your current machine was
    # detected as:" block, followed by a `Platforms:` header and one row
    # per workspace platform.
    out = _run_platform(
        pixi,
        tmp_pixi_workspace,
        "list",
        stdout_contains=[
            "Your current machine was detected as:",
            "Platforms:",
            "linux-64: platform=linux-64",
            "osx-64: platform=osx-64",
        ],
    )
    assert out.returncode == 0


def test_list_alias_ls(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "--no-install")
    _run_platform(pixi, tmp_pixi_workspace, "ls", stdout_contains=["linux-64"])


def test_list_json(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "osx-arm64", "--no-install")
    out = _run_platform(pixi, tmp_pixi_workspace, "list", "--json")
    payload = json.loads(out.stdout)
    # New shape: `{current_subdir, platforms: [autodetected, ...workspace]}`.
    # The auto-detected host comes first, with `is_autodetected: true`.
    assert "current_subdir" in payload
    assert payload["platforms"][0].get("is_autodetected") is True
    names = [p["name"] for p in payload["platforms"][1:]]
    assert "linux-64" in names and "osx-arm64" in names


@pytest.mark.skipif(not Path("/dev/full").exists(), reason="needs /dev/full")
@pytest.mark.parametrize("flags", [[], ["--json"], ["--machine-readable"]])
def test_list_reports_stdout_write_failures(
    pixi: Path, tmp_pixi_workspace: Path, flags: list[str]
) -> None:
    """Unlike a closed pipe, a stdout that cannot be written to is an error."""
    _seed_workspace(tmp_pixi_workspace)
    with open("/dev/full", "w") as full:
        result = subprocess.run(
            [pixi, "workspace", "platform", "list", *flags],
            check=False,
            cwd=tmp_pixi_workspace,
            stdout=full,
            stderr=subprocess.PIPE,
            text=True,
        )
    assert result.returncode == ExitCode.FAILURE
    assert "failed to write to stdout" in result.stderr


def test_list_shows_platform_virtual_packages(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    # The one-line entry uses the same friendly key (`cuda`) as the add
    # flag rather than the raw `__cuda` form.
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "list",
        stdout_contains=["gpu-linux: platform=linux-64, cuda=12.0"],
    )


# ----------------------------------------------------------------------------
# remove
# ----------------------------------------------------------------------------


def test_remove_single(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "osx-64", "--no-install")
    _run_platform(pixi, tmp_pixi_workspace, "remove", "osx-64", "--no-install")
    assert "osx-64" not in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")


def test_remove_multiple(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "linux-64",
        "osx-64",
        "win-64",
        "--no-install",
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "remove",
        "osx-64",
        "win-64",
        "--no-install",
    )
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    names = [p if isinstance(p, str) else p["name"] for p in platforms]
    assert "osx-64" not in names
    assert "win-64" not in names


def test_remove_alias_rm(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "osx-64", "--no-install")
    _run_platform(pixi, tmp_pixi_workspace, "rm", "osx-64", "--no-install")


def test_remove_unknown_rejected(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "remove",
        "no-such-platform",
        "--no-install",
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="no-such-platform",
    )


def test_remove_custom_platform_drops_vps(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    _run_platform(pixi, tmp_pixi_workspace, "remove", "gpu-linux", "--no-install")
    names = [
        p if isinstance(p, str) else p["name"]
        for p in _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    ]
    assert "gpu-linux" not in names


# ----------------------------------------------------------------------------
# list (virtual packages and output formats)
# ----------------------------------------------------------------------------


def test_list_shows_cuda_platform_in_block(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Platforms with custom virtual packages render as `<name>: platform=..., <friendly>=<value>`."""
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "list",
        stdout_contains=["gpu-linux: platform=linux-64, cuda=11.0"],
    )


def test_list_shows_cuda_table_inline(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """A platform declaring both CUDA packages renders the grouped table token
    in the `list` line, mirroring the pixi.toml shape."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"gpu={CURRENT_PLATFORM}",
        "--cuda",
        "12.0",
        "--cuda-arch",
        "8.6",
        "--no-install",
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "list",
        stdout_contains=[
            f'gpu: platform={CURRENT_PLATFORM}, cuda = {{ driver = "12.0", arch = "8.6" }}'
        ],
    )


def test_list_json_payload_shape(pixi: Path, tmp_pixi_workspace: Path) -> None:
    _seed_with_cuda_platform(tmp_pixi_workspace, pixi)
    out = _run_platform(pixi, tmp_pixi_workspace, "list", "--json")
    payload = json.loads(out.stdout)
    auto = payload["platforms"][0]
    assert auto.get("is_autodetected") is True
    assert auto["name"] == "current"
    gpu = next(p for p in payload["platforms"][1:] if p["name"] == "gpu-linux")
    assert gpu["subdir"] == "linux-64"
    assert "cuda=11.0" in gpu["virtual_packages"]
    assert "detected_virtual_packages" in gpu


def test_list_with_only_current_platform(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """A workspace with only the current platform lists the host header and
    marks the matching workspace row as supported."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "list",
        stdout_contains=[
            "Your current machine was detected as:",
            "Platforms:",
            f"{CURRENT_PLATFORM}: platform={CURRENT_PLATFORM} (supported by current machine)",
        ],
    )


def test_list_omits_supported_marker_for_non_matching_subdir(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """A platform whose subdir doesn't match the host gets no support
    marker, and the host can't drag it along."""
    # Pick a subdir that's guaranteed not to match the current host. On
    # the off chance CI ever runs on that exact subdir, fall back to a
    # different one so the test stays meaningful.
    other = "linux-aarch64" if CURRENT_PLATFORM != "linux-aarch64" else "osx-arm64"
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", other, "--no-install")
    out = _run_platform(pixi, tmp_pixi_workspace, "list")
    assert f"{other}: platform={other}" in out.stdout
    # The non-matching row never carries the support marker.
    assert f"{other}: platform={other} (supported by current machine)" not in out.stdout


def test_list_shows_environments_and_features_using_platform(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """When the manifest references a platform from features/environments,
    those names appear as indented `Used in ...` lines under the row."""
    manifest = tmp_pixi_workspace / "pixi.toml"
    manifest.write_text(
        f"""\
[workspace]
name = "platform-test"
channels = []
platforms = ["{CURRENT_PLATFORM}"]

[feature.cuda]
platforms = ["{CURRENT_PLATFORM}"]

[environments]
gpu = ["cuda"]
"""
    )
    out = _run_platform(pixi, tmp_pixi_workspace, "list")
    assert f"{CURRENT_PLATFORM}:" in out.stdout
    # Environments listing the platform: both `default` (implicit) and `gpu`.
    assert "    Used in environments: default, gpu" in out.stdout
    assert "    Used in features    : cuda" in out.stdout


def test_list_omits_usage_lines_for_single_environment_workspace(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """A workspace with only the implicit `default` environment and no
    feature platform pins emits neither usage line: the env line would
    only ever say `default`, and there are no features to mention."""
    _seed_workspace(tmp_pixi_workspace)
    out = _run_platform(pixi, tmp_pixi_workspace, "list")
    assert "Used in environments" not in out.stdout
    assert "Used in features" not in out.stdout


def test_list_respects_conda_override_cuda(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """A workspace platform pinned to `__cuda=11.0` should pick up the
    `CONDA_OVERRIDE_CUDA=12.0` env var: the host now claims `__cuda=12.0`,
    which satisfies the platform's `>=11.0` requirement, so the row is
    marked supported."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"with-cuda={CURRENT_PLATFORM}",
        "--cuda",
        "11.0",
        "--no-install",
    )
    out = verify_cli_command(
        [
            str(pixi),
            "workspace",
            "--manifest-path",
            str(tmp_pixi_workspace / "pixi.toml"),
            "platform",
            "list",
        ],
        env={"CONDA_OVERRIDE_CUDA": "12.0"},
        strip_ansi=True,
    )
    cuda_line = next(
        (line for line in out.stdout.splitlines() if line.startswith("with-cuda:")),
        None,
    )
    assert cuda_line is not None
    assert cuda_line.endswith(" (supported by current machine)"), cuda_line
    # The host header echoes the override so users can see what they're
    # being matched against.
    assert "cuda=12.0" in out.stdout


def test_list_respects_conda_override_cuda_arch(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """`CONDA_OVERRIDE_CUDA_ARCH` overrides host auto-detection of the
    `__cuda_arch` virtual package. rattler couples the two CUDA packages:
    `__cuda_arch` is only reported when `__cuda` is also present (CEP), so
    both override vars are set. The detected-host header echoes the raw
    `__cuda_arch=<cc>` form because there is no friendly key for it."""
    _seed_workspace(tmp_pixi_workspace)
    out = verify_cli_command(
        [
            str(pixi),
            "workspace",
            "--manifest-path",
            str(tmp_pixi_workspace / "pixi.toml"),
            "platform",
            "list",
        ],
        env={"CONDA_OVERRIDE_CUDA": "12.0", "CONDA_OVERRIDE_CUDA_ARCH": "8.6"},
        strip_ansi=True,
    )
    # The host header mirrors the on-disk TOML shape, so the overridden CUDA
    # packages render as the grouped table.
    assert 'cuda = { driver = "12.0", arch = "8.6" }' in out.stdout


def test_list_respects_pixi_override_platform(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Setting `PIXI_OVERRIDE_PLATFORM` cross-targets the listing: a
    platform whose subdir matches the override gets the support marker
    even when it doesn't match the literal host."""
    other = "linux-aarch64" if CURRENT_PLATFORM != "linux-aarch64" else "osx-arm64"
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", other, "--no-install")
    out = verify_cli_command(
        [
            str(pixi),
            "workspace",
            "--manifest-path",
            str(tmp_pixi_workspace / "pixi.toml"),
            "platform",
            "list",
        ],
        env={"PIXI_OVERRIDE_PLATFORM": other},
        strip_ansi=True,
    )
    target_line = next(
        (line for line in out.stdout.splitlines() if line.startswith(f"{other}:")),
        None,
    )
    assert target_line is not None
    assert target_line.endswith(" (supported by current machine)"), target_line
    # The host header agrees with the override.
    assert f"platform={other}" in out.stdout


def test_list_marks_platform_unsupported_when_vps_unsatisfied(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    """A platform on the host subdir whose custom virtual package
    the host can't satisfy is not marked as supported."""
    _seed_workspace(tmp_pixi_workspace)
    # `__cuda=999.0` is essentially guaranteed not to be present on any CI
    # host, so the row must lack the support marker.
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        f"cuda-pinned={CURRENT_PLATFORM}",
        "__cuda=999.0",
        "--no-install",
    )
    out = _run_platform(pixi, tmp_pixi_workspace, "list")
    cuda_line = next(
        (line for line in out.stdout.splitlines() if line.startswith("cuda-pinned:")),
        None,
    )
    assert cuda_line is not None
    assert not cuda_line.endswith(" (supported by current machine)")


# ----------------------------------------------------------------------------
# TOML round-trip via re-parsing after the CLI rewrites
# ----------------------------------------------------------------------------


def test_round_trip_string_and_inline_table_entries(pixi: Path, tmp_pixi_workspace: Path) -> None:
    """Mixed entries: string entries stay as strings, inline-table entries stay as tables."""
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "--no-install")
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "12.0",
        "--no-install",
    )
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    assert "linux-64" in platforms  # bare string survives as bare string
    gpu_platform = next(p for p in platforms if isinstance(p, dict) and p["name"] == "gpu-linux")
    assert gpu_platform["subdir"] == "linux-64"
    assert gpu_platform["cuda"] == "12.0"


def test_round_trip_after_edit_preserves_other_entries(
    pixi: Path, tmp_pixi_workspace: Path
) -> None:
    _seed_workspace(tmp_pixi_workspace)
    _run_platform(pixi, tmp_pixi_workspace, "add", "linux-64", "--no-install")
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "add",
        "gpu-linux=linux-64",
        "--cuda",
        "11.0",
        "--no-install",
    )
    _run_platform(
        pixi,
        tmp_pixi_workspace,
        "edit",
        "gpu-linux",
        "--cuda",
        "12.4",
        "--no-install",
    )
    platforms = _platforms_from_toml(tmp_pixi_workspace / "pixi.toml")
    assert "linux-64" in platforms
    gpu_platform = next(p for p in platforms if isinstance(p, dict) and p["name"] == "gpu-linux")
    assert gpu_platform["cuda"] == "12.4"


if __name__ == "__main__":  # pragma: no cover - convenience entry point
    sys.exit(pytest.main([__file__, "-x", "-q"]))
