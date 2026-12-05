//! Snowflake Cortex: the models a Snowflake account offers, through its
//! Chat Completions endpoint at `https://<account>.snowflakecomputing.com/api/v2/cortex/v1`.
//! There are two ways to sign in:
//!
//! - Key pair: calx signs a JWT, valid for under an hour, with the user's
//!   RSA private key. The user's Snowflake profile holds the public key
//!   (`RSA_PUBLIC_KEY`).
//! - SSO in the browser, the way Snowflake's drivers do it for
//!   `authenticator=externalbrowser`. Snowflake hands back a session token
//!   (good for about an hour) and a master token that renews it (good for
//!   about four hours). When the account allows it, it also hands back an
//!   ID token that signs in again without the browser.
//!
//! The SSO endpoints are the ones the drivers use, not a documented public
//! API. This follows snowflake-connector-python 4.8.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der, PublicKeyX509Der};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{KeyPair, RSA_PKCS1_SHA256, RsaKeyPair};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use pkcs8::{EncryptedPrivateKeyInfoRef, SecretDocument};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};
use url::Url;

use crate::auth::now_secs;
use crate::store::CredentialStore;

/// Snowflake checks which driver signs in, so calx presents itself as the
/// Python connector it follows.
const CLIENT_APP_ID: &str = "PythonConnector";
const CLIENT_APP_VERSION: &str = "4.8.1";
/// Snowflake accepts key-pair JWTs that live at most an hour.
const JWT_LIFETIME_SECS: u64 = 59 * 60;
/// Renew this many seconds before a token expires.
const EXPIRY_MARGIN_SECS: u64 = 120;
/// How long a session token lasts when Snowflake does not say.
const DEFAULT_SESSION_SECS: u64 = 3600;

/// A saved Snowflake sign-in.
#[derive(Clone, Serialize, Deserialize)]
pub struct SnowflakeCredential {
    /// The account identifier, such as `myorg-myaccount`.
    pub account: String,
    pub user: String,
    /// The account's URL, such as `https://myorg-myaccount.snowflakecomputing.com`.
    pub server: String,
    #[serde(flatten)]
    pub method: Method,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Method {
    /// The RSA private key, as base64 PKCS#8 DER.
    KeyPair {
        private_key: String,
    },
    Sso(Session),
}

/// The tokens a browser sign-in gives.
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    session_token: String,
    session_expires_at: u64,
    master_token: String,
    master_expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
    #[serde(default)]
    id_token_expires_at: u64,
}

/// The account identifier from what the user typed: the identifier itself,
/// or the account's URL or host name.
fn account_identifier(input: &str) -> String {
    let s = input.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let host = s.split('/').next().unwrap_or(s);
    let lower = host.to_lowercase();
    match lower.strip_suffix(".snowflakecomputing.com") {
        Some(rest) => host[..rest.len()].to_string(),
        None => host.to_string(),
    }
}

/// The account's URL. Host names use `-` where account names have `_`.
/// `CALX_AUTH_BASE_URL` points it at a test server instead.
fn server_url(account: &str) -> String {
    if let Ok(url) = std::env::var("CALX_AUTH_BASE_URL") {
        return url.trim_end_matches('/').to_string();
    }
    format!(
        "https://{}.snowflakecomputing.com",
        account.to_lowercase().replace('_', "-")
    )
}

/// The account as sign-in requests name it: without a region or other
/// suffix after a `.`, such as `XY12345` for `xy12345.us-east-1`.
fn account_name(account: &str) -> String {
    account.split('.').next().unwrap_or(account).to_uppercase()
}

impl SnowflakeCredential {
    /// A key-pair sign-in, from a private key read with [`read_private_key`].
    pub fn key_pair(account: &str, user: &str, pkcs8: &[u8]) -> Self {
        let account = account_identifier(account);
        Self {
            server: server_url(&account),
            account,
            user: user.to_string(),
            method: Method::KeyPair {
                private_key: STANDARD.encode(pkcs8),
            },
        }
    }

    /// The Cortex endpoint for Chat Completions.
    pub fn base_url(&self) -> String {
        format!("{}/api/v2/cortex/v1", self.server)
    }

    /// For the user: "key pair SHA256:…", or "SSO".
    pub fn describe(&self) -> String {
        match &self.method {
            Method::KeyPair { private_key } => {
                match key_from_base64(private_key).and_then(|key| fingerprint(&key)) {
                    Ok(fp) => format!("key pair {fp}"),
                    Err(_) => "key pair (unreadable key)".into(),
                }
            }
            Method::Sso(_) => "SSO".into(),
        }
    }
}

/// Reads a PEM private key as PKCS#8 DER. Handles unencrypted PKCS#8
/// (`BEGIN PRIVATE KEY`), encrypted PKCS#8 (`BEGIN ENCRYPTED PRIVATE KEY`),
/// which asks `passphrase`, and PKCS#1 (`BEGIN RSA PRIVATE KEY`).
pub fn read_private_key(pem: &str, passphrase: impl FnOnce() -> Result<String>) -> Result<Vec<u8>> {
    let (label, doc) = SecretDocument::from_pem(pem.trim())
        .map_err(|e| anyhow!("the key file is not a PEM private key: {e}"))?;
    let der = match label {
        "PRIVATE KEY" => doc.as_bytes().to_vec(),
        "ENCRYPTED PRIVATE KEY" => {
            let info = EncryptedPrivateKeyInfoRef::try_from(doc.as_bytes())
                .map_err(|e| anyhow!("the encrypted key is not valid: {e}"))?;
            info.decrypt(passphrase()?)
                .map_err(|_| anyhow!("could not decrypt the key; check the passphrase"))?
                .as_bytes()
                .to_vec()
        }
        "RSA PRIVATE KEY" => {
            let key = RsaKeyPair::from_der(doc.as_bytes())
                .map_err(|e| anyhow!("the RSA key is not valid: {e}"))?;
            let der: Pkcs8V1Der = key
                .as_der()
                .map_err(|_| anyhow!("could not convert the key"))?;
            der.as_ref().to_vec()
        }
        other => bail!("the key file holds a {other}, not an RSA private key"),
    };
    RsaKeyPair::from_pkcs8(&der).map_err(|e| anyhow!("the key is not an RSA key: {e}"))?;
    Ok(der)
}

fn key_from_base64(private_key: &str) -> Result<RsaKeyPair> {
    let der = STANDARD
        .decode(private_key)
        .context("the saved key is not valid")?;
    RsaKeyPair::from_pkcs8(&der).map_err(|e| anyhow!("the saved key is not valid: {e}"))
}

/// The public key's fingerprint as Snowflake shows it in `RSA_PUBLIC_KEY_FP`.
pub fn fingerprint(key: &RsaKeyPair) -> Result<String> {
    let spki: PublicKeyX509Der = key
        .public_key()
        .as_der()
        .map_err(|_| anyhow!("could not encode the public key"))?;
    Ok(format!(
        "SHA256:{}",
        STANDARD.encode(Sha256::digest(spki.as_ref()))
    ))
}

/// A JWT for key-pair authentication, valid from `now` for under an hour.
fn sign_jwt(key: &RsaKeyPair, account: &str, user: &str, now: u64) -> Result<String> {
    let qualified = format!("{}.{}", account_name(account), user.to_uppercase());
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = json!({
        "iss": format!("{qualified}.{}", fingerprint(key)?),
        "sub": qualified,
        "iat": now,
        "exp": now + JWT_LIFETIME_SECS,
    });
    let signed = format!("{header}.{}", URL_SAFE_NO_PAD.encode(claims.to_string()));
    let mut signature = vec![0; key.public_modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .map_err(|_| anyhow!("could not sign the Snowflake JWT"))?;
    Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// Hands out the headers that authenticate a Cortex request, keeping a
/// key-pair JWT or SSO session current.
pub struct SnowflakeAuth {
    pub name: String,
    /// The Cortex endpoint for Chat Completions.
    pub base_url: String,
    store: CredentialStore,
    http: reqwest::Client,
    state: Mutex<State>,
}

struct State {
    credential: SnowflakeCredential,
    /// The parsed key and current JWT with its expiry, for a key pair.
    key: Option<RsaKeyPair>,
    jwt: Option<(String, u64)>,
}

impl SnowflakeAuth {
    pub fn load(name: &str, store: CredentialStore) -> Result<Arc<Self>> {
        let credential = store.snowflake(name)?.with_context(|| {
            format!("no Snowflake sign-in named {name}; run `calx snowflake login {name}`")
        })?;
        let key = match &credential.method {
            Method::KeyPair { private_key } => Some(key_from_base64(private_key)?),
            Method::Sso(_) => None,
        };
        Ok(Arc::new(Self {
            name: name.to_string(),
            base_url: credential.base_url(),
            store,
            http: reqwest::Client::new(),
            state: Mutex::new(State {
                credential,
                key,
                jwt: None,
            }),
        }))
    }

    /// The `Authorization` header, and for a JWT the header that says it is one.
    pub async fn headers(&self) -> Result<Vec<(&'static str, String)>> {
        let mut state = self.state.lock().await;
        if let Some(key) = &state.key {
            let now = now_secs();
            let jwt = match &state.jwt {
                Some((jwt, exp)) if now + EXPIRY_MARGIN_SECS < *exp => jwt.clone(),
                _ => {
                    let c = &state.credential;
                    let jwt = sign_jwt(key, &c.account, &c.user, now)?;
                    state.jwt = Some((jwt.clone(), now + JWT_LIFETIME_SECS));
                    jwt
                }
            };
            return Ok(vec![
                ("authorization", format!("Bearer {jwt}")),
                ("x-snowflake-authorization-token-type", "KEYPAIR_JWT".into()),
            ]);
        }
        self.fresh_session(&mut state.credential, false).await?;
        let Method::Sso(session) = &state.credential.method else {
            unreachable!("a credential without a key is an SSO session")
        };
        Ok(vec![(
            "authorization",
            format!("Snowflake Token=\"{}\"", session.session_token),
        )])
    }

    /// Gets new tokens after Snowflake rejected one.
    pub async fn refresh(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        state.jwt = None;
        if state.key.is_none() {
            self.fresh_session(&mut state.credential, true).await?;
        }
        Ok(())
    }

    /// Makes sure the session token has time left, renewing it with the
    /// master token, else signing in again with the ID token. Saves what
    /// changed.
    async fn fresh_session(&self, credential: &mut SnowflakeCredential, force: bool) -> Result<()> {
        let Method::Sso(session) = &mut credential.method else {
            return Ok(());
        };
        let now = now_secs();
        if !force && now + EXPIRY_MARGIN_SECS < session.session_expires_at {
            return Ok(());
        }
        let mut renewed = false;
        if now + EXPIRY_MARGIN_SECS < session.master_expires_at {
            renewed = renew(&self.http, &credential.server, session).await.is_ok();
        }
        if !renewed
            && let Some(id_token) = session.id_token.clone()
            && now + EXPIRY_MARGIN_SECS < session.id_token_expires_at
        {
            let fresh = login_request(
                &self.http,
                &credential.server,
                &credential.account,
                &credential.user,
                "ID_TOKEN",
                &id_token,
                None,
            )
            .await;
            if let Ok(mut fresh) = fresh {
                if fresh.id_token.is_none() {
                    fresh.id_token = Some(id_token);
                    fresh.id_token_expires_at = session.id_token_expires_at;
                }
                *session = fresh;
                renewed = true;
            }
        }
        if !renewed {
            bail!(
                "your Snowflake sign-in {name} has ended; run `calx snowflake login {name}`",
                name = self.name
            );
        }
        self.store.set_snowflake(&self.name, Some(credential))
    }
}

/// The fields every sign-in request carries.
fn login_data(account: &str, user: &str) -> Value {
    json!({
        "CLIENT_APP_ID": CLIENT_APP_ID,
        "CLIENT_APP_VERSION": CLIENT_APP_VERSION,
        "ACCOUNT_NAME": account_name(account),
        "LOGIN_NAME": user,
        "CLIENT_ENVIRONMENT": {
            "APPLICATION": "calx",
            "OS": std::env::consts::OS,
        },
    })
}

/// POSTs to one of Snowflake's session endpoints, which answer
/// `{"success": …, "data": …, "message": …}`, and returns `data`.
async fn session_post(
    http: &reqwest::Client,
    url: &str,
    accept: &str,
    authorization: Option<String>,
    body: &Value,
) -> Result<Value> {
    let mut request = http
        .post(url)
        .header("accept", accept)
        .header(
            "user-agent",
            format!("{CLIENT_APP_ID}/{CLIENT_APP_VERSION}"),
        )
        .json(body);
    if let Some(value) = authorization {
        request = request.header("authorization", value);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("could not reach {url}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let reply: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow!("Snowflake returned {status}: {}", text.trim()))?;
    if reply["success"].as_bool() != Some(true) {
        let message = reply["message"].as_str().unwrap_or("no message");
        let code = reply["code"].as_str().unwrap_or("");
        bail!("Snowflake refused the sign-in ({status} {code}): {message}");
    }
    Ok(reply["data"].clone())
}

fn expires_in(data: &Value, field: &str, default: u64) -> u64 {
    now_secs() + data[field].as_u64().unwrap_or(default)
}

async fn login_request(
    http: &reqwest::Client,
    server: &str,
    account: &str,
    user: &str,
    authenticator: &str,
    token: &str,
    proof_key: Option<&str>,
) -> Result<Session> {
    let mut data = login_data(account, user);
    data["AUTHENTICATOR"] = json!(authenticator);
    data["TOKEN"] = json!(token);
    if let Some(proof_key) = proof_key {
        data["PROOF_KEY"] = json!(proof_key);
    }
    // Asks for an ID token, so a later sign-in can skip the browser.
    data["SESSION_PARAMETERS"] = json!({ "CLIENT_STORE_TEMPORARY_CREDENTIAL": true });
    let url = format!(
        "{server}/session/v1/login-request?request_id={}",
        crate::new_id()
    );
    let data = session_post(
        http,
        &url,
        "application/snowflake",
        None,
        &json!({ "data": data }),
    )
    .await?;
    let field = |name: &str| -> Result<String> {
        data[name]
            .as_str()
            .map(str::to_string)
            .with_context(|| format!("Snowflake's sign-in reply has no {name}"))
    };
    Ok(Session {
        session_token: field("token")?,
        session_expires_at: expires_in(&data, "validityInSeconds", DEFAULT_SESSION_SECS),
        master_token: field("masterToken")?,
        master_expires_at: expires_in(&data, "masterValidityInSeconds", 4 * 3600),
        id_token: data["idToken"].as_str().map(str::to_string),
        id_token_expires_at: expires_in(&data, "idTokenValidityInSeconds", 4 * 3600),
    })
}

/// Trades the master token for a new session token.
async fn renew(http: &reqwest::Client, server: &str, session: &mut Session) -> Result<()> {
    let url = format!(
        "{server}/session/token-request?requestId={}",
        crate::new_id()
    );
    let data = session_post(
        http,
        &url,
        "application/json",
        Some(format!("Snowflake Token=\"{}\"", session.master_token)),
        &json!({ "oldSessionToken": session.session_token, "requestType": "RENEW" }),
    )
    .await?;
    session.session_token = data["sessionToken"]
        .as_str()
        .context("Snowflake's renewal has no sessionToken")?
        .to_string();
    session.session_expires_at = expires_in(&data, "validityInSeconds", DEFAULT_SESSION_SECS);
    if let Some(master) = data["masterToken"].as_str() {
        session.master_token = master.to_string();
        if data["masterValidityInSeconds"].is_u64() {
            session.master_expires_at = expires_in(&data, "masterValidityInSeconds", 0);
        }
    }
    Ok(())
}

/// A browser sign-in in progress: the identity provider's URL to open, and
/// the local port Snowflake sends the browser back to.
pub struct PendingSsoLogin {
    pub url: String,
    account: String,
    user: String,
    server: String,
    proof_key: String,
    listener: TcpListener,
}

impl PendingSsoLogin {
    pub async fn start(account: &str, user: &str) -> Result<Self> {
        let account = account_identifier(account);
        let server = server_url(&account);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let mut data = login_data(&account, user);
        data["AUTHENTICATOR"] = json!("EXTERNALBROWSER");
        data["BROWSER_MODE_REDIRECT_PORT"] = json!(port.to_string());
        let data = session_post(
            &reqwest::Client::new(),
            &format!("{server}/session/authenticator-request"),
            "application/json",
            None,
            &json!({ "data": data }),
        )
        .await?;
        let field = |name: &str| -> Result<String> {
            data[name]
                .as_str()
                .map(str::to_string)
                .with_context(|| format!("Snowflake's SSO reply has no {name}"))
        };
        Ok(Self {
            url: field("ssoUrl")?,
            proof_key: field("proofKey")?,
            account,
            user: user.to_string(),
            server,
            listener,
        })
    }

    /// Waits for the browser to bring back the SSO token.
    pub async fn wait_for_callback(&self) -> Result<String> {
        wait_for_token(&self.listener, &self.server).await
    }

    /// Reads the URL the browser ended on, when it could not reach calx.
    pub fn parse_pasted(&self, input: &str) -> Result<String> {
        let url = Url::parse(input.trim())
            .map_err(|_| anyhow!("paste the full URL from the browser's address bar"))?;
        url.query_pairs()
            .find(|(k, v)| k == "token" && !v.is_empty())
            .map(|(_, v)| v.into_owned())
            .context("that URL has no token")
    }

    pub async fn finish(self, token: String) -> Result<SnowflakeCredential> {
        let session = login_request(
            &reqwest::Client::new(),
            &self.server,
            &self.account,
            &self.user,
            "EXTERNALBROWSER",
            &token,
            Some(&self.proof_key),
        )
        .await?;
        Ok(SnowflakeCredential {
            account: self.account,
            user: self.user,
            server: self.server,
            method: Method::Sso(session),
        })
    }
}

/// Answers the browser until one request brings a token: a GET with
/// `?token=`, or a POST from the Snowflake page (`origin`) whose body is
/// JSON or a form with `token`. That page first sends a CORS preflight.
async fn wait_for_token(listener: &TcpListener, origin: &str) -> Result<String> {
    let (tx, mut rx) = mpsc::channel(4);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                // Browsers open spare connections that never send a request.
                tokio::spawn(answer_browser(stream, origin.to_string(), tx.clone()));
            }
            Some(token) = rx.recv() => return Ok(token),
        }
    }
}

async fn answer_browser(mut stream: TcpStream, origin: String, tx: mpsc::Sender<String>) {
    let Some((head, body)) = read_request(&mut stream).await else {
        return;
    };
    let mut lines = head.lines();
    let mut start = lines.next().unwrap_or("").split_whitespace();
    let method = start.next().unwrap_or("").to_uppercase();
    let target = start.next().unwrap_or("/");
    let header = |name: &str| {
        head.lines().skip(1).find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
    };
    let request_origin = header("origin").filter(|o| o != "null");
    let trusted = request_origin
        .as_deref()
        .map(|o| o.eq_ignore_ascii_case(&origin));
    let token = match (method.as_str(), trusted) {
        ("OPTIONS", Some(true)) => {
            let response = format!(
                "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Methods: POST\r\nAccess-Control-Allow-Headers: Content-Type\r\nAccess-Control-Max-Age: 86400\r\nAccess-Control-Allow-Origin: {origin}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(response.as_bytes()).await;
            return;
        }
        ("GET", None | Some(true)) => Url::parse(&format!("http://localhost{target}"))
            .ok()
            .and_then(|url| {
                url.query_pairs()
                    .find(|(k, _)| k == "token")
                    .map(|(_, v)| v.into_owned())
            }),
        ("POST", Some(true)) => serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v["token"].as_str().map(str::to_string))
            .or_else(|| {
                url::form_urlencoded::parse(body.as_bytes())
                    .find(|(k, _)| k == "token")
                    .map(|(_, v)| v.into_owned())
            }),
        _ => None,
    }
    .filter(|t| !t.is_empty());
    let response = match (&token, trusted) {
        (Some(_), Some(true)) => {
            // The page asks whether to cache an ID token; yes.
            let body = r#"{"consent":true}"#;
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: {origin}\r\nVary: Accept-Encoding, Origin\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        (Some(_), _) => {
            let body = "<!doctype html><meta charset=utf-8><title>calx</title><body style=\"font-family:system-ui;padding:3em\"><h2>Signed in to Snowflake. You can close this window.</h2></body>";
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        (None, _) => {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        }
    };
    let _ = stream.write_all(response.as_bytes()).await;
    if let Some(token) = token {
        let _ = tx.send(token).await;
    }
}

/// Reads one HTTP request's head and body, up to 64 KB.
async fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    const LIMIT: usize = 64 * 1024;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > LIMIT {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0)
        .min(LIMIT);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some((head, String::from_utf8_lossy(&body).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    const PKCS8: &str = include_str!("../testdata/snowflake_test_key.p8");
    const ENCRYPTED: &str = include_str!("../testdata/snowflake_test_key_encrypted.p8");
    const PKCS1: &str = include_str!("../testdata/snowflake_test_key_pkcs1.pem");
    /// From `openssl rsa -pubin -outform DER | openssl dgst -sha256 -binary | base64`.
    const FINGERPRINT: &str = "SHA256:myye9XbtRhGdQ9o5Bcn3Z8XD9gx6mw5001sFyU0g6Mw=";

    fn no_passphrase() -> Result<String> {
        panic!("an unencrypted key must not ask for a passphrase")
    }

    #[test]
    fn reads_every_key_format_as_the_same_key() {
        let plain = read_private_key(PKCS8, no_passphrase).unwrap();
        let encrypted = read_private_key(ENCRYPTED, || Ok("hunter2".into())).unwrap();
        let pkcs1 = read_private_key(PKCS1, no_passphrase).unwrap();
        for der in [&plain, &encrypted, &pkcs1] {
            let key = RsaKeyPair::from_pkcs8(der).unwrap();
            assert_eq!(fingerprint(&key).unwrap(), FINGERPRINT);
        }
        let wrong = read_private_key(ENCRYPTED, || Ok("wrong".into())).unwrap_err();
        assert!(wrong.to_string().contains("passphrase"), "{wrong}");
    }

    #[test]
    fn signs_a_jwt_snowflake_accepts() {
        let key = RsaKeyPair::from_pkcs8(&read_private_key(PKCS8, no_passphrase).unwrap()).unwrap();
        let jwt = sign_jwt(&key, "xy12345.us-east-1", "jane_doe", 1_000).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["sub"], "XY12345.JANE_DOE");
        assert_eq!(claims["iss"], format!("XY12345.JANE_DOE.{FINGERPRINT}"));
        assert_eq!(claims["iat"], 1_000);
        assert_eq!(claims["exp"], 1_000 + JWT_LIFETIME_SECS);
        let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key.public_key().as_ref())
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .expect("the signature verifies with the public key");
    }

    #[test]
    fn finds_the_account_in_a_url_or_identifier() {
        for input in [
            "MyOrg_MyAcct",
            "https://MyOrg_MyAcct.snowflakecomputing.com/",
            "myorg_myacct.SNOWFLAKECOMPUTING.COM",
        ] {
            let account = account_identifier(input);
            assert!(
                account.eq_ignore_ascii_case("myorg_myacct"),
                "{input} gave {account}"
            );
        }
        assert_eq!(account_name("xy12345.us-east-1"), "XY12345");
        let c = SnowflakeCredential::key_pair("MyOrg_MyAcct", "u", b"");
        assert_eq!(
            c.base_url(),
            "https://myorg-myacct.snowflakecomputing.com/api/v2/cortex/v1"
        );
    }

    async fn send(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    }

    #[tokio::test]
    async fn takes_the_sso_token_only_from_the_snowflake_page() {
        const ORIGIN: &str = "https://acct.snowflakecomputing.com";
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(async move { wait_for_token(&listener, ORIGIN).await });

        let preflight = send(
            port,
            &format!("OPTIONS / HTTP/1.1\r\nOrigin: {ORIGIN}\r\nAccess-Control-Request-Method: POST\r\n\r\n"),
        )
        .await;
        assert!(preflight.starts_with("HTTP/1.1 200"), "{preflight}");
        assert!(preflight.contains(&format!("Access-Control-Allow-Origin: {ORIGIN}")));

        let body = r#"{"token":"stolen"}"#;
        let foreign = send(
            port,
            &format!(
                "POST / HTTP/1.1\r\nOrigin: https://evil.example\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(foreign.starts_with("HTTP/1.1 404"), "{foreign}");

        let body = r#"{"token":"the-sso-token","consent":true}"#;
        let ok = send(
            port,
            &format!(
                "POST / HTTP/1.1\r\nOrigin: {ORIGIN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(ok.contains(r#"{"consent":true}"#), "{ok}");
        assert_eq!(waiting.await.unwrap().unwrap(), "the-sso-token");
    }
}
