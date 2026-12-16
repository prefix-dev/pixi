Pixi solves `[dependencies]` from conda channels first. It then resolves `[pypi-dependencies]` against that result. The important distinction is *where you declare the dependency*, not whether the package was originally published on PyPI.

## Solvers

1. Pixi uses [resolvo](https://github.com/prefix-dev/resolvo) to solve the conda dependencies, including Python itself.
2. Pixi maps the selected conda packages to the Python distributions they provide.
3. [uv](https://github.com/astral-sh/uv) resolves the remaining PyPI requirements, treating the mapped packages as pinned to their conda versions.

For example, `pandas` requires `numpy`:

```toml title="pixi.toml"
[dependencies]
python = "3.13.*"
numpy = "*"

[pypi-dependencies]
pandas = "*"
```

If the conda version of `numpy` satisfies `pandas`, uv uses it rather than installing a second copy. If you remove `numpy` from `[dependencies]` and nothing else pulls it into the conda solve, uv resolves it from PyPI instead.

For a pure Python wheel that you want in the **first** solve, see [Using the conda-pypi channel](conda_pypi_channel.md). You don't need that channel to use `[pypi-dependencies]`.

## Mapping order

Conda and PyPI names can differ: the conda package `pytorch`, for example, provides the Python distribution `torch`. Pixi consults workspace mappings first, then its default [conda-to-PyPI mapping](https://prefix-dev.github.io/parselmouth/). If neither has an entry, Pixi can fall back to the conda name. This fallback is enabled by default for conda-forge. For conda-pypi wheels, Pixi skips the default mapping lookup and uses the same-name fallback directly unless the workspace overrides it.

### Overriding the name mapping

To supply a name for one package without replacing the rest of the mapping:

```toml title="pixi.toml"
[workspace.conda-pypi-map]
conda-forge = { mapping = { pytorch = "torch" } }
```

See [`conda-pypi-map`](../reference/pixi_manifest.md#conda-pypi-map-optional) for inline entries, mapping files, and how to disable mapping for a package or channel.

### Offline and firewall-restricted environments

If `conda-mapping.prefix.dev` is unreachable, use a local mapping file with `mapping-mode = "replace"`:

```toml title="pixi.toml"
[workspace.conda-pypi-map]
conda-forge = { location = "mapping.json", mapping-mode = "replace" }
```

Omit `location` to rely on the same-name fallback alone. That won't identify packages whose names differ between ecosystems.

## Pinned package conflicts

The PyPI solver cannot revise the conda solve. If conda selects `typing_extensions` 4.15 and a PyPI dependency requires `typing-extensions<4.15`, the environment is unsatisfiable, even if an older conda build would work.

Apply the bound in the conda solve. Use `[dependencies]` if you need the package directly, or [`[constraints]`](../reference/pixi_manifest.md#constraints) if it's only a transitive dependency:

```toml title="pixi.toml"
[constraints]
typing_extensions = "<4.15"
```

### PyPI overrides vs constraints

A constraint narrows the allowed versions without adding a dependency. A [PyPI dependency override](../advanced/override.md) instead *replaces* the requirement uv sees. Use a conda constraint when the version that needs to change was selected by conda.
