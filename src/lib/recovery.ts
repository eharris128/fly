/**
 * Renderer-crash recovery, the frontend's pure half (the shell's is
 * `electron/recovery.js`). When the shell reloads the frontend after the
 * renderer died — or on the crash page's manual retry — it loads the same
 * URL with the `recovered` fragment, so the fresh mount can tell a recovery
 * from a first launch and skip the one thing a crash loop must not repeat:
 * the dashboard's remote usage fetch (2026-09-01: 127 reloads in two hours
 * rate-limited the endpoint). Everything else about the mount is identical;
 * the panel's ↻ fetches on demand.
 */
export const RECOVERED_FRAGMENT = "recovered";

/** Is this mount a recovery reload? `hash` is `window.location.hash`. */
export function isRecoveredMount(hash: string): boolean {
  return hash.replace(/^#/, "") === RECOVERED_FRAGMENT;
}
