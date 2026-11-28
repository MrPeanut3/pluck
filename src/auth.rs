//! Spotify login (Authorization Code + PKCE, no client secret) and token storage.

use crate::config::{Config, config_dir, token_path};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

const AUTHORIZE_URL: &str = "https://accounts.spotify.com/authorize";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
pub const SCOPES: &str = "user-read-playback-state user-modify-playback-state \
user-read-currently-playing user-read-recently-played playlist-read-private \
playlist-read-collaborative user-library-read user-library-modify \
playlist-modify-private playlist-modify-public";

#[derive(Clone, Serialize, Deserialize)]
pub struct Token {
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_string(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("no randomness: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

pub fn login(cfg: &Config) -> Result<(), String> {
    let verifier = random_string(64)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_string(16)?;
    let redirect = cfg.redirect_uri();

    let listener = TcpListener::bind(("127.0.0.1", cfg.port))
        .map_err(|e| format!("can't listen on 127.0.0.1:{}: {e}", cfg.port))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let url = url::Url::parse_with_params(
        AUTHORIZE_URL,
        &[
            ("client_id", cfg.client_id.as_str()),
            ("response_type", "code"),
            ("redirect_uri", redirect.as_str()),
            ("scope", SCOPES),
            ("state", state.as_str()),
            ("code_challenge_method", "S256"),
            ("code_challenge", challenge.as_str()),
        ],
    )
    .map_err(|e| e.to_string())?;

    println!("Opening Spotify login in your browser. If nothing opens, visit:\n\n{url}\n");
    let _ = std::process::Command::new("xdg-open")
        .arg(url.as_str())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();

    let code = wait_for_code(&listener, &state)?;

    let resp: TokenResponse = ureq::post(TOKEN_URL)
        .send_form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect.as_str()),
            ("client_id", cfg.client_id.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .map_err(describe_token_error)?
        .into_json()
        .map_err(|e| format!("bad token response: {e}"))?;

    let token = Token {
        client_id: cfg.client_id.clone(),
        access_token: resp.access_token,
        refresh_token: resp.refresh_token.ok_or("Spotify sent no refresh token")?,
        expires_at: now() + resp.expires_in,
    };
    save_token(&token)
}

fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        if Instant::now() > deadline {
            return Err("login timed out after 5 minutes".into());
        }
        let (mut stream, _) = match listener.accept() {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        let path = line.split_whitespace().nth(1).unwrap_or("");
        if !path.starts_with("/callback") {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n");
            continue;
        }
        let parsed =
            url::Url::parse(&format!("http://127.0.0.1{path}")).map_err(|e| e.to_string())?;
        let get = |k: &str| {
            parsed
                .query_pairs()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.into_owned())
        };
        let result = if get("state").as_deref() != Some(state) {
            Err("login state didn't match (try again)".to_string())
        } else if let Some(err) = get("error") {
            Err(format!("Spotify said: {err}"))
        } else {
            get("code").ok_or_else(|| "no code in callback".to_string())
        };
        let body = if result.is_ok() {
            "Logged in to Pluck. You can close this tab."
        } else {
            "Login failed. Check the terminal."
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n{body}"
        );
        return result;
    }
}

fn describe_token_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, r) => {
            format!(
                "token request failed ({code}): {}",
                r.into_string().unwrap_or_default()
            )
        }
        ureq::Error::Transport(t) => format!("network error: {t}"),
    }
}

pub fn refresh(cfg: &Config, old: &Token) -> Result<Token, String> {
    let resp: TokenResponse = ureq::post(TOKEN_URL)
        .send_form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", old.refresh_token.as_str()),
            ("client_id", cfg.client_id.as_str()),
        ])
        .map_err(describe_token_error)?
        .into_json()
        .map_err(|e| format!("bad token response: {e}"))?;
    let token = Token {
        client_id: old.client_id.clone(),
        access_token: resp.access_token,
        refresh_token: resp
            .refresh_token
            .unwrap_or_else(|| old.refresh_token.clone()),
        expires_at: now() + resp.expires_in,
    };
    save_token(&token)?;
    Ok(token)
}

pub fn load_token(cfg: &Config) -> Option<Token> {
    let text = std::fs::read_to_string(token_path()).ok()?;
    let token: Token = serde_json::from_str(&text).ok()?;
    (token.client_id == cfg.client_id).then_some(token)
}

/// Written atomically with mode 0600 so only you can read it.
pub fn save_token(token: &Token) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = config_dir();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| e.to_string())?;
    let tmp = dir.join(".token.json.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    f.write_all(
        serde_json::to_string(token)
            .map_err(|e| e.to_string())?
            .as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, token_path()).map_err(|e| e.to_string())
}

pub fn logout() -> Result<(), String> {
    match std::fs::remove_file(token_path()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
