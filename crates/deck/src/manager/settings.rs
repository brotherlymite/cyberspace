//! The `[manager]` table of `config.toml` (SPEC 16): the model and the
//! live voice, budgets and quiet hours. Saving keeps the rest of the file,
//! comments too.
//!
//! Tables from when the manager used an OpenAI API key named an API base
//! and API models (`base_url`, `voice_model`, `transcribe_model`): those
//! keys are dropped quietly, with the `model` and `voice` written next to
//! them; budgets and quiet hours stay.

use std::path::Path;

use deck_proto::ManagerSettings;
use serde::Deserialize;

use crate::paths::write_private;

/// Keys of the old table that are dropped.
const OLD_KEYS: &[&str] = &["base_url", "voice_model", "transcribe_model"];

/// `[manager]` as written; every key is optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    model: Option<String>,
    voice: Option<String>,
    daily_tokens: Option<u64>,
    daily_voice_minutes: Option<u32>,
    quiet_from: Option<String>,
    quiet_to: Option<String>,
    time_zone: Option<String>,
    #[serde(default, rename = "base_url")]
    _base_url: Option<toml::Value>,
    #[serde(default, rename = "voice_model")]
    _voice_model: Option<toml::Value>,
    #[serde(default, rename = "transcribe_model")]
    _transcribe_model: Option<toml::Value>,
}

impl Table {
    fn old(&self) -> bool {
        self._base_url.is_some() || self._voice_model.is_some() || self._transcribe_model.is_some()
    }
}

#[derive(Debug, Default, Deserialize)]
struct Config {
    #[serde(default)]
    manager: Table,
}

pub fn defaults() -> ManagerSettings {
    ManagerSettings {
        model: None,
        voice: None,
        daily_tokens: 200_000,
        daily_voice_minutes: 20,
        quiet_from: None,
        quiet_to: None,
        time_zone: None,
    }
}

/// The settings in `config.toml`, defaults for what it leaves out. True
/// when the table is an old one that [`save`] should write again.
pub fn load(path: &Path) -> Result<(ManagerSettings, bool), String> {
    let text = read(path)?;
    let config: Config =
        toml::from_str(&text).map_err(|e| format!("bad [manager] in {}: {e}", path.display()))?;
    let t = config.manager;
    let api_table = t.old();
    let d = defaults();
    // A voice the live call does not have (an older deck took others) is
    // dropped, and the table written again.
    let known = |v: &String| crate::voice::VOICES.contains(&v.as_str());
    let old = api_table || t.voice.as_ref().is_some_and(|v| !known(v));
    let s = ManagerSettings {
        model: if api_table { None } else { t.model },
        voice: if api_table {
            None
        } else {
            t.voice.filter(known)
        },
        daily_tokens: t.daily_tokens.unwrap_or(d.daily_tokens),
        daily_voice_minutes: t.daily_voice_minutes.unwrap_or(d.daily_voice_minutes),
        quiet_from: t.quiet_from,
        quiet_to: t.quiet_to,
        time_zone: t.time_zone,
    };
    check(&s).map_err(|e| format!("bad [manager] in {}: {e}", path.display()))?;
    Ok((s, old))
}

/// The checks of the protocol, plus a voice the live call has and a time
/// zone this host knows.
pub fn check(s: &ManagerSettings) -> Result<(), String> {
    s.validate().map_err(|e| e.to_string())?;
    if let Some(v) = &s.voice {
        if !crate::voice::VOICES.contains(&v.as_str()) {
            return Err(format!(
                "unknown voice {v:?}; the voices are {}",
                crate::voice::VOICES.join(", ")
            ));
        }
    }
    if let Some(tz) = &s.time_zone {
        jiff::tz::TimeZone::get(tz).map_err(|_| format!("unknown time zone {tz:?}"))?;
    }
    Ok(())
}

/// Write `[manager]`, keeping every other table and comment.
pub fn save(path: &Path, s: &ManagerSettings) -> Result<(), String> {
    check(s)?;
    let mut doc: toml_edit::DocumentMut = read(path)?
        .parse()
        .map_err(|e| format!("bad {}: {e}", path.display()))?;
    let entry = doc.entry("manager").or_insert(toml_edit::table());
    let Some(table) = entry.as_table_like_mut() else {
        return Err(format!(
            "bad {}: `manager` must be a table ([manager])",
            path.display()
        ));
    };
    for k in OLD_KEYS {
        table.remove(k);
    }
    table.insert(
        "daily_tokens",
        toml_edit::value(i64::try_from(s.daily_tokens).unwrap_or(i64::MAX)),
    );
    table.insert(
        "daily_voice_minutes",
        toml_edit::value(i64::from(s.daily_voice_minutes)),
    );
    for (k, v) in [
        ("model", &s.model),
        ("voice", &s.voice),
        ("quiet_from", &s.quiet_from),
        ("quiet_to", &s.quiet_to),
        ("time_zone", &s.time_zone),
    ] {
        match v {
            Some(v) => {
                table.insert(k, toml_edit::value(v.as_str()));
            }
            None => {
                table.remove(k);
            }
        }
    }
    let text = doc.to_string();
    // The whole file must still read: deckd's other settings come from it
    // too, and a key of [manager] this deck does not know would make the
    // next start fall back to the defaults.
    crate::log::check_config(&text, path)?;
    toml::from_str::<Config>(&text)
        .map_err(|e| format!("bad [manager] in {}: {e}", path.display()))?;
    write_private(path, text.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn read(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_keep_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(load(&path).unwrap(), (defaults(), false));
        std::fs::write(
            &path,
            "# my deck\n[queue]\nconcurrency = 2 # two at once\n\n[telegram]\napi_base = \"http://127.0.0.1:9\"\n",
        )
        .unwrap();
        let mut s = defaults();
        s.model = Some("gpt-5.5".into());
        s.voice = Some("sol".into());
        s.daily_tokens = 0;
        s.quiet_from = Some("22:00".into());
        s.quiet_to = Some("07:30".into());
        s.time_zone = Some("Europe/Berlin".into());
        save(&path, &s).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# my deck") && text.contains("# two at once"),
            "{text}"
        );
        assert!(text.contains("api_base = \"http://127.0.0.1:9\""), "{text}");
        assert_eq!(load(&path).unwrap(), (s.clone(), false));
        assert_eq!(crate::log::load_settings(&path).unwrap().concurrency, 2);

        s.model = None;
        s.quiet_from = None;
        s.quiet_to = None;
        save(&path, &s).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("model") && !text.contains("quiet_from"),
            "{text}"
        );

        for bad in [
            ManagerSettings {
                model: Some("--yolo".into()),
                ..s.clone()
            },
            ManagerSettings {
                time_zone: Some("Mars/Base".into()),
                ..s.clone()
            },
            ManagerSettings {
                voice: Some("alloy".into()),
                ..s.clone()
            },
            ManagerSettings {
                quiet_from: Some("22:00".into()),
                ..s.clone()
            },
        ] {
            assert!(save(&path, &bad).is_err(), "{bad:?}");
        }
        assert_eq!(load(&path).unwrap(), (s, false));
    }

    #[test]
    fn a_voice_the_live_call_lacks_is_dropped_and_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[manager]\nvoice = \"cedar\"\ndaily_tokens = 7\n").unwrap();
        let (s, old) = load(&path).unwrap();
        assert!(old);
        assert_eq!((s.voice, s.daily_tokens), (None, 7));
    }

    #[test]
    fn an_old_openai_table_keeps_only_budgets_and_quiet_hours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[manager]\nbase_url = \"https://api.openai.com/v1\"\nmodel = \"gpt-5.2\"\nvoice_model = \"gpt-realtime\"\nvoice = \"marin\"\ntranscribe_model = \"gpt-4o-mini-transcribe\"\ndaily_tokens = 5000\ndaily_voice_minutes = 3\nquiet_from = \"22:00\"\nquiet_to = \"07:00\"\n",
        )
        .unwrap();
        let (s, old) = load(&path).unwrap();
        assert!(old);
        assert_eq!(
            s,
            ManagerSettings {
                daily_tokens: 5000,
                daily_voice_minutes: 3,
                quiet_from: Some("22:00".into()),
                quiet_to: Some("07:00".into()),
                ..defaults()
            }
        );
        save(&path, &s).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for gone in ["base_url", "gpt-", "marin", "transcribe"] {
            assert!(!text.contains(gone), "{text}");
        }
        assert_eq!(load(&path).unwrap(), (s, false));
    }
}
