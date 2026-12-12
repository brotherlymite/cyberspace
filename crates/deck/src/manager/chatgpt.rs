//! The manager's own ChatGPT sign-in (SPEC 16.6): the ChatGPT (Codex)
//! OAuth flows, run by deckd itself. The tokens live only in the deck's
//! secret store (`[chatgpt]` in `<home>/secrets.toml`, mode 0600); they
//! never go into argv, a log line, an event, an error or the webview.
//!
//! Two ways in, both finished in your laptop's browser:
//! - a device code (works when deckd runs on a server): deckd shows a link
//!   and a code, you enter the code there, and deckd polls until you did;
//! - a browser link (PKCE): the browser ends on a `localhost` address that
//!   does not load on the laptop; you paste that address back.
//!
//! The access token is renewed with the refresh token shortly before it
//! expires, one renewal at a time. Signing out removes the deck's tokens
//! and nothing else.

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use deck_proto::text::clean_line;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::http::{self, HttpError};
use crate::paths::now;
use crate::secrets::Secrets;

/// The OAuth client of the ChatGPT (Codex) sign-in.
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const SCOPE: &str = "openid profile email offline_access";
/// The address the browser sign-in ends on. Only the laptop's browser
/// goes there; you paste it back.
pub const REDIRECT: &str = "http://localhost:1455/auth/callback";
/// Where the device-code sign-in's code is exchanged.
const DEVICE_REDIRECT: &str = "https://auth.openai.com/deviceauth/callback";
/// Names this program in the sign-in and in model calls.
pub const ORIGINATOR: &str = "cyberspace";
/// The client version the backend gates models on.
pub const CLIENT_VERSION: &str = "0.172.0";
/// The table of `secrets.toml` that holds the sign-in.
const TABLE: &str = "chatgpt";
/// Renew the access token when it has less than this left.
const RENEW_BEFORE: i64 = 5 * 60;
const TOKEN_TIMEOUT: Duration = Duration::from_secs(15);
/// Claims in the tokens.
const AUTH_CLAIM: &str = "https://api.openai.com/auth";
const PROFILE_CLAIM: &str = "https://api.openai.com/profile";

/// Where the sign-in, the model and the voice live. Tests point all three
/// at one fake server on 127.0.0.1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// The OAuth server, `https://auth.openai.com`.
    pub auth: String,
    /// The ChatGPT backend, `https://chatgpt.com/backend-api`.
    pub backend: String,
    /// The voice call's control socket host, `wss://api.openai.com`.
    pub live: String,
}

/// Tests set this to `http://127.0.0.1:<port>` to reach their fake
/// servers; any other value is ignored.
const TEST_BASE: &str = "DECK_CHATGPT_TEST_BASE";

impl Endpoints {
    pub fn real() -> Self {
        Self {
            auth: "https://auth.openai.com".to_owned(),
            backend: "https://chatgpt.com/backend-api".to_owned(),
            live: "wss://api.openai.com".to_owned(),
        }
    }

    /// The real endpoints, or a test's fake server on this machine.
    pub fn from_env() -> Self {
        match std::env::var(TEST_BASE) {
            Ok(base) => Self::local(&base).unwrap_or_else(Self::real),
            Err(_) => Self::real(),
        }
    }

    /// One fake server on 127.0.0.1 for everything; None for any other base.
    pub fn local(base: &str) -> Option<Self> {
        let rest = base.strip_prefix("http://127.0.0.1:")?;
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Self {
            auth: base.to_owned(),
            backend: format!("{base}/backend-api"),
            live: format!("ws://127.0.0.1:{rest}"),
        })
    }

    fn token_url(&self) -> String {
        format!("{}/oauth/token", self.auth)
    }

    /// The page where you enter a device code.
    pub fn device_page(&self) -> String {
        format!("{}/codex/device", self.auth)
    }
}

/// The signed-in account and its tokens. Never printed: no `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct Creds {
    pub access: String,
    pub refresh: String,
    /// When the access token expires, Unix seconds.
    pub expires: i64,
    pub account_id: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,
}

impl Creds {
    /// The account in words: the email, else the plan.
    pub fn who(&self) -> String {
        match (&self.email, &self.plan) {
            (Some(e), _) => clean_line(e, 120),
            (None, Some(p)) => format!("ChatGPT {}", clean_line(p, 40)),
            (None, None) => "ChatGPT".to_owned(),
        }
    }

    /// Headers every backend call carries.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut h = vec![("authorization", format!("Bearer {}", self.access))];
        if let Some(id) = &self.account_id {
            h.push(("chatgpt-account-id", id.clone()));
        }
        if let Some(r) = residency(&self.access) {
            h.push(("x-openai-internal-codex-residency", r));
        }
        h
    }

    fn to_table(&self) -> Vec<(&'static str, String)> {
        let mut t = vec![
            ("access", self.access.clone()),
            ("refresh", self.refresh.clone()),
            ("expires", self.expires.to_string()),
        ];
        for (k, v) in [
            ("account_id", &self.account_id),
            ("email", &self.email),
            ("plan", &self.plan),
        ] {
            if let Some(v) = v {
                t.push((k, v.clone()));
            }
        }
        t
    }

    fn from_table(t: &toml::Table) -> Option<Self> {
        let text = |k: &str| t.get(k).and_then(toml::Value::as_str).map(str::to_owned);
        Some(Self {
            access: text("access").filter(|s| !s.is_empty())?,
            refresh: text("refresh").filter(|s| !s.is_empty())?,
            expires: text("expires")?.parse().ok()?,
            account_id: text("account_id"),
            email: text("email"),
            plan: text("plan"),
        })
    }
}

/// Why no token can be had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// No sign-in is stored.
    SignedOut,
    /// The sign-in no longer works (refused or revoked): sign in again.
    Expired(String),
    /// Something else failed (network, a broken store); the sign-in stays.
    Failed(String),
}

impl AuthError {
    /// The error in words for the dock.
    pub fn note(&self) -> String {
        match self {
            AuthError::SignedOut => NOT_SIGNED_IN.to_owned(),
            AuthError::Expired(why) => format!(
                "The ChatGPT sign-in stopped working ({why}). Sign in again: Settings → Manager."
            ),
            AuthError::Failed(why) => why.clone(),
        }
    }
}

/// The note when nobody signed the manager in.
pub const NOT_SIGNED_IN: &str =
    "The manager is not signed in: Settings → Manager → Sign in with ChatGPT.";

/// The deck's ChatGPT sign-in: the stored tokens, kept in memory too, and
/// one renewal at a time.
pub struct ChatGpt {
    pub endpoints: Endpoints,
    /// None until read from the store once.
    cached: Mutex<Option<Option<Creds>>>,
    renewing: Mutex<()>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ChatGpt {
    pub fn new(endpoints: Endpoints) -> Self {
        Self {
            endpoints,
            cached: Mutex::new(None),
            renewing: Mutex::new(()),
        }
    }

    /// The stored sign-in, if any.
    pub fn stored(&self, secrets: &Secrets) -> Result<Option<Creds>, AuthError> {
        if let Some(c) = lock(&self.cached).clone() {
            return Ok(c);
        }
        let creds = secrets
            .table(TABLE)
            .map_err(|e| AuthError::Failed(format!("the ChatGPT sign-in could not be read: {e}")))?
            .and_then(|t| Creds::from_table(&t));
        *lock(&self.cached) = Some(creds.clone());
        Ok(creds)
    }

    /// Store a new sign-in, replacing any other.
    pub fn save(&self, secrets: &Secrets, creds: &Creds) -> Result<(), String> {
        let table = creds.to_table();
        let pairs: Vec<(&str, &str)> = table.iter().map(|(k, v)| (*k, v.as_str())).collect();
        secrets
            .set_table(TABLE, &pairs)
            .map_err(|e| format!("the ChatGPT sign-in could not be stored: {e}"))?;
        *lock(&self.cached) = Some(Some(creds.clone()));
        Ok(())
    }

    /// Sign out: forget the deck's own tokens. Nothing else is touched.
    pub fn sign_out(&self, secrets: &Secrets) -> Result<(), String> {
        let _renewal = lock(&self.renewing);
        secrets
            .remove_table(TABLE)
            .map_err(|e| format!("the ChatGPT sign-in could not be removed: {e}"))?;
        *lock(&self.cached) = Some(None);
        Ok(())
    }

    /// A sign-in whose access token is good for a few more minutes,
    /// renewed first when it is about to expire.
    pub fn access(&self, secrets: &Secrets) -> Result<Creds, AuthError> {
        let creds = self.stored(secrets)?.ok_or(AuthError::SignedOut)?;
        if creds.expires - now() > RENEW_BEFORE {
            return Ok(creds);
        }
        self.renew(secrets, &creds, "proactive_expiry")
    }

    /// The backend refused `used`: renew it once (unless another call
    /// already did) and answer the new sign-in.
    pub fn after_refusal(&self, secrets: &Secrets, used: &Creds) -> Result<Creds, AuthError> {
        self.renew(secrets, used, "unauthorized_recovery")
    }

    fn renew(&self, secrets: &Secrets, old: &Creds, reason: &str) -> Result<Creds, AuthError> {
        let _renewal = lock(&self.renewing);
        // Another call may have renewed it while this one waited.
        let current = self.stored(secrets)?.ok_or(AuthError::SignedOut)?;
        if current.access != old.access {
            return Ok(current);
        }
        let answer = http::post_form(
            &self.endpoints.token_url(),
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &current.refresh),
                ("client_id", CLIENT_ID),
                ("refresh_reason", reason),
            ],
            TOKEN_TIMEOUT,
        );
        let data = match answer {
            Ok(d) => d,
            Err(e) if dead_grant(&e) => {
                let why = e
                    .code()
                    .or_else(|| e.api_message())
                    .unwrap_or_else(|| e.to_string());
                // The refresh token is spent or revoked: keep no dead tokens.
                if let Err(err) = secrets.remove_table(TABLE) {
                    return Err(AuthError::Failed(err));
                }
                *lock(&self.cached) = Some(None);
                return Err(AuthError::Expired(why));
            }
            Err(e) => {
                return Err(AuthError::Failed(format!(
                    "the ChatGPT sign-in could not be renewed: {}",
                    words(&e)
                )));
            }
        };
        let mut creds = tokens(&data, Some(&current)).map_err(AuthError::Failed)?;
        // The renewal may leave out who it is for.
        creds.account_id = creds.account_id.or(current.account_id);
        creds.email = creds.email.or(current.email);
        creds.plan = creds.plan.or(current.plan);
        self.save(secrets, &creds).map_err(AuthError::Failed)?;
        Ok(creds)
    }

    // ---- the device code ----

    /// Ask for a device code. Answers its id, the code and the poll interval.
    pub fn device_start(&self) -> Result<DeviceCode, HttpError> {
        let data = http::post_json(
            &format!("{}/api/accounts/deviceauth/usercode", self.endpoints.auth),
            &serde_json::json!({"client_id": CLIENT_ID}),
            TOKEN_TIMEOUT,
        )?;
        let text = |k: &str| {
            data[k]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
                .map(str::to_owned)
        };
        let interval = data["interval"]
            .as_u64()
            .or_else(|| data["interval"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(5)
            .clamp(1, 60);
        match (text("device_auth_id"), text("user_code")) {
            (Some(id), Some(code)) => Ok(DeviceCode {
                id,
                code,
                interval: Duration::from_secs(interval + 3),
            }),
            _ => Err(HttpError::Json),
        }
    }

    /// One poll of a device code: Ok(None) while you have not entered it.
    pub fn device_poll(&self, d: &DeviceCode) -> Result<Option<Creds>, String> {
        let answer = http::post_json(
            &format!("{}/api/accounts/deviceauth/token", self.endpoints.auth),
            &serde_json::json!({"device_auth_id": d.id, "user_code": d.code}),
            TOKEN_TIMEOUT,
        );
        let data = match answer {
            Ok(d) => d,
            Err(e) if matches!(e.status(), Some(403 | 404)) => return Ok(None),
            Err(e) => return Err(format!("the device code was refused: {}", words(&e))),
        };
        let (Some(code), Some(verifier)) = (
            data["authorization_code"].as_str(),
            data["code_verifier"].as_str(),
        ) else {
            return Err("the device sign-in answered without a code".to_owned());
        };
        self.exchange(code, verifier, DEVICE_REDIRECT).map(Some)
    }

    // ---- the browser link ----

    /// A fresh browser sign-in: the link to open and what to keep for the
    /// address you paste back.
    pub fn browser_start(&self) -> Result<Browser, String> {
        let mut random = [0u8; 64];
        crate::secrets::random_bytes(&mut random)?;
        let (v, s) = random.split_at(32);
        let verifier = base64url(v);
        let state = crate::http::hex(s);
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        let query = http::form_encode(&[
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT),
            ("scope", SCOPE),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", ORIGINATOR),
        ]);
        Ok(Browser {
            url: format!("{}/oauth/authorize?{query}", self.endpoints.auth),
            verifier,
            state,
        })
    }

    /// Finish a browser sign-in with what you pasted: the address the
    /// browser ended on (or just its code).
    pub fn browser_finish(&self, b: &Browser, pasted: &str) -> Result<Creds, String> {
        let code = redirect_code(pasted, &b.state)?;
        self.exchange(&code, &b.verifier, REDIRECT)
    }

    fn exchange(&self, code: &str, verifier: &str, redirect: &str) -> Result<Creds, String> {
        let data = http::post_form(
            &self.endpoints.token_url(),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                ("code", code),
                ("code_verifier", verifier),
                ("redirect_uri", redirect),
            ],
            TOKEN_TIMEOUT,
        )
        .map_err(|e| format!("the code could not be exchanged: {}", words(&e)))?;
        let creds = tokens(&data, None)?;
        if creds.account_id.is_none() && creds.email.is_none() {
            return Err("the sign-in did not say which account it is".to_owned());
        }
        Ok(creds)
    }
}

/// A device code to enter on the sign-in page.
pub struct DeviceCode {
    id: String,
    pub code: String,
    pub interval: Duration,
}

/// A browser sign-in in progress.
pub struct Browser {
    pub url: String,
    verifier: String,
    state: String,
}

/// The tokens of a token endpoint answer. A renewal (`old`) may leave out
/// the refresh token: the old one stays.
fn tokens(data: &Value, old: Option<&Creds>) -> Result<Creds, String> {
    let access = data["access_token"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 16 * 1024)
        .ok_or("the sign-in answered without an access token")?;
    let refresh = data["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 16 * 1024)
        .map(str::to_owned)
        .or_else(|| old.map(|o| o.refresh.clone()))
        .ok_or("the sign-in answered without a refresh token")?;
    let expires_in = data["expires_in"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or("the sign-in answered without an expiry")?;
    let token_text = |t: &str| !t.chars().any(|c| c.is_control() || c.is_whitespace());
    if !token_text(access) || !token_text(&refresh) {
        return Err("the sign-in answered with a broken token".to_owned());
    }
    let access_claims = claims(access);
    let id_claims = data["id_token"].as_str().and_then(claims);
    let pick = |pointer: &str| {
        [&access_claims, &id_claims]
            .iter()
            .find_map(|c| c.as_ref()?.pointer(pointer)?.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 200)
            .map(|s| clean_line(s, 200))
    };
    let account = format!("/{}", AUTH_CLAIM.replace('/', "~1"));
    let profile = format!("/{}", PROFILE_CLAIM.replace('/', "~1"));
    Ok(Creds {
        access: access.to_owned(),
        refresh,
        expires: now() + expires_in,
        account_id: pick(&format!("{account}/chatgpt_account_id")),
        email: pick(&format!("{profile}/email"))
            .or_else(|| pick("/email"))
            .map(|e| e.to_lowercase()),
        plan: pick(&format!("{account}/chatgpt_plan_type")).map(|p| p.to_lowercase()),
    })
}

/// The workspace region the access token is pinned to, if any.
fn residency(access: &str) -> Option<String> {
    let c = claims(access)?;
    let auth = c.get(AUTH_CLAIM)?;
    ["chatgpt_data_residency", "chatgpt_compute_residency"]
        .iter()
        .find_map(|k| auth.get(*k)?.as_str())
        .map(str::trim)
        .filter(|r| {
            !r.is_empty()
                && !r.eq_ignore_ascii_case("no_constraint")
                && r.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .map(str::to_owned)
}

/// The claims of a JWT, read without checking its signature: deckd only
/// reads who the token is for; the backend checks the token.
fn claims(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    serde_json::from_slice(&base64url_decode(payload)?).ok()
}

/// The code from what you pasted: the address the browser ended on (its
/// `state` must be this sign-in's), `code#state`, or the bare code.
fn redirect_code(pasted: &str, state: &str) -> Result<String, String> {
    let pasted = pasted.trim();
    let query = pasted
        .split_once('?')
        .map(|(_, q)| q)
        .or_else(|| pasted.starts_with("code=").then_some(pasted));
    if let Some(query) = query {
        let query = query.split('#').next().unwrap_or("");
        let pairs = http::query_pairs(query).ok_or("the address is broken")?;
        let one = |k: &str| -> Result<Option<&str>, String> {
            let mut all = pairs.iter().filter(|(n, _)| n == k);
            let first = all.next().map(|(_, v)| v.as_str());
            if all.next().is_some() {
                return Err(format!("the address has two {k} values"));
            }
            Ok(first)
        };
        if let Some(err) = one("error")? {
            return Err(format!(
                "the browser sign-in was refused ({})",
                clean_line(err, 80)
            ));
        }
        if one("state")? != Some(state) {
            return Err(
                "this address is from another sign-in; paste the one this sign-in ended on"
                    .to_owned(),
            );
        }
        return one("code")?
            .filter(|c| code_text(c))
            .map(str::to_owned)
            .ok_or_else(|| "the address has no code".to_owned());
    }
    let (code, given) = match pasted.split_once('#') {
        Some((c, s)) => (c, Some(s)),
        None => (pasted, None),
    };
    if given.is_some_and(|s| s != state) {
        return Err("this code is from another sign-in".to_owned());
    }
    if code_text(code) {
        Ok(code.to_owned())
    } else {
        Err("paste the whole address the browser ended on".to_owned())
    }
}

fn code_text(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= 4096
        && c.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

/// A refusal of the refresh token that signing in again fixes.
fn dead_grant(e: &HttpError) -> bool {
    let code = e.code().unwrap_or_default();
    matches!(e.status(), Some(400 | 401))
        && (code.is_empty()
            || [
                "invalid_grant",
                "invalid_refresh_token",
                "token_expired",
                "refresh_token_expired",
                "refresh_token_invalidated",
                "refresh_token_reused",
            ]
            .contains(&code.as_str()))
}

/// An HTTP error in words: the status and the server's own words.
pub fn words(e: &HttpError) -> String {
    match (e.status(), e.api_message()) {
        (Some(code), Some(m)) => format!("{code}: {m}"),
        _ => e.to_string(),
    }
}

/// Base64url without padding.
pub fn base64url(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let take = chunk.len() + 1;
        for i in 0..take {
            out.push(char::from(ABC[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

/// Base64 or base64url, padded or not.
fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32)
    };
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        acc = (acc << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((acc >> bits) & 0xff).ok()?);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(claims: &Value) -> String {
        format!(
            "e30.{}.sig",
            base64url(serde_json::to_string(claims).unwrap().as_bytes())
        )
    }

    #[test]
    fn base64url_round_trips() {
        for n in 0..40 {
            let bytes: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64url_decode(&base64url(&bytes)).unwrap(), bytes);
        }
        assert_eq!(base64url(b"\xfb\xff"), "-_8");
        assert_eq!(base64url_decode("+/8=").unwrap(), b"\xfb\xff");
        assert_eq!(base64url_decode("a b"), None);
    }

    #[test]
    fn tokens_say_who_and_keep_the_old_refresh_token() {
        let access = jwt(&serde_json::json!({
            AUTH_CLAIM: {"chatgpt_account_id": "acc-1", "chatgpt_plan_type": "Pro",
                         "chatgpt_data_residency": "eu"},
        }));
        let id = jwt(&serde_json::json!({PROFILE_CLAIM: {"email": "Me@Example.com"}}));
        let data = serde_json::json!({
            "access_token": access, "refresh_token": "r1", "id_token": id, "expires_in": 3600
        });
        let c = tokens(&data, None).unwrap();
        assert_eq!(c.account_id.as_deref(), Some("acc-1"));
        assert_eq!(c.email.as_deref(), Some("me@example.com"));
        assert_eq!(c.plan.as_deref(), Some("pro"));
        assert!((c.expires - now() - 3600).abs() <= 2);
        assert_eq!(c.who(), "me@example.com");
        let h = c.headers();
        assert!(h.contains(&("chatgpt-account-id", "acc-1".to_owned())));
        assert!(h.contains(&("x-openai-internal-codex-residency", "eu".to_owned())));

        let renewed = tokens(
            &serde_json::json!({"access_token": "a2", "expires_in": 60}),
            Some(&c),
        )
        .unwrap();
        assert_eq!(renewed.refresh, "r1");
        assert!(
            tokens(
                &serde_json::json!({"access_token": "a2", "expires_in": 60}),
                None
            )
            .is_err()
        );
        assert!(
            tokens(
                &serde_json::json!({"access_token": "a b", "refresh_token": "r", "expires_in": 60}),
                None
            )
            .is_err()
        );
        let back = Creds::from_table(
            &c.to_table()
                .into_iter()
                .map(|(k, v)| (k.to_owned(), toml::Value::String(v)))
                .collect(),
        )
        .unwrap();
        assert!(back == c);
    }

    #[test]
    fn a_pasted_address_must_be_from_this_sign_in() {
        let state = "abc123";
        let url = format!("{REDIRECT}?code=ac_9-x.y&scope=openid&state={state}");
        assert_eq!(redirect_code(&url, state).unwrap(), "ac_9-x.y");
        assert_eq!(
            redirect_code(&format!("  {url}  "), state).unwrap(),
            "ac_9-x.y"
        );
        assert_eq!(redirect_code("ac_9#abc123", state).unwrap(), "ac_9");
        assert_eq!(redirect_code("ac_9", state).unwrap(), "ac_9");
        let other = format!("{REDIRECT}?code=x&state=zzz");
        assert!(
            redirect_code(&other, state)
                .unwrap_err()
                .contains("another sign-in")
        );
        let no_state = format!("{REDIRECT}?code=x");
        assert!(redirect_code(&no_state, state).is_err());
        let twice = format!("{REDIRECT}?code=x&state={state}&state={state}");
        assert!(redirect_code(&twice, state).is_err());
        let refused = format!("{REDIRECT}?error=access_denied&state={state}");
        assert!(
            redirect_code(&refused, state)
                .unwrap_err()
                .contains("access_denied")
        );
        assert!(redirect_code("x#zzz", state).is_err());
        assert!(redirect_code("not a code", state).is_err());
    }

    #[test]
    fn the_browser_link_carries_pkce_and_a_fresh_state() {
        let g = ChatGpt::new(Endpoints::real());
        let a = g.browser_start().unwrap();
        let b = g.browser_start().unwrap();
        assert_ne!(a.state, b.state);
        assert!(a.url.starts_with("https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hrann&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback&scope=openid%20profile%20email%20offline_access&code_challenge="), "{}", a.url);
        let challenge = base64url(&Sha256::digest(a.verifier.as_bytes()));
        assert!(a.url.contains(&format!(
            "code_challenge={challenge}&code_challenge_method=S256&state={}",
            a.state
        )));
        assert_eq!(a.verifier.len(), 43);
    }

    #[test]
    fn only_a_local_test_base_replaces_the_real_endpoints() {
        assert_eq!(
            Endpoints::local("http://127.0.0.1:4242").unwrap().live,
            "ws://127.0.0.1:4242"
        );
        for bad in [
            "https://evil.example",
            "http://127.0.0.1.evil:1",
            "http://127.0.0.1:",
            "http://127.0.0.1:80/x",
        ] {
            assert_eq!(Endpoints::local(bad), None, "{bad}");
        }
    }
}
