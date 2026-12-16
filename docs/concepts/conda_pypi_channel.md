The [conda-pypi channel](https://github.com/conda/conda-pypi) makes pure Python wheels from PyPI available in `[dependencies]`. Use it when you want a wheel solved together with your conda packages. Use `[pypi-dependencies]` for compiled wheels, source distributions, editable installs, Git or path dependencies, and custom Python indexes.

## Adding the channel

In a workspace that already uses conda-forge, run:

```shell
pixi workspace channel add conda-pypi
pixi add art
```

The resulting channel order matters:

```toml title="pixi.toml"
[workspace]
channels = ["conda-forge", "conda-pypi"]
requires-pixi = ">=0.84.1"
```

With [strict channel priority](../advanced/channel_logic.md), conda-forge supplies packages it has; conda-pypi supplies the rest. Pixi versions before 0.84.1 don't read the channel's wheel records.

To choose the wheel even when conda-forge has a build, pin the package to the channel:

```shell
pixi add conda-pypi::boltons
```

The pin applies only to `boltons`. Its dependencies follow normal channel priority. If a `[pypi-dependencies]` entry also needs `boltons`, the wheel can satisfy it like any other mapped conda package; see [How Pixi resolves dependencies](conda_pypi.md).

## Names and extras

Use the **conda** package name: for PyPI's `typing-extensions`, run `pixi add conda-pypi::typing_extensions`. To request an optional dependency group, use the conda `extras` field:

```toml title="pixi.toml"
[dependencies]
black = { version = "*", channel = "conda-pypi", extras = ["colorama"] }
```

## Global tools, `pixi exec` and `pixi search`

```shell
pixi search -c conda-pypi art
pixi exec -c conda-forge -c conda-pypi -s python=3.13 -s conda-pypi::black -- black --version
pixi global install -c conda-forge -c conda-pypi --with python=3.13 art
```

Pixi 0.87.0 and older don't include channel wheels in `pixi exec` or `pixi search`.

## What gets installed

The channel hosts metadata, not wheel files. Its `noarch` repodata lists wheel records under `v3.whl`, following the [draft CEP for wheel support](https://github.com/conda/ceps/pull/145). The records translate Python requirements and environment markers into conda dependencies. For the same build, Pixi prefers `.conda` over `.whl`, and `.whl` over `.tar.bz2`.

In `pixi.lock`, the package is recorded as `conda`: its URL points to the wheel on `files.pythonhosted.org`, while `channel` identifies the source of the metadata. Pixi checks the locked hash and installs the wheel with a `conda-meta` record. As with other channels, you trust its metadata to identify the right artifact and dependencies; inclusion is not a review of the package.
