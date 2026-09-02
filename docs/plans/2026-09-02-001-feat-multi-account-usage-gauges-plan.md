---
title: "feat: multi-account usage gauges — more than one Claude login as a source of truth on the dashboard"
type: feat
date: 2026-09-02
status: executed 2026-09-02 — U1–U5 + U7 landed the same day (see Results
  at the bottom). U0 (token-lifecycle spike, incl. the refresh-rotation
  probe) and the U6 it gates are NOT done: KTD4's default (fly never
  refreshes a token) ships. Written the same day the usage cache +
  persisted 429 backoff landed (d4f1623), which this plan builds on.
origin: maintainer request 2026-09-02 — "two separate weekly usage indicators
  on my dashboard", one per Claude login (`~/.claude` and the isolated
  `~/.claude-alt` profile behind the `ca` alias), WITHOUT touching how agent
  panes authenticate.
evidence:
  - `~/.local/bin/claude-alt`: `CLAUDE_CONFIG_DIR=$HOME/.claude-alt exec claude`
    — the second profile is a whole separate config dir, credentials included.
  - both dirs hold a `.credentials.json` with the same `claudeAiOauth` shape
    (`accessToken`, `refreshToken`, `expiresAt`, `subscriptionType`,
    `rateLimitTier`, `scopes`); primary is `max`, alt is `team`.
  - `<dir>/.claude.json` (`~/.claude.json` for the default dir) carries
    `oauthAccount.organizationName` / `emailAddress` — a free label source.
  - token lifetime observed ~8 h: primary written 23:51 → expires ~08:00; alt
    written 21:26 → expired ~05:40. Claude Code refreshes the file while a
    session under that dir runs; `claude auth status` does NOT refresh it
    (checked 2026-09-02: `expiresAt` unchanged after the call).
  - all live `claude` processes on this box run on the default dir; fly's
    core inherits no `CLAUDE_CONFIG_DIR`, so "primary" == `~/.claude` here.
---

# feat: multi-account usage gauges

## Summary

Let the dashboard's usage panel show the `/usage` gauges for **more than one
Claude login** at once: the primary (whatever `usage/` reads today) plus any
extra config dirs the user lists in `config.json`. Each account gets its own
labeled block with the same gauges, its own cache + persisted 429 backoff
(the d4f1623 machinery, instantiated per account), and its own honest status
line — so an expired token reads "start a session under that config dir to
refresh", not a blank panel, and never hides the other account.

**Generality (the repo is public):** the maintainer's own setup — a `ca`
alias wrapping `CLAUDE_CONFIG_DIR=~/.claude-alt` — is the *evidence*, not
the design. The unit of "another login" is **a Claude config dir**, which
is how every known way of keeping a second login works: a
`CLAUDE_CONFIG_DIR` wrapper script or alias, a switched `$HOME` (then the
dir is `<that home>/.claude`), a per-project dotdir, a container-mounted
one. Nothing in fly may name, glob for, or assume `~/.claude-alt`, `ca`,
`claude-alt`, or any naming convention (R9); the only things fly reads from
a dir are the two files Claude Code itself writes there.

**Scope fence (the maintainer's explicit constraint):** this is a read-only
*gauge* feature. Agent launches, pane env, `fly hooks`, resume, handoff, and
the automations usage gate all keep exactly one identity — the primary. An
extra account is a credentials file fly reads, nothing more.

The whole design turns on one fact from the evidence block: an access token
on disk is only as fresh as the last Claude Code session that ran under that
dir (~8 h lifetime, refreshed by a running session, not by `auth status`).
fly never refreshes tokens itself (KTD4), so the honest product is "live
gauges while that profile has run recently; a clear nudge otherwise" —
unless U0's spike shows an in-memory refresh is safe.

## Requirements

- **R1** `config.usage.accounts` lists extra Claude config dirs (each with an
  optional label). The primary is implicit, always present, always first,
  and never configurable here (it is whatever `credentials_path()` resolves
  today — `CLAUDE_CONFIG_DIR` or `~/.claude`). An entry that resolves to the
  primary's dir is dropped, not duplicated.
- **R2** The dashboard renders one block per account: label, plan, the same
  gauge rows the panel shows today, and a per-account footer (refreshed /
  cached-rate-limited / token expired / not a claude.ai login). A failing account
  never suppresses another's gauges.
- **R3** Every account's fetch goes through its **own** `UsageCache` with its
  own persisted backoff stamp. The primary keeps `usage-backoff.json`
  byte-for-byte (no migration); extra accounts get their own files.
- **R4** An expired on-disk token is detected **locally** (`expiresAt`) and
  reported without sending a request — no 401 round-trip, no wasted quota,
  and a message that names the fix (run a session under that profile).
- **R5** fly writes nothing under any Claude config dir — extended from the
  existing `~/.claude` rule to every dir listed. Read-only, always.
- **R6** Launch paths are untouched: pane env, `resume`, handoff, automations
  dispatch and the usage gate all resolve the primary exactly as before. A
  test pins that the gate consults the primary's cache and only it.
- **R7** One dashboard open costs at most one request per account, fetched
  concurrently, inside the existing 30 s budget overall (not 30 s × N).
- **R8** `cargo test --offline`, `pnpm check`, `pnpm test:unit` green after
  every unit; the sparse-config round-trip and the registry-name test both
  still pass.
- **R9** Setup-neutral: no source, default, or user-facing string references
  a particular alias, wrapper, or dir name for the second login. The
  expired-token nudge is phrased in terms of the one universal handle — the
  config dir — never a command the user may not have.
- **R10** Auth-method-neutral: a listed dir whose profile is not a claude.ai
  OAuth login (API key via `ANTHROPIC_API_KEY`/`apiKeyHelper`, Bedrock,
  Vertex — no `.credentials.json`, or one without `claudeAiOauth`) renders a
  calm "no plan gauges for this profile (not a claude.ai login)" line, not an
  error, and is never retried on a timer. Plan gauges exist only for
  subscription logins; the panel says so instead of guessing.
- **R11** Labels are always distinct on screen, and never an email address
  by default (dashboards get screenshotted). Two orgs with the same display
  name — the common solo-user case, `"<name>'s Organization"` twice — fall
  back to something that actually differs.

## Key Technical Decisions

- **KTD1 — Accounts are config-declared credential *sources*, nothing else.**
  `UsageConfig { accounts: Vec<UsageAccount { label: Option<String>,
  config_dir: String }> }`, sparse-persisted like everything else. The
  `config_dir` string is stored **unexpanded** — the `feed.dropDir` lesson:
  `set_config` round-trips the whole `Config`, so a tilde expanded at
  deserialization would be persisted as an absolute path the first time the
  settings menu saves anything. Expansion happens at use, in the pure
  resolver (U1). No settings-menu UI in this plan; the file is the surface
  (matches `terminal`, `notificationCommand`).
  **Explicit list, no discovery.** fly does not glob `~/.claude-*` or scan
  `$XDG_CONFIG_HOME`: a second login can live anywhere (see Summary), a
  glob would miss most of them and could pick up a stale copy or a backup,
  and reading credentials from a dir the user never named is the wrong
  default for a tool that reads OAuth tokens. The README's config section
  shows the shape with a neutral example (`~/.claude-work`) and the
  one-line wrapper pattern that keeps such a dir in sync
  (`CLAUDE_CONFIG_DIR=<dir> claude "$@"`), without prescribing a name.

- **KTD2 — The primary is implicit and authoritative.** `Account::Primary`
  resolves through today's `credentials_path()`; extras are
  `Account::Extra { dir }`. Everything identity-bearing (gate, launches)
  binds to `Primary` by construction — there is no API that takes "an
  account" for those paths, so the scope fence is structural, not a
  convention.

- **KTD3 — One cache per account, one backoff file per account.** A
  `UsageCaches` registry (`HashMap<AccountId, Arc<UsageCache>>`) replaces
  the single `Backend.usage`; the primary's path stays `usage-backoff.json`,
  extras use `usage-backoff.<slug>.json` where the slug is a short hash of
  the canonical dir. Rate-limit *scope* on `/api/oauth/usage` is unknown
  (per token? per IP?) — per-account backoff is the conservative read that
  can't wrongly freeze a healthy account; revisit if a 429 on one is ever
  observed to coincide with the other.

- **KTD4 — fly never refreshes a token (default); U0 may relax it.** The
  refresh token lives in Claude's file; if the OAuth refresh rotates it and
  fly held the new one only in memory, the user's next session under that
  dir would face a dead refresh token and a forced re-login — the one outcome worse than a
  stale gauge. And persisting it would violate R5. So the default product
  is: `expiresAt` in the past ⇒ `FetchError::TokenExpired`, rendered as
  "token expired · start a Claude Code session with
  `CLAUDE_CONFIG_DIR=<dir>` to refresh" — the dir, because it is the one
  handle every user has, whatever alias or wrapper they put in front of it
  (R9). The label is decoration on the block header, never the
  instruction. U0 tests, once,
  whether the token endpoint rotates the refresh token; only a clean "no"
  unlocks U6 (in-memory access-token refresh, refresh token never
  persisted, never reused past what Claude's file holds).

- **KTD5 — New plural command, singular removed.** `usage_snapshots
  {fresh?}` returns `{ accounts: [AccountUsage] }`, primary first, each
  `{ id, label, plan, primary: bool, ok?: Served, err?: { kind, message } }`
  with `kind ∈ expired | notOauth | rateLimited | other`. The frontend is
  the only caller of `usage_snapshot`, so it goes (the registry-name test
  moves with it). `Served` is d4f1623's shape, unchanged.

- **KTD6 — Label precedence: config → org name → dir basename, made
  unique.** `label` from config wins. Else `oauthAccount.organizationName`
  from that dir's `.claude.json` (note the path quirk: `~/.claude.json` for
  the default dir but `<dir>/.claude.json` under `CLAUDE_CONFIG_DIR`). Else
  the dir's basename (`.claude-work`), which is the one thing guaranteed to
  differ between two dirs. After derivation, any collision across the
  resolved accounts (two "`X's Organization`") gets the basename appended
  to the *non-primary* side (`X's Organization · .claude-work`), so labels
  are distinct on screen (R11). `emailAddress` is deliberately not in the
  chain — it is often identical across a user's orgs anyway, and a dashboard
  is a screenshot surface. The plan (`max`/`team`) is shown beside the
  label, not used as one. Read-only, best-effort, every field optional.

- **KTD7 — Concurrent per-account fetches on the crate runtime.** The cache
  lock is per account, so N accounts fetch in parallel; the command joins
  them with one overall deadline. A single dead account can't serialize
  the others behind its 30 s timeout.

- **KTD8 — The recovery-mount skip and the 429 backoff apply per account
  unchanged.** Nothing in this plan adds a timer; the d4f1623 invariants
  hold for every account.

## Units

- **U0 — Token-lifecycle spike (½ day, gates U6).** Record in
  `docs/notes/2026-09-02-claude-token-lifecycle.md`: (a) access-token
  lifetime from `expiresAt − mtime` across a few refreshes; (b) which CLI
  invocations refresh the file (`auth status` does not; does `claude -p`?
  does an idle interactive session?); (c) **does the OAuth refresh rotate
  the refresh token?** — one refresh against the *alt* profile with the
  response inspected for a differing `refresh_token`, using the alt dir so
  the daily-driver login is never at risk; if it rotates, U6 is dead and
  the note says so. Nothing in fly changes in U0.

- **U1 — Config + resolver.** `config/schema.rs`: `UsageConfig` (KTD1) on
  `Config` as `usage`. `usage/accounts.rs`: `Account`, `AccountId`, and the
  pure `resolve_accounts(&UsageConfig, primary_dir) -> Vec<Account>` —
  primary first, tilde expansion at use, canonicalize-and-dedupe, label
  precedence + collision handling (KTD6/R11) as a pure function over the
  two files' contents. Tests: dedupe against the primary, tilde survives a
  config round-trip (`sparse_value`/`prune_equal`), unknown keys preserved,
  a `$HOME`-style dir (`/srv/home-b/.claude`) resolves like any other, two
  same-named orgs get distinct labels, a dir with no `.claude.json` labels
  by basename, a dir with no OAuth block classifies as `notOauth` (R10).

- **U2 — Per-account fetch + local expiry check.** `usage/mod.rs`:
  `credentials_path_for(&Account)`, `read_oauth_for`, `fetch_snapshot_for(
  &Account, timeout)`; `read_oauth` gains the `expiresAt` check → new
  `FetchError::TokenExpired { expired_at_ms }` (R4), also improving today's
  primary-only 401 wording ("token expired" vs "not signed in"); a missing
  file or a file without `claudeAiOauth` becomes `FetchError::NotOauth`
  (R10) — classified before any request, cached like an error but with the
  calm rendering. Existing
  `fetch_snapshot(timeout)` becomes the primary-bound wrapper so nothing
  else moves.

- **U3 — Cache registry.** `usage/cache.rs`: `UsageCaches::new(accounts,
  data_dir)` building one `UsageCache` per account with the KTD3 file
  layout; `Backend.usage` and `CoreHandles.usage` become the registry; the
  gate is constructed from `caches.primary()` (R6 test: a fake registry
  with two accounts, the gate fetches only the primary's).

- **U4 — Command + wire.** `control/registry.rs`: `usage_snapshots` (KTD5)
  fanning out over the runtime (KTD7); DTO in `usage/wire.rs`; the
  `tests/control_registry.rs` name pin updated; `docs/core-protocol.md`
  unchanged (it doesn't enumerate commands).

- **U5 — Frontend.** `ipc.ts`: `AccountUsage`, `usageSnapshots({fresh})`.
  `App.svelte`: `usage` → `usageAccounts: AccountUsage[]`; the recovery-
  mount skip and `fresh` refresh unchanged. `HomeView.svelte`: one block
  per account under the existing 300 px aside (blocks stack; the header
  shows label + plan; one ↻ refreshes all). `home.ts`: pure
  `usageStatusLine(account, nowMs)` (refreshed / cached-rate-limited /
  expired-with-dir-nudge / not-a-claude.ai-login) with tests, reusing
  `formatClock`; the block header's tooltip shows the resolved dir, so a
  user can see which login a block is reading (and, for the primary, notice
  a `CLAUDE_CONFIG_DIR` mismatch — see Risks).

- **U6 — In-memory access-token refresh (ONLY if U0 says the refresh token
  does not rotate).** `usage/refresh.rs`: on `TokenExpired`, exchange the
  file's refresh token for an access token held in the account's cache
  entry only; never written anywhere; discarded when the file's own
  `expiresAt` moves forward (Claude refreshed it). Off by default behind
  `usage.refreshExpiredTokens: false` even then — the maintainer flips it.

- **U7 — Docs + live check.** CLAUDE.md `usage/` bullet and `config/` key
  list; README product story (one line: gauges for more than one login) and
  a config example using a neutral dir name plus the wrapper one-liner
  (KTD1) — never the maintainer's alias;
  a live pass on `fly-el` with `usage.accounts` pointing at `~/.claude-alt`
  in three states — alt session running (live gauges), alt token expired
  (nudge line, no request sent — verify with the core's stderr), alt dir
  missing (signed-out line). Update the `usage-endpoint` memory.

## Blast radius

`core/src/usage/{mod,cache,gate}.rs` + two new files, `config/schema.rs`,
`backend.rs`, `control/registry.rs`, `cli/core.rs`, `tests/control_registry.rs`;
`src/ipc.ts`, `App.svelte`, `lib/HomeView.svelte`, `lib/home.ts` (+ tests).
Untouched by design: `stream/`, `session/`, `hooks/`, `automations/`
(beyond the gate's constructor argument), `feed/` (the feed carries no
usage today and gains none here).

## Risks

- **Stale-token UX is the whole feature's ceiling.** With KTD4's default,
  a block goes "expired" ~8 h after the last session under its dir. That is
  honest but may feel broken; the nudge text must say exactly what to do.
  U0 → U6 is the only path to always-live gauges, and it may be closed.
- **Undocumented endpoint, now ×N.** Every account's fetch is a request to
  an internal endpoint; the per-account cache keeps it at one per open.
  If rate limiting turns out to be per IP, two accounts halve the headroom
  — the backoff still bounds it; KTD3 records the revisit trigger.
- **`.claude.json` path quirk (KTD6).** Getting the default-dir case wrong
  silently drops the label to the plan name — cosmetic, covered by a test.
- **A listed dir that isn't a login at all** (typo, API-key profile, a
  backup copy) must read as R10's calm line, never as an error that hides
  the primary (R2).
- **Primary mismatch for users who export `CLAUDE_CONFIG_DIR` globally.**
  Their shells' `claude` runs under one dir while fly, launched from the
  desktop with no such env, treats `~/.claude` as the primary. This is
  app-wide and pre-existing (resume, transcripts, livestate all resolve the
  same way), not created here — but this feature makes it *visible*, since
  the "primary" block may show a login the user doesn't think of as primary.
  U5's dir tooltip is the mitigation; a real fix (an explicit primary
  override) belongs with the launches non-goal, not this plan.
- **Other users' second-login mechanisms we haven't seen.** Anything that
  is not "a dir Claude Code writes `.credentials.json` into" (a hypothetical
  keychain-backed store, a credential helper that never writes the file) is
  out of reach of a file reader and renders as R10's line. Acceptable: fly
  is Linux-only and Claude Code's Linux store is the file.

## Validation

- Unit: resolver dedupe/tilde/label tests (U1); `TokenExpired` from an
  `expiresAt` in the past with no fetcher call (U2); registry builds one
  cache per account with the KTD3 paths and the gate binds to the primary
  (U3); DTO shape and concurrent fan-out with one slow account (U4);
  status-line helper (U5).
- Live (U7): the three alt-profile states on `fly-el`; primary gauges
  unchanged throughout; `fly automation` dispatch still gated on the
  primary only (a due agent automation with the alt at 100 % must still
  fire).

## Deferred (explicitly not this plan)

- Multiple identities for **launches** (per-pane `CLAUDE_CONFIG_DIR`, a
  "launch as" chord, per-automation account) — the maintainer's stated
  non-goal. If it ever comes, KTD2's `Account` enum is the seam.
- A settings-menu editor for `usage.accounts`.
- An explicit primary override (`usage.primaryConfigDir`) for the global-
  `CLAUDE_CONFIG_DIR` mismatch above — it would have to move launches too,
  which is the non-goal.
- Auto-discovery of candidate dirs (KTD1 says why not).
- Usage in the feed (`/feed` roster) — no consumer asks for it.
- Rate-limit-aware *routing* (spend on whichever account has headroom) —
  requires the launches non-goal first.

## Open questions

1. U0(c): does the refresh rotate the refresh token? Decides U6.
2. Should an extra account's block hide the per-model `weekly_scoped` rows
   to save vertical space, showing only session + weekly (the "two weekly
   indicators" the request literally asked for)? Default in U5: same rows
   as the primary; a one-line `gauges` filter per account is a cheap
   follow-up if the panel gets tall.

## Results (2026-09-02, as-built)

- **U1** `config::{UsageConfig,UsageAccountConfig}` (`usage.accounts[]`,
  `configDir` stored unexpanded); `usage/accounts.rs` — `Account`,
  `AccountId` (`primary` / `dir-<fnv12>`), `resolve_accounts` with injected
  canonicalizer + file reader; 9 tests incl. same-named-org disambiguation,
  switched-`$HOME` dir, relative/foreign-home entries dropped.
- **U2** `fetch_snapshot_at(creds_path)`; `oauth_from_json(body, now_ms)`
  → `FetchError::{TokenExpired, NotOauth}` decided locally; a missing
  credentials file is `NotOauth`. The primary path is the same call with
  the process-resolved file.
- **U3** `usage/cache.rs::UsageCaches` — lazy per-account caches,
  `usage-backoff.<id>.json` per extra (primary file unchanged), gate bound
  to `primary()`; `UsageError { kind, message }` replaces the string error.
- **U4** `usage_snapshots {fresh?}` → `{ accounts: [AccountUsage] }`
  (`usage/wire.rs`), concurrent via `thread::scope`; the singular
  `usage_snapshot` removed (frontend was its only caller). The expired
  message carries the dir-based hint server-side.
- **U5** `ipc.ts` `AccountUsage`/`UsageError`/`usageSnapshots`;
  `home.ts::usageStatusLine` (+3 tests); `HomeView` renders one block per
  account — a lone primary keeps the pre-plan look (no header, plan pill in
  the panel header), extras add a labeled header (dir as tooltip) and a
  rule between blocks; calm vs error footer tone.
- **U7** CLAUDE.md, README config example (neutral dir name + wrapper
  one-liner), this note. Live check: see the session log — a `fly-el`
  debug core with `usage.accounts` → the maintainer's alt dir.
- **Not done:** U0 (a)–(c) and U6. Open question 2 (weekly-only rows for
  extras) resolved by default: same rows as the primary.
