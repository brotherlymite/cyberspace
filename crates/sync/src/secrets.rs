//! The secret guard (SPEC 9.5): before the first sync, look for secrets in
//! the files that will sync.
//!
//! A hit is a warning, not a block: the user picks "add to the ignores"
//! or "sync anyway". A [`Finding`] names the file, the line and the rule,
//! never the text that matched, so the secret itself is never shown,
//! logged or sent.
//!
//! Only the built-in rules run, even when `gitleaks` is installed, so the
//! result is the same on every machine.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use regex::bytes::RegexSet;
use serde::Serialize;

use crate::policy::Policy;
use crate::{join_rel, sorted_entries};

/// Bigger files are not scanned.
pub const MAX_SCAN_FILE: u64 = 1 << 20;
/// A NUL byte in this many first bytes marks a binary file.
const BINARY_PROBE: usize = 8 * 1024;

/// The built-in rules: a name and a pattern. Names are stable: the UI and
/// the store use them.
const RULES: &[(&str, &str)] = &[
    (
        "private-key",
        r"-----BEGIN ([A-Z0-9]+ )*PRIVATE KEY( BLOCK)?-----",
    ),
    ("aws-access-key", r"AKIA[0-9A-Z]{16}"),
    ("github-token", r"ghp_[A-Za-z0-9]{36}"),
    ("github-pat", r"github_pat_[A-Za-z0-9_]{22,}"),
    // The fixed prefixes need a key body after them, so a line of docs
    // that only names the prefix is not a hit.
    ("anthropic-key", r"sk-ant-[A-Za-z0-9_-]{20,}"),
    (
        "openai-key",
        r"sk-proj-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9]{32,}",
    ),
    ("slack-token", r"xox[abprs]-[A-Za-z0-9-]{10,}"),
    ("stripe-live-key", r"(sk|rk)_live_[A-Za-z0-9]{16,}"),
    ("google-api-key", r"AIza[0-9A-Za-z_-]{35}"),
];

/// One hit of the secret guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// The file, relative to the sync root, with `/` between parts. This
    /// is the real file name: pass it through `deck_proto::text::clean_line`
    /// before it is shown.
    pub path: String,
    /// The line number, from 1.
    pub line: usize,
    /// The name of the rule that matched, like `aws-access-key`.
    pub rule: String,
}

/// The rules as one set. They are fixed and tested, so this cannot fail.
#[expect(
    clippy::expect_used,
    reason = "the rules are constants, and every_rule_matches_its_shape compiles them"
)]
static RULE_SET: LazyLock<RegexSet> =
    LazyLock::new(|| RegexSet::new(RULES.iter().map(|(_, re)| *re)).expect("secret rules compile"));

/// Scan the files under `root` that `policy` lets sync. Skips files over
/// [`MAX_SCAN_FILE`], binary files, symbolic links, and files that cannot
/// be read. Findings come sorted by path, then line.
pub fn scan_secrets(root: &Path, policy: &Policy) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((abs, rel)) = stack.pop() {
        let Ok(entries) = sorted_entries(&abs) else {
            continue;
        };
        let mut dirs = Vec::new();
        for entry in entries {
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let rel = join_rel(&rel, name);
            if policy.ignored_entry(&rel, kind.is_dir()) {
                continue;
            }
            if kind.is_dir() {
                dirs.push((entry.path(), rel));
            } else if kind.is_file() {
                scan_file(&entry.path(), &rel, &mut findings);
            }
        }
        stack.extend(dirs.into_iter().rev());
    }
    findings.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
    findings
}

fn scan_file(path: &Path, rel: &str, out: &mut Vec<Finding>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_file() || meta.len() > MAX_SCAN_FILE {
        return;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    let read = fs::File::open(path).and_then(|f| f.take(MAX_SCAN_FILE + 1).read_to_end(&mut buf));
    if read.is_err() || buf.len() as u64 > MAX_SCAN_FILE {
        return;
    }
    scan_bytes(&buf, rel, out);
}

/// Scan the text of one file.
fn scan_bytes(buf: &[u8], rel: &str, out: &mut Vec<Finding>) {
    if buf[..buf.len().min(BINARY_PROBE)].contains(&0) {
        return;
    }
    let set = &*RULE_SET;
    if !set.is_match(buf) {
        return;
    }
    for (index, line) in buf.split(|b| *b == b'\n').enumerate() {
        for rule in set.matches(line).iter() {
            out.push(Finding {
                path: rel.to_owned(),
                line: index + 1,
                rule: RULES[rule].0.to_owned(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PolicyOptions, build_policy};

    // Fake keys, made up for these tests. They are built from parts so the
    // source file itself does not look like it holds a key.
    fn aws() -> String {
        format!("AKIA{}", "Z7QX2V4MBN6P8RTW")
    }

    fn pem() -> String {
        format!("-----BEGIN {} PRIVATE KEY-----", "OPENSSH")
    }

    fn tree(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
        }
        dir
    }

    fn scan(dir: &tempfile::TempDir) -> Vec<Finding> {
        let policy = build_policy(dir.path(), &PolicyOptions::default()).unwrap();
        scan_secrets(dir.path(), &policy)
    }

    fn finding(path: &str, line: usize, rule: &str) -> Finding {
        Finding {
            path: path.to_owned(),
            line,
            rule: rule.to_owned(),
        }
    }

    #[test]
    fn finds_keys_with_their_lines() {
        let config = format!("region = \"eu-west-1\"\n\naccess_key = \"{}\"\n", aws());
        let notes = format!(
            "Deploy notes\n{}\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n",
            pem()
        );
        let dir = tree(&[
            ("src/config.toml", config.as_bytes()),
            ("docs/notes.md", notes.as_bytes()),
            ("src/clean.rs", b"fn main() {}\n"),
            ("zz.txt", config.as_bytes()),
        ]);
        let found = scan(&dir);
        assert_eq!(
            found,
            vec![
                finding("docs/notes.md", 2, "private-key"),
                finding("src/config.toml", 3, "aws-access-key"),
                finding("zz.txt", 3, "aws-access-key"),
            ]
        );
    }

    #[test]
    fn findings_hold_no_secret_text() {
        let dir = tree(&[("app.js", format!("const k = '{}';\n", aws()).as_bytes())]);
        let found = scan(&dir);
        assert_eq!(found.len(), 1);
        let json = serde_json::to_string(&found).unwrap();
        assert!(!json.contains(&aws()));
        assert!(!json.contains("Z7QX2V4MBN6P8RTW"));
        assert!(!format!("{:?}", found[0]).contains("Z7QX"));
    }

    #[test]
    fn skips_ignored_files() {
        let key = format!("{}\n", pem());
        let creds = format!("{}\n", aws());
        let dir = tree(&[
            ("deploy/id_ed25519", key.as_bytes()),
            ("server.pem", key.as_bytes()),
            (".env", creds.as_bytes()),
            ("node_modules/pkg/index.js", creds.as_bytes()),
            ("logs/debug.txt", creds.as_bytes()),
            (".gitignore", b"logs/\n"),
            ("visible.txt", creds.as_bytes()),
        ]);
        assert_eq!(
            scan(&dir),
            vec![finding("visible.txt", 1, "aws-access-key")]
        );
    }

    #[test]
    fn skips_binary_and_large_files() {
        let mut binary = b"\x7fELF\0\0\0".to_vec();
        binary.extend_from_slice(aws().as_bytes());
        let mut large = vec![b'a'; MAX_SCAN_FILE as usize];
        large.extend_from_slice(aws().as_bytes());
        let dir = tree(&[("tool.bin", &binary), ("dump.txt", &large)]);
        assert_eq!(scan(&dir), vec![]);
    }

    #[test]
    fn a_nul_after_the_probe_is_still_text() {
        let mut body = vec![b'x'; BINARY_PROBE];
        body.extend_from_slice(format!("\n{}\n\0", aws()).as_bytes());
        let dir = tree(&[("data.txt", &body)]);
        assert_eq!(scan(&dir), vec![finding("data.txt", 2, "aws-access-key")]);
    }

    #[test]
    fn every_rule_matches_its_shape() {
        let cases = [
            ("private-key", "-----BEGIN PRIVATE KEY-----".to_owned()),
            ("private-key", "-----BEGIN RSA PRIVATE KEY-----".to_owned()),
            (
                "private-key",
                "-----BEGIN PGP PRIVATE KEY BLOCK-----".to_owned(),
            ),
            ("aws-access-key", aws()),
            ("github-token", format!("ghp_{}", "a1B2".repeat(9))),
            ("github-pat", format!("github_pat_{}", "11AB_cd".repeat(4))),
            (
                "anthropic-key",
                format!("sk-ant-api03-{}", "x9_Y".repeat(6)),
            ),
            ("openai-key", format!("sk-proj-{}", "Ab-1".repeat(6))),
            ("openai-key", format!("sk-{}", "Ab12".repeat(8))),
            ("slack-token", "xoxb-1234567890-abcdef".to_owned()),
            ("stripe-live-key", format!("sk_live_{}", "4eC3".repeat(4))),
            ("stripe-live-key", format!("rk_live_{}", "4eC3".repeat(4))),
            (
                "google-api-key",
                format!("AIza{}", "Sy0_-b1C2".repeat(4).get(..35).unwrap()),
            ),
        ];
        for (rule, text) in cases {
            let mut out = Vec::new();
            scan_bytes(format!("x = {text}\n").as_bytes(), "f", &mut out);
            assert!(
                out.iter().any(|f| f.rule == rule),
                "{rule} must match {text}: {out:?}"
            );
        }
    }

    #[test]
    fn near_misses_are_not_hits() {
        for text in [
            "-----BEGIN PUBLIC KEY-----",
            "-----BEGIN CERTIFICATE-----",
            "AKIA1234",
            "akia1234567890123456",
            "ghp_short",
            "Keys start with sk-ant- and sk-proj-.",
            "sk-short",
            "xoxb-123",
            "sk_test_4eC39HqLyjWDarjtT1zdp7dc",
            "AIzaShort",
        ] {
            let mut out = Vec::new();
            scan_bytes(text.as_bytes(), "f", &mut out);
            assert_eq!(out, vec![], "{text:?} must not match");
        }
    }

    #[test]
    fn symlinks_are_not_followed() {
        let outside = tree(&[("key.txt", format!("{}\n", aws()).as_bytes())]);
        let dir = tree(&[("a.txt", b"hello\n")]);
        std::os::unix::fs::symlink(outside.path().join("key.txt"), dir.path().join("link.txt"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("linked-dir")).unwrap();
        assert_eq!(scan(&dir), vec![]);
    }
}
