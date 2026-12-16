use minijinja::Environment;
use pixi_build_backend::shell_quote::Shell;
use serde::Serialize;

#[derive(Serialize)]
pub struct BuildScriptContext {
    pub build_platform: BuildPlatform,
    pub source_dir: String,
    pub extra_args: Vec<String>,
    /// Whether the package has native code (influences compiler setup)
    pub has_native_code: bool,
}

#[derive(Copy, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(test, derive(strum::Display))]
#[cfg_attr(test, strum(serialize_all = "snake_case"))]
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
    use rstest::*;

    #[rstest]
    fn test_build_script(
        #[values(BuildPlatform::Windows, BuildPlatform::Unix)] build_platform: BuildPlatform,
        #[values(true, false)] has_native_code: bool,
        #[values(vec![String::from("--no-multiarch")], vec![])] extra_args: Vec<String>,
    ) {
        let context = BuildScriptContext {
            build_platform,
            source_dir: String::from("/path/to/package"),
            extra_args: extra_args.clone(),
            has_native_code,
        };
        let script = context.render().expect("the script renders");

        let mut settings = insta::Settings::clone_current();
        settings.set_snapshot_suffix(format!(
            "{}-{}-{}",
            build_platform,
            if has_native_code { "native" } else { "pure" },
            if extra_args.is_empty() {
                "no-extra-args"
            } else {
                "with-extra-args"
            }
        ));
        settings.bind(|| {
            insta::assert_snapshot!(script);
        });
    }

    #[test]
    fn test_install_arguments_are_quoted() {
        let install_lines = [BuildPlatform::Unix, BuildPlatform::Windows]
            .map(|build_platform| {
                BuildScriptContext {
                    build_platform,
                    source_dir: String::from(r#"/src/it's a "dir"; touch stray-file"#),
                    extra_args: vec![
                        String::from("--configure-vars=LIB=$PREFIX/lib"),
                        String::from("--configure-vars=LIB=%PREFIX%\\lib"),
                        String::from("| touch stray-file"),
                    ],
                    has_native_code: false,
                }
                .render()
                .expect("the script renders")
                .lines()
                .skip_while(|line| !line.contains("INSTALL"))
                .take_while(|line| !line.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n")
            })
            .join("\n\n");
        insta::assert_snapshot!(install_lines, @r#"
        R CMD INSTALL --library=$PREFIX/lib/R/library \
            --no-lock \
            "--configure-vars=LIB=$PREFIX/lib" \
            "--configure-vars=LIB=%PREFIX%\\lib" \
            "| touch stray-file" "/src/it's a \"dir\"; touch stray-file"

        R.exe CMD INSTALL --library=%PREFIX%\Lib\R\library ^
            --no-lock ^
            "--configure-vars=LIB=$PREFIX/lib" ^
            "--configure-vars=LIB=%PREFIX%\lib" ^
            "| touch stray-file" "/src/it's a ""dir""; touch stray-file"
        "#);
    }
}
