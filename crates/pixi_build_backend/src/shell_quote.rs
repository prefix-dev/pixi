//! Quoting of the values that the backends' build script templates place on a
//! command line, so that each value reaches the command as exactly one
//! argument.

use minijinja::{Environment, ErrorKind};

/// The shell that runs a generated build script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// A bash script.
    Bash,
    /// A cmd.exe batch file.
    CmdExe,
}

/// A value that cannot be passed as one argument.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum QuoteError {
    /// cmd.exe ends a command at a line break, even inside quotes.
    #[error("cannot pass '{0}' as an argument in a cmd.exe script, as it contains a line break")]
    LineBreakInCmdExe(String),
}

impl Shell {
    /// Quotes `value` as one argument that the command receives exactly as
    /// written, e.g. a path.
    pub fn quote_literal(self, value: &str) -> Result<String, QuoteError> {
        self.quote(value, false)
    }

    /// Quotes `value` as one argument in which environment variable
    /// references still expand: `$NAME` and `${NAME}` in bash, `%NAME%` in
    /// cmd.exe. Any other shell syntax, such as `$(...)`, `;` or `|`, reaches
    /// the command as plain text.
    pub fn quote_arg(self, value: &str) -> Result<String, QuoteError> {
        self.quote(value, true)
    }

    /// Adds the `quote_literal` and `quote_arg` filters to `env`, which apply
    /// [`Shell::quote_literal`] and [`Shell::quote_arg`] for this shell.
    pub fn add_filters(self, env: &mut Environment<'_>) {
        env.add_filter("quote_literal", move |value: &str| {
            self.quote_literal(value).map_err(template_error)
        });
        env.add_filter("quote_arg", move |value: &str| {
            self.quote_arg(value).map_err(template_error)
        });
    }

    fn quote(self, value: &str, expand_variables: bool) -> Result<String, QuoteError> {
        match self {
            Shell::Bash => Ok(quote_bash(value, expand_variables)),
            Shell::CmdExe => quote_cmd_exe(value, expand_variables),
        }
    }
}

/// Converts a [`QuoteError`] into an error that fails the template rendering.
pub fn template_error(error: QuoteError) -> minijinja::Error {
    minijinja::Error::new(ErrorKind::InvalidOperation, error.to_string())
}

/// Puts `value` in double quotes, inside which only `\`, `$`, `` ` `` and
/// `"` are special to bash.
fn quote_bash(value: &str, expand_variables: bool) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        if expand_variables && let Some(length) = bash_variable_length(rest) {
            quoted.push_str(&rest[..length]);
            rest = &rest[length..];
            continue;
        }
        if matches!(c, '\\' | '$' | '`' | '"') {
            quoted.push('\\');
        }
        quoted.push(c);
        rest = &rest[c.len_utf8()..];
    }
    quoted.push('"');
    quoted
}

/// The length of the `$NAME` or `${NAME}` reference that `text` starts with.
fn bash_variable_length(text: &str) -> Option<usize> {
    let after_dollar = text.strip_prefix('$')?;
    if let Some(braced) = after_dollar.strip_prefix('{') {
        let name_length = variable_name_length(braced);
        (name_length > 0 && braced[name_length..].starts_with('}')).then_some(name_length + 3)
    } else {
        let name_length = variable_name_length(after_dollar);
        (name_length > 0).then_some(name_length + 1)
    }
}

/// Puts `value` in double quotes, inside which cmd.exe only expands `%NAME%`
/// references. An embedded quote is doubled, which keeps cmd.exe inside the
/// quotes and which the Microsoft C runtime reads as one literal quote, and
/// backslashes before a quote are doubled so the runtime keeps them.
fn quote_cmd_exe(value: &str, expand_variables: bool) -> Result<String, QuoteError> {
    if value.contains(['\n', '\r']) {
        return Err(QuoteError::LineBreakInCmdExe(value.to_string()));
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    let mut backslashes = 0;
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        if expand_variables && let Some(length) = cmd_exe_variable_length(rest) {
            quoted.push_str(&rest[..length]);
            rest = &rest[length..];
            backslashes = 0;
            continue;
        }
        match c {
            '\\' => {
                backslashes += 1;
                quoted.push(c);
            }
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push_str("\"\"");
                backslashes = 0;
            }
            '%' => {
                quoted.push_str("%%");
                backslashes = 0;
            }
            _ => {
                quoted.push(c);
                backslashes = 0;
            }
        }
        rest = &rest[c.len_utf8()..];
    }
    quoted.push_str(&"\\".repeat(backslashes));
    quoted.push('"');
    Ok(quoted)
}

/// The length of the `%NAME%` reference that `text` starts with.
fn cmd_exe_variable_length(text: &str) -> Option<usize> {
    let after_percent = text.strip_prefix('%')?;
    let name_length = variable_name_length(after_percent);
    (name_length > 0 && after_percent[name_length..].starts_with('%')).then_some(name_length + 2)
}

/// The length of the variable name (a letter or `_`, then letters, digits or
/// `_`) that `text` starts with.
fn variable_name_length(text: &str) -> usize {
    let mut length = 0;
    for (index, c) in text.char_indices() {
        let valid = c == '_' || c.is_ascii_alphabetic() || (index > 0 && c.is_ascii_digit());
        if !valid {
            break;
        }
        length = index + 1;
    }
    length
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values whose shell syntax must reach the command as plain text.
    const SHELL_SYNTAX: [&str; 18] = [
        "plain",
        "a dir with spaces",
        "it's",
        r#"say "hi""#,
        "project; touch stray-file",
        "&& touch stray-file",
        "| tee stray-file",
        "> stray-file",
        "$(touch stray-file)",
        "`touch stray-file`",
        "${HOME:-$(touch stray-file)}",
        "$((1 + 1))",
        "$1",
        "100%",
        r"C:\dir\",
        "line\nbreak",
        "*",
        "~",
    ];

    /// Runs `printf` on the quoted values in bash, in an empty directory, and
    /// returns the arguments it received.
    #[cfg(unix)]
    fn bash_arguments(quoted: &[String]) -> Vec<String> {
        let dir = tempfile::tempdir().expect("failed to create a temp dir");
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!("printf '%s\\0' {}", quoted.join(" ")))
            .current_dir(dir.path())
            .env("NAME", "value")
            .output()
            .expect("failed to run bash");
        assert!(
            output.status.success(),
            "bash failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            fs_err::read_dir(dir.path())
                .expect("failed to list the temp dir")
                .next()
                .is_none(),
            "the command line created a file"
        );
        String::from_utf8(output.stdout)
            .expect("printf wrote invalid UTF-8")
            .split_terminator('\0')
            .map(str::to_string)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn test_bash_literal_reaches_the_command_verbatim() {
        let mut values = SHELL_SYNTAX.to_vec();
        values.extend(["$NAME", "${NAME}"]);
        let quoted = values
            .iter()
            .map(|value| Shell::Bash.quote_literal(value))
            .collect::<Result<Vec<_>, _>>()
            .expect("bash quotes every value");

        assert_eq!(bash_arguments(&quoted), values);
    }

    #[cfg(unix)]
    #[test]
    fn test_bash_arg_expands_only_variables() {
        let mut cases = SHELL_SYNTAX
            .iter()
            .map(|value| (*value, *value))
            .collect::<Vec<_>>();
        cases.extend([
            ("$NAME", "value"),
            ("${NAME}", "value"),
            ("-I${NAME}/include", "-Ivalue/include"),
            ("-DX=$NAME;$NAME", "-DX=value;value"),
            ("$NAME_SUFFIX", ""),
            ("${NAME", "${NAME"),
            ("100$", "100$"),
        ]);
        let quoted = cases
            .iter()
            .map(|(value, _)| Shell::Bash.quote_arg(value))
            .collect::<Result<Vec<_>, _>>()
            .expect("bash quotes every value");

        let expected = cases
            .iter()
            .map(|(_, expected)| expected.to_string())
            .collect::<Vec<_>>();
        assert_eq!(bash_arguments(&quoted), expected);
    }

    #[test]
    fn test_cmd_exe_quoting() {
        let values = SHELL_SYNTAX
            .iter()
            .copied()
            .filter(|value| !value.contains('\n'))
            .chain([
                "%NAME%",
                "-I%NAME%\\include",
                "%NAME",
                "50% of %NAME%",
                r#"a\"b"#,
                "&& calc ^ (x)",
            ]);
        let quoted = values
            .map(|value| {
                let literal = Shell::CmdExe
                    .quote_literal(value)
                    .unwrap_or_else(|e| e.to_string());
                let arg = Shell::CmdExe
                    .quote_arg(value)
                    .unwrap_or_else(|e| e.to_string());
                format!("{value:<26} literal {literal:<30} arg {arg}")
            })
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!(quoted, @r#"
        plain                      literal "plain"                        arg "plain"
        a dir with spaces          literal "a dir with spaces"            arg "a dir with spaces"
        it's                       literal "it's"                         arg "it's"
        say "hi"                   literal "say ""hi"""                   arg "say ""hi"""
        project; touch stray-file  literal "project; touch stray-file"    arg "project; touch stray-file"
        && touch stray-file        literal "&& touch stray-file"          arg "&& touch stray-file"
        | tee stray-file           literal "| tee stray-file"             arg "| tee stray-file"
        > stray-file               literal "> stray-file"                 arg "> stray-file"
        $(touch stray-file)        literal "$(touch stray-file)"          arg "$(touch stray-file)"
        `touch stray-file`         literal "`touch stray-file`"           arg "`touch stray-file`"
        ${HOME:-$(touch stray-file)} literal "${HOME:-$(touch stray-file)}" arg "${HOME:-$(touch stray-file)}"
        $((1 + 1))                 literal "$((1 + 1))"                   arg "$((1 + 1))"
        $1                         literal "$1"                           arg "$1"
        100%                       literal "100%%"                        arg "100%%"
        C:\dir\                    literal "C:\dir\\"                     arg "C:\dir\\"
        *                          literal "*"                            arg "*"
        ~                          literal "~"                            arg "~"
        %NAME%                     literal "%%NAME%%"                     arg "%NAME%"
        -I%NAME%\include           literal "-I%%NAME%%\include"           arg "-I%NAME%\include"
        %NAME                      literal "%%NAME"                       arg "%%NAME"
        50% of %NAME%              literal "50%% of %%NAME%%"             arg "50%% of %NAME%"
        a\"b                       literal "a\\""b"                       arg "a\\""b"
        && calc ^ (x)              literal "&& calc ^ (x)"                arg "&& calc ^ (x)"
        "#);
    }

    #[test]
    fn test_cmd_exe_rejects_line_breaks() {
        for value in ["line\nbreak", "carriage\rreturn"] {
            assert_eq!(
                Shell::CmdExe.quote_arg(value),
                Err(QuoteError::LineBreakInCmdExe(value.to_string()))
            );
        }
    }
}
