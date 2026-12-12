//! Secrets on the host (SPEC 16.6, 20): `<home>/secrets.toml`, mode 0600,
//! written in one step. A value is a literal, `env:NAME` (read from deckd's
//! environment) or `!program args…` (run as an argv, never through a shell,
//! with a 10 s limit; its trimmed stdout is the value).
//!
//! Values are resolved when used and kept for 5 minutes. They never reach a
//! log line, an event, the store, an answer or an error: errors name the
//! secret and the reason only.
//!
//! The manager's ChatGPT sign-in keeps its tokens in a table of the same
//! file (`[chatgpt]`), literal values only, written and read by deckd
//! itself; the window can neither set nor read it.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::SecretName;
use deck_proto::manager::{MAX_SECRET, check_secret};
use deck_proto::text::clean_line;

use crate::paths::write_private;

/// How long a resolved value is kept before it is read again.
const CACHE_FOR: Duration = Duration::from_secs(5 * 60);
/// How long a `!program` may run.
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(10);
/// The most stdout read from a `!program`.
const MAX_OUTPUT: u64 = 64 * 1024;

/// Fill `buf` with random bytes from the OS.
pub fn random_bytes(buf: &mut [u8]) -> Result<(), String> {
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .map_err(|e| format!("cannot read random bytes: {e}"))
}

pub struct Secrets {
    path: PathBuf,
    /// Resolved values by [`slot`], with the time they were read.
    cache: Mutex<[Option<(Instant, String)>; 1]>,
}

/// Keys an older deck stored that nothing reads any more: the OpenAI key
/// the manager once used. The manager signs in to ChatGPT now.
const OLD_KEYS: &[&str] = &["openai_key"];

impl Secrets {
    pub fn new(home: &Path) -> Self {
        Self {
            path: home.join("secrets.toml"),
            cache: Mutex::new([None]),
        }
    }

    fn cache(&self) -> MutexGuard<'_, [Option<(Instant, String)>; 1]> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remove secrets an older deck stored and nothing reads now. True when
    /// one was there.
    pub fn drop_old(&self) -> Result<bool, String> {
        let text = self.read()?;
        let table: toml::Table =
            toml::from_str(&text).map_err(|_| "secrets.toml is not valid TOML".to_owned())?;
        if !OLD_KEYS.iter().any(|k| table.contains_key(*k)) {
            return Ok(false);
        }
        self.edit(|doc| {
            for k in OLD_KEYS {
                doc.remove(k);
            }
        })?;
        Ok(true)
    }

    /// Store a value (a literal or a reference). It is checked first.
    pub fn set(&self, name: SecretName, value: &str) -> Result<(), String> {
        check_secret(value).map_err(|e| e.to_string())?;
        self.edit(|doc| {
            doc.insert(key(name), toml_edit::value(value));
        })?;
        self.cache()[slot(name)] = None;
        Ok(())
    }

    pub fn clear(&self, name: SecretName) -> Result<(), String> {
        self.edit(|doc| {
            doc.remove(key(name));
        })?;
        self.cache()[slot(name)] = None;
        Ok(())
    }

    /// A value or a reference is stored. It may still fail to resolve.
    pub fn is_set(&self, name: SecretName) -> bool {
        matches!(self.stored(name), Ok(Some(_)))
    }

    /// The resolved value; `None` when nothing is stored.
    pub fn get(&self, name: SecretName) -> Result<Option<String>, String> {
        if let Some((at, value)) = &self.cache()[slot(name)] {
            if at.elapsed() < CACHE_FOR {
                return Ok(Some(value.clone()));
            }
        }
        let failed = |why: String| format!("{} could not be read: {why}", what(name));
        let Some(raw) = self.stored(name).map_err(failed)? else {
            return Ok(None);
        };
        let value = resolve(&raw, PROGRAM_TIMEOUT).map_err(failed)?;
        self.cache()[slot(name)] = Some((Instant::now(), value.clone()));
        Ok(Some(value))
    }

    /// The stored text of one secret, unresolved.
    fn stored(&self, name: SecretName) -> Result<Option<String>, String> {
        let text = self.read()?;
        // Parse errors quote the file, which holds secrets: never pass them on.
        let table: toml::Table =
            toml::from_str(&text).map_err(|_| "secrets.toml is not valid TOML".to_owned())?;
        match table.get(key(name)) {
            None => Ok(None),
            Some(toml::Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
            Some(_) => Err(format!("{} in secrets.toml is not a text value", key(name))),
        }
    }

    /// An internal table of literal text values, such as `[chatgpt]`; None
    /// when it is not there.
    pub fn table(&self, name: &str) -> Result<Option<toml::Table>, String> {
        let text = self.read()?;
        let mut table: toml::Table =
            toml::from_str(&text).map_err(|_| "secrets.toml is not valid TOML".to_owned())?;
        match table.remove(name) {
            None => Ok(None),
            Some(toml::Value::Table(t)) => Ok(Some(t)),
            Some(_) => Err(format!("{name} in secrets.toml is not a table")),
        }
    }

    /// Replace an internal table with these values, in one write.
    pub fn set_table(&self, name: &str, values: &[(&str, &str)]) -> Result<(), String> {
        self.edit(|doc| {
            let mut table = toml_edit::Table::new();
            for (k, v) in values {
                table.insert(k, toml_edit::value(*v));
            }
            doc.insert(name, toml_edit::Item::Table(table));
        })
    }

    /// Remove an internal table; nothing there is fine.
    pub fn remove_table(&self, name: &str) -> Result<(), String> {
        if self.table(name)?.is_none() {
            return Ok(());
        }
        self.edit(|doc| {
            doc.remove(name);
        })
    }

    fn read(&self) -> Result<String, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => Ok(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(format!("cannot read secrets.toml ({})", e.kind())),
        }
    }

    fn edit(&self, f: impl FnOnce(&mut toml_edit::DocumentMut)) -> Result<(), String> {
        let mut doc: toml_edit::DocumentMut = self
            .read()?
            .parse()
            .map_err(|_| "secrets.toml is not valid TOML; fix or remove it".to_owned())?;
        f(&mut doc);
        write_private(&self.path, doc.to_string().as_bytes())
            .map_err(|e| format!("cannot write secrets.toml ({})", e.kind()))
    }
}

fn key(name: SecretName) -> &'static str {
    match name {
        SecretName::TelegramToken => "telegram_token",
    }
}

fn slot(name: SecretName) -> usize {
    match name {
        SecretName::TelegramToken => 0,
    }
}

/// The secret in words, for errors.
pub fn what(name: SecretName) -> &'static str {
    match name {
        SecretName::TelegramToken => "the Telegram token",
    }
}

/// A stored text to its value. Errors never hold the value or the output
/// of a program.
fn resolve(raw: &str, timeout: Duration) -> Result<String, String> {
    let value = if let Some(var) = raw.strip_prefix("env:") {
        std::env::var(var).map_err(|_| {
            format!(
                "the environment variable {} is not set",
                clean_line(var, 64)
            )
        })?
    } else if let Some(command) = raw.strip_prefix('!') {
        run_program(command, timeout)?
    } else {
        raw.to_owned()
    };
    let value = value.trim();
    if value.is_empty() {
        return Err("the value is empty".to_owned());
    }
    if value.len() > MAX_SECRET || value.chars().any(char::is_control) {
        return Err("the value is too long or has control characters".to_owned());
    }
    Ok(value.to_owned())
}

/// Run `!program args…` as an argv and read its stdout. stderr goes
/// nowhere: tools print secrets there too.
fn run_program(command: &str, timeout: Duration) -> Result<String, String> {
    let argv = split_args(command)?;
    let Some((program, args)) = argv.split_first() else {
        return Err("the command after ! is empty".to_owned());
    };
    let name = Path::new(program)
        .file_name()
        .map_or_else(|| program.clone(), |n| n.to_string_lossy().into_owned());
    let name = clean_line(&name, 40);
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{name} could not start ({})", e.kind()))?;
    let Some(stdout) = child.stdout.take() else {
        return Err(format!("{name} has no output"));
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_OUTPUT).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{name} took longer than {} s",
                    timeout.as_secs_f32()
                ));
            }
            Err(e) => return Err(format!("cannot wait for {name} ({})", e.kind())),
        }
    };
    if !status.success() {
        return Err(match status.code() {
            Some(code) => format!("{name} exited with code {code}"),
            None => format!("{name} was stopped by a signal"),
        });
    }
    // A child of the program may hold stdout open: wait no longer than the limit.
    let left = deadline.saturating_duration_since(Instant::now());
    let out = rx
        .recv_timeout(left.max(Duration::from_millis(100)))
        .map_err(|_| format!("{name} left its output open"))?;
    String::from_utf8(out).map_err(|_| format!("{name} printed something that is not UTF-8"))
}

/// Split a command on whitespace. Single and double quotes group words;
/// there are no escapes and no expansions.
pub fn split_args(s: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    args.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            None => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("the command has a quote that is not closed".to_owned());
    }
    if in_word {
        args.push(word);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const VALUE: &str = "123456:test-VALUE-1234567890";
    const TOKEN: SecretName = SecretName::TelegramToken;

    #[test]
    fn the_file_is_private_and_old_keys_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let s = Secrets::new(dir.path());
        assert!(!s.is_set(TOKEN));
        assert_eq!(s.get(TOKEN).unwrap(), None);
        assert!(!s.drop_old().unwrap());
        let path = dir.path().join("secrets.toml");
        std::fs::write(&path, "openai_key = \"sk-old\"\n# kept\n").unwrap();
        s.set(TOKEN, VALUE).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(s.get(TOKEN).unwrap().as_deref(), Some(VALUE));
        assert!(s.drop_old().unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-old") && text.contains(VALUE), "{text}");
        s.clear(TOKEN).unwrap();
        assert_eq!(s.get(TOKEN).unwrap(), None, "clear drops the cache too");
        assert!(s.set(TOKEN, "a\nb").is_err());
    }

    #[test]
    fn internal_tables_are_written_whole_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let s = Secrets::new(dir.path());
        assert_eq!(s.table("chatgpt").unwrap(), None);
        s.set(TOKEN, VALUE).unwrap();
        s.set_table("chatgpt", &[("access", "a1"), ("refresh", "r1")])
            .unwrap();
        s.set_table("chatgpt", &[("access", "a2")]).unwrap();
        let t = s.table("chatgpt").unwrap().unwrap();
        assert_eq!(t.get("access").and_then(|v| v.as_str()), Some("a2"));
        assert!(t.get("refresh").is_none(), "the table is replaced whole");
        let path = dir.path().join("secrets.toml");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        s.remove_table("chatgpt").unwrap();
        assert_eq!(s.table("chatgpt").unwrap(), None);
        assert_eq!(
            s.get(TOKEN).unwrap().as_deref(),
            Some(VALUE),
            "other keys stay"
        );
        s.remove_table("chatgpt").unwrap();
    }

    #[test]
    fn env_and_program_references_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let s = Secrets::new(dir.path());
        let home = std::env::var("HOME").unwrap();
        s.set(TOKEN, "env:HOME").unwrap();
        assert_eq!(s.get(TOKEN).unwrap(), Some(home));

        s.set(TOKEN, "!/bin/echo '  123:from' \"the program \"")
            .unwrap();
        assert_eq!(
            s.get(TOKEN).unwrap().as_deref(),
            Some("123:from the program")
        );

        s.set(TOKEN, "env:CYBERSPACE_TEST_UNSET_9").unwrap();
        let e = s.get(TOKEN).unwrap_err();
        assert_eq!(
            e,
            "the Telegram token could not be read: the environment variable CYBERSPACE_TEST_UNSET_9 is not set"
        );
    }

    #[test]
    fn errors_never_hold_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let s = Secrets::new(dir.path());
        // The program prints the value on both streams, then fails.
        let cmd = format!("!/bin/sh -c 'echo {VALUE}; echo {VALUE} >&2; exit 3'");
        s.set(TOKEN, &cmd).unwrap();
        let e = s.get(TOKEN).unwrap_err();
        assert_eq!(
            e,
            "the Telegram token could not be read: sh exited with code 3"
        );

        // A broken file that holds the value is not quoted back.
        std::fs::write(
            dir.path().join("secrets.toml"),
            format!("telegram_token = \"{VALUE}\nbroken = ["),
        )
        .unwrap();
        for e in [
            s.get(TOKEN).unwrap_err(),
            s.set(TOKEN, "x").unwrap_err(),
            s.drop_old().unwrap_err(),
        ] {
            assert!(!e.contains(VALUE) && !e.contains("test-VALUE"), "{e}");
        }

        let e = resolve("!/bin/sleep 5", Duration::from_millis(200)).unwrap_err();
        assert_eq!(e, "sleep took longer than 0.2 s");
        let e = resolve("!/nonexistent/prog", PROGRAM_TIMEOUT).unwrap_err();
        assert!(e.starts_with("prog could not start"), "{e}");
    }

    #[test]
    fn commands_split_on_whitespace_with_quotes() {
        assert_eq!(
            split_args(" op read  'op://vault/open ai/key' \"a b\"c ").unwrap(),
            ["op", "read", "op://vault/open ai/key", "a bc"]
        );
        assert_eq!(split_args("x ''").unwrap(), ["x", ""]);
        assert!(split_args("x 'y").is_err());
    }
}
