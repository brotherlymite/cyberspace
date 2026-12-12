use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    /// A manifest, rules file or hook template is wrong. `file` names it.
    #[error("{file}: {message}")]
    Invalid { file: String, message: String },
    #[error("cannot read {}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A plain argv element needs a value that was not given.
    #[error("harness {harness}: {{{name}}} has no value")]
    Missing { harness: String, name: &'static str },
    #[error("harness {harness}: bad value for {{{name}}}: {reason}")]
    BadValue {
        harness: String,
        name: &'static str,
        reason: String,
    },
    /// The manifest has no flags or template for what was asked.
    #[error("harness {harness} has no {what}")]
    Unsupported { harness: String, what: &'static str },
    /// The harness printed something the manifest cannot read.
    #[error("harness {harness}: {reason}")]
    BadOutput { harness: String, reason: String },
}

impl HarnessError {
    pub(crate) fn invalid(file: &str, message: impl Into<String>) -> Self {
        HarnessError::Invalid {
            file: file.to_owned(),
            message: message.into(),
        }
    }
}
