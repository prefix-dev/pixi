from pathlib import Path

import pytest
import tomli
from dirty_equals import IsPartialDict
from inline_snapshot import snapshot

from .common import ExitCode, verify_cli_command


def test_pixi_init_cwd(pixi: Path, tmp_pixi_workspace: Path) -> None:
    # Create a new project
    verify_cli_command([pixi, "init", "."], cwd=tmp_pixi_workspace)

    # Verify that the manifest file is created
    manifest_path = tmp_pixi_workspace / "pixi.toml"
    assert manifest_path.exists()

    # Verify that the manifest file contains expected content
    manifest_content = manifest_path.read_text()
    assert "[workspace]" in manifest_content


def test_pixi_init_non_existing_dir(pixi: Path, tmp_pixi_workspace: Path) -> None:
    # Specify project dir
    project_dir = tmp_pixi_workspace / "project_dir"

    # Create a new project
    verify_cli_command([pixi, "init", project_dir])

    # Verify that the manifest file is created
    manifest_path = project_dir / "pixi.toml"
    assert manifest_path.exists()

    # Verify that the manifest file contains expected content
    manifest_content = manifest_path.read_text()
    assert "[workspace]" in manifest_content


def test_pixi_init_pixi_home_parent(pixi: Path, tmp_pixi_workspace: Path) -> None:
    pixi_home = tmp_pixi_workspace / ".pixi"
    pixi_home.mkdir(exist_ok=True)

    verify_cli_command(
        [pixi, "init", pixi_home.parent],
        ExitCode.FAILURE,
        # Test that we print a helpful error message
        stderr_contains="pixi init",
        env={"PIXI_HOME": str(pixi_home)},
    )


def test_pixi_init_import_environment_empty_pip(pixi: Path, tmp_pixi_workspace: Path) -> None:
    environment_file = tmp_pixi_workspace / "environment.yml"
    environment_file.write_text(
        """name: test
channels:
  - conda-forge
dependencies:
  - python=3.13
  - pip
  - pip:
"""
    )

    verify_cli_command(
        [pixi, "init", "--import", "environment.yml"],
        cwd=tmp_pixi_workspace,
    )

    manifest = tmp_pixi_workspace.joinpath("pixi.toml")

    assert manifest.is_file()

    assert tomli.loads(manifest.read_text()) == snapshot(
        {
            "workspace": IsPartialDict,
            "tasks": {},
            "dependencies": {"python": "3.13.*", "pip": "*"},
        }
    )


@pytest.mark.slow
def test_pixi_init_pyproject(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pyproject.toml"
    # Create a new project
    verify_cli_command([pixi, "init", tmp_pixi_workspace, "--format", "pyproject"])
    # Verify that install works
    verify_cli_command([pixi, "install", "--manifest-path", manifest_path])


def test_pixi_init_pyproject_read_only(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest_path = tmp_pixi_workspace / "pyproject.toml"
    manifest_path.write_text('[project]\nname = "foo"\n')
    manifest_path.chmod(0o444)

    # Failing to extend the existing pyproject.toml must report why
    verify_cli_command(
        [pixi, "init", tmp_pixi_workspace, "--format", "pyproject"],
        ExitCode.FAILURE,
        stderr_contains=["failed to extend", "pyproject.toml"],
        stderr_excludes="Missing field",
    )


def test_pixi_init_gitignore_append_newline(pixi: Path, tmp_pixi_workspace: Path) -> None:
    gitignore_path = tmp_pixi_workspace / ".gitignore"
    # Write some existing content without a trailing newline
    gitignore_path.write_text("data/")

    # Initialize pixi project
    verify_cli_command([pixi, "init", "."], cwd=tmp_pixi_workspace)

    # Verify that the .gitignore has the content appended on a new line
    gitignore_content = gitignore_path.read_text()
    assert gitignore_content.startswith("data/\n")
    assert ".pixi/*" in gitignore_content


def test_pixi_init_scm_none_skips_vcs_files(pixi: Path, tmp_pixi_workspace: Path) -> None:
    fresh_dir = tmp_pixi_workspace / "fresh"
    verify_cli_command([pixi, "init", "--scm", "none", fresh_dir])
    assert (fresh_dir / "pixi.toml").is_file()
    assert not (fresh_dir / ".gitignore").exists()
    assert not (fresh_dir / ".gitattributes").exists()

    existing_dir = tmp_pixi_workspace / "existing"
    existing_dir.mkdir()
    gitignore = existing_dir / ".gitignore"
    gitattributes = existing_dir / ".gitattributes"
    gitignore.write_text("custom-ignore/\n")
    gitattributes.write_text("*.bin binary\n")
    env_file = existing_dir / "environment.yml"
    env_file.write_text("name: test\nchannels:\n  - conda-forge\ndependencies:\n  - python=3.13\n")

    verify_cli_command(
        [pixi, "init", "--import", "environment.yml", "--scm", "none"],
        cwd=existing_dir,
    )
    assert (existing_dir / "pixi.toml").is_file()
    assert gitignore.read_text() == "custom-ignore/\n"
    assert gitattributes.read_text() == "*.bin binary\n"
