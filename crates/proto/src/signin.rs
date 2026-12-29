//! The sign-in link a program in a pane opens (SPEC 11.6). On the VPS the
//! browser is on your laptop, so the window opens the link there. The page
//! then sends the browser to `localhost`, where nothing answers, and you
//! paste that address into the program. The link comes from a pane, so it
//! is untrusted.

use serde::{Deserialize, Serialize};

/// The sign-in pages the deck opens, without their query. Any other page is
/// refused, so a pane can never send your browser elsewhere.
const PAGES: [&str; 2] = [
    "https://claude.ai/oauth/authorize",
    "https://auth.openai.com/oauth/authorize",
];
/// Sign-in links carry long query strings.
const MAX_LINK: usize = 8192;

/// The text never holds the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a sign-in link the deck opens")]
pub struct SignInError;

/// A link to one of [`PAGES`] whose one `redirect_uri` is `http` on
/// `localhost` or `127.0.0.1` with a port. Checked when it is made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SignInLink(String);

impl SignInLink {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SignInLink {
    type Error = SignInError;

    fn try_from(url: String) -> Result<Self, SignInError> {
        if is_sign_in(&url) {
            Ok(Self(url))
        } else {
            Err(SignInError)
        }
    }
}

impl From<SignInLink> for String {
    fn from(link: SignInLink) -> Self {
        link.0
    }
}

fn is_sign_in(url: &str) -> bool {
    url.len() <= MAX_LINK
        && url.bytes().all(|b| b.is_ascii_graphic())
        && !url.contains('#')
        && PAGES
            .iter()
            .find_map(|page| url.strip_prefix(page)?.strip_prefix('?'))
            .and_then(return_address)
            .is_some_and(|back| is_local(&back))
}

/// The one `redirect_uri` of a page's query.
fn return_address(query: &str) -> Option<String> {
    // Names are decoded too: `redirect%5Furi` is the same name to the page.
    // Two of them could mean one to the deck and the other to the page.
    let mut found = query.split('&').filter_map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (decode(name)? == b"redirect_uri").then_some(value)
    });
    let back = String::from_utf8(decode(found.next()?)?).ok()?;
    found.next().is_none().then_some(back)
}

/// True for `http` on `localhost` or `127.0.0.1` with a port, so the page
/// never sends the sign-in's code to another machine.
fn is_local(back: &str) -> bool {
    back.strip_prefix("http://localhost:")
        .or_else(|| back.strip_prefix("http://127.0.0.1:"))
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(port, _)| {
            port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
        })
}

/// Undo percent-encoding and `+`; `None` for a broken `%` pair.
fn decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let high = char::from(bytes.next()?).to_digit(16)?;
                let low = char::from(bytes.next()?).to_digit(16)?;
                u8::try_from(high * 16 + low).ok()?
            }
            b'+' => b' ',
            b => b,
        });
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(url: &str) -> bool {
        SignInLink::try_from(url.to_owned()).is_ok_and(|l| l.as_str() == url)
    }

    #[test]
    fn the_sign_in_pages_are_taken_as_they_are() {
        // As omp 19.8 opens it, with a made-up challenge and state.
        assert!(taken(
            "https://claude.ai/oauth/authorize?client_id=9d1c&response_type=code\
             &redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback\
             &scope=org%3Acreate_api_key+user%3Aprofile&code_challenge=U69G\
             &code_challenge_method=S256&state=13be&code=true"
        ));
        assert!(taken(
            "https://auth.openai.com/oauth/authorize?redirect_uri=http://127.0.0.1:1455/auth/callback"
        ));
    }

    #[test]
    fn other_pages_and_other_ways_back_are_refused() {
        let claude = "https://claude.ai/oauth/authorize?redirect_uri=";
        for bad in [
            "",
            "https://claude.ai/oauth/authorize",
            "https://claude.ai/oauth/authorize?state=1",
            "http://claude.ai/oauth/authorize?redirect_uri=http://localhost:54545/x",
            "https://claude.ai.evil.example/oauth/authorize?redirect_uri=http://localhost:54545/x",
            "https://me@claude.ai/oauth/authorize?redirect_uri=http://localhost:54545/x",
            "https://claude.ai/new?redirect_uri=http://localhost:54545/x",
            "https://evil.example/?redirect_uri=http://localhost:54545/x",
            "-a?redirect_uri=http://localhost:54545/x",
            "https://claude.ai/oauth/authorize?redirect_uri=http://localhost:54545/x\n",
            "https://claude.ai/oauth/authorize?redirect_uri=http://localhost:54545/x#y",
        ] {
            assert!(!taken(bad), "{bad:?}");
        }
        for back in [
            "https://localhost:54545/x",
            "http://localhost/x",
            "http://localhost:54545",
            "http://localhost:/x",
            "http://localhost:99999/x",
            "http://localhost:+54545/x",
            "http://localhost:54545@evil.example/x",
            "http://evil.example:54545/x",
            "http://localhost.evil.example:54545/x",
            "http%3A%2F%2Flocalhost%3A54545%2",
            "http://localhost:54545/x&redirect_uri=http://evil.example/",
            "http://localhost:54545/x&redirect%5Furi=http://evil.example/",
        ] {
            assert!(!taken(&format!("{claude}{back}")), "{back:?}");
        }
        let long = format!("{claude}http://localhost:54545/{}", "a".repeat(MAX_LINK));
        assert!(!taken(&long));
    }

    #[test]
    fn a_refused_link_is_not_named_in_the_error() {
        let err = serde_json::from_str::<SignInLink>("\"https://evil.example/?state=abc\"")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("evil") && !err.contains("abc"), "{err}");
    }
}
