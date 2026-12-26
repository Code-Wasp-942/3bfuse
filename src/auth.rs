use crate::config::{AppPaths, write_private_file};
use crate::i18n::I18n;
use anyhow::Context as _;
use base64::Engine as _;
use cookie_store::{CookieStore, RawCookie};
use parking_lot::RwLock;
use pkcs8::DecodePublicKey as _;
use rand::Rng as _;
use reqwest::header::HeaderValue;
use rsa::{Pkcs1v15Encrypt, RsaPublicKey, rand_core::OsRng};
use serde::Deserialize;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use url::Url;

pub const KEYRING_SERVICE: &str = "com.3bfuse.cli";
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36";

const IAAA_OAUTH_PAGE: &str = "https://iaaa.pku.edu.cn/iaaa/oauth.jsp";
const IAAA_PUBKEY: &str = "https://iaaa.pku.edu.cn/iaaa/getPublicKey.do";
const IAAA_OAUTH_LOGIN: &str = "https://iaaa.pku.edu.cn/iaaa/oauthlogin.do";
const IAAA_IS_MOBILE: &str = "https://iaaa.pku.edu.cn/iaaa/isMobileAuthen.do";
const CAMPUS_LOGIN_REDIR: &str =
    "http://course.pku.edu.cn/webapps/bb-sso-BBLEARN/execute/authValidate/campusLogin";
const CAMPUS_LOGIN_HTTPS: &str =
    "https://course.pku.edu.cn/webapps/bb-sso-BBLEARN/execute/authValidate/campusLogin";
const PORTAL_FRAMESET: &str = "https://course.pku.edu.cn/webapps/portal/frameset.jsp";

#[derive(Debug, Default)]
pub struct PersistentCookieJar {
    store: RwLock<CookieStore>,
}

impl PersistentCookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_from_file(&self, path: &std::path::Path) -> anyhow::Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let data = fs::read(path).with_context(|| format!("read cookies {}", path.display()))?;
        let loaded = cookie_store::serde::json::load_all(Cursor::new(data))
            .map_err(|e| anyhow::anyhow!("parse cookies {}: {e}", path.display()))?;
        *self.store.write() = loaded;
        Ok(true)
    }

    pub fn save_to_file(&self, path: &std::path::Path) -> anyhow::Result<()> {
        let mut buf = Vec::new();
        {
            let guard = self.store.read();
            cookie_store::serde::json::save_incl_expired_and_nonpersistent(&guard, &mut buf)
                .map_err(|e| anyhow::anyhow!("serialize cookies: {e}"))?;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_private_file(path, &buf)
            .with_context(|| format!("write cookies {}", path.display()))?;
        Ok(())
    }

    pub fn clear(&self) {
        *self.store.write() = CookieStore::default();
    }
}

impl reqwest::cookie::CookieStore for PersistentCookieJar {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut guard = self.store.write();
        for header in cookie_headers {
            if let Ok(s) = header.to_str()
                && let Ok(raw) = RawCookie::parse(s.to_owned())
            {
                let _ = guard.insert_raw(&raw, url);
            }
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let guard = self.store.read();
        let joined = guard
            .get_request_values(url)
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        if joined.is_empty() {
            None
        } else {
            HeaderValue::from_str(&joined).ok()
        }
    }
}

pub fn store_password(username: &str, password: &str) -> anyhow::Result<()> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, username).context("open macOS Keychain entry")?;
    entry
        .set_password(password)
        .context("save password to macOS Keychain")?;
    Ok(())
}

pub fn load_password(username: &str) -> anyhow::Result<Option<String>> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, username).context("open macOS Keychain entry")?;
    match entry.get_password() {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("read password from macOS Keychain: {e}")),
    }
}

pub fn delete_password(username: &str) -> anyhow::Result<()> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, username).context("open macOS Keychain entry")?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(anyhow::anyhow!("delete password from macOS Keychain: {e}")),
    }
}

#[derive(Debug, Clone)]
pub struct AuthError {
    pub code: Option<String>,
    pub message: String,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(code) = &self.code {
            write!(f, "[{code}] {}", self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for AuthError {}

#[derive(Default)]
struct ReauthState {
    last_success: Option<Instant>,
    blocked_until: Option<Instant>,
}

pub struct AuthManager {
    pub http: reqwest::Client,
    pub cookies: Arc<PersistentCookieJar>,
    cookies_path: PathBuf,
    username: RwLock<Option<String>>,
    reauth_lock: Mutex<ReauthState>,
    i18n: I18n,
}

impl AuthManager {
    pub fn new(paths: &AppPaths, username: Option<String>, i18n: I18n) -> anyhow::Result<Self> {
        let cookies = Arc::new(PersistentCookieJar::new());
        let cookies_path = paths.cookies_file();
        if let Err(e) = cookies.load_from_file(&cookies_path) {
            log::warn!("failed to load saved cookies: {e}");
        }

        let http = reqwest::Client::builder()
            .cookie_provider(cookies.clone())
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .build()
            .context("build HTTP client with native-tls")?;

        Ok(Self {
            http,
            cookies,
            cookies_path,
            username: RwLock::new(username),
            reauth_lock: Mutex::new(ReauthState::default()),
            i18n,
        })
    }

    pub fn set_username(&self, username: Option<String>) {
        *self.username.write() = username;
    }

    pub fn username(&self) -> Option<String> {
        self.username.read().clone()
    }

    pub async fn requires_otp(&self, username: &str) -> anyhow::Result<bool> {
        let rand_val: f64 = rand::rng().random();
        let rand_str = format!("{rand_val:.16}");
        let res = self
            .http
            .get(IAAA_IS_MOBILE)
            .query(&[
                ("appId", "blackboard"),
                ("userName", username),
                ("_rand", rand_str.as_str()),
            ])
            .send()
            .await
            .context("query IAAA mobile auth mode")?;

        let body = res.text().await?;
        #[derive(Deserialize)]
        struct ErrResp {
            errors: Option<IaaaErrorDto>,
            #[serde(rename = "authenMode")]
            authen_mode: Option<String>,
        }
        let parsed: ErrResp = serde_json::from_str(&body).unwrap_or(ErrResp {
            errors: None,
            authen_mode: None,
        });
        if let Some(err) = parsed.errors {
            return Err(self.map_iaaa_error(err.code, err.msg).into());
        }
        Ok(parsed.authen_mode.as_deref() == Some("OTP"))
    }

    pub async fn login(
        &self,
        username: &str,
        password: &str,
        otp_code: &str,
        rand_code: &str,
    ) -> anyhow::Result<()> {
        let trimmed = username.trim();
        anyhow::ensure!(
            !trimmed.is_empty() && !password.is_empty(),
            "empty credentials"
        );

        // 1. Prime IAAA session cookie.
        let oauth_url = Url::parse_with_params(
            IAAA_OAUTH_PAGE,
            &[
                ("appID", "blackboard"),
                ("appName", "1"),
                ("redirectUrl", CAMPUS_LOGIN_REDIR),
            ],
        )?;
        let _ = self.http.get(oauth_url.clone()).send().await;

        // 2. Fetch RSA public key.
        let key_res = self
            .http
            .get(IAAA_PUBKEY)
            .header("X-Requested-With", "XMLHttpRequest")
            .send()
            .await
            .context("fetch IAAA public key")?;
        anyhow::ensure!(
            key_res.status().is_success(),
            "IAAA public key HTTP {}",
            key_res.status()
        );
        #[derive(Deserialize)]
        struct PubKeyDto {
            success: bool,
            key: String,
            version: Option<String>,
        }
        let key_dto: PubKeyDto = key_res.json().await.context("decode IAAA public key")?;
        anyhow::ensure!(key_dto.success, "IAAA public key returned success=false");

        let encrypted = encrypt_password(&key_dto.key, password)?;

        // 3. Exchange credentials for one-time token.
        let mut fields: Vec<(&str, String)> = vec![
            ("appid", "blackboard".to_string()),
            ("userName", trimmed.to_string()),
            ("password", encrypted),
        ];
        if let Some(v) = key_dto.version
            && !v.is_empty()
        {
            fields.push(("keyVersion", v));
        }
        fields.extend([
            ("randCode", rand_code.to_string()),
            ("smsCode", String::new()),
            ("otpCode", otp_code.to_string()),
            ("remTrustChk", "false".to_string()),
            ("redirUrl", CAMPUS_LOGIN_REDIR.to_string()),
        ]);

        let login_res = self
            .http
            .post(IAAA_OAUTH_LOGIN)
            .header("Origin", "https://iaaa.pku.edu.cn")
            .header("Referer", oauth_url.as_str())
            .form(&fields)
            .send()
            .await
            .context("submit IAAA login")?;
        anyhow::ensure!(
            login_res.status().is_success(),
            "IAAA login HTTP {}",
            login_res.status()
        );

        #[derive(Deserialize)]
        struct LoginDto {
            success: bool,
            token: Option<String>,
            errors: Option<IaaaErrorDto>,
        }
        let login_dto: LoginDto = login_res
            .json()
            .await
            .context("decode IAAA login response")?;
        let token = match (login_dto.success, login_dto.token) {
            (true, Some(tok)) if !tok.is_empty() => tok,
            _ => {
                let err = login_dto.errors.unwrap_or_default();
                return Err(self.map_iaaa_error(err.code, err.msg).into());
            }
        };

        // 4. Complete Blackboard SSO handshake.
        let rand_val: f64 = rand::rng().random();
        let rand_str = format!("{rand_val:.16}");
        let sso_res = self
            .http
            .get(CAMPUS_LOGIN_HTTPS)
            .query(&[("rand", rand_str.as_str()), ("token", token.as_str())])
            .send()
            .await
            .context("complete Blackboard SSO campusLogin")?;
        anyhow::ensure!(
            sso_res.status().is_success(),
            "Blackboard campusLogin HTTP {}",
            sso_res.status()
        );

        // 5. Warm up portal frameset so Blackboard issues path-scoped REST session cookies.
        let _ = self.http.get(PORTAL_FRAMESET).send().await;

        self.set_username(Some(trimmed.to_string()));
        if let Err(e) = self.cookies.save_to_file(&self.cookies_path) {
            log::warn!("failed to persist cookies: {e}");
        }
        Ok(())
    }

    /// Single-flight background re-authentication using macOS Keychain credentials.
    /// Prevents thundering-herd logins and respects IAAA E21 rate-limit backoff.
    pub async fn try_reauth(&self) -> anyhow::Result<()> {
        let mut state = self.reauth_lock.lock().await;
        let now = Instant::now();

        if let Some(last) = state.last_success
            && now.duration_since(last) < Duration::from_secs(15)
        {
            return Ok(());
        }
        if let Some(until) = state.blocked_until
            && now < until
        {
            let rem = until.duration_since(now).as_secs();
            anyhow::bail!("re-authentication cooling down ({rem}s remaining)");
        }

        let Some(username) = self.username() else {
            anyhow::bail!(
                "{}",
                self.i18n.t(
                    "not logged in; run `3bfuse login` first",
                    "尚未登录，请先运行 `3bfuse login`"
                )
            );
        };

        let Some(password) = load_password(&username)? else {
            anyhow::bail!(
                "{}",
                self.i18n.t(
                    "no password found in macOS Keychain; run `3bfuse login`",
                    "macOS 钥匙串中未找到密码，请运行 `3bfuse login`"
                )
            );
        };

        log::info!("Blackboard session expired; re-authenticating via IAAA");
        match self.login(&username, &password, "", "").await {
            Ok(()) => {
                state.last_success = Some(Instant::now());
                state.blocked_until = None;
                Ok(())
            }
            Err(e) => {
                if let Some(auth_err) = e.downcast_ref::<AuthError>() {
                    if auth_err.code.as_deref() == Some("E21") {
                        state.blocked_until = Some(Instant::now() + Duration::from_secs(30 * 60));
                    } else {
                        state.blocked_until = Some(Instant::now() + Duration::from_secs(60));
                    }
                } else {
                    state.blocked_until = Some(Instant::now() + Duration::from_secs(60));
                }
                Err(e)
            }
        }
    }

    pub fn clear_session(&self) -> anyhow::Result<()> {
        self.cookies.clear();
        if self.cookies_path.exists() {
            let _ = fs::remove_file(&self.cookies_path);
        }
        if let Some(username) = self.username() {
            let _ = delete_password(&username);
        }
        self.set_username(None);
        Ok(())
    }

    fn map_iaaa_error(&self, code: Option<String>, msg: Option<String>) -> AuthError {
        let friendly = match code.as_deref() {
            Some("E21") => self
                .i18n
                .t(
                    "Too many login attempts (IAAA rate limit). Please retry in 30 minutes.",
                    "登录尝试过于频繁（IAAA 限频），请半小时后再试。",
                )
                .to_string(),
            Some("E01") => self
                .i18n
                .t("Invalid username or password.", "学号或密码错误。")
                .to_string(),
            Some("E02") => self
                .i18n
                .t(
                    "Account is not activated on IAAA.",
                    "账号尚未在 IAAA 激活。",
                )
                .to_string(),
            Some("E03") => self
                .i18n
                .t(
                    "Graphical CAPTCHA required; pass --rand-code or retry later.",
                    "需要图形验证码，请使用 --rand-code 或稍后重试。",
                )
                .to_string(),
            Some("E04") => self
                .i18n
                .t(
                    "SMS verification required; please sign in on the web first.",
                    "需要短信验证码，请先前往网页完成登录。",
                )
                .to_string(),
            Some("E05") => self
                .i18n
                .t(
                    "OTP token code required or incorrect; pass --otp-code.",
                    "需要手机令牌验证码或验证码错误，请使用 --otp-code。",
                )
                .to_string(),
            _ => msg.filter(|m| !m.trim().is_empty()).unwrap_or_else(|| {
                self.i18n
                    .t("IAAA login failed.", "IAAA 登录失败。")
                    .to_string()
            }),
        };
        AuthError {
            code,
            message: friendly,
        }
    }
}

#[derive(Deserialize, Default)]
struct IaaaErrorDto {
    code: Option<String>,
    msg: Option<String>,
}

pub fn encrypt_password(pubkey_pem: &str, password: &str) -> anyhow::Result<String> {
    let key = RsaPublicKey::from_public_key_pem(pubkey_pem)
        .map_err(|e| anyhow::anyhow!("invalid IAAA RSA public key PEM: {e}"))?;
    let mut rng = OsRng;
    let encrypted = key
        .encrypt(&mut rng, Pkcs1v15Encrypt, password.as_bytes())
        .map_err(|e| anyhow::anyhow!("RSA PKCS#1 v1.5 encryption failed: {e}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(encrypted))
}
