//! deckd's log file and its config file.

use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;

use serde::Deserialize;

use crate::paths::{now, write_private};

/// The log keeps one old file when it grows past this size.
const MAX_LOG: u64 = 4 << 20;

/// `logs/serve.log`. Lines never hold secrets, pasted text or env values.
pub struct Log {
    file: Mutex<Option<File>>,
}

impl Log {
    pub fn open(path: &Path) -> Self {
        if fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG) {
            let _ = fs::rename(path, path.with_extension("log.1"));
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .ok();
        Self {
            file: Mutex::new(file),
        }
    }

    pub fn line(&self, msg: impl Display) {
        let text = format!("{} {msg}\n", utc(now()));
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = guard.as_mut() {
            let _ = f.write_all(text.as_bytes());
        }
    }
}

/// Unix seconds as `2026-12-09T17:02:03Z`.
pub fn utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's method).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// Where this deck runs: it picks the default permission level (SPEC 20).
/// A deckd in remote mode runs on the VPS; in local mode on the laptop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Laptop,
    Vps,
}

impl Host {
    pub fn as_str(self) -> &'static str {
        match self {
            Host::Laptop => "laptop",
            Host::Vps => "vps",
        }
    }
}

/// The most queued runs at once that `[queue] concurrency` may ask for.
const MAX_CONCURRENCY: usize = 16;

#[derive(Debug, Default, Deserialize)]
struct Config {
    #[serde(default)]
    host: HostConfig,
    #[serde(default)]
    queue: QueueConfig,
}

/// `[host]`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostConfig {
    /// deckd runs on another machine than the window (SPEC 7.2).
    #[serde(default)]
    remote: bool,
}

#[derive(Debug, Default, Deserialize)]
struct QueueConfig {
    #[serde(default)]
    concurrency: Option<usize>,
}

/// What `config.toml` sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// `[host] remote = true`: this is the VPS of a remote deck. It copies
    /// project seeds into workdirs and owns them.
    pub remote: bool,
    /// Queued tasks that run at once (SPEC 15.1).
    pub concurrency: usize,
}

impl Settings {
    pub fn host(&self) -> Host {
        if self.remote { Host::Vps } else { Host::Laptop }
    }
}

/// Read `config.toml`. No file means local mode with a queue of one at a time.
pub fn load_settings(path: &Path) -> Result<Settings, String> {
    parse_settings(&read_config(path)?, path)
}

/// Check that the new text of `config.toml` still reads, before it is written.
pub fn check_config(text: &str, path: &Path) -> Result<(), String> {
    parse_settings(text, path).map(|_| ())
}

/// The text of `config.toml`; empty when there is none.
fn read_config(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn parse_settings(text: &str, path: &Path) -> Result<Settings, String> {
    let config: Config =
        toml::from_str(text).map_err(|e| format!("bad {}: {e}", path.display()))?;
    let concurrency = config.queue.concurrency.unwrap_or(1);
    if !(1..=MAX_CONCURRENCY).contains(&concurrency) {
        return Err(format!(
            "bad {}: queue.concurrency must be 1 to {MAX_CONCURRENCY}",
            path.display()
        ));
    }
    Ok(Settings {
        remote: config.host.remote,
        concurrency,
    })
}

/// Set `[host] remote` in `config.toml` (`deck host-mode`), keeping the
/// rest of the file, comments too. The file is written in one step with
/// mode 0600, and only when the result still reads as a valid config.
/// deckd reads it when it starts.
pub fn set_remote(path: &Path, remote: bool) -> Result<(), String> {
    let text = read_config(path)?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("bad {}: {e}", path.display()))?;
    let host = doc.entry("host").or_insert(toml_edit::table());
    let Some(table) = host.as_table_like_mut() else {
        return Err(format!(
            "bad {}: `host` must be a table ([host] remote = true or false)",
            path.display()
        ));
    };
    table.insert("remote", toml_edit::value(remote));
    let new = doc.to_string();
    parse_settings(&new, path)?;
    write_private(path, new.as_bytes()).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc(1_796_816_503), "2026-12-09T11:41:43Z");
    }

    #[test]
    fn settings_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let local = load_settings(&path).unwrap();
        assert_eq!(
            (local.remote, local.host(), local.concurrency),
            (false, Host::Laptop, 1)
        );
        fs::write(
            &path,
            "other = 1\n[host]\nremote = true\n[queue]\nconcurrency = 3\n",
        )
        .unwrap();
        let remote = load_settings(&path).unwrap();
        assert_eq!(
            (remote.remote, remote.host(), remote.concurrency),
            (true, Host::Vps, 3)
        );
        for bad in [
            "host = \"vps\"\n",
            "[host]\nremote = \"yes\"\n",
            "[host]\nremot = true\n",
            "[queue]\nconcurrency = 0\n",
        ] {
            fs::write(&path, bad).unwrap();
            assert!(load_settings(&path).is_err(), "{bad}");
        }
    }

    #[test]
    fn host_mode_is_set_and_the_rest_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        set_remote(&path, true).unwrap();
        assert!(load_settings(&path).unwrap().remote);
        let mode =
            std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);

        fs::write(
            &path,
            "# my deck\n[queue]\nconcurrency = 2 # two at once\n\n[host]\nremote = true\n",
        )
        .unwrap();
        set_remote(&path, false).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# my deck") && text.contains("# two at once"),
            "{text}"
        );
        let s = load_settings(&path).unwrap();
        assert_eq!((s.remote, s.concurrency), (false, 2));

        // An old `host = "vps"` is not dropped without a word.
        fs::write(&path, "host = \"vps\"\n").unwrap();
        assert!(set_remote(&path, true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "host = \"vps\"\n");
        fs::write(&path, "[queue]\nconcurrency = 99\n").unwrap();
        assert!(
            set_remote(&path, true).is_err(),
            "a bad config stays as it was"
        );
    }
}
