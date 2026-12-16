# conda-pypi integration

This example uses packages from the [conda-pypi](https://github.com/conda/conda-pypi) channel together with conda-forge.
See [Using the conda-pypi channel](https://pixi.sh/latest/concepts/conda_pypi/#using-the-conda-pypi-channel) for details.

- `python` comes from conda-forge.
- `boltons` and `black` are wheels from the conda-pypi channel, installed as conda packages.

Run the smoke test with:

```sh
pixi run test
```
