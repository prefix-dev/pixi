use super::config::{MojoBinConfig, MojoPkgConfig};
use minijinja::Environment;
use pixi_build_backend::shell_quote::{QuoteError, Shell, template_error};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct BuildScriptContext {
    /// Any executable artifacts to create.
    pub bins: Option<Vec<MojoBinConfig>>,
    /// Any packages to create.
    pub pkg: Option<MojoPkgConfig>,
    /// Whether the recipe uses the mojo_accelerator build variant.
    pub accelerator_variants_enabled: bool,
}

impl BuildScriptContext {
    pub fn render(&self) -> String {
        let mut env = Environment::new();
        // With accelerator variants, rattler-build evaluates the script as a
        // template, so the quoted values must not contain template syntax.
        let escape_template = self.accelerator_variants_enabled;
        let quote = move |quoted: Result<String, QuoteError>| {
            quoted.map_err(template_error).map(|quoted| {
                if escape_template {
                    escape_template_syntax(&quoted)
                } else {
                    quoted
                }
            })
        };
        env.add_filter("quote_literal", move |value: &str| {
            quote(Shell::Bash.quote_literal(value))
        });
        env.add_filter("quote_arg", move |value: &str| {
            quote(Shell::Bash.quote_arg(value))
        });
        let template = env
            .template_from_str(include_str!("build_script.j2"))
            .unwrap();
        // Normalize line endings to Unix-style for consistent output across platforms
        template
            .render(minijinja::value::Serde(self))
            .unwrap()
            .trim()
            .replace("\r\n", "\n")
            .to_string()
    }
}

/// Writes every `{` as an expression that evaluates to it, so that no `${{`,
/// `{%` or `{#` remains for rattler-build's template engine to evaluate.
fn escape_template_syntax(text: &str) -> String {
    text.replace('{', "${{ '{' }}")
}

#[cfg(test)]
mod tests {
    use rattler_build_jinja::Variable;
    use rattler_build_recipe::{
        stage0::evaluate::evaluate_string_value, stage1::EvaluationContext,
    };
    use rattler_conda_types::Subdir;

    use super::*;
    use crate::accelerator::{VARIANT_KEY, template};

    fn render(accelerator_variants_enabled: bool) -> String {
        BuildScriptContext {
            bins: Some(vec![MojoBinConfig {
                name: Some(String::from("it's ${{ 'x' }}")),
                path: Some(String::from(r#"/src/a "dir"; touch stray-file/main.mojo"#)),
                extra_args: Some(vec![
                    String::from("-I$PREFIX/include"),
                    String::from("{% if true %}${{ '; touch stray-file' }}{% endif %}"),
                    String::from("&& touch stray-file"),
                ]),
            }]),
            pkg: None,
            accelerator_variants_enabled,
        }
        .render()
    }

    /// The lines of the command that builds the binary.
    fn build_command(script: &str) -> String {
        script
            .lines()
            .skip_while(|line| !line.contains("\"$MOJO_COMPILER\" build"))
            .take(4)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn test_bin_arguments_are_quoted() {
        insta::assert_snapshot!(build_command(&render(false)), @r#"
        "$MOJO_COMPILER" build "${mojo_build_args[@]}" \
            "-I$PREFIX/include" "{% if true %}\${{ '; touch stray-file' }}{% endif %}" "&& touch stray-file" \
            "/src/a \"dir\"; touch stray-file/main.mojo" \
            -o "$PREFIX/bin/""it's \${{ 'x' }}"
        "#);
    }

    /// rattler-build evaluates the script of an accelerator build as a
    /// template, which must leave the quoted values as they were.
    #[test]
    fn test_template_syntax_in_arguments_is_not_evaluated() {
        let mut context = EvaluationContext::for_platform(Subdir::Linux64);
        context.insert(VARIANT_KEY.to_string(), Variable::from("cpu"));
        let evaluated = evaluate_string_value(
            &template(render(true)).expect("the script is a valid template"),
            &context,
        )
        .expect("the script evaluates");

        assert_eq!(build_command(&evaluated), build_command(&render(false)));
    }
}
