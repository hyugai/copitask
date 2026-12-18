use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const DRIVE_FILE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthClientConfig {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_epoch: u64,
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

fn default_expires_in() -> u64 {
    3600
}

#[derive(Debug, Clone)]
pub struct AuthStore {
    config_dir: PathBuf,
}

impl AuthStore {
    pub fn default_store() -> Option<Self> {
        let config_dir = resolve_config_dir(
            std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        )?;
        Some(Self { config_dir })
    }

    #[cfg(test)]
    pub fn new(config_dir: PathBuf) -> Self {
        Self { config_dir }
    }

    pub fn client_config_path(&self) -> PathBuf {
        self.config_dir.join("gdrive_client.json")
    }

    pub fn tokens_path(&self) -> PathBuf {
        self.config_dir.join("gdrive_tokens.json")
    }

    pub fn is_signed_in(&self) -> bool {
        self.tokens_path().is_file()
    }

    pub fn load_client_config(&self) -> Result<OAuthClientConfig> {
        let env_id = std::env::var("COPITASK_GDRIVE_CLIENT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let env_secret = std::env::var("COPITASK_GDRIVE_CLIENT_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        if let Some(client_id) = env_id {
            return Ok(OAuthClientConfig {
                client_id,
                client_secret: env_secret,
            });
        }

        let path = self.client_config_path();
        if !path.is_file() {
            bail!(
                "Google Drive client config not found. Set COPITASK_GDRIVE_CLIENT_ID or create {}",
                path.display()
            );
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: OAuthClientConfig = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in {}", path.display()))?;
        if cfg.client_id.trim().is_empty() {
            bail!("client_id in {} cannot be empty", path.display());
        }
        Ok(cfg)
    }

    pub fn save_client_config(&self, cfg: &OAuthClientConfig) -> Result<()> {
        if cfg.client_id.trim().is_empty() {
            bail!("client_id cannot be empty");
        }
        fs::create_dir_all(&self.config_dir)
            .with_context(|| format!("failed to create {}", self.config_dir.display()))?;
        let path = self.client_config_path();
        let json = serde_json::to_string_pretty(cfg)?;
        fs::write(&path, json).with_context(|| format!("failed to write {}", path.display()))?;
        restrict_file_permissions(&path);
        Ok(())
    }

    fn ensure_client_config(&self, prompt_if_missing: bool) -> Result<OAuthClientConfig> {
        match self.load_client_config() {
            Ok(cfg) => Ok(cfg),
            Err(err) if prompt_if_missing => {
                println!(
                    "No Google Drive OAuth client configured yet ({}).",
                    self.client_config_path().display()
                );
                print!("Enter Google OAuth Client ID: ");
                std::io::stdout().flush()?;
                let mut id = String::new();
                std::io::stdin().read_line(&mut id)?;
                let client_id = id.trim().to_string();
                if client_id.is_empty() {
                    return Err(err);
                }
                print!("Enter Google OAuth Client Secret (leave blank if none): ");
                std::io::stdout().flush()?;
                let mut secret = String::new();
                std::io::stdin().read_line(&mut secret)?;
                let cfg = OAuthClientConfig {
                    client_id,
                    client_secret: secret.trim().to_string(),
                };
                self.save_client_config(&cfg)?;
                println!("Saved OAuth client config to {}", self.client_config_path().display());
                Ok(cfg)
            }
            Err(err) => Err(err),
        }
    }

    pub fn load_tokens(&self) -> Result<Option<StoredTokens>> {
        let path = self.tokens_path();
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let tokens: StoredTokens = serde_json::from_str(&raw)
            .with_context(|| format!("invalid token JSON in {}", path.display()))?;
        Ok(Some(tokens))
    }

    pub fn save_tokens(&self, tokens: &StoredTokens) -> Result<()> {
        fs::create_dir_all(&self.config_dir)
            .with_context(|| format!("failed to create {}", self.config_dir.display()))?;
        let path = self.tokens_path();
        let json = serde_json::to_string_pretty(tokens)?;
        fs::write(&path, json).with_context(|| format!("failed to write {}", path.display()))?;
        restrict_file_permissions(&path);
        Ok(())
    }

    pub fn logout(&self) -> Result<bool> {
        let path = self.tokens_path();
        if path.is_file() {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Returns a valid access token, refreshing via `refresh_token` if needed.
    pub fn ensure_access_token(&self, client: &Client) -> Result<Option<String>> {
        let Some(tokens) = self.load_tokens()? else {
            return Ok(None);
        };
        let now = now_epoch_secs();
        if tokens.expires_at_epoch > now.saturating_add(60) {
            return Ok(Some(tokens.access_token));
        }

        let cfg = self.load_client_config()?;
        let mut params = vec![
            ("client_id", cfg.client_id.as_str()),
            ("refresh_token", tokens.refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ];
        if !cfg.client_secret.is_empty() {
            params.push(("client_secret", cfg.client_secret.as_str()));
        }

        let resp = client
            .post(GOOGLE_TOKEN_URL)
            .form(&params)
            .send()
            .context("failed to refresh Google Drive access token")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            bail!("token refresh failed ({status}): {body}");
        }

        let parsed: TokenEndpointResponse = resp
            .json()
            .context("invalid token refresh response from Google")?;
        let updated = StoredTokens {
            access_token: parsed.access_token.clone(),
            refresh_token: parsed
                .refresh_token
                .filter(|s| !s.is_empty())
                .unwrap_or(tokens.refresh_token),
            expires_at_epoch: now_epoch_secs().saturating_add(parsed.expires_in),
        };
        self.save_tokens(&updated)?;
        Ok(Some(updated.access_token))
    }

    /// Runs interactive browser OAuth 2.0 PKCE loopback login and persists tokens.
    pub fn interactive_login(
        &self,
        client: &Client,
        print_url_to_stdout: bool,
        prompt_client_config: bool,
    ) -> Result<()> {
        let cfg = self.ensure_client_config(prompt_client_config)?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .context("failed to bind local OAuth callback port")?;
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");

        let verifier = random_urlsafe_token(32);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_urlsafe_token(16);

        let auth_url = format!(
            "{GOOGLE_AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&code_challenge={}&code_challenge_method=S256&state={}",
            url_encode(&cfg.client_id),
            url_encode(&redirect_uri),
            url_encode(DRIVE_FILE_SCOPE),
            url_encode(&challenge),
            url_encode(&state),
        );

        if print_url_to_stdout {
            println!("Open this URL in your browser to sign in to Google Drive:\n{auth_url}");
        }
        let _ = open_browser(&auth_url);

        let code = wait_for_oauth_code(&listener, &state, Duration::from_secs(180))?;

        let mut params = vec![
            ("code", code.as_str()),
            ("client_id", cfg.client_id.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("code_verifier", verifier.as_str()),
            ("grant_type", "authorization_code"),
        ];
        if !cfg.client_secret.is_empty() {
            params.push(("client_secret", cfg.client_secret.as_str()));
        }

        let resp = client
            .post(GOOGLE_TOKEN_URL)
            .form(&params)
            .send()
            .context("failed to exchange OAuth authorization code")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            bail!("OAuth token exchange failed ({status}): {body}");
        }

        let parsed: TokenEndpointResponse = resp
            .json()
            .context("invalid OAuth token response from Google")?;
        let refresh_token = parsed
            .refresh_token
            .filter(|s| !s.is_empty())
            .context("Google did not return a refresh_token; revoke app access and try again")?;

        let tokens = StoredTokens {
            access_token: parsed.access_token,
            refresh_token,
            expires_at_epoch: now_epoch_secs().saturating_add(parsed.expires_in),
        };
        self.save_tokens(&tokens)?;
        Ok(())
    }
}

pub fn resolve_config_dir(xdg_config_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(xdg).join("copitask"));
    }
    if let Some(home_dir) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(home_dir).join(".config").join("copitask"));
    }
    None
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_urlsafe_token(num_bytes: usize) -> String {
    let mut bytes = Vec::with_capacity(num_bytes);
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        ^ ((std::process::id() as u128) << 64);

    if let Ok(mut dev_urandom) = fs::File::open("/dev/urandom") {
        use std::io::Read as _;
        let mut buf = vec![0u8; num_bytes];
        if dev_urandom.read_exact(&mut buf).is_ok() {
            return URL_SAFE_NO_PAD.encode(buf);
        }
    }

    for i in 0..num_bytes {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407 ^ i as u128);
        bytes.push((seed >> 56) as u8);
    }
    URL_SAFE_NO_PAD.encode(bytes)
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

fn url_decode(input: &str) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let raw = input.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let Ok(hex_str) = std::str::from_utf8(&raw[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            bytes.push(val);
            i += 3;
            continue;
        }
        if raw[i] == b'+' {
            bytes.push(b' ');
        } else {
            bytes.push(raw[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn wait_for_oauth_code(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String> {
    listener.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + timeout;

    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut reader = BufReader::new(&stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line)?;

                let target = request_line.split_whitespace().nth(1).unwrap_or("");
                let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
                let mut code = None;
                let mut state = None;
                let mut error = None;

                for pair in query.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        match k {
                            "code" => code = Some(url_decode(v)),
                            "state" => state = Some(url_decode(v)),
                            "error" => error = Some(url_decode(v)),
                            _ => {}
                        }
                    }
                }

                let (status_line, body, result) = if let Some(err) = error {
                    (
                        "HTTP/1.1 400 Bad Request",
                        format!("<html><body><h3>Google Drive sign-in failed: {err}</h3></body></html>"),
                        Err(anyhow::anyhow!("Google OAuth error: {err}")),
                    )
                } else if state.as_deref() != Some(expected_state) {
                    (
                        "HTTP/1.1 400 Bad Request",
                        "<html><body><h3>Invalid OAuth state.</h3></body></html>".to_string(),
                        Err(anyhow::anyhow!("OAuth state mismatch")),
                    )
                } else if let Some(c) = code {
                    (
                        "HTTP/1.1 200 OK",
                        "<html><body><h3>copitask signed in to Google Drive!</h3><p>You can close this tab and return to your terminal.</p></body></html>".to_string(),
                        Ok(c),
                    )
                } else {
                    (
                        "HTTP/1.1 400 Bad Request",
                        "<html><body><h3>Missing authorization code.</h3></body></html>".to_string(),
                        Err(anyhow::anyhow!("missing authorization code in OAuth callback")),
                    )
                };

                let response = format!(
                    "{status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                return result;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    bail!("Timed out waiting for Google Drive OAuth callback");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn open_browser(url: &str) -> Result<()> {
    if let Ok(browser) = std::env::var("BROWSER") {
        let mut parts = browser.split_whitespace();
        if let Some(bin) = parts.next() {
            let mut cmd = Command::new(bin);
            cmd.args(parts)
                .arg(url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if cmd.spawn().is_ok() {
                return Ok(());
            }
        }
    }

    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("open", &[])];
    #[cfg(not(target_os = "macos"))]
    let candidates: &[(&str, &[&str])] = &[("xdg-open", &[]), ("gio", &["open"])];

    for (bin, args) in candidates {
        if Command::new(bin)
            .args(*args)
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
    }
    bail!("could not launch web browser automatically")
}

#[cfg(unix)]
fn restrict_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_file_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "copitask_auth_test_{prefix}_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn resolves_config_dir_and_persists_tokens() {
        assert_eq!(
            resolve_config_dir(Some("/xdg/cfg"), Some("/home/u")),
            Some(PathBuf::from("/xdg/cfg/copitask"))
        );
        assert_eq!(
            resolve_config_dir(None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.config/copitask"))
        );

        let tmp = TempDir::new("tokens");
        let store = AuthStore::new(tmp.path.clone());
        assert!(!store.is_signed_in());
        assert!(store.load_tokens().unwrap().is_none());

        let client_cfg = OAuthClientConfig {
            client_id: "test-client.apps.googleusercontent.com".to_string(),
            client_secret: "test-secret".to_string(),
        };
        store.save_client_config(&client_cfg).unwrap();
        assert!(store.client_config_path().is_file());
        if std::env::var("COPITASK_GDRIVE_CLIENT_ID").is_err() {
            let loaded_cfg = store.load_client_config().unwrap();
            assert_eq!(loaded_cfg.client_id, client_cfg.client_id);
            assert_eq!(loaded_cfg.client_secret, client_cfg.client_secret);
        }

        let tokens = StoredTokens {
            access_token: "acc".to_string(),
            refresh_token: "ref".to_string(),
            expires_at_epoch: u64::MAX,
        };
        store.save_tokens(&tokens).unwrap();
        assert!(store.is_signed_in());

        let loaded = store.load_tokens().unwrap().unwrap();
        assert_eq!(loaded.access_token, "acc");
        assert_eq!(loaded.refresh_token, "ref");

        let client = Client::new();
        assert_eq!(
            store.ensure_access_token(&client).unwrap(),
            Some("acc".to_string())
        );

        assert!(store.logout().unwrap());
        assert!(!store.is_signed_in());
        assert!(!store.logout().unwrap());
    }
}
