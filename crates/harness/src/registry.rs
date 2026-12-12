//! The set of known harnesses: the built-ins, then your own files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::{HarnessError, Manifest, ScreenRules};

mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtin.rs"));
}

/// The largest manifest, rules file or hook template read from disk.
const MAX_FILE: u64 = 256 * 1024;

/// A manifest and its screen rules.
#[derive(Debug, Clone)]
pub struct Harness {
    pub manifest: Manifest,
    pub rules: Option<ScreenRules>,
}

/// Every known harness, by id.
#[derive(Debug, Clone)]
pub struct Registry {
    harnesses: BTreeMap<String, Harness>,
}

impl Registry {
    /// The built-in harnesses, then every `*.toml` file in `user_dir`.
    /// Rules and hook files are found next to the manifest that names them;
    /// a `.toml` file with `[[rules]]` and no `id` is a rules file, not a
    /// manifest. A user file with the id of a built-in replaces it. Every
    /// file is checked, and the first bad one is the error. A missing
    /// `user_dir` is fine.
    pub fn load(user_dir: Option<&Path>) -> Result<Registry, HarnessError> {
        let mut harnesses = BTreeMap::new();
        for (name, text) in builtin::FILES {
            if name.contains('/') || !name.ends_with(".toml") {
                continue;
            }
            let file = format!("harnesses/{name}");
            let h = build(Manifest::parse(&file, text)?, builtin_file)?;
            if harnesses.insert(h.manifest.id.clone(), h).is_some() {
                return Err(HarnessError::invalid(
                    &file,
                    "another built-in has the same id",
                ));
            }
        }
        if let Some(dir) = user_dir {
            let mut ids = BTreeSet::new();
            for (path, manifest) in user_manifests(dir)? {
                let id = manifest.id.clone();
                if !ids.insert(id.clone()) {
                    return Err(HarnessError::invalid(
                        &path.display().to_string(),
                        format!("another file in this folder has the id {id:?}"),
                    ));
                }
                let h = build(manifest, |rel| user_file(dir, rel))?;
                harnesses.insert(id, h);
            }
        }
        Ok(Registry { harnesses })
    }

    pub fn get(&self, id: &str) -> Option<&Harness> {
        self.harnesses.get(id)
    }

    /// Every harness, by id.
    pub fn iter(&self) -> impl Iterator<Item = &Harness> {
        self.harnesses.values()
    }
}

/// A built-in side file: its name for errors, and its text.
fn builtin_file(rel: &str) -> Result<(String, String), HarnessError> {
    let file = format!("harnesses/{rel}");
    match builtin::FILES.iter().find(|(name, _)| *name == rel) {
        Some((_, text)) => Ok((file, (*text).to_owned())),
        None => Err(HarnessError::invalid(&file, "no such built-in file")),
    }
}

/// A user side file next to the manifests: its path for errors, and its text.
fn user_file(dir: &Path, rel: &str) -> Result<(String, String), HarnessError> {
    let path = dir.join(rel);
    let text = read(&path)?;
    Ok((path.display().to_string(), text))
}

/// Loads the files a manifest names through `side`.
fn build(
    mut manifest: Manifest,
    side: impl Fn(&str) -> Result<(String, String), HarnessError>,
) -> Result<Harness, HarnessError> {
    let rules = match manifest.rules_file_name() {
        Some(rel) => {
            let (file, text) = side(rel)?;
            Some(ScreenRules::parse(&file, &text)?)
        }
        None => None,
    };
    if let Some(rel) = manifest.hooks_file_name() {
        let (file, text) = side(rel)?;
        manifest.set_hooks_text(&file, text)?;
    }
    if let Some(rel) = manifest.voice_file_name() {
        let (file, text) = side(rel)?;
        manifest.set_voice_text(&file, text)?;
    }
    Ok(Harness { manifest, rules })
}

/// The manifests in `dir`, by file name. A file with `[[rules]]` and no
/// `id` is a screen rules file: it is checked here, and loaded with the
/// manifest that names it.
fn user_manifests(dir: &Path) -> Result<Vec<(PathBuf, Manifest)>, HarnessError> {
    let io = |source| HarnessError::Io {
        path: dir.to_owned(),
        source,
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io(e)),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.map_err(io)?.path();
        let is_toml = path.extension().is_some_and(|e| e == "toml");
        let hidden = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_none_or(|n| n.starts_with('.'));
        if is_toml && !hidden && path.is_file() {
            paths.push(path);
        }
    }
    paths.sort();

    let mut manifests = Vec::new();
    for path in paths {
        let file = path.display().to_string();
        let text = read(&path)?;
        let table: toml::Table =
            toml::from_str(&text).map_err(|e| HarnessError::invalid(&file, e.to_string()))?;
        if table.contains_key("rules") && !table.contains_key("id") {
            ScreenRules::parse(&file, &text)?;
            continue;
        }
        manifests.push((path, Manifest::parse(&file, &text)?));
    }
    Ok(manifests)
}

fn read(path: &Path) -> Result<String, HarnessError> {
    let io = |source| HarnessError::Io {
        path: path.to_owned(),
        source,
    };
    let len = fs::metadata(path).map_err(io)?.len();
    if len > MAX_FILE {
        return Err(HarnessError::invalid(
            &path.display().to_string(),
            format!("larger than {MAX_FILE} bytes"),
        ));
    }
    fs::read_to_string(path).map_err(io)
}
