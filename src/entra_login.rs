//! Microsoft Entra ID sign-in for Entra-joined Windows PCs (RDS AAD / RDSAAD).

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ironrdp::client::entra::{EntraAuthSession, EntraPopKey, RdpResource};
use rand::random;
use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use url::Url;
use zeroize::Zeroizing;

/// Microsoft Remote Desktop / FreeRDP public client used for `ms-device-service` RDP tokens.
pub const MS_RDP_CLIENT_ID: &str = "a85cf173-4192-42f8-81fa-777a763e6e2c";
/// Registered redirect URI on Microsoft's first-party Remote Desktop app (`a85cf173-...`).
/// Opt-in via `LINUXRDP_ENTRA_USE_CUSTOM_SCHEME=1` (desktop/macOS scheme handler).
/// Default sign-in uses `http://localhost:<port>` so the browser can show a finished page.
pub const CUSTOM_SCHEME_REDIRECT_URI: &str = "msauth.com.microsoft.rdc.macos://auth";
const CUSTOM_SCHEME_PREFIX: &str = "msauth.com.microsoft.rdc.macos://";
const AUTHORITY: &str = "https://login.microsoftonline.com/common";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_AUTHORITY_RESPONSE_SIZE: usize = 64 * 1024;
const MAX_CALLBACK_URI_SIZE: usize = 16 * 1024;

const LOOPBACK_SUCCESS_HTML: &str = "\
HTTP/1.1 200 OK\r\n\
Content-Type: text/html; charset=utf-8\r\n\
Connection: close\r\n\
\r\n\
<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Signed in</title></head>\
<body style=\"font-family:system-ui,sans-serif;padding:2rem;text-align:center\">\
<h2>Sign-in complete</h2>\
<p>You can close this tab and return to LinuxRDP.</p>\
<script>setTimeout(function(){window.close()},400);</script>\
</body></html>";

const LOOPBACK_FAILURE_HTML: &str = "\
HTTP/1.1 400 Bad Request\r\n\
Content-Type: text/html; charset=utf-8\r\n\
Connection: close\r\n\
\r\n\
<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Sign-in failed</title></head>\
<body style=\"font-family:system-ui,sans-serif;padding:2rem;text-align:center\">\
<h2>Sign-in failed</h2>\
<p>Close this tab and return to LinuxRDP to try again.</p>\
</body></html>";

/// True when a CLI argument is an Entra OAuth redirect meant for a running LinuxRDP instance.
pub fn is_oauth_callback_uri(arg: &str) -> bool {
    arg.len() >= CUSTOM_SCHEME_PREFIX.len()
        && arg[..CUSTOM_SCHEME_PREFIX.len()].eq_ignore_ascii_case(CUSTOM_SCHEME_PREFIX)
}

/// Forward an incoming custom-scheme OAuth callback URI to the running LinuxRDP instance.
#[cfg(unix)]
pub fn forward_callback_uri(uri: &str) -> anyhow::Result<()> {
    let path = callback_socket_path()?;
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("connect to LinuxRDP OAuth callback socket ({})", path.display()))?;
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    stream.write_all(uri.as_bytes()).context("write OAuth callback URI")?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

#[cfg(not(unix))]
pub fn forward_callback_uri(_uri: &str) -> anyhow::Result<()> {
    bail!("custom-scheme OAuth callback handoff is only supported on Unix")
}

fn callback_socket_path() -> anyhow::Result<PathBuf> {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(runtime_dir).join("linuxrdp-oauth.sock"));
    }
    let data_dir = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share"))
        })
        .context("cannot determine XDG_RUNTIME_DIR or HOME for OAuth callback socket")?;
    let dir = data_dir.join("linuxrdp");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join("oauth.sock"))
}

#[cfg(unix)]
struct SocketGuard(PathBuf);

#[cfg(unix)]
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn client_id() -> String {
    std::env::var("LINUXRDP_ENTRA_CLIENT_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| MS_RDP_CLIENT_ID.to_owned())
}

fn configured_loopback_port() -> u16 {
    std::env::var("LINUXRDP_ENTRA_REDIRECT_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(0)
}

fn prefer_custom_scheme() -> bool {
    matches!(
        std::env::var("LINUXRDP_ENTRA_USE_CUSTOM_SCHEME")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Short hostname as stored in Entra (not an IP address).
pub fn normalize_hostname(host: &str) -> anyhow::Result<String> {
    let trimmed = host.trim();
    ensure!(!trimmed.is_empty(), "host is empty");
    ensure!(!host_looks_like_ip(trimmed), "Entra RDP requires the PC hostname, not an IP address");
    let short = trimmed.split('.').next().unwrap_or(trimmed).to_owned();
    Ok(short)
}

pub fn host_looks_like_ip(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok()
}

/// Interactive sign-in (browser). Defaults to `http://localhost:<port>` so Microsoft redirects
/// into a page LinuxRDP serves (“Sign-in complete”). Set `LINUXRDP_ENTRA_USE_CUSTOM_SCHEME=1`
/// to use `msauth.com.microsoft.rdc.macos://auth` instead. Optional fixed port via
/// `LINUXRDP_ENTRA_REDIRECT_PORT`.
pub async fn sign_in(
    hostname: &str,
    login_hint: Option<&str>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<EntraAuthSession> {
    let host = normalize_hostname(hostname)?;
    let resource_uri = RdpResource::HostName(host).uri()?;
    let key = tokio::task::spawn_blocking(EntraPopKey::generate)
        .await
        .context("join Entra PoP key generation")??;
    let req_cnf = key.req_cnf()?;
    let http = entra_http_client()?;
    let cid = client_id();

    let token = if prefer_custom_scheme() {
        #[cfg(unix)]
        {
            acquire_custom_scheme(&http, &cid, &resource_uri, &req_cnf, login_hint, cancel).await?
        }
        #[cfg(not(unix))]
        {
            bail!("custom-scheme Entra sign-in is only supported on Unix; unset LINUXRDP_ENTRA_USE_CUSTOM_SCHEME")
        }
    } else {
        acquire_loopback(
            &http,
            &cid,
            configured_loopback_port(),
            &resource_uri,
            &req_cnf,
            login_hint,
            cancel,
        )
        .await?
    };
    session_from_token(token, key, resource_uri)
}

fn session_from_token(
    token: TokenResponse,
    key: EntraPopKey,
    resource_uri: String,
) -> anyhow::Result<EntraAuthSession> {
    let expires_in = validate_pop_token(&token, &resource_uri)?;
    EntraAuthSession::from_pop_token(token.access_token, expires_in, key, resource_uri, None)
}

fn build_authorize_url(
    cid: &str,
    redirect_uri: &str,
    resource_uri: &str,
    state: &str,
    code_challenge: &str,
    login_hint: Option<&str>,
) -> anyhow::Result<Url> {
    let mut auth_url = Url::parse(&format!("{AUTHORITY}/oauth2/v2.0/authorize"))?;
    {
        let mut query = auth_url.query_pairs_mut();
        query
            .append_pair("client_id", cid)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_mode", "query")
            .append_pair("scope", resource_uri)
            .append_pair("state", state)
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256");
        if let Some(hint) = login_hint.filter(|value| !value.is_empty()) {
            query.append_pair("login_hint", hint);
        }
    }
    Ok(auth_url)
}

fn parse_callback_query(callback: &Url) -> (Option<String>, Option<String>, Option<String>) {
    let mut code = None;
    let mut returned_state = None;
    let mut oauth_error = None;
    let mut oauth_desc = None;
    for (key, value) in callback.query_pairs() {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => returned_state = Some(value.into_owned()),
            "error" => oauth_error = Some(value.into_owned()),
            "error_description" => oauth_desc = Some(value.into_owned()),
            _ => {}
        }
    }
    let combined_err = oauth_error.map(|e| match oauth_desc {
        Some(desc) if !desc.is_empty() => format!("{e}: {desc}"),
        _ => e,
    });
    (code, returned_state, combined_err)
}

#[cfg(unix)]
async fn acquire_custom_scheme(
    http: &reqwest::Client,
    cid: &str,
    resource_uri: &str,
    req_cnf: &str,
    login_hint: Option<&str>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<TokenResponse> {
    use std::os::unix::fs::PermissionsExt as _;

    let sock_path = callback_socket_path()?;
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("bind OAuth callback socket at {}", sock_path.display()))?;
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    let _guard = SocketGuard(sock_path);

    let state = URL_SAFE_NO_PAD.encode(random::<[u8; 32]>());
    let code_verifier = Zeroizing::new(URL_SAFE_NO_PAD.encode(random::<[u8; 32]>()));
    let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));

    let auth_url = build_authorize_url(
        cid,
        CUSTOM_SCHEME_REDIRECT_URI,
        resource_uri,
        &state,
        &code_challenge,
        login_hint,
    )?;

    open_browser(auth_url.as_str())?;
    tracing::info!(
        redirect_uri = CUSTOM_SCHEME_REDIRECT_URI,
        "Waiting for Microsoft sign-in in the browser (custom URI callback)"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let (code, returned_state, oauth_error) = loop {
        if *cancel.borrow() {
            bail!("Microsoft sign-in cancelled");
        }
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .context("timed out waiting for Microsoft sign-in (five minutes)")?;
        let (mut stream, _) = tokio::select! {
            _ = cancel.changed() => {
                bail!("Microsoft sign-in cancelled");
            }
            res = tokio::time::timeout(remaining, listener.accept()) => {
                res.context("timed out waiting for Microsoft sign-in (five minutes)")?
                    .context("accept OAuth custom-scheme callback")?
            }
        };

        let mut buf = Vec::with_capacity(2048);
        let read_res = tokio::time::timeout(HTTP_TIMEOUT, async {
            let mut chunk = [0u8; 1024];
            while buf.len() < MAX_CALLBACK_URI_SIZE {
                let n = stream.read(&mut chunk).await.context("read OAuth callback URI")?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if read_res.is_err() || buf.is_empty() {
            continue;
        }
        let uri_str = String::from_utf8_lossy(&buf).trim().to_owned();
        let Ok(callback) = Url::parse(&uri_str) else {
            tracing::warn!("Ignoring malformed OAuth callback URI");
            continue;
        };
        break parse_callback_query(&callback);
    };

    if let Some(error) = oauth_error {
        bail!("Microsoft sign-in failed: {error}");
    }
    let code = code.context("Microsoft sign-in did not return an authorization code")?;
    ensure!(
        returned_state.as_deref() == Some(state.as_str()),
        "Microsoft sign-in state mismatch (possible CSRF)"
    );

    exchange_code(
        http,
        cid,
        &code,
        resource_uri,
        CUSTOM_SCHEME_REDIRECT_URI,
        &code_verifier,
        req_cnf,
    )
    .await
}

async fn acquire_loopback(
    http: &reqwest::Client,
    cid: &str,
    bind_port: u16,
    resource_uri: &str,
    req_cnf: &str,
    login_hint: Option<&str>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<TokenResponse> {
    let v4_listener = TcpListener::bind(("127.0.0.1", bind_port))
        .await
        .context("bind loopback OAuth redirect listener")?;
    let port = v4_listener.local_addr()?.port();
    let v6_listener = TcpListener::bind(("::1", port)).await.ok();
    let redirect_uri = format!("http://localhost:{port}");

    let state = URL_SAFE_NO_PAD.encode(random::<[u8; 32]>());
    let code_verifier = Zeroizing::new(URL_SAFE_NO_PAD.encode(random::<[u8; 32]>()));
    let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));

    let auth_url = build_authorize_url(
        cid,
        &redirect_uri,
        resource_uri,
        &state,
        &code_challenge,
        login_hint,
    )?;

    open_browser(auth_url.as_str())?;
    tracing::info!(%redirect_uri, "Waiting for Microsoft sign-in in the browser");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let (code, returned_state, oauth_error) = loop {
        if *cancel.borrow() {
            bail!("Microsoft sign-in cancelled");
        }
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .context("timed out waiting for Microsoft sign-in (five minutes)")?;
        let accept_fut = async {
            match &v6_listener {
                Some(v6) => {
                    tokio::select! {
                        res = v4_listener.accept() => res,
                        res = v6.accept() => res,
                    }
                }
                None => v4_listener.accept().await,
            }
        };
        let (mut socket, _) = tokio::select! {
            _ = cancel.changed() => {
                bail!("Microsoft sign-in cancelled");
            }
            res = tokio::time::timeout(remaining, accept_fut) => {
                res.context("timed out waiting for Microsoft sign-in (five minutes)")?
                    .context("accept OAuth redirect")?
            }
        };

        let mut req_buf = Vec::with_capacity(8192);
        let mut header_complete = false;
        let read_res = tokio::time::timeout(HTTP_TIMEOUT, async {
            let mut chunk = [0u8; 2048];
            while req_buf.len() < 16_384 {
                let n = socket.read(&mut chunk).await.context("read OAuth redirect")?;
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
                if req_buf.windows(4).any(|window| window == b"\r\n\r\n") {
                    header_complete = true;
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if read_res.is_err() || !header_complete {
            continue;
        }

        let req_str = String::from_utf8_lossy(&req_buf);
        let request_line = req_str.lines().next().unwrap_or("");
        let path_and_query = request_line.split_whitespace().nth(1).unwrap_or("/");
        if path_and_query.starts_with("/favicon") {
            let _ = socket
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            let _ = socket.shutdown().await;
            continue;
        }
        let callback = Url::parse(&format!("http://localhost{path_and_query}"))?;
        let (code, returned_state, combined_err) = parse_callback_query(&callback);

        let html = if combined_err.is_some() || code.is_none() {
            LOOPBACK_FAILURE_HTML
        } else {
            LOOPBACK_SUCCESS_HTML
        };
        let _ = socket.write_all(html.as_bytes()).await;
        let _ = socket.shutdown().await;

        break (code, returned_state, combined_err);
    };

    if let Some(error) = oauth_error {
        bail!("Microsoft sign-in failed: {error}");
    }
    let code = code.context("Microsoft sign-in did not return an authorization code")?;
    ensure!(
        returned_state.as_deref() == Some(state.as_str()),
        "Microsoft sign-in state mismatch (possible CSRF)"
    );

    exchange_code(http, cid, &code, resource_uri, &redirect_uri, &code_verifier, req_cnf).await
}

#[allow(dead_code)]
async fn acquire_device_code(
    http: &reqwest::Client,
    resource_uri: &str,
    req_cnf: &str,
) -> anyhow::Result<TokenResponse> {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("client_id", MS_RDP_CLIENT_ID)
        .append_pair("scope", resource_uri);
    let response = http
        .post(format!("{AUTHORITY}/oauth2/v2.0/devicecode"))
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form.finish().into_bytes())
        .send()
        .await
        .context("request Entra device code")?;
    let status = response.status();
    let bytes = response.bytes().await?;
    ensure!(
        status.is_success(),
        "device code request failed (HTTP {status}): {}",
        String::from_utf8_lossy(&bytes)
    );
    let device: DeviceCodeResponse = serde_json::from_slice(&bytes).context("decode device code response")?;
    eprintln!("{}", device.message);
    open_browser(&device.verification_uri)?;

    let mut interval = Duration::from_secs(device.interval.max(5));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(device.expires_in.max(60));

    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(interval).await;
        let mut poll = url::form_urlencoded::Serializer::new(String::new());
        poll.append_pair("client_id", MS_RDP_CLIENT_ID)
            .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:device_code")
            .append_pair("device_code", &device.device_code)
            .append_pair("req_cnf", req_cnf)
            .append_pair("token_type", "pop");
        let response = http
            .post(format!("{AUTHORITY}/oauth2/v2.0/token"))
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(poll.finish().into_bytes())
            .send()
            .await
            .context("poll Entra device code")?;
        if response.status().is_success() {
            let body = authority_body(response).await?;
            return serde_json::from_slice(&body).context("decode Entra token");
        }
        let body = read_bounded_body(response).await?;
        if let Ok(error) = serde_json::from_slice::<OAuthErrorResponse>(&body) {
            match error.error.as_str() {
                "authorization_pending" => continue,
                "slow_down" => {
                    interval += Duration::from_secs(5);
                    continue;
                }
                _ => {
                    bail!(
                        "Microsoft sign-in failed ({}): {}",
                        error.error,
                        error.error_description.unwrap_or_default()
                    );
                }
            }
        }
        bail!(
            "device code polling failed: {}",
            String::from_utf8_lossy(&body)
        );
    }
    bail!("Microsoft sign-in timed out waiting for device code approval");
}

async fn exchange_code(
    http: &reqwest::Client,
    cid: &str,
    code: &str,
    resource_uri: &str,
    redirect_uri: &str,
    code_verifier: &str,
    req_cnf: &str,
) -> anyhow::Result<TokenResponse> {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("client_id", cid)
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("scope", resource_uri)
        .append_pair("req_cnf", req_cnf)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_verifier", code_verifier);
    let response = http
        .post(format!("{AUTHORITY}/oauth2/v2.0/token"))
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form.finish().into_bytes())
        .send()
        .await
        .context("exchange Entra authorization code")?;
    let body = authority_body(response).await?;
    serde_json::from_slice(&body).context("decode Entra token response")
}

fn validate_pop_token(token: &TokenResponse, expected_resource_uri: &str) -> anyhow::Result<Duration> {
    ensure!(
        token.token_type.eq_ignore_ascii_case("pop"),
        "Microsoft did not return a PoP RDP token (got {})",
        token.token_type
    );
    ensure!(!token.access_token.is_empty(), "Microsoft returned an empty access token");
    ensure!(token.expires_in > 0, "Microsoft returned an expired access token");
    if let Some(scope) = &token.scope {
        ensure!(
            scope
                .split_whitespace()
                .any(|granted| granted.eq_ignore_ascii_case(expected_resource_uri)),
            "token scope did not include the RDP resource"
        );
    }
    Ok(Duration::from_secs(token.expires_in))
}

fn entra_http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("create Entra HTTP client")
}

async fn read_bounded_body(mut response: reqwest::Response) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    if let Some(length) = response.content_length() {
        ensure!(
            usize::try_from(length).is_ok_and(|length| length <= MAX_AUTHORITY_RESPONSE_SIZE),
            "Entra response too large"
        );
    }
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.context("read Entra response")? {
        ensure!(
            body.len().saturating_add(chunk.len()) <= MAX_AUTHORITY_RESPONSE_SIZE,
            "Entra response too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn authority_body(response: reqwest::Response) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let status = response.status();
    let body = read_bounded_body(response).await?;
    if !status.is_success() {
        if let Ok(err) = serde_json::from_slice::<OAuthErrorResponse>(&body) {
            bail!(
                "Entra token error ({}): {}",
                err.error,
                err.error_description.unwrap_or_default()
            );
        }
        bail!("Entra authority returned HTTP {status}");
    }
    Ok(body)
}

fn open_browser(url: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .context("open browser")?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn().context("open browser")?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(url).spawn().context("open browser")?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: u64,
    scope: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct DeviceCodeResponse {
    message: String,
    device_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct OAuthErrorResponse {
    error: String,
    error_description: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_custom_scheme_callback_uri() {
        assert!(is_oauth_callback_uri(
            "msauth.com.microsoft.rdc.macos://auth/?code=abc&state=xyz"
        ));
        assert!(is_oauth_callback_uri(
            "MSAUTH.COM.MICROSOFT.RDC.MACOS://auth?code=1"
        ));
        assert!(!is_oauth_callback_uri("https://example.com"));
        assert!(!is_oauth_callback_uri("--help"));
    }

    #[test]
    fn parses_custom_scheme_callback_query() {
        let url = Url::parse("msauth.com.microsoft.rdc.macos://auth/?code=0.AUIA&state=s123").unwrap();
        let (code, state, err) = parse_callback_query(&url);
        assert_eq!(code.as_deref(), Some("0.AUIA"));
        assert_eq!(state.as_deref(), Some("s123"));
        assert!(err.is_none());
    }
}