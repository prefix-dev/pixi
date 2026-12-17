// This crate is an edge of the error handling, where errors become `miette::Report`s.
#![allow(clippy::disallowed_types, clippy::disallowed_macros)]

mod accelerator;
mod build_script;
mod config;

use build_script::BuildScriptContext;
use config::{LibraryFormat, MojoBackendConfig, clean_project_name};
use miette::{Error, IntoDiagnostic};
use pixi_build_backend::generated_recipe::DefaultMetadataProvider;
use pixi_build_backend::{
    compilers::default_compiler_variants,
    generated_recipe::{GenerateRecipe, GeneratedRecipe, PythonParams},
    intermediate_backend::IntermediateBackendInstantiator,
    tools::BackendIdentifier,
};
use rattler_build_jinja::Variable;
use rattler_build_recipe::stage0::{
    Conditional, ConditionalList, Item, JinjaExpression, NestedItemList, Script,
    SingleOutputRecipe, Value,
};
use rattler_build_types::NormalizedKey;
use rattler_conda_types::{ChannelUrl, NoArchType, Subdir};
use std::collections::HashSet;
use std::path::PathBuf;
use std::{collections::BTreeMap, path::Path, sync::Arc};

#[derive(Default, Clone)]
pub struct MojoGenerator {}

#[async_trait::async_trait]
impl GenerateRecipe for MojoGenerator {
    type Config = MojoBackendConfig;
    type Recipe = SingleOutputRecipe;

    async fn generate_recipe(
        &self,
        model: &pixi_build_types::ProjectModel,
        config: &Self::Config,
        manifest_path: PathBuf,
        host_platform: Subdir,
        _python_params: Option<PythonParams>,
        variants: &HashSet<NormalizedKey>,
        _channels: Vec<ChannelUrl>,
        _cache_dir: Option<PathBuf>,
        _workspace_scratch_directory: Option<PathBuf>,
        _workspace_directory: Option<PathBuf>,
        _checkout_root: Option<PathBuf>,
    ) -> miette::Result<GeneratedRecipe> {
        // Determine the manifest root, because `manifest_path` can be
        // either a direct file path or a directory path.
        let manifest_root = if manifest_path.is_file() {
            manifest_path
                .parent()
                .ok_or_else(|| {
                    miette::Error::msg(format!(
                        "Manifest path {} is a file but has no parent directory.",
                        manifest_path.display()
                    ))
                })?
                .to_path_buf()
        } else {
            manifest_path.clone()
        };

        let mut generated_recipe =
            GeneratedRecipe::from_model(model.clone(), &mut DefaultMetadataProvider)
                .into_diagnostic()?;

        let cleaned_project_name = clean_project_name(
            generated_recipe
                .recipe
                .package
                .name
                .as_concrete()
                .ok_or(Error::msg("Package is missing a name"))?
                .as_str(),
        );

        // Auto-derive bins and pkg fields/configs if needed
        let (mut bins, mut pkg) = config.auto_derive(&manifest_root, &cleaned_project_name)?;
        Self::make_paths_absolute(&manifest_root, &mut bins, &mut pkg)?;

        let format = pkg.as_ref().map(|pkg| pkg.format.unwrap_or_default());
        let compiled = bins.is_some() || format == Some(LibraryFormat::Precompiled);
        if let Some(pkg) = &pkg
            && format != Some(LibraryFormat::Precompiled)
        {
            if pkg.extra_args.as_ref().is_some_and(|args| !args.is_empty()) {
                miette::bail!("remove `pkg.extra-args` or set `pkg.format = \"precompiled\"`");
            }
            if let Some(name) = &pkg.name
                && Path::new(name).file_name().and_then(|s| s.to_str()) != Some(name.as_str())
            {
                miette::bail!("source library name must be a single directory name");
            }
        }
        if bins.is_none() && format == Some(LibraryFormat::Source) {
            generated_recipe.recipe.build.noarch =
                Some(Value::new_concrete(NoArchType::generic(), None));
        }

        let accelerator_variants_enabled = variants
            .contains(&NormalizedKey::from(accelerator::VARIANT_KEY))
            && accelerator::applies(host_platform, bins.as_deref(), pkg.as_ref());
        if accelerator_variants_enabled {
            accelerator::configure_recipe(&mut generated_recipe.recipe)?;
        }

        let needs_compiler_pin = compiled && !accelerator_variants_enabled;
        let requirements = &mut generated_recipe.recipe.requirements;
        if needs_compiler_pin && let Some(targets) = &model.targets {
            // Run pins prefer host records. Align host with build when a build compiler is declared.
            let targets = targets
                .default_target
                .iter()
                .map(|target| (None, target))
                .chain(
                    targets
                        .conditional
                        .iter()
                        .flatten()
                        .map(|(condition, target)| (Some(condition), target)),
                );
            for (condition, target) in targets {
                if !target
                    .build_dependencies
                    .iter()
                    .flatten()
                    .any(|(name, _)| name.as_str().eq_ignore_ascii_case("mojo-compiler"))
                {
                    continue;
                }
                let pin = Item::Value(accelerator::template(
                    "${{ pin_compatible('mojo-compiler', exact=True) }}",
                )?);
                requirements.host.push(match condition {
                    Some(condition) => Item::Conditional(Conditional {
                        condition: JinjaExpression::new(condition.to_string())
                            .map_err(miette::Error::msg)?,
                        then: NestedItemList::single(pin),
                        else_value: None,
                        condition_span: None,
                    }),
                    None => pin,
                });
            }
        }

        if needs_compiler_pin {
            // Libraries require the producing compiler; binaries also need its shared runtime.
            // TODO: Pin only the runtime for binaries once Modular ships it separately from `mojo-compiler`.
            requirements.run.push(Item::Value(accelerator::template(
                "${{ pin_compatible('mojo-compiler', exact=True) }}",
            )?));
        }

        // Add compiler
        let mut compilers = config.compilers.clone().unwrap_or_default();
        if accelerator_variants_enabled {
            for language in ["c", "cxx"] {
                if !compilers.iter().any(|compiler| compiler == language) {
                    compilers.push(language.to_string());
                }
            }
        }

        pixi_build_backend::compilers::add_compilers_to_requirements(
            &compilers,
            &mut requirements.build,
        );
        pixi_build_backend::compilers::add_stdlib_to_requirements(
            &compilers,
            &mut requirements.build,
            variants,
        );

        let build_script = BuildScriptContext {
            bins,
            pkg,
            accelerator_variants_enabled,
        }
        .render();
        let script = if accelerator_variants_enabled {
            Script {
                content: Some(ConditionalList::new(vec![Item::Value(
                    accelerator::template(build_script)?,
                )])),
                ..Default::default()
            }
        } else {
            Script::from_content(build_script)
        };
        *generated_recipe
            .recipe
            .build
            .plan
            .script_mut()
            .expect("generated recipes use script mode") = script
            .with_env(
                config
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::new_concrete(v.clone(), None)))
                    .collect(),
            )
            .with_secrets(model.secrets.iter().cloned().collect());

        generated_recipe.build_input_globs = Self::globs().collect();

        Ok(generated_recipe)
    }

    fn extract_input_globs_from_build(
        &self,
        config: &Self::Config,
        _workdir: impl AsRef<Path>,
        _editable: bool,
    ) -> miette::Result<Vec<String>> {
        Ok(Self::globs()
            .chain(config.extra_input_globs.clone())
            .collect())
    }

    fn validate_variants(
        &self,
        variants: &BTreeMap<NormalizedKey, Vec<Variable>>,
    ) -> miette::Result<()> {
        accelerator::validate_variants(variants)
    }

    fn default_variants(
        &self,
        _config: &Self::Config,
        host_platform: Subdir,
        _channels: &[ChannelUrl],
    ) -> miette::Result<BTreeMap<NormalizedKey, Vec<Variable>>> {
        Ok(default_compiler_variants(host_platform))
    }
}

impl MojoGenerator {
    fn make_paths_absolute(
        manifest_root: &Path,
        bins: &mut Option<Vec<config::MojoBinConfig>>,
        pkg: &mut Option<config::MojoPkgConfig>,
    ) -> miette::Result<()> {
        if let Some(bins) = bins {
            for bin in bins {
                if let Some(path) = &mut bin.path {
                    *path = Self::absolute_path(manifest_root, path)?;
                }
            }
        }
        if let Some(pkg) = pkg
            && let Some(path) = &mut pkg.path
        {
            *path = Self::absolute_path(manifest_root, path)?;
        }
        Ok(())
    }

    fn absolute_path(manifest_root: &Path, path: &str) -> miette::Result<String> {
        let path = Path::new(path);
        if path.is_absolute() {
            return Ok(path.display().to_string());
        }
        let manifest_root = if manifest_root.is_absolute() {
            manifest_root.to_path_buf()
        } else {
            std::env::current_dir()
                .into_diagnostic()?
                .join(manifest_root)
        };
        Ok(manifest_root.join(path).display().to_string())
    }

    fn globs() -> impl Iterator<Item = String> {
        [
            // Source files
            "**/*.mojo",
            "**/*.🔥",
        ]
        .iter()
        .map(|s: &&str| s.to_string())
    }
}

#[tokio::main]
pub async fn main() {
    if let Err(err) = pixi_build_backend::cli::main(|log| {
        IntermediateBackendInstantiator::<MojoGenerator>::new(
            BackendIdentifier::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
            log,
            Arc::default(),
        )
    })
    .await
    {
        eprintln!("{err:?}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::config::{MojoBinConfig, MojoPkgConfig};
    use fs_err as fs;
    use indexmap::IndexMap;
    use pixi_build_backend::shell_quote::Shell;
    use rattler_build_recipe::stage0::Item;

    use super::*;

    #[test]
    fn test_input_globs_includes_extra_globs() {
        let config = MojoBackendConfig {
            extra_input_globs: vec![String::from("**/.c")],
            ..Default::default()
        };

        let generator = MojoGenerator::default();

        let result = generator.extract_input_globs_from_build(&config, PathBuf::new(), false);

        insta::assert_debug_snapshot!(result);
    }

    #[macro_export]
    macro_rules! project_fixture {
        ($($json:tt)+) => {
            serde_json::from_value::<pixi_build_types::ProjectModel>(
                serde_json::json!($($json)+)
            ).expect("Failed to create TestProjectModel from JSON fixture.")
        };
    }

    #[rstest::rstest]
    #[case(Subdir::Linux64, false, None, 1)]
    #[case(Subdir::OsxArm64, true, None, 1)]
    #[case(Subdir::Linux64, true, Some("unix"), 1)]
    #[case(Subdir::Linux64, false, Some("osx"), 0)]
    #[tokio::test]
    async fn test_library_pins_build_compiler(
        #[case] platform: Subdir,
        #[case] with_binary: bool,
        #[case] compiler_condition: Option<&str>,
        #[case] host_pins: usize,
    ) {
        use rattler_build_recipe::stage1::{Dependency, Evaluate, EvaluationContext};

        let mut project_model = project_fixture!({
            "name": "foobar",
            "version": "0.1.0",
            "targets": {
                "defaultTarget": {
                    "buildDependencies": {
                        "mojo-compiler": {"binary": {"version": "==1.2.0"}}
                    },
                    "runDependencies": {
                        "boltons": {"binary": {"version": "*"}}
                    }
                }
            }
        });
        if let Some(condition) = compiler_condition {
            let targets = project_model.targets.as_mut().unwrap();
            let build_dependencies = targets
                .default_target
                .as_mut()
                .unwrap()
                .build_dependencies
                .take();
            targets.conditional = Some(
                [(
                    condition.to_owned().into(),
                    pixi_build_types::Target {
                        build_dependencies,
                        ..Default::default()
                    },
                )]
                .into_iter()
                .collect(),
            );
        }
        let temp = tempfile::TempDir::new().unwrap();
        fs::create_dir(temp.path().join("src")).unwrap();
        fs::write(temp.path().join("src/__init__.mojo"), "").unwrap();
        let config = if with_binary {
            MojoBackendConfig {
                bins: Some(vec![MojoBinConfig {
                    name: Some("example".into()),
                    path: Some("main.mojo".into()),
                    extra_args: None,
                }]),
                pkg: Some(MojoPkgConfig {
                    name: Some("foobar".into()),
                    path: Some("src".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }
        } else {
            MojoBackendConfig {
                pkg: Some(MojoPkgConfig {
                    format: Some(LibraryFormat::Precompiled),
                    ..Default::default()
                }),
                ..Default::default()
            }
        };

        let generated_recipe = MojoGenerator::default()
            .generate_recipe(
                &project_model,
                &config,
                temp.path().to_path_buf(),
                platform,
                None,
                &HashSet::from([NormalizedKey::from(accelerator::VARIANT_KEY)]),
                vec![],
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let requirements = generated_recipe
            .recipe
            .requirements
            .evaluate(&EvaluationContext::for_platform(platform))
            .unwrap();

        assert_eq!(requirements.host.len(), host_pins);
        assert_eq!(requirements.run.len(), 2);
        assert_eq!(requirements.run[0].to_string(), "boltons");
        for dependency in requirements.host.iter().chain(&requirements.run[1..]) {
            let Dependency::PinCompatible(pin) = dependency else {
                panic!("expected a compiler compatibility pin, got {dependency:?}");
            };
            assert_eq!(pin.pin_compatible.name.as_normalized(), "mojo-compiler");
            assert!(pin.pin_compatible.args.exact);
        }
    }

    #[rstest::rstest]
    #[case(LibraryFormat::Source)]
    #[case(LibraryFormat::PlatformSource)]
    #[tokio::test]
    async fn test_source_library_rejects_compiler_args(#[case] format: LibraryFormat) {
        let project = project_fixture!({"name": "foobar", "version": "0.1.0"});
        let config = MojoBackendConfig {
            pkg: Some(MojoPkgConfig {
                format: Some(format),
                path: Some("src".into()),
                extra_args: Some(vec!["-O3".into()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let temp = tempfile::TempDir::new().unwrap();
        let result = MojoGenerator::default()
            .generate_recipe(
                &project,
                &config,
                temp.path().into(),
                Subdir::Linux64,
                None,
                &HashSet::new(),
                vec![],
                None,
                None,
                None,
                None,
            )
            .await;
        insta::allow_duplicates! {
            insta::assert_snapshot!(result.err().unwrap(), @"remove `pkg.extra-args` or set `pkg.format = \"precompiled\"`");
        }
    }

    #[tokio::test]
    async fn test_relative_paths_are_made_absolute() {
        let project_model = project_fixture!({
            "name": "foobar",
            "version": "0.1.0",
        });
        let temp = tempfile::TempDir::new().unwrap();
        let source_dir = temp.path().to_path_buf();

        let generated_recipe = MojoGenerator::default()
            .generate_recipe(
                &project_model,
                &MojoBackendConfig {
                    bins: Some(vec![MojoBinConfig {
                        name: Some(String::from("example")),
                        path: Some(String::from("src/main.mojo")),
                        extra_args: None,
                    }]),
                    pkg: Some(MojoPkgConfig {
                        name: Some(String::from("lib")),
                        path: Some(String::from("src/foobar")),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                source_dir.clone(),
                Subdir::Linux64,
                None,
                &HashSet::new(),
                vec![],
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to generate recipe");

        let content = generated_recipe
            .recipe
            .build
            .plan
            .script()
            .expect("generated recipes use script mode")
            .content
            .clone()
            .unwrap();
        let script = content
            .iter()
            .next()
            .unwrap()
            .as_value()
            .unwrap()
            .as_concrete()
            .unwrap();
        let bin_path = source_dir.join("src/main.mojo").display().to_string();
        let pkg_path = source_dir.join("src/foobar").display().to_string();

        assert!(
            !script
                .lines()
                .any(|line| line.trim_start().starts_with("cd ")),
            "script should not change directory:\n{script}"
        );
        assert!(
            script.contains(&Shell::Bash.quote_literal(&bin_path).unwrap()),
            "script should use absolute bin path:\n{script}"
        );
        assert!(
            script.contains(&Shell::Bash.quote_literal(&pkg_path).unwrap()),
            "script should use absolute pkg path:\n{script}"
        );
    }

    #[tokio::test]
    async fn test_env_vars_are_set() {
        let project_model = project_fixture!({
            "name": "foobar",
            "version": "0.1.0",
            "targets": {
                "defaultTarget": {
                    "runDependencies": {
                        "boltons": {
                            "binary": {
                                "version": "*"
                            }
                        }
                    }
                },
            }
        });

        let env = IndexMap::from([("foo".to_string(), "bar".to_string())]);

        // Create a temporary directory with a main.mojo file so the test has something to build
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join("main.mojo"), "def main():\n    pass").unwrap();

        let generated_recipe = MojoGenerator::default()
            .generate_recipe(
                &project_model,
                &MojoBackendConfig {
                    env: env.clone(),
                    ..Default::default()
                },
                temp.path().to_path_buf(),
                Subdir::Linux64,
                None,
                &HashSet::new(),
                vec![],
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to generate recipe");

        insta::assert_yaml_snapshot!(generated_recipe.recipe.build.plan.script().unwrap(),
        {
            ".content" => "[ ... script ... ]",
        });
    }

    #[tokio::test]
    async fn test_mojo_with_additional_compilers() {
        let project_model = project_fixture!({
            "name": "foobar",
            "version": "0.1.0",
            "targets": {
                "defaultTarget": {
                    "runDependencies": {
                        "boltons": {
                            "binary": {
                                "version": "*"
                            }
                        }
                    }
                },
            }
        });

        // Create a temporary directory with a main.mojo file so the test has something to build
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join("main.mojo"), "def main():\n    pass").unwrap();

        let generated_recipe = MojoGenerator::default()
            .generate_recipe(
                &project_model,
                &MojoBackendConfig {
                    compilers: Some(vec!["c".to_string(), "cxx".to_string()]),
                    ..Default::default()
                },
                temp.path().to_path_buf(),
                Subdir::Linux64,
                None,
                &HashSet::new(),
                vec![],
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to generate recipe");

        // Check that we have both the mojo-compiler package and the additional compilers
        let build_reqs = &generated_recipe.recipe.requirements.build;

        // Check for additional compiler templates
        let compiler_templates: Vec<String> = build_reqs
            .iter()
            .filter_map(|item| match item {
                Item::Value(v) => {
                    let s = v.as_template()?.to_string();
                    s.contains("compiler").then_some(s)
                }
                _ => None,
            })
            .collect();

        // Should have exactly two additional compilers (c and cxx, but not mojo template)
        assert_eq!(
            compiler_templates.len(),
            2,
            "Should have exactly two additional compilers"
        );

        // Check we have the expected additional compilers
        assert!(
            compiler_templates.contains(&"${{ compiler('c') }}".to_string()),
            "C compiler should be in build requirements"
        );
        assert!(
            compiler_templates.contains(&"${{ compiler('cxx') }}".to_string()),
            "C++ compiler should be in build requirements"
        );

        // Ensure we don't have a mojo template (since mojo uses special package)
        assert!(
            !compiler_templates.contains(&"${{ compiler('mojo') }}".to_string()),
            "Should not have mojo compiler template since it uses special package"
        );
    }

    #[tokio::test]
    async fn test_default_mojo_compiler_behavior() {
        let project_model = project_fixture!({
            "name": "foobar",
            "version": "0.1.0",
            "targets": {
                "defaultTarget": {
                    "runDependencies": {
                        "boltons": {
                            "binary": {
                                "version": "*"
                            }
                        }
                    }
                },
            }
        });

        // Create a temporary directory with a main.mojo file so the test has something to build
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join("main.mojo"), "def main():\n    pass").unwrap();

        let generated_recipe = MojoGenerator::default()
            .generate_recipe(
                &project_model,
                &MojoBackendConfig {
                    compilers: None,
                    ..Default::default()
                },
                temp.path().to_path_buf(),
                Subdir::Linux64,
                None,
                &HashSet::new(),
                vec![],
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to generate recipe");

        // Check that we have only the mojo-compiler package by default
        let build_reqs = &generated_recipe.recipe.requirements.build;

        // Check that no additional compiler templates are present
        let compiler_templates: Vec<String> = build_reqs
            .iter()
            .filter_map(|item| match item {
                Item::Value(v) => {
                    let s = v.as_template()?.to_string();
                    s.contains("compiler").then_some(s)
                }
                _ => None,
            })
            .collect();

        // Should have no additional compiler templates by default
        assert_eq!(
            compiler_templates.len(),
            0,
            "Should have no additional compiler templates by default"
        );
    }

    #[tokio::test]
    async fn test_opt_out_of_mojo_compiler() {
        let project_model = project_fixture!({
            "name": "foobar",
            "version": "0.1.0",
            "targets": {
                "defaultTarget": {
                    "runDependencies": {
                        "boltons": {
                            "binary": {
                                "version": "*"
                            }
                        }
                    }
                },
            }
        });

        // Create a temporary directory with a main.mojo file so the test has something to build
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join("main.mojo"), "def main():\n    pass").unwrap();

        let generated_recipe = MojoGenerator::default()
            .generate_recipe(
                &project_model,
                &MojoBackendConfig {
                    compilers: Some(vec!["c".to_string(), "cxx".to_string()]),
                    ..Default::default()
                },
                temp.path().to_path_buf(),
                Subdir::Linux64,
                None,
                &HashSet::new(),
                vec![],
                None,
                None,
                None,
                None,
            )
            .await
            .expect("Failed to generate recipe");

        // Check that mojo-compiler is NOT present when user opts out
        let build_reqs = &generated_recipe.recipe.requirements.build;

        // Check for mojo-compiler package (should NOT be present)
        let has_mojo_compiler = build_reqs
            .iter()
            .any(|item| format!("{item:?}").contains("mojo-compiler"));
        assert!(
            !has_mojo_compiler,
            "Should NOT have mojo-compiler package when user opts out"
        );

        // Check for other compiler templates
        let compiler_templates: Vec<String> = build_reqs
            .iter()
            .filter_map(|item| match item {
                Item::Value(v) => {
                    let s = v.as_template()?.to_string();
                    s.contains("compiler").then_some(s)
                }
                _ => None,
            })
            .collect();

        // Should have exactly two compilers (c and cxx)
        assert_eq!(
            compiler_templates.len(),
            2,
            "Should have exactly two compilers when opting out of mojo"
        );

        // Check we have the expected compilers
        assert!(
            compiler_templates.contains(&"${{ compiler('c') }}".to_string()),
            "C compiler should be in build requirements"
        );
        assert!(
            compiler_templates.contains(&"${{ compiler('cxx') }}".to_string()),
            "C++ compiler should be in build requirements"
        );
    }

    async fn generate_with_variant(
        key: &str,
        compilers: Option<Vec<String>>,
        platform: Subdir,
    ) -> miette::Result<GeneratedRecipe> {
        let project_model = project_fixture!({"name": "foobar", "version": "0.1.0"});
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join("main.mojo"), "def main():\n    pass").unwrap();
        MojoGenerator::default()
            .generate_recipe(
                &project_model,
                &MojoBackendConfig {
                    compilers,
                    ..Default::default()
                },
                temp.path().to_path_buf(),
                platform,
                None,
                &HashSet::from([NormalizedKey::from(key)]),
                vec![],
                None,
                None,
                None,
                None,
            )
            .await
    }

    fn compiler_templates(recipe: &GeneratedRecipe) -> Vec<String> {
        recipe
            .recipe
            .requirements
            .build
            .iter()
            .filter_map(|item| match item {
                Item::Value(v) => v.as_template().map(ToString::to_string),
                _ => None,
            })
            .filter(|s| s.contains("compiler("))
            .collect()
    }

    #[tokio::test]
    async fn test_accelerator_adds_c_and_cxx_without_duplicates() {
        let recipe =
            generate_with_variant("mojo_accelerator", Some(vec!["c".into()]), Subdir::Linux64)
                .await
                .unwrap();
        insta::assert_debug_snapshot!(compiler_templates(&recipe), @r#"
        [
            "${{ compiler('c') }}",
            "${{ compiler('cxx') }}",
        ]
        "#);
        assert!(recipe.recipe.build.variant.use_keys.iter().any(|k| matches!(k, Item::Value(v) if v.as_concrete().map(String::as_str) == Some("mojo_accelerator"))));
    }

    #[tokio::test]
    async fn test_hyphenated_accelerator_key_is_normalized() {
        let recipe = generate_with_variant("mojo-accelerator", None, Subdir::Linux64)
            .await
            .unwrap();
        assert_eq!(compiler_templates(&recipe).len(), 2);
    }

    #[tokio::test]
    async fn test_accelerator_is_ignored_on_osx() {
        let recipe = generate_with_variant("mojo_accelerator", None, Subdir::OsxArm64)
            .await
            .unwrap();
        assert!(compiler_templates(&recipe).is_empty());
        assert!(recipe.recipe.build.variant.use_keys.is_empty());
        assert!(
            recipe
                .recipe
                .build
                .variant
                .down_prioritize_variant
                .is_none()
        );
    }
}
