from pathlib import Path

from inline_snapshot import snapshot

from .common import ExitCode, verify_cli_command


def test_tree_all_environments(pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str) -> None:
    """`--all` prints identical trees once and leaves out environments
    without a matching package."""
    manifest = tmp_pixi_workspace / "pixi.toml"
    manifest.write_text(f"""
[workspace]
name = "tree-all"
channels = ["{dummy_channel_1}"]
platforms = ["linux-64", "osx-arm64"]

[dependencies]
dummy-a = "*"

[feature.test.dependencies]
dummy-g = "*"

[feature.other.dependencies]
dummy-f = "*"

[environments]
test = ["test"]
other = {{ features = ["other"], no-default-feature = true }}
""")
    tree = [pixi, "tree", "--manifest-path", manifest, "--all"]

    output = verify_cli_command([*tree, "-i", "^dummy-c$"])
    assert output.stdout == snapshot("""\
Environments: default (linux-64, osx-arm64), test (linux-64, osx-arm64)

dummy-c 0.1.0 
└── dummy-a 0.1.0 
    └── [feature: 'default']
""")

    output = verify_cli_command([*tree, "-i", "^dummy-b$", "--platform", "linux-64"])
    assert output.stdout == snapshot("""\
Environments: test (linux-64)

dummy-b 0.1.0 
└── dummy-g 0.1.0 
    └── [feature: 'test']
""")

    verify_cli_command(
        [*tree, "-i", "^nope$"],
        ExitCode.FAILURE,
        stderr_contains="no packages match '^nope$'",
    )
    verify_cli_command(
        [*tree, "--environment", "test"],
        ExitCode.INCORRECT_USAGE,
        stderr_contains="cannot be used with",
    )
