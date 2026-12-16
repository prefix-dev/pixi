from pathlib import Path

from .common import ALL_PLATFORMS, ExitCode, verify_cli_command


def test_variable_expansion(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace.joinpath("pixi.toml")
    toml = f"""
        [workspace]
        channels = ["conda-forge"]
        name = "expansion-test"
        platforms = {ALL_PLATFORMS}
        version = "0.1.0"

        [activation.env]
        TEST_VAR = "$PIXI_PROJECT_NAME"

        [target.win-64.activation.env]
        TEST_VAR = "%PIXI_PROJECT_NAME%"

        [tasks]
        start = "echo The project name is $TEST_VAR"
        """
    manifest.write_text(toml)

    # If variable expansion works, we expect `$PIXI_PROJECT_NAME` to expand to the project name "expansion-test"
    verify_cli_command(
        [pixi, "run", "--manifest-path", manifest, "start"],
        stdout_contains="The project name is expansion-test",
    )


def test_install_rejects_relative_cache_dir(pixi: Path, tmp_pixi_workspace: Path) -> None:
    manifest = tmp_pixi_workspace / "pixi.toml"
    manifest.write_text(f'[workspace]\nname = "test"\nchannels = []\nplatforms = {ALL_PLATFORMS}\n')
    verify_cli_command(
        [pixi, "install", "--manifest-path", manifest],
        env={"PIXI_CACHE_DIR": ".pixi_cache"},
        expected_exit_code=ExitCode.FAILURE,
        stderr_contains="`PIXI_CACHE_DIR` must be an absolute path, got: .pixi_cache",
        stderr_excludes="panicked",
    )
