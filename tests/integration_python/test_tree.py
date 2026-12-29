import json
from pathlib import Path

from inline_snapshot import snapshot

from .common import ExitCode, verify_cli_command


def test_tree_multiple_environments_and_platforms(
    pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str
) -> None:
    """Passing `--environment` or `--platform` more than once prints the tree
    of each of those environments on each of those platforms, printing
    identical trees once."""
    manifest = tmp_pixi_workspace / "pixi.toml"
    manifest.write_text(f"""
[workspace]
name = "tree-environments"
channels = ["{dummy_channel_1}"]
platforms = ["linux-64", "osx-arm64"]

[dependencies]
dummy-a = "*"

[feature.test.dependencies]
dummy-g = "*"

[environments]
test = ["test"]
other = ["test"]
""")
    tree = [pixi, "tree", "--manifest-path", manifest, "-p", "linux-64"]

    output = verify_cli_command([*tree, "-e", "default", "-e", "test", "-i", "^dummy-c$"])
    assert output.stdout == snapshot("""\
Environments: default (linux-64), test (linux-64)

dummy-c 0.1.0 
└── dummy-a 0.1.0 
    └── [feature: 'default']
""")

    # `other` also has `dummy-b`, but wasn't asked for.
    output = verify_cli_command([*tree, "-e", "test", "-e", "default", "-i", "^dummy-b$"])
    assert output.stdout == snapshot("""\
Environments: test (linux-64)

dummy-b 0.1.0 
└── dummy-g 0.1.0 
    └── [feature: 'test']
""")

    output = verify_cli_command([*tree, "-e", "test", "-p", "osx-arm64", "-i", "^dummy-b$"])
    assert output.stdout == snapshot("""\
Environments: test (linux-64, osx-arm64)

dummy-b 0.1.0 
└── dummy-g 0.1.0 
    └── [feature: 'test']
""")

    # JSON lists every environment and platform, with an empty tree where no
    # package matches.
    output = verify_cli_command([*tree, "-e", "default", "-e", "test", "-i", "^dummy-b$", "--json"])
    trees = json.loads(output.stdout)
    assert trees == snapshot(
        [
            {"environment": "default", "platform": "linux-64", "tree": []},
            {
                "environment": "test",
                "platform": "linux-64",
                "tree": [
                    {
                        "name": "dummy-b",
                        "version": "0.1.0",
                        "kind": "conda",
                        "is_explicit": False,
                        "dev_sources": [],
                        "requested_in": [],
                        "via_extras": [],
                        "is_deduplicated": False,
                        "is_truncated": False,
                        "required_by": [
                            {
                                "name": "dummy-g",
                                "version": "0.1.0",
                                "kind": "conda",
                                "is_explicit": True,
                                "dev_sources": [],
                                "requested_in": [{"feature": "test", "dependency_type": "conda"}],
                                "via_extras": [],
                                "is_deduplicated": False,
                                "is_truncated": False,
                                "required_by": [],
                            }
                        ],
                    }
                ],
            },
        ]
    )

    # A single tree is wrapped the same way.
    output = verify_cli_command([*tree, "-e", "test", "-i", "^dummy-b$", "--json"])
    assert json.loads(output.stdout) == trees[1:]

    verify_cli_command(
        [*tree, "-e", "default", "-e", "test", "-i", "^nope$", "--json"],
        ExitCode.FAILURE,
        stderr_contains="no packages match '^nope$'",
    )
    verify_cli_command(
        [*tree, "-e", "default", "-e", "nope"],
        ExitCode.FAILURE,
        stderr_contains="unknown environment 'nope'",
    )
