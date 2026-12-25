import json
from pathlib import Path

from inline_snapshot import snapshot

from .common import ExitCode, verify_cli_command


def test_tree_all_environments(pixi: Path, tmp_pixi_workspace: Path, dummy_channel_1: str) -> None:
    """`--all` prints identical trees once and leaves out environments
    without a matching package. `--environment` and `--platform` limit it to
    the environments and platforms passed."""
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

    # JSON lists every environment on each platform, including those without
    # a match.
    output = verify_cli_command([*tree, "-i", "^dummy-c$", "--json"])
    assert [
        (tree["environment"], tree["platform"], [node["name"] for node in tree["tree"]])
        for tree in json.loads(output.stdout)
    ] == snapshot(
        [
            ("default", "linux-64", ["dummy-c"]),
            ("default", "osx-arm64", ["dummy-c"]),
            ("test", "linux-64", ["dummy-c"]),
            ("test", "osx-arm64", ["dummy-c"]),
            ("other", "linux-64", []),
            ("other", "osx-arm64", []),
        ]
    )

    verify_cli_command(
        [*tree, "-i", "^nope$"],
        ExitCode.FAILURE,
        stderr_contains="no packages match '^nope$'",
    )

    # `--environment` limits `--all` to the environments passed, still on
    # each of their locked platforms.
    output = verify_cli_command([*tree, "-e", "test", "-i", "^dummy-b$"])
    assert output.stdout == snapshot("""\
Environments: test (linux-64, osx-arm64)

dummy-b 0.1.0 
└── dummy-g 0.1.0 
    └── [feature: 'test']
""")

    # The environments and platforms passed keep their order.
    output = verify_cli_command(
        [
            *tree,
            "-e",
            "other",
            "-e",
            "test",
            "-p",
            "osx-arm64",
            "-p",
            "linux-64",
            "-i",
            "^dummy-c$",
            "--json",
        ]
    )
    assert [
        (tree["environment"], tree["platform"], [node["name"] for node in tree["tree"]])
        for tree in json.loads(output.stdout)
    ] == snapshot(
        [
            ("other", "osx-arm64", []),
            ("other", "linux-64", []),
            ("test", "osx-arm64", ["dummy-c"]),
            ("test", "linux-64", ["dummy-c"]),
        ]
    )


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
