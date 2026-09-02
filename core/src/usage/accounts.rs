//! Which Claude logins the usage panel reads — the pure resolver behind the
//! multi-account gauges (`docs/plans/2026-09-02-001-…`, U1, KTD1/KTD2/KTD6).
//!
//! An *account* is a Claude **config dir**: the one unit every way of keeping
//! a second login reduces to (a `CLAUDE_CONFIG_DIR` wrapper or alias, a
//! switched `$HOME` whose dir is `<home>/.claude`, a mounted one). The
//! primary is implicit — whatever the process resolves today — and always
//! first; extras come from `config.usage.accounts`. fly reads exactly two
//! files from a dir, both written by Claude Code (`.credentials.json`,
//! `.claude.json`), and never writes (R5). Nothing here names, globs for,
//! or assumes any particular dir or alias (R9).
//!
//! Everything identity-bearing (launches, the automations gate) binds to
//! [`Account::primary`] by construction: the only API that takes "an
//! account" is the gauge fetch, so the scope fence is structural (KTD2).

use std::path::{Path, PathBuf};

use crate::config::UsageConfig;
use crate::feed::drop::expand_tilde;

/// Stable per-account key: `primary`, or a short FNV-1a hash of an extra
/// account's expanded dir (stable across builds — it names the persisted
/// backoff file, KTD3 — and free of the dir's characters).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(pub String);

impl AccountId {
    pub const PRIMARY: &'static str = "primary";

    pub fn primary() -> Self {
        Self(Self::PRIMARY.into())
    }

    fn for_dir(dir: &Path) -> Self {
        Self(format!("dir-{:012x}", fnv1a64(dir.to_string_lossy().as_bytes()) & 0xffff_ffff_ffff))
    }

    pub fn is_primary(&self) -> bool {
        self.0 == Self::PRIMARY
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: AccountId,
    /// Header label (KTD6): config → org name → dir basename, made unique.
    pub label: String,
    /// The expanded config dir.
    pub dir: PathBuf,
}

impl Account {
    pub fn is_primary(&self) -> bool {
        self.id.is_primary()
    }

    /// `<dir>/.credentials.json` — where Claude Code keeps the OAuth block.
    pub fn credentials_path(&self) -> PathBuf {
        self.dir.join(".credentials.json")
    }

    /// Claude's `.claude.json` for this dir. Path quirk: under the default
    /// dir it lives *beside* it (`~/.claude.json`), under `CLAUDE_CONFIG_DIR`
    /// it lives *inside*. Generalized by basename so a switched-`$HOME`
    /// `<home>/.claude` also resolves to `<home>/.claude.json`.
    pub fn claude_json_path(&self) -> PathBuf {
        claude_json_for(&self.dir)
    }

    /// The one-line nudge for an expired token, in terms of the one handle
    /// every user has (R9). Absolute path so it pastes.
    pub fn refresh_hint(&self) -> String {
        format!(
            "start a Claude Code session with CLAUDE_CONFIG_DIR={} to refresh",
            self.dir.display()
        )
    }
}

fn claude_json_for(dir: &Path) -> PathBuf {
    match (dir.file_name().and_then(|n| n.to_str()), dir.parent()) {
        (Some(".claude"), Some(parent)) => parent.join(".claude.json"),
        _ => dir.join(".claude.json"),
    }
}

/// The primary config dir as the process resolves it: `CLAUDE_CONFIG_DIR`,
/// else `$HOME/.claude`. `None` when neither is set.
pub fn primary_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude"))
}

/// Resolve the account list (pure: env and disk are injected). `read` is
/// the file reader for the `.claude.json` label lookup — `None` for a
/// missing or unreadable file; tests pass a map.
///
/// Rules: primary first; each extra's dir tilde-expanded against `home`
/// (unexpandable or relative entries are dropped — a config typo must not
/// become a phantom block); dirs compared after `canon` (the injected
/// canonicalizer, identity in tests) so `~/.claude/` and a symlink to it
/// both dedupe against the primary and each other; labels per KTD6 with
/// collisions disambiguated by the non-primary side's basename (R11).
pub fn resolve_accounts(
    cfg: &UsageConfig,
    primary: PathBuf,
    home: Option<&Path>,
    canon: &dyn Fn(&Path) -> PathBuf,
    read: &dyn Fn(&Path) -> Option<String>,
) -> Vec<Account> {
    let mut out: Vec<(Account, bool)> = Vec::new(); // (account, label_from_config)
    let primary_canon = canon(&primary);
    out.push((
        Account {
            id: AccountId::primary(),
            label: derived_label(&primary, read),
            dir: primary,
        },
        false,
    ));
    let mut seen: Vec<PathBuf> = vec![primary_canon];
    for entry in &cfg.accounts {
        let Ok(dir) = expand_tilde(&entry.config_dir, home) else {
            continue;
        };
        let c = canon(&dir);
        if seen.contains(&c) {
            continue;
        }
        seen.push(c);
        let (label, from_config) = match entry.label.as_deref().map(str::trim) {
            Some(l) if !l.is_empty() => (l.to_owned(), true),
            _ => (derived_label(&dir, read), false),
        };
        out.push((
            Account {
                id: AccountId::for_dir(&dir),
                label,
                dir,
            },
            from_config,
        ));
    }
    disambiguate(&mut out);
    out.into_iter().map(|(a, _)| a).collect()
}

/// KTD6: org name from `.claude.json`, else the dir's basename. Never the
/// email (R11 — a dashboard is a screenshot surface).
fn derived_label(dir: &Path, read: &dyn Fn(&Path) -> Option<String>) -> String {
    read(&claude_json_for(dir))
        .and_then(|body| org_name_from_json(&body))
        .unwrap_or_else(|| basename(dir))
}

fn basename(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string())
}

/// `oauthAccount.organizationName`, trimmed, when present and non-empty.
/// Every field optional — a foreign or partial `.claude.json` yields `None`.
pub fn org_name_from_json(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let name = v.get("oauthAccount")?.get("organizationName")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// R11: any label shared by two accounts gets ` · <basename>` appended on
/// every non-primary holder (the primary keeps the bare name). A label the
/// user set in config is left alone only if it is already unique — a
/// deliberate duplicate still gets disambiguated, since two identical
/// headers are useless.
fn disambiguate(accounts: &mut [(Account, bool)]) {
    let labels: Vec<String> = accounts.iter().map(|(a, _)| a.label.clone()).collect();
    for (i, (acct, _)) in accounts.iter_mut().enumerate() {
        if acct.is_primary() {
            continue;
        }
        let dup = labels
            .iter()
            .enumerate()
            .any(|(j, l)| j != i && *l == acct.label);
        if dup {
            acct.label = format!("{} · {}", acct.label, basename(&acct.dir));
        }
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UsageAccountConfig;
    use std::collections::HashMap;

    fn cfg(entries: &[(&str, Option<&str>)]) -> UsageConfig {
        UsageConfig {
            accounts: entries
                .iter()
                .map(|(dir, label)| UsageAccountConfig {
                    label: label.map(str::to_owned),
                    config_dir: (*dir).to_owned(),
                })
                .collect(),
        }
    }

    fn claude_json(org: &str) -> String {
        format!(r#"{{"oauthAccount":{{"organizationName":"{org}","emailAddress":"x@y"}}}}"#)
    }

    fn resolve(cfg: &UsageConfig, files: &[(&str, String)]) -> Vec<Account> {
        let map: HashMap<PathBuf, String> = files
            .iter()
            .map(|(p, b)| (PathBuf::from(p), b.clone()))
            .collect();
        let read = move |p: &Path| map.get(p).cloned();
        let canon = |p: &Path| PathBuf::from(p.to_string_lossy().trim_end_matches('/'));
        resolve_accounts(
            cfg,
            PathBuf::from("/home/u/.claude"),
            Some(Path::new("/home/u")),
            &canon,
            &read,
        )
    }

    #[test]
    fn primary_first_then_extras_with_tilde_expanded() {
        let a = resolve(&cfg(&[("~/.claude-work", None)]), &[]);
        assert_eq!(a.len(), 2);
        assert!(a[0].is_primary());
        assert_eq!(a[0].dir, PathBuf::from("/home/u/.claude"));
        assert_eq!(a[1].dir, PathBuf::from("/home/u/.claude-work"));
        assert!(a[1].id.0.starts_with("dir-"));
        assert_eq!(a[1].id.0.len(), "dir-".len() + 12);
    }

    #[test]
    fn an_entry_resolving_to_the_primary_is_dropped_not_duplicated() {
        // R1: both the literal and a trailing-slash spelling (the canon seam).
        let a = resolve(&cfg(&[("~/.claude", None), ("/home/u/.claude/", None)]), &[]);
        assert_eq!(a.len(), 1);
        // And two spellings of the same extra dedupe against each other.
        let a = resolve(&cfg(&[("~/.claude-b", None), ("/home/u/.claude-b/", None)]), &[]);
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn a_relative_or_unexpandable_entry_is_dropped() {
        let a = resolve(&cfg(&[("relative/dir", None), ("~other/.claude", None), ("", None)]), &[]);
        assert_eq!(a.len(), 1, "typos must not become phantom blocks");
    }

    #[test]
    fn a_switched_home_dir_resolves_like_any_other() {
        // `/srv/home-b/.claude` is just a dir; its .claude.json sits beside it.
        let a = resolve(
            &cfg(&[("/srv/home-b/.claude", None)]),
            &[("/srv/home-b/.claude.json", claude_json("Beta Org"))],
        );
        assert_eq!(a[1].label, "Beta Org");
        assert_eq!(a[1].claude_json_path(), PathBuf::from("/srv/home-b/.claude.json"));
    }

    #[test]
    fn label_precedence_config_then_org_then_basename() {
        let files = [
            ("/home/u/.claude.json", claude_json("Main Org")),
            ("/home/u/.claude-work/.claude.json", claude_json("Work Org")),
        ];
        let a = resolve(
            &cfg(&[("~/.claude-work", Some("  Work  ")), ("~/.claude-b", None)]),
            &files,
        );
        assert_eq!(a[0].label, "Main Org", "primary: org name from ~/.claude.json");
        assert_eq!(a[1].label, "Work", "config label wins, trimmed");
        assert_eq!(a[2].label, ".claude-b", "no .claude.json ⇒ basename");
    }

    #[test]
    fn same_named_orgs_get_distinct_labels_on_the_non_primary_side() {
        // R11: the solo-user case — every org is "<name>'s Organization".
        let files = [
            ("/home/u/.claude.json", claude_json("U's Organization")),
            ("/home/u/.claude-b/.claude.json", claude_json("U's Organization")),
            ("/home/u/.claude-c/.claude.json", claude_json("U's Organization")),
        ];
        let a = resolve(&cfg(&[("~/.claude-b", None), ("~/.claude-c", None)]), &files);
        assert_eq!(a[0].label, "U's Organization");
        assert_eq!(a[1].label, "U's Organization · .claude-b");
        assert_eq!(a[2].label, "U's Organization · .claude-c");
        // A deliberate duplicate in config is disambiguated too.
        let a = resolve(&cfg(&[("~/.claude-b", Some("U's Organization"))]), &files[..1]);
        assert_eq!(a[1].label, "U's Organization · .claude-b");
    }

    #[test]
    fn org_name_parse_is_defensive() {
        assert_eq!(org_name_from_json(&claude_json(" Acme ")).as_deref(), Some("Acme"));
        assert_eq!(org_name_from_json(r#"{"oauthAccount":{"organizationName":""}}"#), None);
        assert_eq!(org_name_from_json(r#"{"oauthAccount":{}}"#), None);
        assert_eq!(org_name_from_json(r#"{"other":1}"#), None);
        assert_eq!(org_name_from_json("not json"), None);
    }

    #[test]
    fn paths_and_hint_are_setup_neutral() {
        let a = resolve(&cfg(&[("~/.claude-work", None)]), &[]);
        assert_eq!(a[0].claude_json_path(), PathBuf::from("/home/u/.claude.json"));
        assert_eq!(a[1].claude_json_path(), PathBuf::from("/home/u/.claude-work/.claude.json"));
        assert_eq!(a[1].credentials_path(), PathBuf::from("/home/u/.claude-work/.credentials.json"));
        assert_eq!(
            a[1].refresh_hint(),
            "start a Claude Code session with CLAUDE_CONFIG_DIR=/home/u/.claude-work to refresh"
        );
    }

    #[test]
    fn account_ids_are_stable_and_distinct() {
        let a = AccountId::for_dir(Path::new("/home/u/.claude-work"));
        let b = AccountId::for_dir(Path::new("/home/u/.claude-work"));
        let c = AccountId::for_dir(Path::new("/home/u/.claude-b"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(!a.is_primary());
        assert!(AccountId::primary().is_primary());
    }
}
