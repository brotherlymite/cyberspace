//! Embeds every file under `harnesses/` (manifests, screen rules, hook
//! templates, voice extensions), so a new built-in harness needs no code
//! change.

use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../harnesses")
        .canonicalize()
        .map_err(|e| failed("find the harnesses folder at the repo root", e))?;
    println!("cargo:rerun-if-changed={}", root.display());

    let mut files = Vec::new();
    collect(&root, "", &mut files)?;
    files.sort();

    let mut out = String::from(
        "/// Built-in files: (path relative to `harnesses/`, text).\n\
         pub(crate) const FILES: &[(&str, &str)] = &[\n",
    );
    for rel in &files {
        let abs = root.join(rel);
        let abs = abs
            .to_str()
            .ok_or_else(|| format!("{} is not a UTF-8 path", abs.display()))?;
        out.push_str(&format!("    ({rel:?}, include_str!({abs:?})),\n"));
    }
    out.push_str("];\n");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").map_err(|e| failed("read OUT_DIR", e))?);
    fs::write(out_dir.join("builtin.rs"), out).map_err(|e| failed("write builtin.rs", e))
}

fn collect(dir: &Path, prefix: &str, files: &mut Vec<String>) -> Result<(), String> {
    let read = |e| failed(&format!("read {}", dir.display()), e);
    for entry in fs::read_dir(dir).map_err(read)? {
        let entry = entry.map_err(read)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|name| format!("{name:?} in {} is not a UTF-8 name", dir.display()))?;
        if name.starts_with('.') {
            continue;
        }
        let rel = format!("{prefix}{name}");
        let kind = entry.file_type().map_err(read)?;
        if kind.is_dir() {
            collect(&entry.path(), &format!("{rel}/"), files)?;
        } else if name.ends_with(".toml") || name.ends_with(".json") || name.ends_with(".ts") {
            files.push(rel);
        }
    }
    Ok(())
}

/// The message for a step that failed.
fn failed(what: &str, e: impl Display) -> String {
    format!("could not {what}: {e}")
}
