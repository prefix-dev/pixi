use minijinja::Environment;
use pixi_build_backend::shell_quote::Shell;
use serde::Serialize;

#[derive(Serialize)]
pub struct BuildScriptContext {
    /// The location of the source
    pub source_dir: String,

    /// Any additional args to pass to `cargo`
    pub extra_args: Vec<String>,

    /// True if `sccache` is available.
    pub has_sccache: bool,

    /// The platform that is running the build.
    pub is_bash: bool,

    /// Verbosity flag to pass to `cargo`, if any.
    pub verbosity_flag: Option<&'static str>,
}

impl BuildScriptContext {
    /// Renders the script, failing when an argument cannot be quoted for
    /// the build platform's shell.
    pub fn render(&self) -> Result<String, minijinja::Error> {
        let mut env = Environment::new();
        if self.is_bash {
            Shell::Bash
        } else {
            Shell::CmdExe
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
mod test {
    fn render(is_bash: bool, has_sccache: bool, verbosity_flag: Option<&'static str>) -> String {
        super::BuildScriptContext {
            source_dir: String::from("my-prefix-dir"),
            extra_args: vec![],
            has_sccache,
            is_bash,
            verbosity_flag,
        }
        .render()
        .expect("the script renders")
    }

    #[test]
    fn test_cargo_verbosity_flag() {
        let cargo_lines = [true, false]
            .into_iter()
            .flat_map(|is_bash| {
                [None, Some("-v"), Some("-vv")].map(|flag| {
                    render(is_bash, false, flag)
                        .lines()
                        .filter(|line| line.contains(" install "))
                        .collect::<String>()
                })
            })
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!(cargo_lines, @r#"
        "$BUILD_PREFIX/bin/cargo" install --locked --root "$PREFIX" --path "my-prefix-dir" --target-dir target --no-track  --force
        "$BUILD_PREFIX/bin/cargo" install -v --locked --root "$PREFIX" --path "my-prefix-dir" --target-dir target --no-track  --force
        "$BUILD_PREFIX/bin/cargo" install -vv --locked --root "$PREFIX" --path "my-prefix-dir" --target-dir target --no-track  --force
        "%BUILD_PREFIX%\\Library\\bin\\cargo" install --locked --root "%PREFIX%" --path "my-prefix-dir" --target-dir target --no-track  --force
        "%BUILD_PREFIX%\\Library\\bin\\cargo" install -v --locked --root "%PREFIX%" --path "my-prefix-dir" --target-dir target --no-track  --force
        "%BUILD_PREFIX%\\Library\\bin\\cargo" install -vv --locked --root "%PREFIX%" --path "my-prefix-dir" --target-dir target --no-track  --force
        "#);
    }

    #[test]
    fn test_cross_compile_flags_are_target_scoped() {
        let script = render(true, false);
        assert!(script.contains(
            r#"if [ "$BUILD" != "$HOST" ]; then
    export TARGET_CFLAGS="$CFLAGS${TARGET_CFLAGS:+ $TARGET_CFLAGS}"
    export TARGET_CXXFLAGS="$CXXFLAGS${TARGET_CXXFLAGS:+ $TARGET_CXXFLAGS}"
    unset CFLAGS CXXFLAGS
fi"#
        ));
    }

    #[test]
    fn test_build_script_bash() {
        insta::assert_snapshot!(render(true, false, None), @r###"
        if [ -d "$PREFIX/include/openssl" ]; then
            export OPENSSL_DIR="$PREFIX"
        fi



        if [ "$BUILD" != "$HOST" ]; then
            export TARGET_CFLAGS="$CFLAGS${TARGET_CFLAGS:+ $TARGET_CFLAGS}"
            export TARGET_CXXFLAGS="$CXXFLAGS${TARGET_CXXFLAGS:+ $TARGET_CXXFLAGS}"
            unset CFLAGS CXXFLAGS
        fi
        export CARGO="$BUILD_PREFIX/bin/cargo"
        export RUSTC="$BUILD_PREFIX/bin/rustc"
        export RUSTDOC="$BUILD_PREFIX/bin/rustdoc"

        "$BUILD_PREFIX/bin/cargo" install --locked --root "$PREFIX" --path "my-prefix-dir" --target-dir target --no-track  --force
        "###);
    }

    #[test]
    fn test_build_script_cmdexe() {
        insta::assert_snapshot!(render(false, false, None), @r###"
        if exist "%PREFIX%\Library\include\openssl" SET "OPENSSL_DIR=%PREFIX%"



        SET "CARGO=%BUILD_PREFIX%\Library\bin\cargo"
        SET "RUSTC=%BUILD_PREFIX%\Library\bin\rustc"
        SET "RUSTDOC=%BUILD_PREFIX%\Library\bin\rustdoc"

        "%BUILD_PREFIX%\\Library\\bin\\cargo" install --locked --root "%PREFIX%" --path "my-prefix-dir" --target-dir target --no-track  --force
        if errorlevel 1 exit 1
        "###);
    }

    #[test]
    fn test_sccache_bash() {
        insta::assert_snapshot!(render(true, true, None), @r###"
        if [ -d "$PREFIX/include/openssl" ]; then
            export OPENSSL_DIR="$PREFIX"
        fi

        export RUSTC_WRAPPER="sccache"

        if [ "$BUILD" != "$HOST" ]; then
            export TARGET_CFLAGS="$CFLAGS${TARGET_CFLAGS:+ $TARGET_CFLAGS}"
            export TARGET_CXXFLAGS="$CXXFLAGS${TARGET_CXXFLAGS:+ $TARGET_CXXFLAGS}"
            unset CFLAGS CXXFLAGS
        fi
        export CARGO="$BUILD_PREFIX/bin/cargo"
        export RUSTC="$BUILD_PREFIX/bin/rustc"
        export RUSTDOC="$BUILD_PREFIX/bin/rustdoc"

        "$BUILD_PREFIX/bin/cargo" install --locked --root "$PREFIX" --path "my-prefix-dir" --target-dir target --no-track  --force

        sccache --show-stats
        "###);
    }

    #[test]
    fn test_sccache_cmdexe() {
        insta::assert_snapshot!(render(false, true, None), @r###"
        if exist "%PREFIX%\Library\include\openssl" SET "OPENSSL_DIR=%PREFIX%"

        SET "RUSTC_WRAPPER=sccache"

        SET "CARGO=%BUILD_PREFIX%\Library\bin\cargo"
        SET "RUSTC=%BUILD_PREFIX%\Library\bin\rustc"
        SET "RUSTDOC=%BUILD_PREFIX%\Library\bin\rustdoc"

        "%BUILD_PREFIX%\\Library\\bin\\cargo" install --locked --root "%PREFIX%" --path "my-prefix-dir" --target-dir target --no-track  --force
        if errorlevel 1 exit 1

        sccache --show-stats
        "###);
    }

    #[test]
    fn test_cargo_arguments_are_quoted() {
        let cargo_lines = [true, false]
            .map(|is_bash| {
                super::BuildScriptContext {
                    source_dir: String::from(r#"/src/it's a "dir"; touch stray-file"#),
                    extra_args: vec![
                        String::from("--features"),
                        String::from("a b"),
                        String::from("--target-dir=$CARGO_TARGET"),
                        String::from("--target-dir=%CARGO_TARGET%"),
                        String::from("; touch stray-file"),
                        String::from("`touch stray-file`"),
                    ],
                    has_sccache: false,
                    is_bash,
                    verbosity_flag: None,
                }
                .render()
                .expect("the script renders")
                .lines()
                .filter(|line| line.contains(" install "))
                .collect::<String>()
            })
            .join("\n");
        insta::assert_snapshot!(cargo_lines, @r#"
        "$BUILD_PREFIX/bin/cargo" install --locked --root "$PREFIX" --path "/src/it's a \"dir\"; touch stray-file" --target-dir target --no-track "--features" "a b" "--target-dir=$CARGO_TARGET" "--target-dir=%CARGO_TARGET%" "; touch stray-file" "\`touch stray-file\`" --force
        "%BUILD_PREFIX%\\Library\\bin\\cargo" install --locked --root "%PREFIX%" --path "/src/it's a ""dir""; touch stray-file" --target-dir target --no-track "--features" "a b" "--target-dir=$CARGO_TARGET" "--target-dir=%CARGO_TARGET%" "; touch stray-file" "`touch stray-file`" --force
        "#);
    }
}
