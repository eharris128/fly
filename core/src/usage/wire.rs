//! The dashboard's multi-account usage DTO (multi-account-usage-gauges U4,
//! KTD5): one row per resolved login, primary first. `ok` xor `err` — a
//! failing account is a row with `err`, never a missing row (R2). Mirrored
//! by `AccountUsage` in `src/ipc.ts`.

use serde::Serialize;

use super::cache::{Served, UsageError};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsage {
    /// `primary`, or the stable per-dir id (`accounts::AccountId`).
    pub id: String,
    /// Header label (KTD6), already made unique (R11).
    pub label: String,
    pub primary: bool,
    /// The resolved config dir — shown as the header tooltip so a user can
    /// see which login a block reads.
    pub config_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<Served>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub err: Option<UsageError>,
}
