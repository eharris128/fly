//! The cache + rate-limit backoff in front of the usage fetch — the ONE gate
//! every `/api/oauth/usage` request in the process passes through (the
//! dashboard's `usage_snapshot` command and the automations usage gate).
//!
//! Why this exists (2026-09-01 incident): the dashboard is fetched "on open
//! only, never on a timer" (KTD-C), but a renderer crash loop turned that
//! rule into a timer — every reloaded renderer mounts to the dashboard and
//! fetches, 127 mounts in two hours, bursts of ten inside a second, until
//! the endpoint answered 429. The core outlived every one of those reloads,
//! so a core-side cache is the layer that actually collapses the burst:
//!
//! - **Fresh-snapshot TTL** ([`FRESH_TTL`]): a snapshot younger than the
//!   caller's `max_age` is served without a request.
//! - **In-flight dedupe**: the lock is held across the fetch, so a burst of
//!   callers waits on one request and shares its result instead of each
//!   sending its own (the pre-existing gate design, now process-wide). A
//!   request keeps running after the renderer that asked for it dies — the
//!   next mount then finds it cached instead of firing another.
//! - **Rate-limit backoff**: a 429 opens a backoff window — `Retry-After`
//!   when the endpoint sends one, else exponential from [`BACKOFF_BASE`]
//!   capped at [`BACKOFF_MAX`] — during which nothing fetches: a caller gets
//!   the last good snapshot marked `stale` (with the window's end) or, with
//!   nothing cached, a one-line error naming when the next try is allowed.
//!   The window is **persisted** (`usage-backoff.json` under the flavor's data
//!   dir, atomic write) so a *core* crash loop — where every boot also
//!   restarts each pane's `claude`, itself a caller of this endpoint — can't
//!   forget the limit it was just told about. A successful fetch clears it.
//! - **Error TTL** ([`ERROR_TTL`]): a non-429 failure (offline, timeout,
//!   not signed in) is re-served briefly so a double-click or a mount burst
//!   doesn't re-probe a dead network on every call, while a manual retry a
//!   few seconds later still gets a real attempt.
//!
//! The impure edges (the HTTP fetch, the clock) are injected so every rule
//! above is tested without the network or real time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::accounts::{Account, AccountId};
use super::wire::AccountUsage;
use super::UsageSnapshot;

/// Default reuse window for a good snapshot. Sixty seconds is far under the
/// gauges' own drift (the finest window is five hours) and long enough that
/// a crash loop costs one request a minute instead of one per mount.
pub const FRESH_TTL: Duration = Duration::from_secs(60);
/// Reuse window for a *manual* refresh (the panel's ↻): dedupes a double
/// click without making the button a no-op.
pub const REFRESH_TTL: Duration = Duration::from_secs(5);
/// Re-serve window for a non-429 failure.
pub const ERROR_TTL: Duration = Duration::from_secs(10);
/// First backoff after a 429 with no `Retry-After`; doubles per consecutive
/// 429 up to [`BACKOFF_MAX`].
pub const BACKOFF_BASE: Duration = Duration::from_secs(5 * 60);
pub const BACKOFF_MAX: Duration = Duration::from_secs(60 * 60);
/// Sanity ceiling on a server-supplied `Retry-After` (untrusted remote
/// input; release builds compile with `overflow-checks = false`).
const RETRY_AFTER_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// Why a fetch failed — the cache routes on the variant.
#[derive(Debug, Clone, PartialEq)]
pub enum FetchError {
    /// HTTP 429, with the parsed `Retry-After` (seconds form only) if any.
    RateLimited { retry_after: Option<Duration> },
    /// The on-disk access token is past `expiresAt` — decided locally, no
    /// request sent (multi-account R4). Claude Code refreshes the file
    /// while a session runs under that dir; fly never does (KTD4).
    TokenExpired { expired_at_ms: u64 },
    /// The dir holds no claude.ai login at all (API key / Bedrock / Vertex
    /// profile, or no credentials file) — there are no plan gauges to
    /// show, and that is not an error (multi-account R10).
    NotOauth(String),
    /// Everything else, as the user-facing one-liner the panel renders.
    Other(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::RateLimited { .. } => {
                write!(f, "rate limited fetching usage — try again shortly")
            }
            FetchError::TokenExpired { .. } => f.write_str("access token expired"),
            FetchError::NotOauth(s) | FetchError::Other(s) => f.write_str(s),
        }
    }
}

/// The failure a caller (the dashboard) gets: a kind the panel renders
/// differently per case — calm for `expired`/`notOauth`, error styling for
/// `other` — plus the one-line message.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageError {
    pub kind: UsageErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageErrorKind {
    Expired,
    NotOauth,
    RateLimited,
    Other,
}

impl UsageError {
    fn other(message: impl Into<String>) -> Self {
        Self {
            kind: UsageErrorKind::Other,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<UsageError> for String {
    fn from(e: UsageError) -> Self {
        e.message
    }
}

/// The persisted backoff stamp (`usage-backoff.json`). `until_ms` is unix
/// epoch ms — wall-clock, because it must survive a process restart.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backoff {
    #[serde(default)]
    pub until_ms: u64,
    /// Consecutive 429s without an intervening success — the exponent.
    #[serde(default)]
    pub consecutive: u32,
}

impl Backoff {
    fn active(&self, now_ms: u64) -> bool {
        self.until_ms > now_ms
    }

    /// The window a further 429 opens (pure): `Retry-After` verbatim when
    /// present (clamped to sanity), else `BACKOFF_BASE · 2^consecutive`
    /// capped at `BACKOFF_MAX`.
    pub fn next(&self, now_ms: u64, retry_after: Option<Duration>) -> Backoff {
        let consecutive = self.consecutive.saturating_add(1);
        let window = match retry_after {
            Some(d) => d.min(RETRY_AFTER_MAX),
            None => {
                let factor = 1u32.checked_shl(consecutive - 1).unwrap_or(u32::MAX);
                BACKOFF_BASE
                    .checked_mul(factor)
                    .unwrap_or(BACKOFF_MAX)
                    .min(BACKOFF_MAX)
            }
        };
        Backoff {
            until_ms: now_ms.saturating_add(window.as_millis().min(u64::MAX as u128) as u64),
            consecutive,
        }
    }
}

/// What a caller gets: the snapshot plus its provenance, so the dashboard
/// can say "cached, rate limited until …" instead of passing stale gauges
/// off as live.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Served {
    #[serde(flatten)]
    pub snapshot: UsageSnapshot,
    /// Unix ms when this snapshot's data actually came off the wire.
    pub fetched_at_ms: u64,
    /// True when served past the caller's `max_age` because a backoff is
    /// open and this is the best we have.
    pub stale: bool,
    /// End of the open rate-limit window, when one is open.
    pub backoff_until_ms: Option<u64>,
}

/// The injected fetch: the real one is `usage::fetch_snapshot` run on the
/// crate runtime; tests inject a counter.
pub type Fetcher = Arc<dyn Fn(Duration) -> Result<UsageSnapshot, FetchError> + Send + Sync>;
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

struct Inner {
    /// Last good snapshot: its monotonic age anchor, its wall-clock stamp,
    /// and the data.
    good: Option<(Instant, u64, UsageSnapshot)>,
    /// Last non-429 failure, re-served inside [`ERROR_TTL`].
    err: Option<(Instant, UsageError)>,
    backoff: Backoff,
}

pub struct UsageCache {
    inner: Mutex<Inner>,
    /// Where the backoff stamp persists; `None` = in-memory only (tests, or
    /// no data dir).
    path: Option<PathBuf>,
    fetch: Fetcher,
    now_ms: Clock,
}

impl UsageCache {
    /// The app's cache: the real fetch on the crate runtime, the real
    /// clock, the backoff stamp loaded from (and persisted to) `path`.
    pub fn new(path: Option<PathBuf>) -> Self {
        let fetch: Fetcher =
            Arc::new(|timeout: Duration| super::block_on(super::fetch_snapshot(timeout)));
        Self::with_parts(path, fetch, Arc::new(unix_ms))
    }

    /// Construct with injected edges. Loads a persisted backoff from `path`
    /// (a missing or unreadable file is an empty backoff — never an error).
    pub fn with_parts(path: Option<PathBuf>, fetch: Fetcher, now_ms: Clock) -> Self {
        let backoff = path
            .as_deref()
            .and_then(load_backoff)
            .unwrap_or_default();
        Self {
            inner: Mutex::new(Inner {
                good: None,
                err: None,
                backoff,
            }),
            path,
            fetch,
            now_ms,
        }
    }

    /// The open backoff window's end, if one is open right now.
    pub fn backoff_until_ms(&self) -> Option<u64> {
        let g = self.inner.lock().unwrap();
        let now = (self.now_ms)();
        g.backoff.active(now).then_some(g.backoff.until_ms)
    }

    /// Serve a snapshot no older than `max_age`, fetching (with `timeout`)
    /// only when the rules in the module doc allow. The lock is held across
    /// the fetch on purpose — concurrent callers wait for and share the one
    /// in-flight result (a sweep-thread caller can therefore wait behind a
    /// dashboard fetch for up to its 30 s budget; it holds no other lock).
    pub fn get(&self, timeout: Duration, max_age: Duration) -> Result<Served, UsageError> {
        let mut g = self.inner.lock().unwrap();
        let now = (self.now_ms)();

        if let Some((at, fetched_at, snap)) = &g.good {
            if at.elapsed() < max_age {
                return Ok(Served {
                    snapshot: snap.clone(),
                    fetched_at_ms: *fetched_at,
                    stale: false,
                    backoff_until_ms: g.backoff.active(now).then_some(g.backoff.until_ms),
                });
            }
        }
        if g.backoff.active(now) {
            return served_during_backoff(&g, now);
        }
        if let Some((at, e)) = &g.err {
            if at.elapsed() < ERROR_TTL {
                return Err(e.clone());
            }
        }

        match (self.fetch)(timeout) {
            Ok(snap) => {
                g.good = Some((Instant::now(), now, snap.clone()));
                g.err = None;
                if g.backoff != Backoff::default() {
                    g.backoff = Backoff::default();
                    self.persist(&g.backoff);
                }
                Ok(Served {
                    snapshot: snap,
                    fetched_at_ms: now,
                    stale: false,
                    backoff_until_ms: None,
                })
            }
            Err(FetchError::RateLimited { retry_after }) => {
                g.backoff = g.backoff.next(now, retry_after);
                self.persist(&g.backoff);
                eprintln!(
                    "fly core: usage endpoint rate limited (429) — backing off {} (consecutive: {})",
                    human_duration(g.backoff.until_ms.saturating_sub(now)),
                    g.backoff.consecutive
                );
                served_during_backoff(&g, now)
            }
            Err(FetchError::TokenExpired { .. }) => {
                // Local verdict, no request: re-served for ERROR_TTL so a
                // mount burst doesn't re-read the file, short enough that a
                // session starting under that dir is noticed promptly.
                let e = UsageError {
                    kind: UsageErrorKind::Expired,
                    message: "access token expired".into(),
                };
                g.err = Some((Instant::now(), e.clone()));
                Err(e)
            }
            Err(FetchError::NotOauth(msg)) => {
                let e = UsageError {
                    kind: UsageErrorKind::NotOauth,
                    message: msg,
                };
                g.err = Some((Instant::now(), e.clone()));
                Err(e)
            }
            Err(FetchError::Other(msg)) => {
                let e = UsageError::other(msg);
                g.err = Some((Instant::now(), e.clone()));
                Err(e)
            }
        }
    }

    fn persist(&self, b: &Backoff) {
        if let Some(path) = &self.path {
            if let Err(e) = store_backoff(path, b) {
                eprintln!("fly core: couldn't persist usage backoff to {}: {e}", path.display());
            }
        }
    }
}

/// Inside an open window: the last good snapshot marked stale, else the
/// one-line refusal naming when the next try is allowed.
fn served_during_backoff(g: &Inner, now: u64) -> Result<Served, UsageError> {
    match &g.good {
        Some((_, fetched_at, snap)) => Ok(Served {
            snapshot: snap.clone(),
            fetched_at_ms: *fetched_at,
            stale: true,
            backoff_until_ms: Some(g.backoff.until_ms),
        }),
        None => Err(UsageError {
            kind: UsageErrorKind::RateLimited,
            message: format!(
                "rate limited fetching usage — next try in {}",
                human_duration(g.backoff.until_ms.saturating_sub(now))
            ),
        }),
    }
}

/// The per-account cache registry (multi-account-usage-gauges U3, KTD3):
/// one [`UsageCache`] per [`Account`], created on first use and kept for
/// the process, each with its own persisted backoff file — the primary's
/// stays `usage-backoff.json` byte-for-byte, an extra's is
/// `usage-backoff.<id>.json`. The primary cache is built eagerly and handed
/// to the automations gate (R6): nothing identity-bearing ever sees an
/// extra account.
pub struct UsageCaches {
    data_dir: Option<PathBuf>,
    primary: Arc<UsageCache>,
    extras: Mutex<HashMap<AccountId, Arc<UsageCache>>>,
    /// Builds an extra account's fetcher — the real one closes over the
    /// account's credentials path; tests inject scripts.
    make_fetcher: Arc<dyn Fn(&Account) -> Fetcher + Send + Sync>,
    now_ms: Clock,
}

impl UsageCaches {
    /// The app's registry: real fetchers, real clock, backoff files under
    /// `data_dir` (`None` = in-memory only).
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        let make: Arc<dyn Fn(&Account) -> Fetcher + Send + Sync> = Arc::new(|a: &Account| {
            let path = a.credentials_path();
            Arc::new(move |timeout: Duration| {
                super::block_on(super::fetch_snapshot_at(&path, timeout))
            })
        });
        let primary = Arc::new(UsageCache::new(
            data_dir.as_ref().map(|d| d.join("usage-backoff.json")),
        ));
        Self::with_parts(data_dir, primary, make, Arc::new(unix_ms))
    }

    pub fn with_parts(
        data_dir: Option<PathBuf>,
        primary: Arc<UsageCache>,
        make_fetcher: Arc<dyn Fn(&Account) -> Fetcher + Send + Sync>,
        now_ms: Clock,
    ) -> Self {
        Self {
            data_dir,
            primary,
            extras: Mutex::new(HashMap::new()),
            make_fetcher,
            now_ms,
        }
    }

    /// The primary login's cache — what the automations gate binds to.
    pub fn primary(&self) -> Arc<UsageCache> {
        Arc::clone(&self.primary)
    }

    fn cache_for(&self, account: &Account) -> Arc<UsageCache> {
        if account.is_primary() {
            return self.primary();
        }
        let mut extras = self.extras.lock().unwrap();
        Arc::clone(extras.entry(account.id.clone()).or_insert_with(|| {
            let path = self
                .data_dir
                .as_ref()
                .map(|d| d.join(format!("usage-backoff.{}.json", account.id.0)));
            Arc::new(UsageCache::with_parts(
                path,
                (self.make_fetcher)(account),
                Arc::clone(&self.now_ms),
            ))
        }))
    }

    /// One dashboard open: every account fetched **concurrently** (KTD7 —
    /// a dead account can't serialize the others behind its timeout), each
    /// through its own cache. Order = `accounts` order (primary first, by
    /// the resolver's contract). An expired token's message carries the
    /// account's dir-based refresh hint (R9).
    pub fn snapshots(
        &self,
        accounts: &[Account],
        timeout: Duration,
        max_age: Duration,
    ) -> Vec<AccountUsage> {
        let caches: Vec<Arc<UsageCache>> = accounts.iter().map(|a| self.cache_for(a)).collect();
        let results: Vec<Result<Served, UsageError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = caches
                .iter()
                .map(|c| scope.spawn(move || c.get(timeout, max_age)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(UsageError::other("usage fetch panicked")))
                })
                .collect()
        });
        accounts
            .iter()
            .zip(results)
            .map(|(a, r)| {
                let (ok, err) = match r {
                    Ok(s) => (Some(s), None),
                    Err(mut e) => {
                        if e.kind == UsageErrorKind::Expired {
                            e.message = format!("{} · {}", e.message, a.refresh_hint());
                        }
                        (None, Some(e))
                    }
                };
                AccountUsage {
                    id: a.id.0.clone(),
                    label: a.label.clone(),
                    primary: a.is_primary(),
                    config_dir: a.dir.display().to_string(),
                    ok,
                    err,
                }
            })
            .collect()
    }
}

fn load_backoff(path: &Path) -> Option<Backoff> {
    let body = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&body).ok()
}

/// Atomic write (temp + rename) so a crash mid-write can't leave a torn
/// stamp for the next boot to misread.
fn store_backoff(path: &Path, b: &Backoff) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(b)?)?;
    std::fs::rename(&tmp, path)
}

pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// `4m 59s` / `1h 0m` — for the log line and the no-cache refusal.
fn human_duration(ms: u64) -> String {
    let secs = ms.div_ceil(1000);
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    const NOW: u64 = 1_782_820_199_000;

    fn snap(tag: &str) -> UsageSnapshot {
        UsageSnapshot {
            limits: vec![],
            plan: Some(tag.into()),
        }
    }

    /// A scripted fetcher: pops the next outcome, counts calls.
    struct Script {
        outcomes: Mutex<std::collections::VecDeque<Result<UsageSnapshot, FetchError>>>,
        calls: AtomicUsize,
    }

    fn harness(
        path: Option<PathBuf>,
        outcomes: Vec<Result<UsageSnapshot, FetchError>>,
    ) -> (UsageCache, Arc<Script>, Arc<AtomicU64>) {
        let script = Arc::new(Script {
            outcomes: Mutex::new(outcomes.into()),
            calls: AtomicUsize::new(0),
        });
        let clock = Arc::new(AtomicU64::new(NOW));
        let s = Arc::clone(&script);
        let fetch: Fetcher = Arc::new(move |_t| {
            s.calls.fetch_add(1, Ordering::SeqCst);
            s.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(FetchError::Other("script exhausted".into())))
        });
        let c = Arc::clone(&clock);
        let cache = UsageCache::with_parts(path, fetch, Arc::new(move || c.load(Ordering::SeqCst)));
        (cache, script, clock)
    }

    fn calls(s: &Script) -> usize {
        s.calls.load(Ordering::SeqCst)
    }

    #[test]
    fn a_burst_shares_one_fetch_within_the_fresh_ttl() {
        // The incident shape: many dashboard mounts inside a minute → one request.
        let (cache, script, _) = harness(None, vec![Ok(snap("a"))]);
        for _ in 0..10 {
            let s = cache.get(Duration::from_secs(1), FRESH_TTL).unwrap();
            assert_eq!(s.snapshot.plan.as_deref(), Some("a"));
            assert!(!s.stale);
            assert_eq!(s.fetched_at_ms, NOW);
        }
        assert_eq!(calls(&script), 1);
    }

    #[test]
    fn a_zero_max_age_forces_a_fetch() {
        let (cache, script, _) = harness(None, vec![Ok(snap("a")), Ok(snap("b"))]);
        cache.get(Duration::from_secs(1), FRESH_TTL).unwrap();
        let s = cache.get(Duration::from_secs(1), Duration::ZERO).unwrap();
        assert_eq!(s.snapshot.plan.as_deref(), Some("b"));
        assert_eq!(calls(&script), 2);
    }

    #[test]
    fn a_429_with_nothing_cached_is_a_refusal_naming_the_wait() {
        let (cache, script, clock) = harness(
            None,
            vec![Err(FetchError::RateLimited { retry_after: None })],
        );
        let e = cache.get(Duration::from_secs(1), FRESH_TTL).unwrap_err();
        assert_eq!(e.kind, UsageErrorKind::RateLimited);
        assert!(e.message.starts_with("rate limited fetching usage — next try in 5m"), "{e}");
        assert_eq!(cache.backoff_until_ms(), Some(NOW + 5 * 60 * 1000));
        // Inside the window nothing fetches, however hard the caller asks.
        for _ in 0..5 {
            assert!(cache.get(Duration::from_secs(1), Duration::ZERO).is_err());
        }
        assert_eq!(calls(&script), 1);
        // Past it, the next call really tries again.
        clock.store(NOW + 5 * 60 * 1000, Ordering::SeqCst);
        let _ = cache.get(Duration::from_secs(1), Duration::ZERO);
        assert_eq!(calls(&script), 2);
    }

    #[test]
    fn a_429_after_a_good_snapshot_serves_it_stale_with_the_window_end() {
        let (cache, script, clock) = harness(
            None,
            vec![
                Ok(snap("a")),
                Err(FetchError::RateLimited { retry_after: None }),
            ],
        );
        cache.get(Duration::from_secs(1), FRESH_TTL).unwrap();
        clock.store(NOW + 120_000, Ordering::SeqCst);
        let s = cache.get(Duration::from_secs(1), Duration::ZERO).unwrap();
        assert!(s.stale);
        assert_eq!(s.snapshot.plan.as_deref(), Some("a"));
        assert_eq!(s.fetched_at_ms, NOW);
        assert_eq!(s.backoff_until_ms, Some(NOW + 120_000 + 5 * 60 * 1000));
        assert_eq!(calls(&script), 2);
    }

    #[test]
    fn consecutive_429s_double_up_to_the_cap_and_a_success_resets() {
        let b0 = Backoff::default();
        let b1 = b0.next(NOW, None);
        assert_eq!(b1.until_ms - NOW, 5 * 60 * 1000);
        let b2 = b1.next(NOW, None);
        assert_eq!(b2.until_ms - NOW, 10 * 60 * 1000);
        let b3 = b2.next(NOW, None);
        assert_eq!(b3.until_ms - NOW, 20 * 60 * 1000);
        let mut b = b3;
        for _ in 0..40 {
            b = b.next(NOW, None); // shift overflow must saturate, never panic
        }
        assert_eq!(b.until_ms - NOW, 60 * 60 * 1000);

        // Retry-After wins verbatim, clamped to sanity.
        let ra = b0.next(NOW, Some(Duration::from_secs(42)));
        assert_eq!(ra.until_ms - NOW, 42_000);
        let huge = b0.next(NOW, Some(Duration::from_secs(10 * 24 * 3600)));
        assert_eq!(huge.until_ms - NOW, 24 * 3600 * 1000);

        // Through the cache: 429, 429, then a success clears the stamp.
        let (cache, _, clock) = harness(
            None,
            vec![
                Err(FetchError::RateLimited { retry_after: None }),
                Err(FetchError::RateLimited { retry_after: None }),
                Ok(snap("ok")),
            ],
        );
        let _ = cache.get(Duration::from_secs(1), FRESH_TTL);
        clock.store(NOW + 6 * 60 * 1000, Ordering::SeqCst);
        let _ = cache.get(Duration::from_secs(1), FRESH_TTL);
        assert_eq!(
            cache.backoff_until_ms(),
            Some(NOW + 6 * 60 * 1000 + 10 * 60 * 1000)
        );
        clock.store(NOW + 30 * 60 * 1000, Ordering::SeqCst);
        let s = cache.get(Duration::from_secs(1), FRESH_TTL).unwrap();
        assert!(!s.stale);
        assert_eq!(cache.backoff_until_ms(), None);
    }

    #[test]
    fn the_backoff_stamp_survives_a_restart() {
        // The "reboot over reboot" case: a fresh cache on the same path
        // (a rebooted core) inherits the open window and does not fetch.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested").join("usage-backoff.json");
        let (first, s1, _) = harness(
            Some(path.clone()),
            vec![Err(FetchError::RateLimited { retry_after: None })],
        );
        assert!(first.get(Duration::from_secs(1), FRESH_TTL).is_err());
        assert_eq!(calls(&s1), 1);
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists(), "temp file renamed away");

        let (second, s2, clock) = harness(Some(path.clone()), vec![Ok(snap("later"))]);
        assert_eq!(second.backoff_until_ms(), Some(NOW + 5 * 60 * 1000));
        assert!(second.get(Duration::from_secs(1), Duration::ZERO).is_err());
        assert_eq!(calls(&s2), 0, "no fetch inside the inherited window");

        // After the window a success lands and clears the file's stamp.
        clock.store(NOW + 10 * 60 * 1000, Ordering::SeqCst);
        second.get(Duration::from_secs(1), FRESH_TTL).unwrap();
        assert_eq!(calls(&s2), 1);
        let on_disk: Backoff = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk, Backoff::default());
    }

    #[test]
    fn an_expired_or_garbage_stamp_on_disk_does_not_block() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("usage-backoff.json");
        std::fs::write(&path, "{not json").unwrap();
        let (c, s, _) = harness(Some(path.clone()), vec![Ok(snap("a"))]);
        assert!(c.get(Duration::from_secs(1), FRESH_TTL).is_ok());
        assert_eq!(calls(&s), 1);

        std::fs::write(
            &path,
            serde_json::to_string(&Backoff { until_ms: NOW - 1, consecutive: 3 }).unwrap(),
        )
        .unwrap();
        let (c, s, _) = harness(Some(path), vec![Ok(snap("a"))]);
        assert_eq!(c.backoff_until_ms(), None);
        assert!(c.get(Duration::from_secs(1), FRESH_TTL).is_ok());
        assert_eq!(calls(&s), 1);
    }

    #[test]
    fn a_plain_failure_is_reserved_briefly_then_retried() {
        let (cache, script, _) = harness(
            None,
            vec![Err(FetchError::Other("offline".into())), Ok(snap("back"))],
        );
        assert_eq!(cache.get(Duration::from_secs(1), FRESH_TTL).unwrap_err(), UsageError::other("offline"));
        assert_eq!(cache.get(Duration::from_secs(1), Duration::ZERO).unwrap_err().message, "offline");
        assert_eq!(calls(&script), 1, "inside ERROR_TTL: re-served, not re-probed");
        assert_eq!(cache.backoff_until_ms(), None, "a plain failure opens no backoff");
    }

    #[test]
    fn expired_and_not_oauth_are_calm_local_verdicts_without_backoff() {
        let (cache, script, _) = harness(
            None,
            vec![
                Err(FetchError::TokenExpired { expired_at_ms: NOW - 1 }),
                Err(FetchError::NotOauth("no claude.ai login in /x".into())),
            ],
        );
        let e = cache.get(Duration::from_secs(1), FRESH_TTL).unwrap_err();
        assert_eq!(e.kind, UsageErrorKind::Expired);
        assert_eq!(cache.get(Duration::from_secs(1), Duration::ZERO).unwrap_err().kind, UsageErrorKind::Expired);
        assert_eq!(calls(&script), 1, "re-served inside ERROR_TTL");
        assert_eq!(cache.backoff_until_ms(), None);
        // A second cache for a non-login profile.
        let (c2, _, _) = harness(None, vec![Err(FetchError::NotOauth("nope".into()))]);
        let e = c2.get(Duration::from_secs(1), FRESH_TTL).unwrap_err();
        assert_eq!(e.kind, UsageErrorKind::NotOauth);
        assert_eq!(e.message, "nope");
    }

    fn account(id: &str, dir: &str) -> Account {
        Account {
            id: if id == "primary" { AccountId::primary() } else { AccountId(id.into()) },
            label: id.into(),
            dir: PathBuf::from(dir),
        }
    }

    #[test]
    fn the_registry_keeps_one_cache_per_account_with_its_own_backoff_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (primary, _, _) = harness(None, vec![Ok(snap("p")), Ok(snap("p2"))]);
        let made = Arc::new(AtomicUsize::new(0));
        let m = Arc::clone(&made);
        let make: Arc<dyn Fn(&Account) -> Fetcher + Send + Sync> = Arc::new(move |a: &Account| {
            m.fetch_add(1, Ordering::SeqCst);
            let tag = a.label.clone();
            if tag == "slow-429" {
                Arc::new(|_t| Err(FetchError::RateLimited { retry_after: None }))
            } else {
                Arc::new(move |_t| Ok(snap(&tag)))
            }
        });
        let reg = UsageCaches::with_parts(
            Some(tmp.path().to_path_buf()),
            Arc::new(primary),
            make,
            Arc::new(|| NOW),
        );
        let accounts = vec![
            account("primary", "/h/.claude"),
            account("dir-aaa", "/h/.claude-a"),
            account("slow-429", "/h/.claude-b"),
        ];
        // Relabel the third so its fetcher script is the 429 one.
        let mut accounts = accounts;
        accounts[2].label = "slow-429".into();

        let out = reg.snapshots(&accounts, Duration::from_secs(1), FRESH_TTL);
        assert_eq!(out.len(), 3);
        assert!(out[0].primary && out[0].ok.as_ref().unwrap().snapshot.plan.as_deref() == Some("p"));
        assert_eq!(out[1].ok.as_ref().unwrap().snapshot.plan.as_deref(), Some("dir-aaa"));
        assert_eq!(out[2].err.as_ref().unwrap().kind, UsageErrorKind::RateLimited, "one account's failure never hides the others");
        assert_eq!(out[2].config_dir, "/h/.claude-b");
        // Backoff landed in the extra's own file, not the primary's (KTD3).
        assert!(tmp.path().join("usage-backoff.slow-429.json").exists());
        assert!(!tmp.path().join("usage-backoff.json").exists());
        // Caches are kept: a second round builds no new fetchers and the
        // primary is served from its fresh TTL (still "p", not "p2").
        let out = reg.snapshots(&accounts, Duration::from_secs(1), FRESH_TTL);
        assert_eq!(made.load(Ordering::SeqCst), 2);
        assert_eq!(out[0].ok.as_ref().unwrap().snapshot.plan.as_deref(), Some("p"));
        // The gate's handle IS the primary cache (R6).
        assert!(Arc::ptr_eq(&reg.primary(), &reg.cache_for(&accounts[0])));
    }

    #[test]
    fn an_expired_token_message_carries_the_dir_based_hint() {
        let (primary, _, _) = harness(None, vec![Err(FetchError::TokenExpired { expired_at_ms: 1 })]);
        let make: Arc<dyn Fn(&Account) -> Fetcher + Send + Sync> =
            Arc::new(|_a: &Account| Arc::new(|_t| Err(FetchError::TokenExpired { expired_at_ms: 1 })));
        let reg = UsageCaches::with_parts(None, Arc::new(primary), make, Arc::new(|| NOW));
        let out = reg.snapshots(&[account("dir-x", "/h/.claude-work")], Duration::from_secs(1), FRESH_TTL);
        let e = out[0].err.as_ref().unwrap();
        assert_eq!(e.kind, UsageErrorKind::Expired);
        assert_eq!(
            e.message,
            "access token expired · start a Claude Code session with CLAUDE_CONFIG_DIR=/h/.claude-work to refresh"
        );
    }

    #[test]
    fn human_duration_reads_naturally() {
        assert_eq!(human_duration(4_500), "5s");
        assert_eq!(human_duration(5 * 60 * 1000), "5m 0s");
        assert_eq!(human_duration(3_600_000 + 60_000), "1h 1m");
    }
}
