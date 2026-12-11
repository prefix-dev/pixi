# Pixi on distributed clusters

On Unix-like clusters, keeping Pixi and its environments on node-local storage reduces I/O on the shared filesystem.
Nodes can still [reuse a shared read-only package cache](#reuse-a-shared-read-only-package-cache) instead of downloading common packages separately.

## For users

Without administrator access, add the following function to `~/.shrc`. It installs Pixi on each node the first time you use it.
Set `PIXI_HOME` to a directory on local storage. If your administrator already sets `XDG_CACHE_HOME` to a node-local directory, keep that setting.

```bash
# Example for a cluster that provides a node-local $LOCALSCRATCH.
export PIXI_HOME="$LOCALSCRATCH/$USER/pixi"
export XDG_CACHE_HOME="$LOCALSCRATCH/$USER/cache"
export PATH=$PIXI_HOME/bin:$PATH

pixi() {
    local entrypoint="$PIXI_HOME/bin/pixi"

    if [ ! -f $entrypoint ]
    then
        echo "First-time Pixi setup..."
        (curl -fsSL https://pixi.sh/install.sh | PIXI_NO_PATH_UPDATE=true sh) > /dev/null
    fi

    # Keep workspace environments off the shared filesystem.
    command "$entrypoint" config set detached-environments true
    command "$entrypoint" "$@"
}
```

Load `~/.shrc` from your shell and set `ENV` for interactive `sh` sessions. For Bash, add this to `~/.bashrc`:

```bash
export ENV="$HOME/.shrc"
source "$ENV"
```

## For administrators

If you deploy Pixi to each node centrally, set these variables in users' shells. Here `$LOCALSCRATCH` is a node-local filesystem:

```bash
export XDG_CACHE_HOME="$LOCALSCRATCH/$USER/cache"
export PIXI_HOME="$LOCALSCRATCH/$USER/pixi"
export PATH="$PIXI_HOME/bin:$PATH"
```

To keep workspace environments on the node rather than alongside the manifest, set this in `/etc/pixi/config.toml`:

```toml
detached-environments = true
```

### Reuse a shared read-only package cache

If you maintain a conda package cache on a shared mount, add it to `/etc/pixi/config.toml`:

```toml
[[package-cache.layers]]
path = "/shared/conda/pkgs"
writable = false
```

Pixi looks for extracted packages on the mount before checking the user's node-local cache.
If neither has the package, Pixi writes it to the node-local cache, not the shared mount.
See [`package-cache`](../reference/pixi_configuration.md#package-cache) for layer order, package filters, and write policies.

## Global tools are local to each node

With a node-local `PIXI_HOME`, install global tools on each node where you need them.
For a workspace on the shared filesystem, `pixi run` or `pixi shell` creates the local environment on demand.
