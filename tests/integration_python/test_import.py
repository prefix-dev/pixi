import os
from collections.abc import Iterable
from pathlib import Path
from typing import ClassVar

import tomli
import yaml
from dirty_equals import IsPartialDict
from inline_snapshot import snapshot

from .common import (
    ExitCode,
    verify_cli_command,
)


class TestImport:
    simple_env_yaml: ClassVar[dict[str, Iterable[str]]] = {
        "name": "simple-env",
        "channels": ["conda-forge"],
        "dependencies": ["python"],
    }

    def test_import_invalid_format(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_environment.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.simple_env_yaml, file)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # try to import as an invalid format
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=foobar",
            ],
            ExitCode.INCORRECT_USAGE,
            stderr_contains="invalid value 'foobar' for '--format <FORMAT>'",
        )


class TestCondaEnv:
    simple_env_yaml: ClassVar[dict[str, Iterable[str]]] = {
        "name": "simple-env",
        "channels": ["conda-forge"],
        "dependencies": ["python"],
    }

    cowpy_env_yaml: ClassVar[dict[str, Iterable[str]]] = {
        "name": "cowpy",
        "channels": ["conda-forge"],
        "dependencies": ["cowpy"],
    }

    noname_env_yaml: ClassVar[dict[str, Iterable[str]]] = {
        "channels": ["conda-forge"],
        "dependencies": ["python"],
    }

    xpx_env_yaml: ClassVar[dict[str, Iterable[str]]] = {
        "name": "array-api-extra",
        "channels": ["conda-forge"],
        "dependencies": ["array-api-extra"],
    }

    complex_env_yaml: ClassVar[dict[str, Iterable[str]]] = {
        "name": "complex-env",
        "channels": ["conda-forge", "bioconda"],
        "dependencies": ["cowpy=1.1.4", "libblas=*=*openblas", "snakemake-minimal"],
    }

    url_channel_dep_env_yaml: ClassVar[dict[str, Iterable[str]]] = {
        "name": "url-channel-dep-env",
        "channels": ["conda-forge"],
        "dependencies": [
            "https://someartifactory.com/artifactory/api/conda/chaos-conda-dev/::somepackage==0.1.0"
        ],
    }

    def test_import_conda_env(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_environment.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.simple_env_yaml, file)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import a simple `environment.yml`
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=conda-env",
            ],
        )

        # check that no environments are installed
        assert not os.path.isdir(tmp_pixi_workspace / ".pixi/envs")

        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "python" in parsed_manifest["environments"]["simple-env"]["dependencies"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "environments": {
                    "simple-env": {
                        "no-default-feature": True,
                        "channels": ["conda-forge"],
                        "dependencies": {"python": "*"},
                    }
                },
            }
        )

    def test_import_uses_workspace_multichannels(
        self, pixi: Path, tmp_pixi_workspace: Path
    ) -> None:
        manifest = tmp_pixi_workspace / "pixi.toml"
        manifest.write_text(
            '[workspace]\nname = "test"\nchannels = []\nplatforms = ["linux-64"]\n'
            '[workspace.multichannels]\ndefaults = ["a", "b"]\n'
        )
        env_file = tmp_pixi_workspace / "environment.yml"
        env_file.write_text("name: imported\nchannels: [defaults]\ndependencies: [a::python]\n")

        verify_cli_command([pixi, "import", "--manifest-path", manifest, env_file])

        imported = tomli.loads(manifest.read_text())["environments"]["imported"]
        assert imported["channels"] == ["defaults"]
        assert imported["dependencies"]["python"]["channel"] == "a"

    def test_import_no_format(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        # should default to CondaEnv
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_environment.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.simple_env_yaml, file)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import a simple `environment.yml` without specifying `format`
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
            ],
        )

        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "python" in parsed_manifest["environments"]["simple-env"]["dependencies"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "environments": {
                    "simple-env": {
                        "no-default-feature": True,
                        "channels": ["conda-forge"],
                        "dependencies": {"python": "*"},
                    }
                },
            }
        )

    def test_import_no_name(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "noname.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.noname_env_yaml, file)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import an `environment.yml` without a name
        verify_cli_command(
            [
                pixi,
                "import",
                "--format=conda-env",
                "--manifest-path",
                manifest_path,
                import_file_path,
            ],
            ExitCode.FAILURE,
            stderr_contains="Missing name: provide --feature or --environment, or set `name:`",
        )

        # Providing a feature name succeeds
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--feature=foobar",
            ],
        )

    def test_import_platforms(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_environment.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.simple_env_yaml, file)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import a simple `environment.yml` for linux-64 only
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--platform=linux-64",
            ],
        )

        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert (
            "python"
            in parsed_manifest["environments"]["simple-env"]["target"]["linux-64"]["dependencies"]
        )
        assert "osx-arm64" not in parsed_manifest["environments"]["simple-env"]["target"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "environments": {
                    "simple-env": {
                        "no-default-feature": True,
                        "platforms": ["linux-64"],
                        "channels": ["conda-forge"],
                        "target": {"linux-64": {"dependencies": {"python": "*"}}},
                    }
                },
            }
        )

    def test_import_feature_environment(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_environment.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.simple_env_yaml, file)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # by default, the imported content is written inline on an environment
        # named after the imported file, with no-default-feature: True
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "python" in parsed_manifest["environments"]["simple-env"]["dependencies"]
        assert parsed_manifest["environments"]["simple-env"]["no-default-feature"] is True
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "environments": {
                    "simple-env": {
                        "no-default-feature": True,
                        "channels": ["conda-forge"],
                        "dependencies": {"python": "*"},
                    }
                },
            }
        )

        # importing with --feature creates the feature and registers it on
        # the environment of the same name
        import_file_path = tmp_pixi_workspace / "cowpy.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.cowpy_env_yaml, file)

        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--feature=simple-env",
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "cowpy" in parsed_manifest["feature"]["simple-env"]["dependencies"]
        assert "cowpy" not in parsed_manifest["environments"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "simple-env": {
                        "channels": ["conda-forge"],
                        "dependencies": {"cowpy": "*"},
                    }
                },
                "environments": {
                    "simple-env": {
                        "features": ["simple-env"],
                        "channels": ["conda-forge"],
                        "no-default-feature": True,
                        "dependencies": {"python": "*"},
                    }
                },
            }
        )

        # we can create a new feature and add it to an existing environment
        import_file_path = tmp_pixi_workspace / "array-api-extra.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.xpx_env_yaml, file)

        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--environment=simple-env",
                "--feature=array-api-extra",
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "array-api-extra" in parsed_manifest["feature"]["array-api-extra"]["dependencies"]
        assert "array-api-extra" in parsed_manifest["environments"]["simple-env"]["features"]
        # no new environment should be created
        assert "array-api-extra" not in parsed_manifest["environments"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "simple-env": {
                        "channels": ["conda-forge"],
                        "dependencies": {"cowpy": "*"},
                    },
                    "array-api-extra": {
                        "channels": ["conda-forge"],
                        "dependencies": {"array-api-extra": "*"},
                    },
                },
                "environments": {
                    "simple-env": {
                        "features": ["simple-env", "array-api-extra"],
                        "channels": ["conda-forge"],
                        "no-default-feature": True,
                        "dependencies": {"python": "*"},
                    }
                },
            }
        )

        # we can create a new feature (and a matching env by default)
        import_file_path = tmp_pixi_workspace / "cowpy.yml"
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--feature=farm",
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "farm" in parsed_manifest["environments"]["farm"]["features"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "simple-env": {
                        "channels": ["conda-forge"],
                        "dependencies": {"cowpy": "*"},
                    },
                    "array-api-extra": {
                        "channels": ["conda-forge"],
                        "dependencies": {"array-api-extra": "*"},
                    },
                    "farm": {"channels": ["conda-forge"], "dependencies": {"cowpy": "*"}},
                },
                "environments": {
                    "simple-env": {
                        "features": ["simple-env", "array-api-extra"],
                        "channels": ["conda-forge"],
                        "no-default-feature": True,
                        "dependencies": {"python": "*"},
                    },
                    "farm": {"features": ["farm"], "no-default-feature": True},
                },
            }
        )

        # `--environment` without a feature writes the content inline
        import_file_path = tmp_pixi_workspace / "array-api-extra.yml"
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--environment=data",
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "array-api-extra" in parsed_manifest["environments"]["data"]["dependencies"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "simple-env": {
                        "channels": ["conda-forge"],
                        "dependencies": {"cowpy": "*"},
                    },
                    "array-api-extra": {
                        "channels": ["conda-forge"],
                        "dependencies": {"array-api-extra": "*"},
                    },
                    "farm": {"channels": ["conda-forge"], "dependencies": {"cowpy": "*"}},
                },
                "environments": {
                    "simple-env": {
                        "features": ["simple-env", "array-api-extra"],
                        "channels": ["conda-forge"],
                        "no-default-feature": True,
                        "dependencies": {"python": "*"},
                    },
                    "farm": {"features": ["farm"], "no-default-feature": True},
                    "data": {
                        "no-default-feature": True,
                        "channels": ["conda-forge"],
                        "dependencies": {"array-api-extra": "*"},
                    },
                },
            }
        )

    def test_import_channels_and_versions(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "complex_environment.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.complex_env_yaml, file)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import an environment which uses bioconda, pins versions, and specifies a variant
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "environments": {
                    "complex-env": {
                        "no-default-feature": True,
                        "channels": ["conda-forge", "bioconda"],
                        "dependencies": {
                            "cowpy": "1.1.4.*",
                            "libblas": {"version": "*", "build": "*openblas"},
                            "snakemake-minimal": "*",
                        },
                    }
                },
            }
        )

    def test_import_url_channel_dep(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        """
        Check that channels are parsed correctly when a conda-env file provides a
        dependency of the form `url::pkg` under `dependencies:`.
        Regression test for prefix-dev/pixi#4195.
        """
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "url_channel_dep_env.yml"
        with open(import_file_path, "w") as file:
            yaml.dump(self.url_channel_dep_env_yaml, file)

        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import an environment with a `url::pkg` dependency
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=conda-env",
            ],
        )

        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert (
            "https://someartifactory.com/artifactory/api/conda/chaos-conda-dev"
            in parsed_manifest["environments"]["url-channel-dep-env"]["channels"]
        )
        assert parsed_manifest == snapshot(
            {
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "environments": {
                    "url-channel-dep-env": {
                        "no-default-feature": True,
                        "channels": [
                            "conda-forge",
                            "https://someartifactory.com/artifactory/api/conda/chaos-conda-dev",
                        ],
                        "dependencies": {
                            "somepackage": {
                                "version": "==0.1.0",
                                "channel": "https://someartifactory.com/artifactory/api/conda/chaos-conda-dev",
                            }
                        },
                    }
                },
            }
        )


class TestPypiTxt:
    simple_txt: str = "cowpy"
    xpx_txt: str = "array-api-extra"
    numpy_txt: str = "numpy<2"
    complex_txt: str = """
-c numpy_requirements.txt
cowpy==1.1.4
-r xpx_requirements.txt
"""

    def test_pypi_txt(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.simple_txt)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import a simple environment
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=pypi-txt",
                "--feature=simple-env",
            ],
        )

        # check that no environments are installed
        assert not os.path.isdir(tmp_pixi_workspace / ".pixi/envs")

        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "cowpy" in parsed_manifest["feature"]["simple-env"]["pypi-dependencies"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {"simple-env": {"pypi-dependencies": {"cowpy": "*"}}},
                "environments": {
                    "simple-env": {"features": ["simple-env"], "no-default-feature": True}
                },
            }
        )

    def test_no_name(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.simple_txt)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=pypi-txt",
            ],
            ExitCode.FAILURE,
            stderr_contains="Missing name: provide --feature or --environment",
        )

        # Providing a feature name succeeds
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--feature=foobar",
            ],
        )

    def test_platforms(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.simple_txt)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import an environment for linux-64 only
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=pypi-txt",
                "--feature=simple-env",
                "--platform=linux-64",
            ],
        )

        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert (
            "cowpy"
            in parsed_manifest["feature"]["simple-env"]["target"]["linux-64"]["pypi-dependencies"]
        )
        assert "osx-arm64" not in parsed_manifest["feature"]["simple-env"]["target"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "simple-env": {
                        "platforms": ["linux-64"],
                        "target": {"linux-64": {"pypi-dependencies": {"cowpy": "*"}}},
                    }
                },
                "environments": {
                    "simple-env": {"features": ["simple-env"], "no-default-feature": True}
                },
            }
        )

    def test_feature_environment(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "simple_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.simple_txt)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # by default, a new env and feature are created with the same name when one of the flags
        # is provided. The env has no-default-feature.
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=pypi-txt",
                "--feature=simple-env",
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "simple-env" in parsed_manifest["environments"]["simple-env"]["features"]
        assert parsed_manifest["environments"]["simple-env"]["no-default-feature"] is True
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {"simple-env": {"pypi-dependencies": {"cowpy": "*"}}},
                "environments": {
                    "simple-env": {"features": ["simple-env"], "no-default-feature": True}
                },
            }
        )

        # we can import into an existing feature
        import_file_path = tmp_pixi_workspace / "xpx_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.xpx_txt)

        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=pypi-txt",
                "--feature=simple-env",
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "array-api-extra" in parsed_manifest["feature"]["simple-env"]["pypi-dependencies"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "simple-env": {"pypi-dependencies": {"cowpy": "*", "array-api-extra": "*"}}
                },
                "environments": {
                    "simple-env": {"features": ["simple-env"], "no-default-feature": True}
                },
            }
        )

        # we can create a new feature and add it to an existing environment
        import_file_path = tmp_pixi_workspace / "numpy_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.numpy_txt)

        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=pypi-txt",
                "--environment=simple-env",
                "--feature=numpy",
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "numpy" in parsed_manifest["feature"]["numpy"]["pypi-dependencies"]
        assert "numpy" in parsed_manifest["environments"]["simple-env"]["features"]
        # no new environment should be created
        assert "numpy" not in parsed_manifest["environments"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "simple-env": {"pypi-dependencies": {"cowpy": "*", "array-api-extra": "*"}},
                    "numpy": {"pypi-dependencies": {"numpy": "<2"}},
                },
                "environments": {
                    "simple-env": {"features": ["simple-env", "numpy"], "no-default-feature": True}
                },
            }
        )

        # `--environment` without a feature writes the content inline
        import_file_path = tmp_pixi_workspace / "xpx_requirements.txt"
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--environment=data",
            ],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert "array-api-extra" in parsed_manifest["environments"]["data"]["pypi-dependencies"]
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "simple-env": {"pypi-dependencies": {"cowpy": "*", "array-api-extra": "*"}},
                    "numpy": {"pypi-dependencies": {"numpy": "<2"}},
                },
                "environments": {
                    "simple-env": {"features": ["simple-env", "numpy"], "no-default-feature": True},
                    "data": {
                        "no-default-feature": True,
                        "pypi-dependencies": {"array-api-extra": "*"},
                    },
                },
            }
        )

    def test_versions_include_constraints(self, pixi: Path, tmp_pixi_workspace: Path) -> None:
        manifest_path = tmp_pixi_workspace / "pixi.toml"

        import_file_path = tmp_pixi_workspace / "numpy_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.numpy_txt)

        import_file_path = tmp_pixi_workspace / "xpx_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.xpx_txt)

        import_file_path = tmp_pixi_workspace / "complex_requirements.txt"
        with open(import_file_path, "w") as file:
            file.write(self.complex_txt)

        # Create a new project
        verify_cli_command([pixi, "init", tmp_pixi_workspace])

        # Import an environment which pins versions and uses -c and -r
        verify_cli_command(
            [
                pixi,
                "import",
                "--manifest-path",
                manifest_path,
                import_file_path,
                "--format=pypi-txt",
                "--feature=complex-env",
            ],
            # `-c` constraints should be warned about and ignored
            stderr_contains=["Constraints detected"],
        )
        parsed_manifest = tomli.loads(manifest_path.read_text())
        assert parsed_manifest == snapshot(
            {
                # these keys are irrelevant and some are machine-dependent
                "workspace": IsPartialDict,
                "tasks": {},
                "dependencies": {},
                "feature": {
                    "complex-env": {
                        "pypi-dependencies": {"cowpy": "==1.1.4", "array-api-extra": "*"}
                    }
                },
                "environments": {
                    "complex-env": {"features": ["complex-env"], "no-default-feature": True}
                },
            }
        )
