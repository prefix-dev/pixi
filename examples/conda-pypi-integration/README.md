# conda-pypi integration

This example uses packages from the [conda-pypi](https://github.com/conda/conda-pypi) channel together with conda-forge.
See the [conda-pypi channel docs](https://pixi.sh/latest/concepts/conda_pypi_channel/) for details.

- `python` comes from conda-forge.
- `boltons` and `black` are wheels from the conda-pypi channel, installed as conda packages.

Run the smoke test with:

```sh
pixi run test
```
