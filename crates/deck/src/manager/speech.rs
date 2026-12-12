//! Speech to text for Telegram voice notes (SPEC 17.5), on the host and
//! without a key: the `whisper` runtime tool (`whisper-ctranslate2`,
//! installed with uv under `<root>/tools`). Its models are kept in
//! `<root>/tools/hf`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::text::clean_line;

use crate::agents;
use crate::paths::{mkdir_private, write_private};

/// The program of the `whisper` tool.
pub const PROGRAM: &str = "whisper-ctranslate2";
/// What the bot says when the tool is missing.
pub const MISSING: &str = "Voice notes need the local speech tool: Settings → VPS setup → whisper.";
/// One voice note may take this long (the first one also downloads the model).
const LIMIT: Duration = Duration::from_secs(180);
/// The longest transcript read.
const MAX_TEXT: u64 = 64 * 1024;

/// Where the tool runs: its program, `PATH`, the root's `tools` and `tmp`.
pub struct Speech<'a> {
    pub program: PathBuf,
    pub path: &'a OsStr,
    pub tools: &'a Path,
    pub tmp: &'a Path,
}

impl<'a> Speech<'a> {
    /// The tool on `path`, if it is installed.
    pub fn find(path: &'a OsStr, tools: &'a Path, tmp: &'a Path) -> Option<Self> {
        Some(Self {
            program: agents::find_program(PROGRAM, path)?,
            path,
            tools,
            tmp,
        })
    }

    /// The words of one audio file; `ext` is its extension (`ogg`, `mp3`…).
    pub fn transcribe(&self, audio: &[u8], ext: &str) -> Result<String, String> {
        if !ext.bytes().all(|b| b.is_ascii_alphanumeric()) || ext.is_empty() {
            return Err("bad audio file type".to_owned());
        }
        mkdir_private(self.tmp).map_err(|e| format!("cannot make the temp folder: {e}"))?;
        let mut random = [0u8; 8];
        crate::secrets::random_bytes(&mut random)?;
        let dir = TempDir(
            self.tmp
                .join(format!("voice-{}", crate::http::hex(&random))),
        );
        mkdir_private(&dir.0).map_err(|e| format!("cannot make a temp folder: {e}"))?;
        let input = dir.0.join(format!("voice.{ext}"));
        write_private(&input, audio).map_err(|e| format!("cannot keep the voice note: {e}"))?;
        let out = dir.0.join("out");
        mkdir_private(&out).map_err(|e| format!("cannot make a temp folder: {e}"))?;
        let mut child = Command::new(&self.program)
            .arg(&input)
            .args([
                "--model",
                "small",
                "--output_format",
                "txt",
                "--verbose",
                "False",
            ])
            .arg("--output_dir")
            .arg(&out)
            .current_dir(&dir.0)
            .env("PATH", self.path)
            .env("HF_HOME", self.tools.join("hf"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{PROGRAM} could not start ({})", e.kind()))?;
        let until = Instant::now() + LIMIT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "the speech tool took longer than {} s",
                        LIMIT.as_secs()
                    ));
                }
            }
        };
        if !status.success() {
            return Err(match status.code() {
                Some(code) => format!("the speech tool failed (exit code {code})"),
                None => "the speech tool was stopped by a signal".to_owned(),
            });
        }
        let file = out.join("voice.txt");
        let meta = std::fs::metadata(&file)
            .map_err(|_| "the speech tool wrote no transcript".to_owned())?;
        if meta.len() > MAX_TEXT {
            return Err("the transcript is too long".to_owned());
        }
        let text = std::fs::read_to_string(&file)
            .map_err(|e| format!("cannot read the transcript: {}", e.kind()))?;
        let words: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| clean_line(l, 4000))
            .collect();
        Ok(words.join(" "))
    }
}

/// A folder deleted with what is in it when dropped.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Put a stand-in for the tool into `bin`: it checks its arguments and
/// writes `said` where the real one writes the transcript.
#[cfg(test)]
pub fn install_fake(bin: &Path, said: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(bin).unwrap();
    let words = bin.join("said.txt");
    std::fs::write(&words, said).unwrap();
    let script = format!(
        r#"#!/bin/sh
in="$1"; shift
[ "$1 $2 $3 $4 $5 $6" = "--model small --output_format txt --verbose False" ] || exit 7
[ "$7" = "--output_dir" ] || exit 8
[ -n "$HF_HOME" ] || exit 9
[ -s "$PWD/$(basename "$in")" ] || exit 10
cat '{}' > "$8/voice.txt"
"#,
        words.display()
    );
    let program = bin.join(PROGRAM);
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_voice_note_is_transcribed_by_the_tool_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let tools = dir.path().join("tools");
        let tmp = dir.path().join("tmp");
        let path = std::ffi::OsString::from(format!("{}:/usr/bin:/bin", bin.display()));
        assert!(Speech::find(&path, &tools, &tmp).is_none());
        install_fake(&bin, "what is\n  running now\n");
        let speech = Speech::find(&path, &tools, &tmp).unwrap();
        assert_eq!(
            speech.transcribe(b"OGG", "ogg").unwrap(),
            "what is running now"
        );
        assert!(speech.transcribe(b"OGG", "../x").is_err());
        assert_eq!(
            std::fs::read_dir(&tmp).unwrap().count(),
            0,
            "the temp folder is gone"
        );
    }
}
