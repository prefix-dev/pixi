use clap::Parser;
use fs_err as fs;
use pixi_global::Project;

use crate::global::GlobalCommandError;

/// Edit the global manifest file
///
/// Opens your editor to edit the global manifest file.
#[derive(Parser, Debug)]
#[clap(verbatim_doc_comment)]
pub struct Args {
    /// The editor to use, defaults to `EDITOR` environment variable or `nano` on Unix and `notepad` on Windows
    #[arg(env = "EDITOR")]
    pub editor: Option<String>,
}

pub async fn execute(args: Args) -> Result<(), GlobalCommandError> {
    let manifest_path = Project::default_manifest_path()?;

    // Make sure directory exists to avoid errors when opening the file
    let dir = manifest_path
        .parent()
        .ok_or_else(|| GlobalCommandError::NoManifestDir(manifest_path.clone()))?;
    fs::create_dir_all(dir).map_err(GlobalCommandError::CreateManifestDir)?;

    let editor = args.editor.unwrap_or_else(|| {
        if cfg!(windows) {
            "notepad".to_string()
        } else {
            "nano".to_string()
        }
    });

    let editor_error = |source| GlobalCommandError::Editor {
        editor: editor.clone(),
        source,
    };
    let mut child = if cfg!(windows) {
        std::process::Command::new("cmd")
            .arg("/C")
            .arg(editor.as_str())
            .arg(&manifest_path)
            .spawn()
            .map_err(editor_error)?
    } else {
        std::process::Command::new(editor.as_str())
            .arg(&manifest_path)
            .spawn()
            .map_err(editor_error)?
    };
    child.wait().map_err(editor_error)?;
    Ok(())
}
