//! Live plan-usage snapshot for the agent dashboard — the data behind Claude
//! Code's `/usage` rate-limit gauges.
//!
//! `/usage` shows two different things from two sources: a *breakdown* attributed
//! to skills/subagents/MCP (computed locally from the transcript store) and the
//! *plan-limit gauges* (Session 5h window, Weekly all-models, per-model weekly).
//! The gauges are account-wide state — they reflect usage across all your
//! devices — so they can't be derived locally; Claude Code fetches them from
//! `GET https://api.anthropic.com/api/oauth/usage` (observed in the CLI as
//! `fetchUtilization: GET /api/oauth/usage`). This module reproduces that fetch.
//!
//! Auth is the subscription OAuth bearer token Claude Code stores at
//! `~/.claude/.credentials.json` (`claudeAiOauth.accessToken`). fly only ever
//! **reads** that file — it never writes under `~/.claude` (mirrors
//! [`crate::session::transcript`], which reads the transcript store the same way
//! and honors `CLAUDE_CONFIG_DIR`).
//!
//! Caveat: `/api/oauth/usage` is an **internal, undocumented** endpoint — there
//! is no public contract, so the wire shape is parsed defensively (every field
//! optional / `#[serde(default)]`) and a shape change degrades to an empty or
//! partial panel, never a crash. It can change without notice on a CLI update.
//! The dashboard fetches it on open only (KTD-C), never on a timer, to stay well
//! under any rate limit — and every fetch in the process goes through
//! [`cache::UsageCache`] (fresh TTL, in-flight dedupe, persisted 429 backoff),
//! because a renderer crash loop once turned "on open" into a timer
//! (2026-09-01; see the cache module doc).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub mod accounts;
pub mod cache;
pub mod gate;
pub mod wire;

pub use accounts::{Account, AccountId};
pub use cache::{FetchError, Served, UsageCache, UsageCaches, UsageError, UsageErrorKind};
pub use wire::AccountUsage;

/// The endpoint behind `/usage`'s gauges.
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// The OAuth beta header Claude Code sends with `/api/oauth/*` calls.
const OAUTH_BETA: &str = "oauth-2025-04-20";
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Total round-trip budget for the fetch. `/api/oauth/usage` has highly variable
/// latency (observed 2.8s–9.2s back-to-back), so a tight cap clips the slow tail
/// and surfaces a *false* "usage request failed: …timed out" in the panel even
/// though the endpoint is fine. Fetched on open only (KTD-C), so a generous
/// budget just means a longer "Loading…" spinner on a genuinely dead network,
/// which beats a transient error flash.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The **primary** login's `<config dir>/.credentials.json`. Honors
/// `CLAUDE_CONFIG_DIR` (Claude's own config-dir override) when set, else
/// `$HOME/.claude` — mirroring [`crate::session::transcript`]
/// ([`accounts::primary_dir`]). `None` when neither resolves.
fn credentials_path() -> Option<PathBuf> {
    accounts::primary_dir().map(|d| d.join(".credentials.json"))
}

/// The subscription OAuth block in `~/.claude/.credentials.json`.
#[derive(Deserialize)]
struct Credentials {
    #[serde(rename = "claudeAiOauth")]
    oauth: Option<OAuthCreds>,
}

#[derive(Debug, Deserialize)]
struct OAuthCreds {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    #[serde(rename = "subscriptionType")]
    subscription_type: Option<String>,
    /// Unix ms the access token expires (Claude Code refreshes the file
    /// while a session under that dir runs — ~8 h lifetime observed).
    #[serde(rename = "expiresAt")]
    expires_at: Option<u64>,
}

/// Parse the credentials JSON into the OAuth block and check it locally
/// (pure — tested without disk). A profile that is not a claude.ai login
/// (no `claudeAiOauth` — API key, Bedrock, Vertex) is
/// [`FetchError::NotOauth`] (multi-account R10), never an error that hides
/// another account; an access token past `expiresAt` is
/// [`FetchError::TokenExpired`] (R4) **without a request** — no 401
/// round-trip, and the caller can name the fix.
fn oauth_from_json(body: &str, now_ms: u64) -> Result<OAuthCreds, FetchError> {
    let creds: Credentials = serde_json::from_str(body)
        .map_err(|e| FetchError::Other(format!("can't parse Claude credentials: {e}")))?;
    let oauth = creds
        .oauth
        .ok_or_else(|| FetchError::NotOauth("not a claude.ai login (no claudeAiOauth)".into()))?;
    if oauth.access_token.as_deref().unwrap_or("").is_empty() {
        return Err(FetchError::NotOauth("no OAuth token in this profile".into()));
    }
    if let Some(exp) = oauth.expires_at {
        if exp <= now_ms {
            return Err(FetchError::TokenExpired { expired_at_ms: exp });
        }
    }
    Ok(oauth)
}

/// Read + parse + locally check one login's credentials file (the one IO
/// step before the fetch). A missing file is [`FetchError::NotOauth`]: the
/// dir holds no claude.ai login (R10).
fn read_oauth_at(path: &Path, now_ms: u64) -> Result<OAuthCreds, FetchError> {
    let body = match std::fs::read_to_string(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(FetchError::NotOauth(format!(
                "no claude.ai login in {} (no .credentials.json)",
                path.parent().unwrap_or(path).display()
            )))
        }
        Err(e) => return Err(FetchError::Other(format!("can't read {}: {e}", path.display()))),
    };
    oauth_from_json(&body, now_ms)
}

// ---- wire shapes (defensive: every field optional / defaulted) -------------

#[derive(Deserialize)]
struct RawUsage {
    #[serde(default)]
    limits: Vec<RawLimit>,
}

/// A normalized `limits[]` entry — the shape Claude Code itself renders the
/// gauges from. `percent` is an integer-valued number in practice but typed
/// `f64` so an int or a float both parse.
#[derive(Deserialize)]
struct RawLimit {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    percent: f64,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    resets_at: Option<String>,
    #[serde(default)]
    scope: Option<RawScope>,
    #[serde(default)]
    is_active: bool,
}

#[derive(Deserialize)]
struct RawScope {
    #[serde(default)]
    model: Option<RawModel>,
}

#[derive(Deserialize)]
struct RawModel {
    #[serde(default)]
    display_name: Option<String>,
}

// ---- frontend payload ------------------------------------------------------

/// One plan-limit gauge — a row in the dashboard usage panel.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimit {
    /// e.g. `session`, `weekly_all`, `weekly_scoped`, `overage`.
    pub kind: Option<String>,
    pub group: Option<String>,
    /// Percent of the window consumed, 0–100.
    pub percent: f64,
    /// e.g. `normal`, `warning`, `critical` — drives the bar color.
    pub severity: Option<String>,
    /// ISO 8601 reset time, or null.
    pub resets_at: Option<String>,
    /// Model display name for a per-model (`weekly_scoped`) limit, else null.
    pub scope_label: Option<String>,
    /// Whether this window is the one currently binding (Claude's `is_active`).
    pub is_active: bool,
}

/// The dashboard usage snapshot — the live gauges behind `/usage`.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageSnapshot {
    pub limits: Vec<UsageLimit>,
    /// The subscription tier from the stored credentials (e.g. `max`, `pro`).
    pub plan: Option<String>,
}

/// Map a parsed usage response (+ the plan label from credentials) into the
/// frontend snapshot (pure — tested against a captured real response).
fn snapshot_from_json(body: &str, plan: Option<String>) -> Result<UsageSnapshot, String> {
    let raw: RawUsage =
        serde_json::from_str(body).map_err(|e| format!("couldn't parse usage response: {e}"))?;
    let limits = raw
        .limits
        .into_iter()
        .map(|l| UsageLimit {
            kind: l.kind,
            group: l.group,
            percent: l.percent,
            severity: l.severity,
            resets_at: l.resets_at,
            scope_label: l.scope.and_then(|s| s.model).and_then(|m| m.display_name),
            is_active: l.is_active,
        })
        .collect();
    Ok(UsageSnapshot { limits, plan })
}

/// The shared request core behind [`UsageCache`] (dashboard, 30s budget)
/// and the automations usage gate ([`gate`], short budget — usage-limit-
/// deferral plan, KTD5). One code path so the two callers can't drift on
/// credentials, headers, or parse. Never call this directly from a command
/// or the sweep — go through the cache, which is what keeps the process
/// under the endpoint's rate limit.
pub(crate) async fn fetch_snapshot(timeout: Duration) -> Result<UsageSnapshot, FetchError> {
    let path = credentials_path().ok_or_else(|| {
        FetchError::Other("no HOME or CLAUDE_CONFIG_DIR set to locate Claude credentials".into())
    })?;
    fetch_snapshot_at(&path, timeout).await
}

/// The same request against an explicit credentials file — one login among
/// several (multi-account-usage-gauges U2). The primary path above is this
/// with the process-resolved file.
pub(crate) async fn fetch_snapshot_at(
    creds_path: &Path,
    timeout: Duration,
) -> Result<UsageSnapshot, FetchError> {
    let oauth = read_oauth_at(creds_path, cache::unix_ms())?;
    let plan = oauth.subscription_type.clone();
    let token = oauth.access_token.unwrap_or_default();

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(concat!("fly/", env!("CARGO_PKG_VERSION"), " (usage-panel)"))
        .build()
        .map_err(|e| FetchError::Other(format!("couldn't build HTTP client: {e}")))?;

    let resp = client
        .get(USAGE_URL)
        .bearer_auth(&token)
        .header("anthropic-beta", OAUTH_BETA)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .send()
        .await
        .map_err(|e| FetchError::Other(format!("usage request failed: {e}")))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 | 403 => FetchError::Other("Claude sign-in expired — run /login in a pane".into()),
            429 => FetchError::RateLimited {
                retry_after: retry_after_secs(
                    resp.headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok()),
                ),
            },
            s => FetchError::Other(format!("usage endpoint returned HTTP {s}")),
        });
    }

    let body = resp
        .text()
        .await
        .map_err(|e| FetchError::Other(format!("couldn't read usage response: {e}")))?;
    snapshot_from_json(&body, plan).map_err(FetchError::Other)
}

/// `Retry-After` in its delay-seconds form (a 200 carries no rate-limit
/// headers at all — checked 2026-09-02 — and whether a 429 does is unknown,
/// so this is best-effort). The HTTP-date form is ignored: the cache's own
/// exponential backoff covers it.
fn retry_after_secs(header: Option<&str>) -> Option<Duration> {
    header?.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// The crate's one async runtime (2026-08-27-001 KTD5): lazily built, owned
/// here because the usage fetch is the only async code in a deliberately
/// synchronous crate. Multi-thread with a single worker so `block_on` can be
/// called concurrently from the automations sweep thread (the gate) and a
/// control-connection thread (the dashboard one-shot) without serializing
/// one behind the other's timeout.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("fly-usage-rt")
            .enable_all()
            .build()
            .expect("usage runtime")
    })
}

/// Run a future to completion on the crate runtime from a plain thread.
pub fn block_on<F: std::future::Future>(f: F) -> F::Output {
    runtime().block_on(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A trimmed copy of a real `/api/oauth/usage` 200 response.
    const SAMPLE: &str = r#"{
      "five_hour": { "utilization": 6.0, "resets_at": "2026-06-30T12:49:59+00:00" },
      "seven_day": { "utilization": 28.0, "resets_at": "2026-07-03T12:59:59+00:00" },
      "seven_day_opus": null,
      "seven_day_sonnet": { "utilization": 1.0, "resets_at": "2026-07-03T12:59:59+00:00" },
      "limits": [
        { "kind": "session", "group": "session", "percent": 6, "severity": "normal",
          "resets_at": "2026-06-30T12:49:59+00:00", "scope": null, "is_active": false },
        { "kind": "weekly_all", "group": "weekly", "percent": 28, "severity": "normal",
          "resets_at": "2026-07-03T12:59:59+00:00", "scope": null, "is_active": true },
        { "kind": "weekly_scoped", "group": "weekly", "percent": 1, "severity": "normal",
          "resets_at": "2026-07-03T12:59:59+00:00",
          "scope": { "model": { "id": null, "display_name": "Sonnet" }, "surface": null },
          "is_active": false }
      ]
    }"#;

    #[test]
    fn parses_limits_from_real_response() {
        let snap = snapshot_from_json(SAMPLE, Some("max".into())).unwrap();
        assert_eq!(snap.plan.as_deref(), Some("max"));
        assert_eq!(snap.limits.len(), 3);

        let session = &snap.limits[0];
        assert_eq!(session.kind.as_deref(), Some("session"));
        assert_eq!(session.percent, 6.0);
        assert!(!session.is_active);
        assert_eq!(session.scope_label, None);

        let weekly = &snap.limits[1];
        assert_eq!(weekly.kind.as_deref(), Some("weekly_all"));
        assert!(weekly.is_active);

        // A per-model limit lifts the model name out of the nested scope.
        let scoped = &snap.limits[2];
        assert_eq!(scoped.kind.as_deref(), Some("weekly_scoped"));
        assert_eq!(scoped.scope_label.as_deref(), Some("Sonnet"));
    }

    #[test]
    fn missing_limits_array_yields_empty_not_error() {
        // A shape with no `limits` key degrades to an empty panel, never an error.
        let snap = snapshot_from_json(r#"{"five_hour": null}"#, None).unwrap();
        assert!(snap.limits.is_empty());
        assert_eq!(snap.plan, None);
    }

    #[test]
    fn malformed_json_is_a_clean_error() {
        assert!(snapshot_from_json("not json", None).is_err());
    }

    #[test]
    fn retry_after_parses_only_the_seconds_form() {
        assert_eq!(retry_after_secs(Some("30")), Some(Duration::from_secs(30)));
        assert_eq!(retry_after_secs(Some(" 7 ")), Some(Duration::from_secs(7)));
        assert_eq!(retry_after_secs(Some("Wed, 02 Sep 2026 04:12:59 GMT")), None);
        assert_eq!(retry_after_secs(Some("-1")), None);
        assert_eq!(retry_after_secs(None), None);
    }

    #[test]
    fn oauth_requires_a_nonempty_token_and_classifies_non_logins() {
        let now = 1_000_000;
        assert!(oauth_from_json(r#"{"claudeAiOauth":{"accessToken":"abc","subscriptionType":"max"}}"#, now).is_ok());
        assert!(matches!(
            oauth_from_json(r#"{"claudeAiOauth":{"accessToken":""}}"#, now),
            Err(FetchError::NotOauth(_))
        ));
        assert!(matches!(oauth_from_json(r#"{"other":1}"#, now), Err(FetchError::NotOauth(_))));
        assert!(matches!(oauth_from_json("nope", now), Err(FetchError::Other(_))));
    }

    #[test]
    fn an_expired_access_token_is_reported_locally() {
        // R4: past `expiresAt` ⇒ TokenExpired before any request; a future
        // one (or none — an older file shape) passes through.
        let body = |exp: u64| {
            format!(r#"{{"claudeAiOauth":{{"accessToken":"abc","expiresAt":{exp}}}}}"#)
        };
        assert!(matches!(
            oauth_from_json(&body(999), 1_000),
            Err(FetchError::TokenExpired { expired_at_ms: 999 })
        ));
        assert!(matches!(
            oauth_from_json(&body(1_000), 1_000),
            Err(FetchError::TokenExpired { .. })
        ));
        assert!(oauth_from_json(&body(1_001), 1_000).is_ok());
        assert!(oauth_from_json(r#"{"claudeAiOauth":{"accessToken":"abc"}}"#, 1_000).is_ok());
    }

    #[test]
    fn a_missing_credentials_file_is_not_a_login() {
        let tmp = tempfile::tempdir().unwrap();
        let e = read_oauth_at(&tmp.path().join(".credentials.json"), 0).unwrap_err();
        assert!(matches!(e, FetchError::NotOauth(_)), "{e:?}");
    }
}
