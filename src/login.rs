use crate::config::load_config;
use crate::exit::{Code, WithCode};
use anyhow::{anyhow, Context, Result};
use axum::{
    extract::{Extension, Query},
    http::{header, HeaderMap, HeaderValue},
    response::Html,
    routing::get,
    Router,
};
use colored::*;
use serde::Deserialize;
use std::net::TcpListener;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::sync::Notify;

/// How long to wait for the browser before giving up. Long enough for an MFA
/// prompt and a password manager; short enough that a forgotten terminal does
/// not sit on a listening socket all day.
const LOGIN_TIMEOUT_SECS: u64 = 300;

/// How long to spend asking whether signing in can work at all.
const PREFLIGHT_TIMEOUT_SECS: u64 = 10;

#[derive(Deserialize)]
pub struct CallbackParams {
    token: String,
    username: String,
    #[serde(default)]
    knaix_state: String,
}

#[derive(Clone)]
struct AppState {
    completed: Arc<AtomicBool>,
    save_error: Arc<Mutex<Option<String>>>,
    done: Arc<Notify>,
    expected_state: String,
}

/// Page shown when a callback arrives with a missing or mismatched state
/// nonce. The token is never stored in that case.
const REJECTED_HTML: &str = "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"><title>Knaix</title></head><body style=\"font-family:sans-serif;text-align:center;padding:64px;color:#0f172a\"><h1>Authentication rejected</h1><p>This login callback did not match the request started by your terminal. You can close this window and run <code>knaix login</code> again.</p></body></html>";

/// Page shown when saving the session to disk fails.
const SAVE_FAILED_HTML: &str = "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"><title>Knaix</title></head><body style=\"font-family:sans-serif;text-align:center;padding:64px;color:#0f172a\"><h1>Could not save session</h1><p>The sign-in succeeded, but the CLI could not write your session to disk. Check your terminal for details.</p></body></html>";

/// Headers on every callback response so the URL carrying the session token is
/// never cached by the browser or leaked via Referer.
fn callback_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers
}

/// The hosted dashboard that serves the CLI sign-in page in production.
const DEFAULT_AUTH_BASE: &str = "https://app.kovalentai.com/cli-auth";

/// Where to send the browser to sign in, derived from the API the CLI is
/// pointed at.
///
/// Login has to follow `api_url`, because the token the browser hands back is
/// only valid against the control plane that issued it. Sending someone at a
/// local stack to the production dashboard returns a token their API will
/// reject, which reads as a broken login rather than a misconfiguration. Only
/// the production API keeps the hosted dashboard; anything else serves its own
/// page on its own origin.
fn auth_base(api_url: &str) -> String {
    match url::Url::parse(api_url) {
        Ok(u) if u.host_str() == Some("api.kovalentai.com") => DEFAULT_AUTH_BASE.to_string(),
        Ok(mut u) => {
            u.set_path("/cli-auth");
            u.set_query(None);
            u.to_string()
        }
        Err(_) => DEFAULT_AUTH_BASE.to_string(),
    }
}

/// Generates a 256-bit random state token, hex-encoded, from the OS CSPRNG.
fn new_state_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("failed to read OS randomness");
    crate::fs_util::hex_encode(&bytes)
}

/// Constant-time string comparison, so a mismatched state nonce cannot be
/// recovered byte-by-byte from response timing.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn handle_callback(
    Query(params): Query<CallbackParams>,
    Extension(state): Extension<AppState>,
) -> (HeaderMap, Html<&'static str>) {
    let headers = callback_headers();

    // CSRF protection: only accept a callback that echoes back the exact state
    // nonce this login attempt generated. Without it, any local page could hit
    // our loopback callback and inject an attacker-controlled token.
    if params.knaix_state.is_empty()
        || !constant_time_eq(&params.knaix_state, &state.expected_state)
    {
        eprintln!(
            "\n{} Ignored a login callback with an invalid state token.",
            "Error:".red()
        );
        return (headers, Html(REJECTED_HTML));
    }

    // Single-use: ignore a duplicate callback arriving before the server exits.
    if state.completed.swap(true, Ordering::AcqRel) {
        return (headers, Html(REJECTED_HTML));
    }

    println!();
    if let Err(err) = store_session(&params.token, &params.username) {
        *state.save_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{err:#}"));
        state.done.notify_one();
        return (headers, Html(SAVE_FAILED_HTML));
    }

    state.done.notify_one();

    (
        headers,
        Html(
            r###"
        <!DOCTYPE html>
        <html lang="en">
        <head>
            <meta charset="UTF-8">
            <meta name="viewport" content="width=device-width, initial-scale=1.0">
            <title>Kovalent CLI Authentication</title>
            <style>
                * {
                    margin: 0;
                    padding: 0;
                    box-sizing: border-box;
                }

                body {
                    font-family: 'Inter', -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
                    background-color: #F8FAFC;
                    min-height: 100vh;
                    display: flex;
                    flex-direction: column;
                    align-items: center;
                    justify-content: center;
                    padding: 20px;
                }

                .container {
                    text-align: center;
                    max-width: 600px;
                    background: white;
                    border-radius: 24px;
                    padding: 64px 48px;
                    box-shadow: 0 4px 24px rgba(15, 23, 42, 0.08);
                }

                .logo {
                    width: 140px;
                    height: 140px;
                    margin: 0 auto 32px;
                }

                .logo svg {
                    width: 100%;
                    height: 100%;
                }

                .success-badge {
                    display: inline-flex;
                    align-items: center;
                    gap: 8px;
                    background: linear-gradient(135deg, rgba(245, 158, 11, 0.1) 0%, rgba(71, 197, 217, 0.1) 100%);
                    border: 2px solid transparent;
                    background-clip: padding-box, border-box;
                    background-origin: padding-box, border-box;
                    padding: 12px 24px;
                    border-radius: 100px;
                    margin-bottom: 24px;
                    font-size: 14px;
                    font-weight: 600;
                    background-image:
                        linear-gradient(white, white),
                        linear-gradient(135deg, #F59E0B 0%, #47C5D9 100%);
                }

                .success-icon {
                    font-size: 20px;
                    animation: bounce 0.6s ease-in-out;
                }

                @keyframes bounce {
                    0%, 100% { transform: scale(1); }
                    50% { transform: scale(1.2); }
                }

                h1 {
                    font-size: 42px;
                    font-weight: 700;
                    color: #0f172a;
                    margin-bottom: 16px;
                    line-height: 1.2;
                }

                .gradient-text {
                    background: linear-gradient(135deg, #F59E0B 20%, #47C5D9 80%);
                    -webkit-background-clip: text;
                    -webkit-text-fill-color: transparent;
                    background-clip: text;
                    display: inline-block;
                }

                p {
                    font-size: 18px;
                    color: #64748b;
                    line-height: 1.7;
                    margin-bottom: 16px;
                }

                .username {
                    font-weight: 600;
                    background: linear-gradient(135deg, #F59E0B 20%, #47C5D9 80%);
                    -webkit-background-clip: text;
                    -webkit-text-fill-color: transparent;
                    background-clip: text;
                }

                .close-notice {
                    margin-top: 40px;
                    padding: 20px 24px;
                    background: #f8fafc;
                    border: 1px solid #e2e8f0;
                    border-radius: 16px;
                    font-size: 15px;
                    color: #475569;
                    font-weight: 500;
                }

                .brand {
                    margin-top: 40px;
                    font-size: 13px;
                    color: #94a3b8;
                    font-weight: 500;
                }

                .feature-grid {
                    display: grid;
                    grid-template-columns: repeat(auto-fit, minmax(140px, 1fr));
                    gap: 16px;
                    margin-top: 32px;
                }

                .feature {
                    padding: 16px;
                    background: #f8fafc;
                    border-radius: 12px;
                    font-size: 13px;
                    color: #64748b;
                }

                .feature-icon {
                    font-size: 24px;
                    margin-bottom: 8px;
                }
            </style>
        </head>
        <body>
            <div class="container">
                <div class="logo">
                    <svg version="1.1" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024">
                        <defs>
                            <linearGradient id="kovalentGrad" x1="300" y1="300" x2="800" y2="800" gradientUnits="userSpaceOnUse">
                                <stop offset="0%" stop-color="#F59E0B" />
                                <stop offset="100%" stop-color="#47C5D9" />
                            </linearGradient>
                        </defs>
                        <g>
                            <path d="M626.00,256.00 L708.18,303.45 L708.18,403.00 L468.91,541.15 L468.91,577.23 L443.88,562.78 L443.88,530.98 L684.12,392.28 L684.12,318.93 L626.71,285.79 L577.57,314.16 L577.57,364.02 L404.57,463.90 L404.57,555.06 L580.86,656.85 L580.86,705.01 L628.79,732.68 L679.97,703.13 L679.97,635.99 L520.25,543.78 L551.68,525.63 L710.55,617.36 L710.55,721.01 L631.28,766.78 L551.25,720.57 L551.25,676.00 L377.00,575.40 L377.00,450.98 L551.80,350.06 L551.80,301.99 L627.40,258.34 Z" fill="url(#kovalentGrad)"/>
                        </g>
                        <g>
                            <path d="M393.00,255.00 L473.35,301.39 L473.35,376.00 L444.72,392.53 L444.72,318.00 L393.37,288.35 L343.04,317.41 L343.04,705.00 L396.46,735.84 L445.53,707.50 L445.53,630.00 L473.51,646.15 L473.51,721.00 L395.01,766.32 L314.19,719.67 L314.19,302.00 L393.66,256.12 Z" fill="url(#kovalentGrad)"/>
                        </g>
                    </svg>
                </div>

                <div class="success-badge">
                    <span class="success-icon">
                        <svg width="20" height="20" viewBox="0 0 20 20" fill="none" xmlns="http://www.w3.org/2000/svg">
                            <circle cx="10" cy="10" r="9" stroke="url(#checkGrad)" stroke-width="1.5"/>
                            <path d="M6 10.5L8.5 13L14 7.5" stroke="url(#checkGrad)" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"/>
                            <defs>
                                <linearGradient id="checkGrad" x1="0" y1="0" x2="20" y2="20" gradientUnits="userSpaceOnUse">
                                    <stop offset="0%" stop-color="#F59E0B"/>
                                    <stop offset="100%" stop-color="#47C5D9"/>
                                </linearGradient>
                            </defs>
                        </svg>
                    </span>
                    <span>Authenticated</span>
                </div>

                <h1>Welcome to <span class="gradient-text">Knaix</span></h1>
                <p>Your terminal is now connected to Kovalent's <strong>Private AI Stack</strong>.</p>
                <p>Hello, <span class="username">@username</span></p>

                <div class="feature-grid">
                    <div class="feature">
                        <div class="feature-icon">
                            <!-- Shield with lock: Zero Trust Mesh -->
                            <svg width="28" height="28" viewBox="0 0 24 24" fill="none" xmlns="http://www.w3.org/2000/svg">
                                <defs>
                                    <linearGradient id="featGrad1" x1="0" y1="0" x2="24" y2="24" gradientUnits="userSpaceOnUse">
                                        <stop offset="0%" stop-color="#F59E0B"/>
                                        <stop offset="100%" stop-color="#47C5D9"/>
                                    </linearGradient>
                                </defs>
                                <path d="M12 2L4 6v6c0 5.25 3.5 10.15 8 11.35C16.5 22.15 20 17.25 20 12V6l-8-4z" stroke="url(#featGrad1)" stroke-width="1.5" stroke-linejoin="round" fill="none"/>
                                <rect x="9" y="10" width="6" height="5" rx="1" stroke="url(#featGrad1)" stroke-width="1.4" fill="none"/>
                                <path d="M10 10V8.5a2 2 0 1 1 4 0V10" stroke="url(#featGrad1)" stroke-width="1.4" stroke-linecap="round" fill="none"/>
                            </svg>
                        </div>
                        <div>Zero Trust Mesh</div>
                    </div>
                    <div class="feature">
                        <div class="feature-icon">
                            <!-- Lightning bolt: Low Latency -->
                            <svg width="28" height="28" viewBox="0 0 24 24" fill="none" xmlns="http://www.w3.org/2000/svg">
                                <defs>
                                    <linearGradient id="featGrad2" x1="0" y1="0" x2="24" y2="24" gradientUnits="userSpaceOnUse">
                                        <stop offset="0%" stop-color="#F59E0B"/>
                                        <stop offset="100%" stop-color="#47C5D9"/>
                                    </linearGradient>
                                </defs>
                                <path d="M13 2L4.5 13.5H12L11 22L19.5 10.5H12L13 2z" stroke="url(#featGrad2)" stroke-width="1.5" stroke-linejoin="round" stroke-linecap="round" fill="none"/>
                            </svg>
                        </div>
                        <div>Low Latency</div>
                    </div>
                    <div class="feature">
                        <div class="feature-icon">
                            <!-- Terminal prompt: CLI Ready -->
                            <svg width="28" height="28" viewBox="0 0 24 24" fill="none" xmlns="http://www.w3.org/2000/svg">
                                <defs>
                                    <linearGradient id="featGrad3" x1="0" y1="0" x2="24" y2="24" gradientUnits="userSpaceOnUse">
                                        <stop offset="0%" stop-color="#F59E0B"/>
                                        <stop offset="100%" stop-color="#47C5D9"/>
                                    </linearGradient>
                                </defs>
                                <rect x="2" y="3" width="20" height="18" rx="3" stroke="url(#featGrad3)" stroke-width="1.5" fill="none"/>
                                <path d="M7 9l3.5 3.5L7 16" stroke="url(#featGrad3)" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>
                                <path d="M13 16h4" stroke="url(#featGrad3)" stroke-width="1.5" stroke-linecap="round"/>
                            </svg>
                        </div>
                        <div>CLI Ready</div>
                    </div>
                </div>

                <div class="close-notice">
                    You can safely close this window and return to your terminal.
                </div>

                <div class="brand">Kovalent · Private AI Stack</div>
            </div>

            <script>
                // Update username dynamically
                const params = new URLSearchParams(window.location.search);
                const username = params.get('username') || 'user';
                document.querySelectorAll('.username').forEach(el => {
                    el.textContent = '@' + username;
                });
            </script>
        </body>
        </html>
    "###,
        ),
    )
}

/// Save a new session and say what to do next. Both sign-in paths end here.
///
/// Persists only the disk state plus the new session, so a KNAIX_API_URL set
/// for this shell does not become the user's saved API URL.
fn store_session(token: &str, username: &str) -> Result<()> {
    crate::config::update_active_config(|profile| {
        profile.token = Some(token.to_string());
        profile.username = Some(username.to_string());
    })
    .context("Could not save the session")?;

    println!("{} Successfully logged in!", "✓".green());
    println!("  Welcome, {}", username.cyan());
    println!(
        "  {} lists your nodes; {} makes one the default.",
        crate::brand::cmd("list"),
        crate::brand::cmd("use <node-id>")
    );
    Ok(())
}

/// What `/auth/login` answers, on either step.
#[derive(Deserialize, Default)]
struct LoginReply {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    user: Option<LoginUser>,
    #[serde(default, rename = "mfaRequired")]
    mfa_required: bool,
    #[serde(default, rename = "tempToken")]
    temp_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct LoginUser {
    username: String,
}

impl LoginReply {
    /// The API's own words for a refusal: "Invalid credentials", or the
    /// lockout or pending-approval explanation, which matter more than the code.
    fn refusal(&self, status: reqwest::StatusCode) -> String {
        match (&self.error, &self.message) {
            (Some(e), Some(m)) if m != e => format!("{e}. {m}"),
            (Some(e), _) => e.clone(),
            (None, Some(m)) => m.clone(),
            (None, None) => format!("The API answered {status}"),
        }
    }
}

/// The sign-in route. `api_url` is the control plane's origin, as every other
/// command uses it; the routes live under `/api`.
fn login_url(api_url: &str) -> String {
    format!("{}/api/auth/login", api_url.trim_end_matches('/'))
}

async fn post_login(
    client: &reqwest::Client,
    api_url: &str,
    body: serde_json::Value,
) -> Result<LoginReply> {
    let response = client
        .post(login_url(api_url))
        .json(&body)
        .send()
        .await
        .with_context(|| format!("Could not reach the Kovalent API at {api_url}"))
        .coded(Code::Unavailable)?;
    let status = response.status();
    let reply: LoginReply = response.json().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(reply.refusal(status)))
            .context("Sign-in refused")
            .coded(Code::Auth);
    }
    Ok(reply)
}

/// Sign in here in the terminal: username, a hidden password, and the
/// authenticator code when the account has MFA on.
///
/// Authenticate non-interactively by reading a session token from standard input.
///
/// Reading from stdin keeps the token out of `ps` process listings and shell
/// history. The token is verified against `/api/auth/me` before persisting so
/// expired or mistyped tokens fail closed immediately with exit code 3.
pub async fn login_with_token_stdin(ctx: &crate::nodes::KnaixContext) -> Result<()> {
    use std::io::Read;
    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .context("Could not read token from standard input")?;
    login_with_token(ctx, &raw).await
}

/// Verify `raw_token` against `/api/auth/me` and store it in the active context.
pub(crate) async fn login_with_token(
    ctx: &crate::nodes::KnaixContext,
    raw_token: &str,
) -> Result<()> {
    let token = raw_token.trim().to_string();
    if token.is_empty() {
        return Err(anyhow!(
            "No token received on standard input. Pipe a session token into 'knaix login --token-stdin'."
        ))
        .coded(Code::Usage);
    }

    let base = ctx.config.api_url.trim_end_matches('/');
    let url = format!("{base}/api/auth/me");
    let resp = ctx
        .client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .with_context(|| format!("Could not reach the Kovalent API at {}", ctx.config.api_url))
        .coded(Code::Unavailable)?;

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!(
            "Token was rejected by {} (HTTP {}).",
            ctx.config.api_url,
            status.as_u16()
        ))
        .coded(Code::Auth);
    }
    if !status.is_success() {
        return Err(anyhow!(
            "Could not verify token with {} (HTTP {}).",
            ctx.config.api_url,
            status.as_u16()
        ))
        .coded(Code::for_status(status.as_u16()));
    }

    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    let username = body
        .pointer("/data/username")
        .or_else(|| body.pointer("/user/username"))
        .or_else(|| body.get("username"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("token-user")
        .to_string();

    crate::config::update_active_config(|profile| {
        profile.token = Some(token);
        profile.username = Some(username.clone());
    })
    .context("Could not save the session")?;
    let active_context = crate::config::active_context_override()
        .or_else(|| ctx.config.active_context.clone())
        .unwrap_or_else(|| "default".to_string());

    if ctx.output_format == "json" {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "loggedIn": true,
                "username": username,
                "context": active_context,
                "apiUrl": ctx.config.api_url,
            }))?
        );
    } else if !ctx.quiet {
        println!(
            "{} Logged in as {} (context: {}).",
            "✓".green(),
            username.cyan().bold(),
            active_context.bold()
        );
    }
    Ok(())
}

/// For a machine with no browser (a server, an SSH session), and for any
/// dashboard that cannot serve the sign-in page, as the hosted one cannot
/// during the invite-only Beta. The password goes only to the API's own
/// `/auth/login`, over HTTPS, and is never stored; what is kept is the session
/// token, exactly as the browser flow keeps it.
pub async fn login_in_terminal(username: Option<String>) -> Result<()> {
    use dialoguer::{theme::ColorfulTheme, Input, Password};
    use std::io::IsTerminal;

    if !std::io::stdin().is_terminal() {
        return Err(anyhow!(
            "Signing in without a browser asks for a password, and there is no terminal to ask at"
        ))
        .context("For a script, set KNAIX_TOKEN to a session token instead")
        .coded(Code::Usage);
    }

    let api_url = load_config().api_url;
    let theme = ColorfulTheme::default();
    let username = match username {
        Some(name) if !name.trim().is_empty() => name.trim().to_string(),
        _ => Input::<String>::with_theme(&theme)
            .with_prompt("Username")
            .interact_text()
            .context("Could not read the username")?
            .trim()
            .to_string(),
    };
    let password = Password::with_theme(&theme)
        .with_prompt(format!("Password for {username}"))
        .interact()
        .context("Could not read the password")?;

    let ask_code = || {
        Input::<String>::with_theme(&theme)
            .with_prompt("Authenticator code")
            .interact_text()
            .context("Could not read the code")
    };
    sign_in(&api_url, &username, password, ask_code).await
}

/// Both steps of the terminal sign-in, once the username and password are in
/// hand. `ask_code` is called only when the account has MFA on.
async fn sign_in(
    api_url: &str,
    username: &str,
    password: String,
    ask_code: impl FnOnce() -> Result<String>,
) -> Result<()> {
    let client = crate::fs_util::http_client(std::time::Duration::from_secs(30))?;

    let mut reply = post_login(
        &client,
        api_url,
        serde_json::json!({ "username": username, "password": password }),
    )
    .await?;
    drop(password);

    if reply.mfa_required {
        let temp = reply.temp_token.take().ok_or_else(|| {
            anyhow!("The API asked for an MFA code but sent no session to send it with")
        })?;
        let code: String = ask_code()?.chars().filter(|c| !c.is_whitespace()).collect();
        reply = post_login(
            &client,
            api_url,
            serde_json::json!({ "mfaToken": temp, "mfaCode": code }),
        )
        .await?;
    }

    let token = reply
        .token
        .ok_or_else(|| anyhow!("The API accepted the sign-in but returned no session"))?;
    let username = reply
        .user
        .map_or_else(|| username.to_string(), |u| u.username);
    store_session(&token, &username)
}

/// Whether the control plane that would issue the session can be reached.
///
/// The browser half of the flow cannot report this: it redirects to a callback
/// that never arrives, and the wait then expires blaming the user for not
/// finishing a sign-in that had nowhere to complete. Asking first turns five
/// minutes and a stray browser tab into the same immediate, accurate error
/// every other command gives.
///
/// Reachability, deliberately, and not health. Any reply at all proves there is
/// something there to sign in against, so a WAF answering 403 on this path, a
/// moved endpoint answering 404, or a degraded service answering 503 must not
/// stop a sign-in that would have worked. Only a transport failure -- no DNS,
/// refused connection, no answer inside the deadline -- means there is nowhere
/// to go.
async fn control_plane_answers(api_url: &str) -> bool {
    let Ok(client) =
        crate::fs_util::http_client(std::time::Duration::from_secs(PREFLIGHT_TIMEOUT_SECS))
    else {
        // No client to ask with is not evidence the service is down.
        return true;
    };
    client.get(format!("{api_url}/health")).send().await.is_ok()
}

pub async fn login() -> Result<()> {
    let api_url = load_config().api_url;
    let wait = std::time::Duration::from_secs(LOGIN_TIMEOUT_SECS);
    browser_login(&api_url, open::that, wait).await
}

/// The browser sign-in, with the browser and the wait passed in so a test can
/// stand in for both.
async fn browser_login(
    api_url: &str,
    open_browser: impl FnOnce(String) -> std::io::Result<()>,
    wait: std::time::Duration,
) -> Result<()> {
    if !control_plane_answers(api_url).await {
        return Err(anyhow!("Could not reach the Kovalent API at {api_url}"))
            .context("Signing in needs the control plane, and it did not answer")
            .coded(Code::Unavailable);
    }

    // Bind the callback server to an OS-assigned loopback port. A random port
    // (rather than a fixed 4242) means other local processes cannot predict the
    // callback URL to race or forge it.
    let listener =
        TcpListener::bind(("127.0.0.1", 0)).context("Could not start the local callback server")?;
    let port = listener
        .local_addr()
        .context("Could not resolve the callback port")?
        .port();

    // Single-use nonce the browser redirect must echo back (CSRF protection).
    let expected_state = new_state_token();
    let done = Arc::new(Notify::new());

    let state = AppState {
        completed: Arc::new(AtomicBool::new(false)),
        save_error: Arc::new(Mutex::new(None)),
        done: done.clone(),
        expected_state: expected_state.clone(),
    };

    let app = Router::new()
        .route("/callback", get(handle_callback))
        .layer(Extension(state.clone()));

    let callback_url = format!(
        "http://127.0.0.1:{}/callback?knaix_state={}",
        port, expected_state
    );

    // Build the auth URL with the callback properly percent-encoded, so the
    // callback's own query string survives being nested as a parameter.
    let auth_url = url::Url::parse(&auth_base(api_url))
        .map(|mut u| {
            u.query_pairs_mut().append_pair("callback", &callback_url);
            u.to_string()
        })
        .context("Invalid authentication URL")?;

    println!("{} Opening the browser to sign in.", "Info:".blue());
    println!("  If nothing opened, visit: {}", auth_url.dimmed());
    println!(
        "  No browser here, or the page will not sign you in? {}\n",
        crate::brand::cmd("login --no-browser")
    );

    if let Err(e) = open_browser(auth_url) {
        println!(
            "{} Could not open the browser ({}). Visit the URL above to continue.",
            "Warning:".yellow(),
            e
        );
    }

    // axum 0.8 serves from a tokio listener, which must be non-blocking.
    listener
        .set_nonblocking(true)
        .context("Failed to start callback server")?;
    let listener =
        tokio::net::TcpListener::from_std(listener).context("Failed to start callback server")?;

    // Serve until the callback lands or the wait stops being plausible. The
    // hard timeout is what makes a walked-away-from login exit non-zero
    // instead of holding the port forever.
    tokio::select! {
        result = axum::serve(listener, app) => {
            result.context("The login callback server stopped unexpectedly")?;
        }
        _ = done.notified() => {
            // A beat for the browser to finish reading the success page
            // before the server goes away with the process.
            tokio::time::sleep(std::time::Duration::from_millis(750)).await;
            if let Some(err) = state
                .save_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                return Err(anyhow!("{err}"));
            }
        }
        _ = tokio::time::sleep(wait) => {
            return Err(anyhow!(
                "No sign-in completed within {} minutes. Run 'knaix login' to try again.",
                wait.as_secs() / 60
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(json: &str) -> LoginReply {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn signing_in_posts_to_the_api_routes_under_the_origin() {
        assert_eq!(
            login_url("https://api.kovalentai.com"),
            "https://api.kovalentai.com/api/auth/login"
        );
        assert_eq!(
            login_url("http://localhost:3002/"),
            "http://localhost:3002/api/auth/login"
        );
    }

    #[test]
    fn a_refusal_says_why_in_the_apis_own_words() {
        let status = reqwest::StatusCode::FORBIDDEN;
        assert_eq!(
            reply(r#"{"error":"Account locked","message":"Too many failed attempts. Account locked for 15 minutes."}"#)
                .refusal(status),
            "Account locked. Too many failed attempts. Account locked for 15 minutes."
        );
        assert_eq!(
            reply(r#"{"error":"Invalid credentials"}"#).refusal(reqwest::StatusCode::UNAUTHORIZED),
            "Invalid credentials"
        );
        assert_eq!(
            reply("{}").refusal(status),
            "The API answered 403 Forbidden"
        );
        assert_eq!(
            reply(r#"{"message":"Awaiting approval"}"#).refusal(status),
            "Awaiting approval"
        );
    }

    #[test]
    fn the_mfa_step_is_read_from_the_first_reply() {
        let first = reply(r#"{"mfaRequired":true,"tempToken":"t","message":"MFA code required"}"#);
        assert!(first.mfa_required);
        assert_eq!(first.temp_token.as_deref(), Some("t"));
        assert!(first.token.is_none());

        let done = reply(r#"{"token":"jwt","user":{"username":"diego-ent","roleName":"member"}}"#);
        assert!(!done.mfa_required);
        assert_eq!(done.token.as_deref(), Some("jwt"));
        assert_eq!(done.user.map(|u| u.username).as_deref(), Some("diego-ent"));
    }

    #[test]
    fn production_api_keeps_the_hosted_dashboard() {
        assert_eq!(auth_base("https://api.kovalentai.com"), DEFAULT_AUTH_BASE);
        assert_eq!(
            auth_base("https://api.kovalentai.com/api"),
            DEFAULT_AUTH_BASE
        );
    }

    #[test]
    fn other_control_planes_serve_their_own_sign_in_page() {
        // The token a browser hands back is only valid against the control
        // plane that issued it, so login has to follow api_url.
        assert_eq!(
            auth_base("http://127.0.0.1:3002"),
            "http://127.0.0.1:3002/cli-auth"
        );
        assert_eq!(
            auth_base("https://api-sandbox.kovalentai.com/api"),
            "https://api-sandbox.kovalentai.com/cli-auth"
        );
    }

    #[test]
    fn a_query_string_on_the_api_url_is_not_carried_into_the_auth_url() {
        // It would collide with the callback parameter appended afterwards.
        assert_eq!(
            auth_base("http://localhost:3002/api?trace=1"),
            "http://localhost:3002/cli-auth"
        );
    }

    #[test]
    fn an_unparseable_api_url_falls_back_to_production() {
        assert_eq!(auth_base("not a url"), DEFAULT_AUTH_BASE);
        assert_eq!(auth_base(""), DEFAULT_AUTH_BASE);
    }

    #[test]
    fn state_token_is_256_bits_of_hex() {
        let token = new_state_token();
        assert_eq!(token.len(), 64, "expected 32 bytes as 64 hex chars");
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn state_tokens_do_not_repeat() {
        let a = new_state_token();
        let b = new_state_token();
        assert_ne!(a, b, "each login attempt must get a fresh nonce");
    }

    #[test]
    fn constant_time_eq_matches_only_identical_strings() {
        assert!(constant_time_eq("", ""));
        assert!(constant_time_eq("abc123", "abc123"));
        assert!(!constant_time_eq("abc123", "abc124"));
        // Different lengths must not match and must not panic.
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(!constant_time_eq("abcd", "abc"));
    }

    fn state_with(expected: &str) -> AppState {
        AppState {
            completed: Arc::new(AtomicBool::new(false)),
            save_error: Arc::new(Mutex::new(None)),
            done: Arc::new(Notify::new()),
            expected_state: expected.to_string(),
        }
    }

    #[tokio::test]
    async fn callback_with_missing_state_is_rejected() {
        let state = state_with("expected-nonce");
        let params = CallbackParams {
            token: "attacker-token".to_string(),
            username: "victim".to_string(),
            knaix_state: String::new(),
        };
        let (headers, resp) = handle_callback(Query(params), Extension(state.clone())).await;
        assert_eq!(resp.0, REJECTED_HTML);
        assert_eq!(headers.get(header::REFERRER_POLICY).unwrap(), "no-referrer");
        assert_eq!(
            headers.get(header::CACHE_CONTROL).unwrap(),
            "no-store, no-cache, must-revalidate"
        );
        assert!(
            !state.completed.load(Ordering::Acquire),
            "a callback without a state nonce must not complete login"
        );
    }

    #[tokio::test]
    async fn callback_with_mismatched_state_is_rejected() {
        let state = state_with("expected-nonce");
        let params = CallbackParams {
            token: "attacker-token".to_string(),
            username: "victim".to_string(),
            knaix_state: "wrong-nonce".to_string(),
        };
        let (_, resp) = handle_callback(Query(params), Extension(state.clone())).await;
        assert_eq!(resp.0, REJECTED_HTML);
        assert!(
            !state.completed.load(Ordering::Acquire),
            "a callback with the wrong state nonce must not complete login"
        );
    }

    #[tokio::test]
    async fn duplicate_callback_after_completion_is_rejected() {
        let _home = ScratchHome::new();
        let state = state_with("expected-nonce");
        let first = CallbackParams {
            token: "first-token".to_string(),
            username: "diego".to_string(),
            knaix_state: "expected-nonce".to_string(),
        };
        let (_, body) = handle_callback(Query(first), Extension(state.clone())).await;
        assert!(body.0.contains("<span>Authenticated</span>"));
        assert!(!body.0.contains("fonts.googleapis.com"));

        let replay = CallbackParams {
            token: "second-token".to_string(),
            username: "attacker".to_string(),
            knaix_state: "expected-nonce".to_string(),
        };
        let (_, body) = handle_callback(Query(replay), Extension(state.clone())).await;
        assert_eq!(body.0, REJECTED_HTML);
        assert_eq!(saved(), (Some("first-token".into()), Some("diego".into())));
    }

    use crate::config::{load_stored_config, ScratchHome};
    use axum::{http::StatusCode, routing::post, Json};
    use serde_json::{json, Value};
    use std::collections::VecDeque;

    /// Serve `app` on a loopback port and return its origin.
    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        origin
    }

    /// A control plane whose `/api/auth/login` gives `answers` in order and
    /// records every body it was sent.
    async fn login_api(answers: Vec<(u16, Value)>) -> (String, Arc<Mutex<Vec<Value>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
        let log = sent.clone();
        let app = Router::new().route(
            "/api/auth/login",
            post(move |Json(body): Json<Value>| async move {
                log.lock().unwrap().push(body);
                let (status, reply) = answers
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("an unexpected call");
                (StatusCode::from_u16(status).unwrap(), Json(reply))
            }),
        );
        (serve(app).await, sent)
    }

    /// An authenticator prompt that answers `typed`. Where a test has no MFA
    /// step, the bodies the API received show it was never asked.
    fn code(typed: &'static str) -> impl FnOnce() -> Result<String> {
        move || Ok(typed.to_string())
    }

    fn saved() -> (Option<String>, Option<String>) {
        let c = load_stored_config();
        (c.token, c.username)
    }

    #[tokio::test]
    async fn a_password_sign_in_saves_the_session_under_the_apis_username() {
        let _home = ScratchHome::new();
        let (api, sent) = login_api(vec![(
            200,
            json!({"token": "jwt", "user": {"username": "Diego"}}),
        )])
        .await;

        sign_in(&api, "diego", "hunter2".into(), code("unused"))
            .await
            .unwrap();

        assert_eq!(saved(), (Some("jwt".into()), Some("Diego".into())));
        assert_eq!(
            *sent.lock().unwrap(),
            vec![json!({"username": "diego", "password": "hunter2"})]
        );
    }

    #[tokio::test]
    async fn an_mfa_account_sends_the_code_without_its_spaces_on_the_temp_session() {
        let _home = ScratchHome::new();
        let (api, sent) = login_api(vec![
            (200, json!({"mfaRequired": true, "tempToken": "temp"})),
            (200, json!({"token": "jwt"})),
        ])
        .await;

        sign_in(&api, "diego", "pw".into(), code(" 123 456 "))
            .await
            .unwrap();

        assert_eq!(
            sent.lock().unwrap()[1],
            json!({"mfaToken": "temp", "mfaCode": "123456"})
        );
        // No user in the reply: the typed name is kept.
        assert_eq!(saved(), (Some("jwt".into()), Some("diego".into())));
    }

    #[tokio::test]
    async fn a_refused_sign_in_is_an_auth_error_in_the_apis_words_and_saves_nothing() {
        let _home = ScratchHome::new();
        let (api, _) = login_api(vec![(401, json!({"error": "Invalid credentials"}))]).await;

        let err = sign_in(&api, "diego", "wrong".into(), code("unused"))
            .await
            .unwrap_err();

        assert_eq!(crate::exit::code_of(&err), Code::Auth);
        assert_eq!(err.to_string(), "Sign-in refused");
        assert_eq!(err.root_cause().to_string(), "Invalid credentials");
        assert_eq!(saved(), (None, None));
    }

    #[tokio::test]
    async fn a_failed_code_prompt_stops_before_the_second_step() {
        let _home = ScratchHome::new();
        let (api, sent) = login_api(vec![(
            200,
            json!({"mfaRequired": true, "tempToken": "temp"}),
        )])
        .await;

        let err = sign_in(&api, "diego", "pw".into(), || Err(anyhow!("no tty")))
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "no tty");
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(saved(), (None, None));
    }

    #[tokio::test]
    async fn replies_missing_the_session_are_errors_not_a_silent_sign_in() {
        let _home = ScratchHome::new();
        let (api, _) = login_api(vec![
            (200, json!({"mfaRequired": true})),
            (200, json!({"user": {"username": "diego"}})),
        ])
        .await;

        let mfa = sign_in(&api, "diego", "pw".into(), code("unused"))
            .await
            .unwrap_err();
        assert_eq!(
            mfa.to_string(),
            "The API asked for an MFA code but sent no session to send it with"
        );
        let none = sign_in(&api, "diego", "pw".into(), code("unused"))
            .await
            .unwrap_err();
        assert_eq!(
            none.to_string(),
            "The API accepted the sign-in but returned no session"
        );
        assert_eq!(saved(), (None, None));
    }

    #[tokio::test]
    async fn an_api_that_is_not_listening_is_unavailable() {
        let _home = ScratchHome::new();
        // Port 9 is discard: the connection is refused.
        let err = sign_in("http://127.0.0.1:9", "diego", "pw".into(), code("unused"))
            .await
            .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Unavailable);
        assert_eq!(
            err.to_string(),
            "Could not reach the Kovalent API at http://127.0.0.1:9"
        );
    }

    /// A control plane that only answers the preflight.
    async fn health_api() -> String {
        serve(Router::new().route("/health", get(|| async { "ok" }))).await
    }

    #[tokio::test]
    async fn the_browser_callback_saves_the_session_and_shows_the_success_page() {
        let _home = ScratchHome::new();
        let api = health_api().await;
        let tab = Arc::new(Mutex::new(None));
        let opened = tab.clone();

        // Stand in for the browser: follow the callback the sign-in page would.
        let browser = move |auth_url: String| {
            let auth = url::Url::parse(&auth_url).unwrap();
            assert_eq!(auth.path(), "/cli-auth", "the API's own sign-in page");
            let (_, callback) = auth.query_pairs().find(|(k, _)| k == "callback").unwrap();
            let callback = format!("{callback}&token=jwt&username=diego");
            *opened.lock().unwrap() = Some(tokio::spawn(async move {
                reqwest::get(callback).await.unwrap().text().await.unwrap()
            }));
            Ok(())
        };
        browser_login(&api, browser, std::time::Duration::from_secs(10))
            .await
            .unwrap();

        assert_eq!(saved(), (Some("jwt".into()), Some("diego".into())));
        let page = tab.lock().unwrap().take().unwrap();
        assert!(page.await.unwrap().contains("<span>Authenticated</span>"));
    }

    /// A machine with no browser to open.
    fn no_browser(_: String) -> std::io::Result<()> {
        Err(std::io::Error::other("no browser"))
    }

    #[tokio::test]
    async fn a_sign_in_that_never_comes_back_times_out() {
        let _home = ScratchHome::new();
        let api = health_api().await;
        let err = browser_login(&api, no_browser, std::time::Duration::from_millis(50))
            .await
            .unwrap_err();

        assert!(err.to_string().starts_with("No sign-in completed within"));
        assert_eq!(saved(), (None, None));
    }

    #[tokio::test]
    async fn the_browser_sign_in_refuses_when_the_control_plane_does_not_answer() {
        let err = browser_login(
            "http://127.0.0.1:9",
            no_browser,
            std::time::Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(crate::exit::code_of(&err), Code::Unavailable);
    }
}
