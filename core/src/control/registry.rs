//! **The** command table (Electron-shell migration U2; the sole surface
//! since the Tauri shell's retirement, 2026-08-27-001): every command the
//! frontend invokes, registered under the exact name and camelCase argument
//! keys `src/ipc.ts` sends (KTD1 — `tests/control_registry.rs` pins them; a
//! rename is a wire change). This file is a dispatch table, not a home for
//! logic (2026-08-27-001 KTD3): each arm parses its args and calls a manager
//! method or a plain fn in the owning module — `stream::write_input`,
//! `stream::set_visible_panes`, `automations::dashboard_snapshot`, … — so
//! behavior is testable without the socket.
//!
//! A new command goes in TWO places: the frontend wrapper (`src/ipc.ts` or
//! the lib/ model next to it) and here.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Value};

use super::server::CommandHandler;
use crate::automations::AutomationManager;
use crate::config::{Config, ConfigStore};
use crate::feed::FeedState;
use crate::hooks::TokenRegistry;
use crate::pty::{PaneId, PtyManager};
use crate::state::AttentionManager;
use crate::stream::coalesce::CoalescerRegistry;
use crate::stream::{spawn_pane_with, SpawnDeps, SpawnRequest};

/// Where a registry-dispatched command sends events (`pane://…` names, KTD1) —
/// the canonical alias lives beside the spawn machinery in `stream`.
/// `fly core` wires this to `ControlServer::broadcast_event`; tests record.
pub use crate::stream::EventSink;

/// Per-pane raw-output fan-out: `(paneId, bytes)` → the KTD3 binary frames.
/// `fly core` wires this to `ControlServer::broadcast_pane_output`.
pub type PaneBytesSink = Arc<dyn Fn(u64, Vec<u8>) + Send + Sync>;

/// The shared state a registry closes over (the `Backend` fields).
/// `automations`/`alerts`/`feed` are optional
/// because the U3 core boots without the automations subsystem and feed
/// listener (they arrive with U3.5's full backend host); their commands
/// answer a clear error when absent.
pub struct CoreHandles {
    pub pty: Arc<PtyManager>,
    pub tokens: Arc<TokenRegistry>,
    pub attention: Arc<AttentionManager>,
    pub config: Arc<ConfigStore>,
    pub coalescers: Arc<CoalescerRegistry>,
    pub automations: Option<Arc<AutomationManager>>,
    pub alerts: Option<Arc<crate::automations::alerts::AlertsLog>>,
    pub feed: Option<Arc<FeedState>>,
    /// The per-account usage cache registry (`usage/cache.rs`): every
    /// `usage_snapshots` goes through it, so a renderer crash loop can't
    /// turn the dashboard-open fetch into a timer (2026-09-01).
    pub usage: Arc<crate::usage::UsageCaches>,
    /// Injected into every spawned pane's env as `FLY_SOCKET_PATH` — the
    /// stable per-flavor hook-socket path (tmux-substrate KTD8). The U3 core
    /// stamps the path before the hook *server* exists there (U3.5 boots it);
    /// pane env must already point at the right place.
    pub hook_socket_path: std::path::PathBuf,
    pub launch_mode: crate::LaunchMode,
    pub events: EventSink,
    pub pane_bytes: PaneBytesSink,
    /// `core/shutdown` trigger (U6): asks the host to run the ordered
    /// teardown (`backend::ordered_shutdown`) and exit. `None` (tests, or a
    /// host that owns its own lifetime) answers a clear error. The handler
    /// only *requests* — the host tears down after the response has flushed,
    /// so the caller sees its ack.
    pub shutdown: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("bad arguments: {e}"))
}

fn to_ok<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| format!("serialize: {e}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaneArg {
    pane_id: PaneId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeafArgs {
    leaf_key: String,
    #[serde(default)]
    live_cwd: Option<String>,
}

/// Build the command handler for a core serving these handles. The returned
/// closure runs on a connection's read thread (`docs/core-protocol.md`).
pub fn build_registry(h: CoreHandles) -> CommandHandler {
    Arc::new(move |cmd, args| {
        match cmd {
            // ---- protocol built-ins -------------------------------------
            "core/ping" => Ok(json!({
                "pong": true,
                "version": env!("CARGO_PKG_VERSION"),
            })),
            "core/shutdown" => match &h.shutdown {
                Some(trigger) => {
                    trigger();
                    Ok(json!({ "shuttingDown": true }))
                }
                None => Err("this host does not accept core/shutdown".into()),
            },

            // ---- shell/session glue -------------------------------------
            "frontend_log" => {
                #[derive(Deserialize)]
                struct A {
                    msg: String,
                }
                let a: A = parse(args)?;
                // Uncaught renderer errors land in the core's stderr, where
                // the shell's log capture can see them.
                eprintln!("[fly-webview] {}", a.msg);
                Ok(Value::Null)
            }

            // ---- config -------------------------------------------------
            "get_config" => to_ok(h.config.get()),
            "set_config" => {
                #[derive(Deserialize)]
                struct A {
                    config: Config,
                }
                let a: A = parse(args)?;
                h.config.set(a.config.clone())?;
                to_ok(a.config)
            }

            // ---- pty ----------------------------------------------------
            "pty_write" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    pane_id: PaneId,
                    data: String,
                }
                let a: A = parse(args)?;
                crate::stream::write_input(&h.pty, &h.attention, &h.events, a.pane_id, &a.data)?;
                Ok(Value::Null)
            }
            "pty_resize" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    pane_id: PaneId,
                    rows: u16,
                    cols: u16,
                }
                let a: A = parse(args)?;
                h.pty.resize(a.pane_id, a.rows, a.cols)?;
                Ok(Value::Null)
            }
            "close_pane" => {
                let a: PaneArg = parse(args)?;
                h.pty.close(a.pane_id)?;
                Ok(Value::Null)
            }
            "pty_pause" => {
                let a: PaneArg = parse(args)?;
                h.pty.pause(a.pane_id)?;
                Ok(Value::Null)
            }
            "pty_resume" => {
                let a: PaneArg = parse(args)?;
                h.pty.resume(a.pane_id)?;
                Ok(Value::Null)
            }
            "pane_cwd" => {
                let a: PaneArg = parse(args)?;
                to_ok(h.pty.cwd(a.pane_id).map(|p| p.to_string_lossy().into_owned()))
            }
            "pane_command" => {
                let a: PaneArg = parse(args)?;
                to_ok(h.pty.pane_command(a.pane_id))
            }
            "pane_session_id" => {
                let a: PaneArg = parse(args)?;
                to_ok(h.pty.pane_session_id(a.pane_id))
            }
            "pane_activity" => {
                let a: PaneArg = parse(args)?;
                to_ok(crate::pty::pane_activity_snapshot(&h.pty, a.pane_id))
            }
            "panes_status" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    pane_ids: Vec<PaneId>,
                }
                let a: A = parse(args)?;
                to_ok(h.pty.panes_status(&a.pane_ids))
            }

            // ---- attention / focus replication --------------------------
            "attach_pane" => {
                let a: PaneArg = parse(args)?;
                crate::stream::attach_pane_now(&h.pty, &h.config, a.pane_id)?;
                Ok(Value::Null)
            }
            "set_visible_panes" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    pane_ids: Vec<PaneId>,
                }
                let a: A = parse(args)?;
                crate::stream::set_visible_panes(&h.attention, &h.coalescers, &h.events, &a.pane_ids);
                Ok(Value::Null)
            }
            "set_window_foreground" => {
                #[derive(Deserialize)]
                struct A {
                    foregrounded: bool,
                }
                let a: A = parse(args)?;
                crate::stream::set_window_foreground(&h.attention, &h.events, a.foregrounded);
                Ok(Value::Null)
            }
            "set_panel_open" => {
                #[derive(Deserialize)]
                struct A {
                    open: bool,
                }
                let a: A = parse(args)?;
                h.attention.set_panel_open(a.open);
                Ok(Value::Null)
            }
            "set_muted" => {
                #[derive(Deserialize)]
                struct A {
                    muted: bool,
                }
                let a: A = parse(args)?;
                h.attention.set_muted(a.muted);
                Ok(Value::Null)
            }
            "set_workspace_muted" => {
                #[derive(Deserialize)]
                struct A {
                    workspace: String,
                    muted: bool,
                }
                let a: A = parse(args)?;
                h.attention.set_workspace_muted(a.workspace, a.muted);
                Ok(Value::Null)
            }
            "set_pane_workspace" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    pane_id: PaneId,
                    workspace: String,
                }
                let a: A = parse(args)?;
                h.attention.set_pane_workspace(a.pane_id, a.workspace);
                Ok(Value::Null)
            }

            // ---- session / scrollback (plain fns, no managed state) -----
            "save_session" => {
                #[derive(Deserialize)]
                struct A {
                    layout: Value,
                }
                let a: A = parse(args)?;
                crate::session::save_session(a.layout)?;
                Ok(Value::Null)
            }
            "load_session" => to_ok(crate::session::load_session()),
            "save_scrollback" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    pane_key: String,
                    data: String,
                }
                let a: A = parse(args)?;
                crate::session::save_scrollback(a.pane_key, a.data)?;
                Ok(Value::Null)
            }
            "load_scrollback" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    pane_key: String,
                }
                let a: A = parse(args)?;
                to_ok(crate::session::load_scrollback(a.pane_key))
            }

            // ---- resume / attribution -----------------------------------
            "load_resume_records" => to_ok(crate::session::resume::load_resume_records()),
            "save_resume_record" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    leaf_key: String,
                    argv: Vec<String>,
                }
                let a: A = parse(args)?;
                crate::session::resume::save_resume_record(a.leaf_key, a.argv)?;
                Ok(Value::Null)
            }
            "save_resume_session" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    leaf_key: String,
                    session_id: String,
                    #[serde(default)]
                    session_cwd: Option<String>,
                }
                let a: A = parse(args)?;
                to_ok(crate::session::resume::save_resume_session(
                    a.leaf_key,
                    a.session_id,
                    a.session_cwd,
                )?)
            }
            "save_session_pick" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    leaf_key: String,
                    session_id: String,
                    #[serde(default)]
                    session_cwd: Option<String>,
                }
                let a: A = parse(args)?;
                to_ok(crate::session::resume::save_session_pick(
                    a.leaf_key,
                    a.session_id,
                    a.session_cwd,
                )?)
            }
            "reset_pane_attribution" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    leaf_key: String,
                }
                let a: A = parse(args)?;
                crate::session::resume::reset_pane_attribution(a.leaf_key)?;
                Ok(Value::Null)
            }
            "prune_resume_records" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    live_leaf_keys: Vec<String>,
                }
                let a: A = parse(args)?;
                crate::session::resume::prune_resume_records(a.live_leaf_keys)?;
                Ok(Value::Null)
            }

            // ---- transcript / handoff -----------------------------------
            "continue_target" => {
                #[derive(Deserialize)]
                struct A {
                    cwd: String,
                }
                let a: A = parse(args)?;
                to_ok(crate::session::transcript::continue_target(a.cwd))
            }
            "qualifying_session_count" => {
                #[derive(Deserialize)]
                struct A {
                    cwd: String,
                }
                let a: A = parse(args)?;
                to_ok(crate::session::transcript::qualifying_session_count(a.cwd))
            }
            "resolve_resume_spawn_cwd" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    session_id: String,
                    recorded_cwd: String,
                }
                let a: A = parse(args)?;
                to_ok(crate::session::transcript::resolve_resume_spawn_cwd(
                    a.session_id,
                    a.recorded_cwd,
                ))
            }
            "resolve_handoff_target" => {
                let a: LeafArgs = parse(args)?;
                to_ok(crate::session::handoff::resolve_handoff_target(
                    a.leaf_key, a.live_cwd,
                ))
            }
            "list_handoff_candidates" => {
                let a: LeafArgs = parse(args)?;
                to_ok(crate::session::handoff::list_handoff_candidates(
                    a.leaf_key, a.live_cwd,
                ))
            }

            // ---- usage --------------------------------------------------
            // Blocks the connection thread for the fetch's own timeout on
            // the crate runtime (KTD5) — the dashboard-open one-shot
            // (KTD-C), not a hot path — via the per-account caches, which
            // serve a fresh-enough snapshot without a request and refuse to
            // fetch inside a 429 backoff window. `fresh: true` (the panel's
            // ↻) narrows the reuse window to a double-click's worth; nothing
            // bypasses the backoff. Accounts resolve from the live config
            // each call (multi-account-usage-gauges U4), primary first.
            "usage_snapshots" => {
                #[derive(Deserialize, Default)]
                struct A {
                    #[serde(default)]
                    fresh: bool,
                }
                let a: A = if args.is_null() { A::default() } else { parse(args)? };
                let max_age = if a.fresh {
                    crate::usage::cache::REFRESH_TTL
                } else {
                    crate::usage::cache::FRESH_TTL
                };
                let primary = crate::usage::accounts::primary_dir()
                    .ok_or("no HOME or CLAUDE_CONFIG_DIR set to locate Claude credentials")?;
                let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
                let accounts = crate::usage::accounts::resolve_accounts(
                    &h.config.get().usage,
                    primary,
                    home.as_deref(),
                    &|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()),
                    &|p| std::fs::read_to_string(p).ok(),
                );
                to_ok(json!({
                    "accounts": h.usage.snapshots(&accounts, crate::usage::REQUEST_TIMEOUT, max_age)
                }))
            }

            // ---- automations / feed (absent until the U3 full host) -----
            "automations_frontend_ready" => {
                let m = h.automations.as_ref().ok_or("automations unavailable in this core (U3)")?;
                m.set_frontend_ready();
                Ok(Value::Null)
            }
            "list_automations" => {
                let m = h.automations.as_ref().ok_or("automations unavailable in this core (U3)")?;
                to_ok(crate::automations::dashboard_snapshot(m))
            }
            "delete_automation" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                }
                let m = h.automations.as_ref().ok_or("automations unavailable in this core (U3)")?;
                let a: A = parse(args)?;
                m.delete(&a.id).map(|_| ())?;
                Ok(Value::Null)
            }
            "monitor_pickup_check" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    transcript_path: String,
                    cwd: String,
                }
                let a: A = parse(args)?;
                to_ok(crate::automations::monitor_pickup_check(a.transcript_path, a.cwd))
            }
            "read_monitor_bundle" => {
                #[derive(Deserialize)]
                struct A {
                    path: String,
                }
                let m = h.automations.as_ref().ok_or("automations unavailable in this core (U3)")?;
                let a: A = parse(args)?;
                to_ok(crate::automations::read_bundle_for(m, &a.path)?)
            }
            "publish_agent_feed" => {
                #[derive(Deserialize)]
                struct A {
                    payload: crate::feed::wire::FeedPublishPayload,
                }
                let f = h.feed.as_ref().ok_or("feed unavailable in this core (U3)")?;
                let a: A = parse(args)?;
                to_ok(f.publish(a.payload.agents, crate::feed::now_ms()))
            }

            // ---- pane lifecycle (U3: bytes ride the 0x02 frames) --------
            "spawn_pane" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    rows: u16,
                    cols: u16,
                    #[serde(default)]
                    cwd: Option<String>,
                    leaf_key: String,
                    #[serde(default)]
                    command: Option<Vec<String>>,
                    #[serde(default)]
                    automation_run_id: Option<String>,
                    #[serde(default)]
                    ephemeral: Option<bool>,
                }
                let a: A = parse(args)?;
                let deps = SpawnDeps {
                    pty: Arc::clone(&h.pty),
                    tokens: Arc::clone(&h.tokens),
                    attention: Arc::clone(&h.attention),
                    coalescers: Arc::clone(&h.coalescers),
                    automations: h.automations.clone(),
                    alerts: h.alerts.clone(),
                    hook_socket_path: h.hook_socket_path.to_string_lossy().into_owned(),
                    events: Arc::clone(&h.events),
                };
                let sink = Arc::clone(&h.pane_bytes);
                let byte_sink = Box::new(move |id: u64, bytes: Vec<u8>| sink(id, bytes));
                let pane = spawn_pane_with(
                    &deps,
                    SpawnRequest {
                        rows: a.rows,
                        cols: a.cols,
                        cwd: a.cwd,
                        leaf_key: a.leaf_key,
                        command: a.command,
                        automation_run_id: a.automation_run_id,
                        ephemeral: a.ephemeral,
                    },
                    byte_sink,
                )?;
                to_ok(pane)
            }
            "register_alert_sink" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    pane_id: u64,
                }
                let alerts = h.alerts.as_ref().ok_or("automations unavailable in this core (U3.5)")?;
                let a: A = parse(args)?;
                for _ in alerts.register_sink(a.pane_id) {
                    crate::raise_alert_with(&h.events, &h.attention, a.pane_id);
                }
                Ok(Value::Null)
            }
            "get_launch_mode" => to_ok(h.launch_mode),
            // Renderer-crash recovery: the reloaded frontend re-attaches to
            // the pane the core still owns for a leaf instead of spawning a
            // second one — the bytes keep riding the same per-pane broadcast
            // sink (0x02 frames, keyed by pane id), which is what makes a
            // re-bind possible.
            "adopt_live_pane" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    leaf_key: String,
                }
                let a: A = parse(args)?;
                to_ok(crate::stream::adopt_live_pane_with(
                    &h.pty,
                    &h.attention,
                    &a.leaf_key,
                ))
            }

            other => Err(format!("unknown command: {other}")),
        }
    })
}
