# pixi-build-ros

The `pixi-build-ros` backend is designed for building [ROS (Robot Operating System)](https://www.ros.org/) packages using the native ROS build systems.
No more requirement to use `colcon` or `catkin_tools` to build your ROS packages.
It provides seamless integration with Pixi's package management workflow while supporting ROS1 and ROS2 packages with automatic dependency resolution.

!!! warning
    `pixi-build` is a preview flag, and will change until it is stabilized.
    This is why we require users to opt in to that feature by adding "pixi-build" to `workspace.preview`.

    ```toml
    [workspace]
    preview = ["pixi-build"]
    ```

## Overview

This backend automatically generates conda packages from ROS projects by:

- **package.xml Integration**: Automatically reads package metadata (name, version, description, maintainers, dependencies) from your ROS `package.xml` file
- **Multi-build system support**: Supports ament_cmake, ament_python, catkin, and cmake build types
- **ROS Distribution Support**: Works with both ROS1 and ROS2 distributions (noetic, humble, jazzy, etc.)
- **Cross-platform support**: Supports Linux, macOS and Windows
- **Automatic dependency mapping**: Maps ROS dependencies to conda packages using RoboStack mappings

## Basic Usage

To use the ROS backend in your `pixi.toml`, add it to your package's build configuration:

```toml
[workspace]
preview = ["pixi-build"]
channels = [
    "https://prefix.dev/robostack-jazzy",  # or robostack-humble, robostack-noetic, etc.
    "https://prefix.dev/conda-forge"
]
platforms = ["linux-64", "osx-arm64"]

[package.build]
backend = { name = "pixi-build-ros" }

[package.build.config]
distro = "jazzy"  # or "humble", "noetic", etc.
```

??? Note "Workspace Configuration"
    The workspace can be defined in the `pixi.toml` of the package or in a separate `pixi.toml` at the workspace root.
    For example, with a workspace structure like this:
    ```shell
    tree -L 2
    .
    ├── pixi.toml  # Workspace configuration
    └── src
        └── my_ros_package
            ├── package.xml  # ROS package manifest
            └── pixi.toml  # Package configuration
    ```

Then you can run `pixi publish` to create conda packages for your ROS packages.
```shell
pixi publish --target-dir ./output
```

When you want to install it into your environment, you can do so by adding the following to your workspace `pixi.toml`:

```toml
[dependencies]
ros2-my-ros-package = { path = "." }
# or if the package is in a separate pixi.toml
# ros2-my-ros-package = { path = "src/my_ros_package" }
```
Note that you need to specify the `ros2-` prefix (`ros-<distro>-` for ROS 1) when you use a distro configuration.

!!! note "Migrating from `ros-<distro>-` names"
    Earlier versions of the backend named ROS 2 packages `ros-<distro>-<name>`.
    By default the backend also builds each ROS 2 package as `ros-<distro>-<name>`, with the same contents as `ros2-<name>`, so such entries in your `pixi.toml` keep working.
    Both packages install the same files, so they conflict: an environment that asks for both names fails to solve.
    A dependency in a package's `pixi.toml` under either name replaces the `package.xml` dependency under the other, in both packages.
    [`package-name-mode`](#package-name-mode) selects which names are built.
    New entries should use `ros2-<name>`, e.g. `ros2-my-ros-package` instead of `ros-jazzy-my-ros-package`.
    RoboStack builds its ROS 2 packages for macOS 14 or newer, so declare `macos = "14.0"` on your workspace's macOS [platforms](../../workspace/multi_platform_configuration.md#declared-detected-and-required-virtual-packages):

    ```toml
    [workspace]
    platforms = ["linux-64", { subdir = "osx-arm64", macos = "14.0" }]
    ```


### Automatic Metadata Detection

The backend will automatically read metadata from your `package.xml` file to populate package information **that is not** explicitly defined in your `pixi.toml`.
This includes:

- **Package name and version**: Automatically used if not specified in `pixi.toml`
- **Description**: Uses the description from `package.xml`
- **Maintainers**: Extracted from maintainer fields in `package.xml`
- **Homepage**: From URL fields with type "website" in `package.xml`
- **Repository**: From URL fields with type "repository" in `package.xml`

```xml
<package format="3">
  <name>my_ros_package</name>
  <version>1.0.0</version>
  <description>A useful ROS package for navigation</description>
  <maintainer email="developer@example.com">John Doe</maintainer>
  <url type="website">https://github.com/user/my_ros_package</url>
  <url type="repository">https://github.com/user/my_ros_package</url>
</package>
```

It would be equivalent to the following `pixi.toml`:

```toml
[package]
name = "my_ros_package"
version = "1.0.0"
description = "A useful ROS package for navigation"
maintainers = ["John Doe <developer@example.com"]
homepage = "https://github.com/user/my_ros_package"
repository = "https://github.com/user/my_ros_package"
```

The backend will automatically use the metadata from `package.xml` to generate a complete conda package named `ros2-my-ros-package`.
The fields in the `pixi.toml` will override the values from `package.xml` if they are explicitly set.

### Automatic Distro Detection
`pixi-build-ros` will automatically detect the ROS distro based on the `channels` in the workspace.
If a `distro` is not specified in the `pixi.toml`, it will be automatically detected based on the `channels` in the workspace.

```toml title="pixi.toml"
[workspace]
channels = ["conda-forge", "robostack-jazzy"]


[package.build.config]
 # This would already be automatically detected by a function in the backend.
 # Because it searches for `robostack-` and uses the first match, if it's not defined like this.
distro = "jazzy"
```

This is implemented to easily switch between distros over ros packages, by changing the `channel` used in the `workspace` section.

This does not work with the `robostack-staging` channel, as it contains packages for multiple distros.

### Automatic Dependency Resolution

Because the definition of a dependency in a `package.xml` file is not similar to a conda package name, the backend needs to map ROS dependencies to conda packages.

- **Workspace siblings**: Other ROS packages in the same workspace are discovered automatically and resolved as **source** dependencies, built from their sibling directory. See [Workspace Source Discovery](#workspace-source-discovery).
- **Known dependencies**: Mapped using RoboStack's [shared mappings](https://github.com/RoboStack/robostack/blob/main/shared/robostack.yaml), with the distribution-specific overrides of the distributions RoboStack builds (e.g. Qt5 for `humble`, `jazzy`, `kilted` and `noetic`) bundled in the backend. Other distributions get the shared mappings only, which follow the newest distributions (e.g. Qt6); add [`extra-package-mappings`](#extra-package-mappings) to change that.
- **Custom mappings**: You can provide additional mappings in your `pixi.toml` under [`[package.build.config.extra-package-mappings]`](#extra-package-mappings)
- **Other packages**: Mapped to RoboStack's names: `ros2-<package-name>` for ROS 2 and `ros-<distro>-<package-name>` for ROS 1.

ROS 2 names don't include the distribution: the generated recipe pins the distro mutex (`ros2-distro-mutex * <distro>_*`) to the `distro` configuration in the build, host, and run environments.
An explicit mutex build constraint can be `*`, the same distro pattern, or an exact build matching that pattern (for example, `jazzy_0`).
Merging different non-exact build patterns is not supported.

### Workspace Source Discovery

When a `package.xml` declares a `<depend>` (or `build_depend` / `run_depend` / `exec_depend`) on another ROS package that lives in the same workspace, the backend automatically resolves it as a source dependency. There is no need to hand-write `path = "..."` entries in `pixi.toml` for every sibling reference.

Concretely, the backend walks the workspace root looking for every `package.xml`, and for each declared dependency in the current package whose `<name>` matches a sibling's `<name>`, it emits `ros2-<sibling-name>` as a source dep pointing at the sibling's `package.xml` instead of mapping it through RoboStack as a binary.

Discovery follows colcon conventions: directories that contain a `COLCON_IGNORE`, `AMENT_IGNORE`, or `CATKIN_IGNORE` marker file are pruned from the walk. Colcon writes these markers into its own `build/`, `install/`, and `log/` directories on first use, so those are skipped automatically once a colcon build has run.

Two `package.xml` files declaring the same `<name>` is an error.

A manual entry in `pixi.toml` always wins over discovery, per requirement class. For example, if you declare:

```toml
[package.run-dependencies]
ros2-pkg-b = { binary = { version = "==1.2.3" } }
```

then `ros2-pkg-b` stays a pinned binary in the `run` class, while discovery still applies in `build` and `host` if the same sibling is referenced there. Use this to pin a single sibling against a stability baseline while still iterating on the rest of the workspace. To skip discovery entirely for a single package, set [`ignore-workspace-sources = true`](#ignore-workspace-sources) on that package.

## Configuration Options

You can customize the ROS backend behavior using the `[package.build.config]` section in your `pixi.toml`. The backend supports the following configuration options:

### `distro` (Optional)

- **Type**: `String`
- **Default**: Uses the [automated detection](#automatic-distro-detection) based on the `channels` in the workspace.
- **Target Merge Behavior**: `Overwrite` - Platform-specific distro takes precedence over base

The ROS distribution to build for. This affects dependency mapping and build configuration.
If set the package name will be prefixed with `ros2-` (`ros-<distro>-` for ROS 1) automatically, otherwise the package name from `pixi.toml` or `package.xml` is used.

```toml
[package.build.config]
distro = "jazzy"  # or "humble", "kilted", "noetic", etc.
```

### `env`

- **Type**: `Map<String, String>`
- **Default**: `{}`
- **Target Merge Behavior**: `Merge` - Platform environment variables override base variables with same name, others are merged

Environment variables to set during the build process. These variables are available during compilation.

```toml
[package.build.config]
env = { AMENT_CMAKE_ENVIRONMENT_HOOKS_ENABLED = "1" }
```

#### Automatically injected environment variables

The ROS backend keeps the following variables in sync with the selected distro, so you do not need to set them manually in `env`:

- `ROS_DISTRO` &mdash; set to the distro name you configure in `distro`.
- `ROS_VERSION` &mdash; set to `"1"` for ROS 1 distros and `"2"` for ROS 2 distros.

These values are available both while evaluating `package.xml` conditionals and during the generated build script. Any custom entries you provide in `env` are merged on top of these defaults.
If you explicitly set `ROS_DISTRO` or `ROS_VERSION` in `env`, your values take precedence over the defaults.

--8<-- "docs/partials/build-config-env-expansion.md"

### `debug-dir`

The backend always writes JSON-RPC request/response logs and the generated intermediate recipe to the `debug` subdirectory inside the work directory (for example `<work_directory>/debug`). The deprecated `debug-dir` configuration option is ignored; if it is still present in a manifest the backend emits a warning so you can safely remove it.

### `extra-input-globs`

- **Type**: `Array<String>`
- **Default**: `[]`
- **Target Merge Behavior**: `Overwrite` - Platform-specific globs completely replace base globs

Additional glob patterns to include as input files for the build process. These patterns are added to the default input globs that include ROS-specific files.

```toml title="pixi.toml"
[package.build.config]
extra-input-globs = [
    "urdf/**/*.urdf",
    "worlds/**/*.sdf"
]
```

Default input globs include:

- Source files: `**/*.{c,cpp,h,hpp,rs,sh,py,pyx}`
- ROS configuration: `package.xml`, `setup.py`, `setup.cfg`, `pyproject.toml`
- Build files: `CMakeLists.txt`
- Launch files: `launch/**/*.py`
- Config files: `config/*.yaml`
- Message definitions: `msg/**/*.msg`
- Service definitions: `srv/**/*.srv`
- Action definitions: `action/**/*.action`

### `ignore-workspace-sources`

- **Type**: `Boolean`
- **Default**: `false`
- **Target Merge Behavior**: `Or` &mdash; if either the base or platform-specific value is `true`, discovery is skipped

When set to `true`, [workspace source discovery](#workspace-source-discovery) is skipped for this package: every dependency declared in `package.xml` is resolved through RoboStack as a binary, even if a sibling with the same name exists in the workspace. Useful to pin a single package against a stability baseline while iterating on the rest of the workspace.

```toml
[package.build.config]
ignore-workspace-sources = true
```

### `package-name-mode`

- **Type**: `"both" | "new" | "legacy"`
- **Default**: `"both"`
- **Target Merge Behavior**: `Overwrite` - Platform-specific value takes precedence over base

Which names ROS 2 packages are built under, like `package_name_mode` in RoboStack's `vinca.yaml`:

- `new`: only `ros2-<name>`.
- `legacy`: only `ros-<distro>-<name>`.
- `both`: two packages with the same contents, `ros2-<name>` and `ros-<distro>-<name>`. Each depends on ROS packages under its own naming, and neither depends on the other. They install the same files, so each constrains the other away, and an environment can only have one of them. If the `ros-<distro>-<name>` package can't be generated, the backend warns and builds only `ros2-<name>`.

ROS 1 packages are always named `ros-<distro>-<name>`.

```toml
[package.build.config]
package-name-mode = "new"
```

### `extra-package-mappings`

- **Type**: list of inline mappings or `{ path = "mapping.yml" }` entries
- **Default**: `[]`

Additional dependency mappings to apply to the dependency mapping process.
These mappings are used to extend the usage of the dependencies in the `package.xml` file.
The first source containing a dependency key wins, ahead of the bundled distribution-specific and shared mappings.
A relative file path is looked up in the package directory first and then at the workspace root, so one workspace-level mapping file can serve packages at any depth. Missing, unreadable or malformed files are errors.

```toml title="pixi.toml"
[package.build.config]
extra-package-mappings = [
    {"ros-custom" = { ros =  ["ros-custom-msgs"] }},
    { path = "mapping.yml" }
]
```

Or using a toml array of tables:

```toml title="pixi.toml"
[[package.build.config.extra-package-mappings]]
custom_msgs = { ros = ["custom-messages"] }
```

Or you can use a file directly in the list:

```toml title="pixi.toml"
[package.build.config]
extra-package-mappings = [{ path = "mapping.yml" }]
```

The mapping file can contain the following:

```yaml title="mapping.yml"
package_name:  # The name of the package in the package.xml
  conda: conda-package-name # Maps to a conda package, e.g. from `conda-forge`
package_name2: # The name of the package in the package.xml
  conda: [package1, package2] # Maps to a list of conda packages
ros_package:   # The name of the package in the package.xml
  ros: ros_package # Maps to a RoboStack style package name, e.g. `ros2-ros-package`
```

Mappings can also select packages by OS (`linux`, `osx`, `win64`, `emscripten`) or exact subdir:

```yaml
example:
  conda:
    linux: [primary-package, companion-package]
    linux-aarch64: []
    osx: [primary-package]
```

An exact subdir entry takes precedence over the OS entry, including an empty or null entry.
A missing platform entry, `[]`, or YAML `null` means no dependency for that platform; it does not trigger the ROS-name fallback.
Package templates such as `cuda-nvcc-dev_${{ target_platform }}` are rendered for the requested target before validating the conda spec.
For a conda mapping with several packages, a `package.xml` version constraint applies only to the first package. A pre-existing constraint on that package remains an error.
The older `REQUIRE_GL` (`libgl-devel` on Linux) and `REQUIRE_OPENGL` (`libgl-devel` and `libopengl-devel` on Linux, `xorg-libx11` and `xorg-libxext` on Linux and macOS) markers still work in conda mappings; RoboStack's own mappings list these packages explicitly per platform instead.


## Default Variants

On every platform, the backend sets the `ros_distro` variant to the [distro](#distro-optional) it builds for.
Every package uses it, so the distro is part of the package hash: the builds of a package for two distros get different file names and can share a channel.
Choose the distro with `distro` or the channels rather than this variant.

On Windows platforms, the backend automatically sets the following default variants:

- `c_compiler`: `vs2022` - Visual Studio 2022 C compiler
- `cxx_compiler`: `vs2022` - Visual Studio 2022 C++ compiler

This default is set to align with conda-forge's switch to Visual Studio 2022 and because [mainstream support for Visual Studio 2019 ended in 2024](https://learn.microsoft.com/en-us/lifecycle/products/visual-studio-2019).
The `vs2022` compiler is more widely supported on modern GitHub runners and build environments.

You can override these defaults by explicitly setting variants using [`[workspace.build-variants]`](https://pixi.sh/latest/reference/pixi_manifest/#build-variants-optional) in your `pixi.toml`:

```toml
[workspace.build-variants]
c_compiler = ["vs2019"]
cxx_compiler = ["vs2019"]
```

## Build Process

The ROS backend follows this build process:

1. **Package Detection**: Parses `package.xml` to determine build type (`ament_cmake`, `ament_python`, `catkin`)
2. **Dependency Resolution**: Maps ROS dependencies to conda packages using RoboStack mappings
3. **Environment Setup**: Configures ROS-specific environment variables
4. **Build Execution**: Uses the appropriate build template based on package type.
5. **Installation**: Installs built artifacts to the conda package prefix

## ROS Package Types

The backend supports different ROS package build types:

### ament_cmake (ROS2)
For C++ packages using ament build system:
```xml
<export>
  <build_type>ament_cmake</build_type>
</export>
```

### ament_python (ROS2)
For Python packages using ament build system:
```xml
<export>
  <build_type>ament_python</build_type>
</export>
```

Packages whose `setup.cfg` does not set `install_scripts` are installed with pip. Its verbosity follows the build log level: no flag by default, `-v` with `pixi -vv`, and `-vv` with `pixi -vvv` or more.

### catkin (ROS1)
For ROS1 packages using catkin build system:
```xml
<export>
  <build_type>catkin</build_type>
</export>
```

## Limitations

- **Version constraints**: Dependency versions from `package.xml` are currently ignored
- **Conditional dependencies**: Dependencies with conditions are not fully supported yet
- **Target-specific dependencies**: Platform-specific dependencies in `package.xml` need manual handling

## See Also

- [ROS Documentation](https://docs.ros.org/) - Official ROS documentation
- [RoboStack](https://robostack.github.io/) - Conda packages for the Robot Operating System
- [ament Build System](https://docs.ros.org/en/rolling/Concepts/Build-System-Development/ament.html) - ROS2 build system
- [catkin Build System](http://wiki.ros.org/catkin) - ROS1 build system
