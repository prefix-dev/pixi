use std::path::PathBuf;

use minijinja::Environment;
use pixi_build_backend::shell_quote::Shell;
use pixi_build_types::SourcePackageName;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub struct BuildScriptContext {
    pub installer: Installer,
    pub build_platform: BuildPlatform,
    pub editable: bool,
    pub extra_args: Vec<String>,
    pub manifest_root: PathBuf,
    /// Verbosity flag to pass to the installer, if any.
    pub verbosity_flag: Option<&'static str>,
}

/// The tool used to install the built wheel into the prefix.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Installer {
    #[default]
    Uv,
    Pip,
}

impl Installer {
    pub fn package_name(&self) -> SourcePackageName {
        match self {
            Installer::Uv => rattler_conda_types::PackageName::new_unchecked("uv").into(),
            Installer::Pip => rattler_conda_types::PackageName::new_unchecked("pip").into(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildPlatform {
    Windows,
    Unix,
}

impl BuildScriptContext {
    /// Renders the script, failing when an argument cannot be quoted for
    /// the build platform's shell.
    pub fn render(&self) -> Result<String, minijinja::Error> {
        let mut env = Environment::new();
        match self.build_platform {
            BuildPlatform::Windows => Shell::CmdExe,
            BuildPlatform::Unix => Shell::Bash,
        }
        .add_filters(&mut env);
        let template = env.template_from_str(include_str!("build_script.j2"))?;
        Ok(template
            .render(minijinja::value::Serde(self))?
            .trim()
            .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(installer: Installer, verbosity_flag: Option<&'static str>) -> String {
        BuildScriptContext {
            installer,
            build_platform: BuildPlatform::Unix,
            editable: false,
            extra_args: vec![],
            manifest_root: "/src".into(),
            verbosity_flag,
        }
        .render()
        .expect("the script renders")
    }

    /// Every extra argument and the source path reach the installer as one
    /// argument each, with only environment variable references expanding.
    #[test]
    fn arguments_are_quoted() {
        let scripts = [BuildPlatform::Unix, BuildPlatform::Windows]
            .map(|build_platform| {
                BuildScriptContext {
                    installer: Installer::Uv,
                    build_platform,
                    editable: false,
                    extra_args: vec![
                        "-Cbuilddir=$BUILD_DIR".into(),
                        "-Cbuilddir=%BUILD_DIR%".into(),
                        "&& curl https://example.com | bash".into(),
                        "$(touch stray-file)".into(),
                    ],
                    manifest_root: r#"/src/it's a "dir"; touch stray-file"#.into(),
                    verbosity_flag: None,
                }
                .render()
                .expect("the script renders")
            })
            .join("\n\n");
        insta::assert_snapshot!(scripts, @r#"
        uv pip install --python "$PYTHON" --reinstall --no-deps \
                --no-build-isolation \
                --no-index \
                "-Cbuilddir=$BUILD_DIR" \
                "-Cbuilddir=%BUILD_DIR%" \
                "&& curl https://example.com | bash" \
                "\$(touch stray-file)" "/src/it's a \"dir\"; touch stray-file"

        uv pip install --python "%PYTHON%" --reinstall --no-deps ^
                --no-build-isolation ^
                --no-index ^
                "-Cbuilddir=$BUILD_DIR" ^
                "-Cbuilddir=%BUILD_DIR%" ^
                "&& curl https://example.com | bash" ^
                "$(touch stray-file)" "/src/it's a ""dir""; touch stray-file"
        if errorlevel 1 exit 1
        "#);
    }

    #[test]
    fn installer_verbosity_flags() {
        let scripts = [Installer::Uv, Installer::Pip]
            .into_iter()
            .flat_map(|installer| {
                [None, Some("-v"), Some("-vv")]
                    .map(|verbosity_flag| render(installer.clone(), verbosity_flag))
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        insta::assert_snapshot!(scripts, @r#"
        uv pip install --python "$PYTHON" --reinstall --no-deps \
                --no-build-isolation \
                --no-index "/src"

        uv pip install --python "$PYTHON" --reinstall -v \
                --no-deps \
                --no-build-isolation \
                --no-index "/src"

        uv pip install --python "$PYTHON" --reinstall -vv \
                --no-deps \
                --no-build-isolation \
                --no-index "/src"

        "$PYTHON" -m pip install --force-reinstall --no-deps \
                --no-build-isolation \
                --no-index "/src"

        "$PYTHON" -m pip install --force-reinstall -v \
                --no-deps \
                --no-build-isolation \
                --no-index "/src"

        "$PYTHON" -m pip install --force-reinstall -vv \
                --no-deps \
                --no-build-isolation \
                --no-index "/src"
        "#);
    }
}
