The [conda-pypi](https://github.com/conda/conda-pypi) channel serves pure Python wheels from PyPI as conda packages.
Add it to your workspace and Pixi solves those wheels together with your conda packages, locks them in `pixi.lock`, and installs them like any other conda package.
This lets you use PyPI-only packages without `[pypi-dependencies]`.

!!! warning "Requires Pixi 0.84.1 or later"
    Older versions of Pixi don't read the wheel records in the channel, so packages that only exist as wheels are not found.
    Set [`requires-pixi`](../reference/pixi_manifest.md#requires-pixi-optional) to `">=0.84.1"` in workspaces that use the channel.

## How it works

The channel is hosted by Anaconda.
Its `noarch` repodata lists PyPI wheels in a `v3.whl` section next to regular conda records, following the draft [CEP for repodata wheel support](https://github.com/conda/ceps/pull/145).
Each wheel record carries conda metadata: a name, a version, the build string `py3_none_any_0`, `noarch: python`, and dependencies translated from the wheel's `Requires-Python` and `Requires-Dist`.
The channel hosts this metadata only; Pixi downloads the wheel itself from `files.pythonhosted.org`.

During the solve, wheel records compete with `.conda` and `.tar.bz2` records under the normal conda rules, including [channel priority](../advanced/channel_logic.md).
When the same build exists in several formats, Pixi prefers `.conda`, then `.whl`, then `.tar.bz2`.
At install time, Pixi unpacks the wheel into the package cache as a conda package and links it into the environment.
The installed package has a regular `conda-meta` record, and its `INSTALLER` file says `conda`.

## Adding the channel

Add `conda-pypi` after `conda-forge`:

```shell
pixi workspace channel add conda-pypi
```

```toml title="pixi.toml"
[workspace]
channels = ["conda-forge", "conda-pypi"]
platforms = ["linux-64", "osx-arm64", "win-64"]

[dependencies]
python = "3.13.*"
art = "*"
```

`art` is not on conda-forge, so Pixi takes it from conda-pypi.
`conda-pypi` is short for `https://conda.anaconda.org/conda-pypi`, like `conda-forge` is for `https://conda.anaconda.org/conda-forge`.

Wheels are `noarch` packages, so the same wheel serves every platform in the workspace.

### Keep conda-forge first

Pixi uses strict channel priority by default: a package comes from the first channel that has it.
With `conda-forge` first, Pixi uses the conda-pypi channel only for packages that conda-forge doesn't have.
If you put `conda-pypi` first, it also replaces conda-forge builds of pure Python packages, such as `boltons` or `black`, with wheels.

The conda-pypi project recommends the channel as a supplement to channels like conda-forge, not a replacement.

### Taking a package from conda-pypi on purpose

To use the wheel even though conda-forge has the package, pin the dependency to the channel:

```shell
pixi add conda-pypi::boltons
```

```toml title="pixi.toml"
[dependencies]
boltons = { version = "*", channel = "conda-pypi" }
```

Only the pinned package comes from conda-pypi.
Its dependencies follow channel priority as usual, so `black = { version = "*", channel = "conda-pypi" }` still takes `click` and `packaging` from conda-forge.

## Package names

The channel uses conda package names, which can differ from the PyPI project name.
Dependencies of wheels use the same names, so they match packages on conda-forge.
For example, PyPI's `typing-extensions` is `typing_extensions`, and `jupyterlab-code-formatter` is `jupyterlab_code_formatter`:

```shell
pixi add conda-pypi::typing_extensions   # works
pixi add conda-pypi::typing-extensions   # fails: no such package
```

## Extras and environment markers

Optional dependencies of a wheel become conda extras.
Select them with the `extras` field:

```toml title="pixi.toml"
[dependencies]
black = { version = "*", channel = "conda-pypi", extras = ["colorama"] }
```

Dependencies with a Python version marker become conditional dependencies.
`black` depends on `tomli` only for Python older than 3.11, so the solve adds `tomli` with `python = "3.10.*"` and leaves it out with `python = "3.13.*"`.

## Mixing with `[pypi-dependencies]`

Packages from the conda-pypi channel are conda packages, so Pixi handles them in the conda solve, before it resolves `[pypi-dependencies]`.
Pixi records them as installed PyPI packages for that second step, as it does for conda-forge packages, and uv doesn't install them again:

```toml title="pixi.toml"
[workspace]
channels = ["conda-forge", "conda-pypi"]
platforms = ["linux-64"]

[dependencies]
python = "3.13.*"
boltons = { version = "*", channel = "conda-pypi" }

[pypi-dependencies]
glom = "*"  # depends on boltons
```

```shell
$ pixi list
Name     Version  Build           Kind   Source
attrs    26.1.0                   pypi   https://pypi.org/simple
boltons  26.2.0   py3_none_any_0  conda  https://conda.anaconda.org/conda-pypi
face     26.0.1                   pypi   https://pypi.org/simple
glom     25.12.0                  pypi   https://pypi.org/simple
...
```

Because the channel holds PyPI wheels, Pixi maps each package to the PyPI project with the same name.
It never looks these packages up in the [conda-PyPI mapping](conda_pypi.md#mapping-order); you can still override them with [`conda-pypi-map`](../reference/pixi_manifest.md#conda-pypi-map-optional).

Use the conda-pypi channel when the package has no dependencies that need to be built and you want it in the same solve as your conda packages.
Use `[pypi-dependencies]` for source distributions, Git or path dependencies, editable installs, compiled wheels, and custom package indexes.

## The lock file

Wheels from the channel are locked as `conda` packages.
The URL points at the wheel on PyPI, and `channel` records where the metadata came from:

```yaml title="pixi.lock"
- conda: https://files.pythonhosted.org/packages/d2/ac/1f8e4f4855e382a67392ca3bba329cb93aba1e3039289c52a86bf337f7a2/boltons-26.2.0-py3-none-any.whl
  name: boltons
  version: 26.2.0
  build: py3_none_any_0
  subdir: noarch
  noarch: python
  sha256: 41942cbce440211bbcf2487ccdc356964ad674f95a01068b8a0dd7a1d1fed036
  md5: 393dc9999f6cf8c41976b1e57f0355dd
  depends:
  - python>=3.7
  channel: https://conda.anaconda.org/conda-pypi
  file_name: boltons-26.2.0-py3_none_any_0.whl
  purls:
  - pkg:pypi/boltons
  size: 199536
```

Pixi checks the wheel against the locked `sha256` when it installs it.
Converted wheels live in the package cache under `pkgs/wheels-v2/`, next to the extracted conda packages, so `pixi install --frozen` works offline once a wheel is cached.

## Global tools, `pixi exec` and `pixi search`

`pixi global` also solves with wheels, so you can install command line tools that only exist on PyPI:

```shell
pixi global install -c conda-forge -c conda-pypi --with python=3.13 art
```

Pixi exposes the wheel's console scripts like those of any other package.

`pixi exec` and `pixi search` see wheels too:

```shell
pixi exec -c conda-forge -c conda-pypi -s python=3.13 -s conda-pypi::black -- black --version
pixi search -c conda-pypi art
```

!!! note "Pixi 0.87.0 and older"
    In Pixi 0.87.0 and older, `pixi exec` and `pixi search` don't use the wheel records: `pixi exec -s art` fails with "No candidates were found for art", and `pixi search` doesn't list wheel-only packages.

## Limitations

- **Pure Python wheels only.** The channel has no compiled wheels. A package like `orjson` can't come from it; use conda-forge or `[pypi-dependencies]`.
- **No vetting.** Packages are not reviewed or scanned, so the security posture matches installing from PyPI directly.
- **Experimental format.** The repodata format follows a draft CEP that can still change, and newer channel data may need a newer Pixi.
