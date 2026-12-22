// The fly Electron shell (Electron-shell migration U4) — deliberately thin:
// window + single-instance, `fly core` spawn-or-adopt, and the control-socket
// bridge (this process owns the socket; the sandboxed renderer reaches it
// only through the preload's typed surface — proposal KTD4).
'use strict';

const { app, BrowserWindow, ipcMain, Menu, nativeTheme, screen } = require('electron');
const net = require('net');
const path = require('path');
const fs = require('fs');
const { spawn, execFileSync } = require('child_process');
const { encodeJson, encodePaneInput, FrameReader } = require('./protocol');
const { shouldFlash } = require('./urgency');
const { titlebarMode } = require('./titlebar');
const {
  ReloadBudget,
  canDeliver,
  closePlan,
  needsRecovery,
} = require('./recovery');

// ---- flavor isolation (proposal KTD5) --------------------------------------
// FLY_APP_NAME drives everything: the core's config/session/socket roots and
// this shell's own userData/single-instance scope. The packaged app IS fly
// (default flavor); a repo checkout defaults to the fly-el dev flavor so it
// coexists with an installed release (the flavor:dev story, U7).
const FLAVOR = process.env.FLY_APP_NAME || (app.isPackaged ? 'fly' : 'fly-el');
process.env.FLY_APP_NAME = FLAVOR;
app.setPath('userData', path.join(app.getPath('appData'), `${FLAVOR}-shell`));

// ---- macOS login-shell PATH ------------------------------------------------
// A Finder/Dock launch inherits launchd's bare PATH (/usr/bin:/bin:…), so the
// core — and every pane it spawns — would miss Homebrew's tmux, ~/.local/bin's
// claude, and the rest of the user's toolchain. Ask the login shell once, at
// startup, before the core is spawned with this env. Best-effort: on any
// failure the inherited PATH stands.
if (process.platform === 'darwin' && app.isPackaged) {
  try {
    const shell = process.env.SHELL || '/bin/zsh';
    const out = execFileSync(shell, ['-ilc', 'printf "__FLYPATH__%s" "$PATH"'], {
      encoding: 'utf8',
      timeout: 5000,
      stdio: ['ignore', 'pipe', 'ignore'],
    });
    const found = out.split('__FLYPATH__').pop().trim();
    if (found) process.env.PATH = found;
  } catch (e) {
    console.error(`[shell] could not read the login-shell PATH: ${e}`);
  }
}

const RUNTIME_DIR =
  process.env.XDG_RUNTIME_DIR || process.env.TMPDIR || '/tmp';
const CONTROL_SOCK = path.join(RUNTIME_DIR, FLAVOR, 'control.sock');

// The fly binary: env override for dev; the bundled resource when packaged
// (the same Rust binary serving the CLI role — /usr/bin/fly symlinks to it,
// see deb/postinst.sh); else the repo debug build beside this checkout; else
// PATH.
function flyBinary() {
  if (process.env.FLY_CORE_BIN) return process.env.FLY_CORE_BIN;
  if (app.isPackaged) return path.join(process.resourcesPath, 'fly');
  const dev = path.join(__dirname, '..', 'core', 'target', 'debug', 'fly');
  if (require('fs').existsSync(dev)) return dev;
  return 'fly';
}

// The user-facing argv: packaged `fly-shell <args>` vs dev `electron . <args>`.
function launchArgs() {
  return process.argv.slice(app.isPackaged ? 1 : 2);
}

// ---- single instance -------------------------------------------------------
// A second launch (`fly` / `fly resume` from a terminal while the app runs,
// routine since bare `fly` execs this shell — 2026-08-27-001 KTD7) hands off
// to the running instance's `second-instance` handler and must do nothing
// else: `app.quit()` is asynchronous, and without the `gotLock` guard on
// `whenReady` the loser raced on to adopt the core and try to load a window.
const gotLock = app.requestSingleInstanceLock();
if (!gotLock) {
  app.quit();
} else {
  app.on('second-instance', () => {
    const win = BrowserWindow.getAllWindows()[0];
    if (win) {
      if (win.isMinimized()) win.restore();
      win.focus();
    }
  });
}

// ---- Linux title bar (opt-in) -----------------------------------------------
// The mode is read from the core's config.json when the window is created, so a
// change applies on the next launch.
function readTitlebarMode() {
  const base = process.env.XDG_CONFIG_HOME || path.join(app.getPath('home'), '.config');
  let text = '';
  try {
    text = fs.readFileSync(path.join(base, FLAVOR, 'config.json'), 'utf8');
  } catch {
    // no config yet, or unreadable
  }
  return titlebarMode(process.platform, text);
}

// Matches --color-bg-subtle / --color-text-muted and the control bar's height
// (less its bottom border).
function titlebarColors() {
  const dark = nativeTheme.shouldUseDarkColors;
  return {
    color: dark ? '#1c1c24' : '#efeff2',
    symbolColor: dark ? '#a9a9b8' : '#5b5b6b',
    height: 43,
  };
}

// ---- core connection --------------------------------------------------------
let coreChild = null; // set only when THIS shell spawned the core
let sock = null;
let nextId = 1;
const pending = new Map(); // id -> {resolve, reject}
let win = null;
let quitting = false; // set by before-quit; suppresses reconnect/restart
let rewireTimer = null; // single-flight guard: core-exit and socket-close can
// both observe the same crash — only one reconnect chain may run, or two
// wireCore() races overwrite `sock` and double-spawn the core.

// ---- renderer health (renderer-crash recovery, 2026-08-22) ------------------
// What the send sites and the close flow need to know about the renderer.
// The core and its panes are NOT affected by any of this: a renderer death
// is a display outage, and recovery is reload + re-attach (the frontend's
// `adopt_live_pane` on mount), never a respawn.
const renderer = { crashed: false, hung: false, loaded: false };
const reloads = new ReloadBudget({ max: 3, windowMs: 60_000 });
let onErrorPage = false; // crashed.html is up (budget exhausted)
let closePending = null; // {ackTimer} while a close waits on the renderer
let allowClose = false; // the close flow's verdict: let the next `close` through
let droppedLogged = false; // one "frames dropped" line per outage, not 2,119

function rendererCrashed() {
  if (!win || win.isDestroyed()) return true;
  const wc = win.webContents;
  return (
    renderer.crashed ||
    wc.isDestroyed() ||
    (typeof wc.isCrashed === 'function' && wc.isCrashed())
  );
}

/** The ONE path to the renderer for control-socket traffic (events and
 * pane-output frames). A crashed render frame is not a destroyed window —
 * `webContents.send` throws "Render frame was disposed" on every call until
 * the reload lands — so guard on the frame and swallow the race. */
function sendToRenderer(channel, ...args) {
  if (!win || win.isDestroyed()) return;
  const wc = win.webContents;
  if (!canDeliver({ destroyed: wc.isDestroyed(), crashed: rendererCrashed() })) {
    if (!droppedLogged) {
      droppedLogged = true;
      console.error('[shell] renderer unreachable — dropping frames until it reloads');
    }
    return;
  }
  try {
    wc.send(channel, ...args);
  } catch (e) {
    if (!droppedLogged) {
      droppedLogged = true;
      console.error(`[shell] send to renderer failed (dropping until reload): ${e}`);
    }
  }
}

function forceClose() {
  allowClose = true;
  if (closePending) {
    if (closePending.ackTimer) clearTimeout(closePending.ackTimer);
    closePending = null;
  }
  if (win && !win.isDestroyed()) win.destroy();
}

function scheduleRewire(delayMs, label) {
  if (quitting || rewireTimer) return;
  rewireTimer = setTimeout(() => {
    rewireTimer = null;
    wireCore().catch((e) => console.error(`[shell] ${label} failed: ${e}`));
  }, delayMs);
}

function connectControl(attempt = 0) {
  return new Promise((resolve, reject) => {
    const s = net.createConnection(CONTROL_SOCK);
    s.on('connect', () => resolve(s));
    s.on('error', (e) => {
      if (attempt < 40) {
        setTimeout(
          () => connectControl(attempt + 1).then(resolve, reject),
          125
        );
      } else {
        reject(e);
      }
    });
  });
}

async function ensureCore() {
  // Adopt-or-spawn: a live socket answers `core/ping`; a dead one refuses
  // connect and we spawn our own core (whose bind reclaims the residue).
  try {
    const probe = await new Promise((resolve, reject) => {
      const s = net.createConnection(CONTROL_SOCK);
      s.on('connect', () => resolve(s));
      s.on('error', reject);
    });
    probe.destroy();
    console.log(`[shell] adopting running core at ${CONTROL_SOCK}`);
    return;
  } catch {
    /* no live core — spawn one */
  }
  const bin = flyBinary();
  // `fly resume` (2026-08-27-001 KTD7): the CLI binary execs this shell with
  // its argv, and the launch mode is the core's to resolve — so forward the
  // word to the core we spawn. Only a spawned core can honor it: an adopted
  // one already resolved its mode at boot, and a second shell launch never
  // gets here (single-instance lock focuses the running window).
  const coreArgs = launchArgs().includes('resume') ? ['core', 'resume'] : ['core'];
  console.log(`[shell] starting core: ${bin} ${coreArgs.join(' ')} (flavor ${FLAVOR})`);
  coreChild = spawn(bin, coreArgs, {
    env: { ...process.env, FLY_APP_NAME: FLAVOR },
    stdio: ['ignore', 'inherit', 'inherit'],
  });
  coreChild.on('exit', (code, sig) => {
    console.error(`[shell] core exited (code=${code} sig=${sig})`);
    coreChild = null;
    // Crash-restart with a beat of backoff, unless we are quitting. The
    // socket-close handler sees the same crash; scheduleRewire single-flights.
    scheduleRewire(500, 'core restart');
  });
}

async function wireCore() {
  await ensureCore();
  sock = await connectControl();
  sock.setNoDelay(true);
  const reader = new FrameReader(
    (msg) => {
      if (msg.id !== undefined && pending.has(msg.id)) {
        const p = pending.get(msg.id);
        pending.delete(msg.id);
        if ('ok' in msg) p.resolve(msg.ok);
        else p.reject(new Error(msg.err ?? 'unknown error'));
      } else if (msg.event !== undefined) {
        // Window urgency on a raise (2026-08-27-001 KTD4): the hint the
        // pre-Electron shell set on every banner; cleared on focus below.
        if (win && !win.isDestroyed() && shouldFlash(msg.event, msg.payload, win.isFocused())) {
          win.flashFrame(true);
        }
        sendToRenderer('fly:event', msg.event, msg.payload);
      }
    },
    (paneId, bytes) => {
      // Transferable-free but structured-clone efficient; exact bytes.
      sendToRenderer('fly:pane-output', paneId, bytes);
    },
    (err) => {
      console.error(`[shell] control protocol error: ${err}`);
      sock.destroy();
    }
  );
  sock.on('data', (chunk) => reader.push(chunk));
  sock.on('close', () => {
    // Fail every in-flight request; reconnect (the core may be restarting).
    for (const [, p] of pending) p.reject(new Error('core connection lost'));
    pending.clear();
    scheduleRewire(300, 'reconnect');
  });
  console.log(`[shell] control connected: ${CONTROL_SOCK}`);
}

function invoke(cmd, args) {
  return new Promise((resolve, reject) => {
    if (!sock || sock.destroyed) {
      reject(new Error('core not connected'));
      return;
    }
    const id = nextId++;
    pending.set(id, { resolve, reject });
    sock.write(encodeJson({ id, cmd, args: args ?? null }));
  });
}

// ---- the preload's surface --------------------------------------------------
// Standard Electron hardening: only the shell's own window may drive these
// channels. No remote content ever loads, so this is belt-and-suspenders.
function fromShell(e) {
  return win !== null && !win.isDestroyed() && e.sender === win.webContents;
}
ipcMain.handle('fly:invoke', (e, cmd, args) => {
  if (!fromShell(e)) throw new Error('unexpected sender');
  return invoke(cmd, args);
});
// The renderer-drawn traffic lights (Linux). `close` goes through win.close(),
// so the busy-agents confirm still applies.
ipcMain.on('fly:window-control', (e, action) => {
  if (!fromShell(e) || !win || win.isDestroyed()) return;
  if (action === 'close') win.close();
  else if (action === 'minimize') win.minimize();
  else if (action === 'toggle-maximize') {
    if (win.isMaximized()) win.unmaximize();
    else win.maximize();
  }
});
ipcMain.on('fly:pane-input', (e, paneId, bytes) => {
  if (!fromShell(e)) return;
  if (sock && !sock.destroyed) {
    sock.write(encodePaneInput(paneId, Buffer.from(bytes)));
  }
});

// ---- window -----------------------------------------------------------------
app.whenReady().then(async () => {
  if (!gotLock) return; // the losing second instance is already quitting
  try {
    await wireCore();
  } catch (e) {
    console.error(`[shell] cannot reach fly core: ${e}`);
  }
  // Default content size of 1000x690 (Alacritty's 100x30 cells), like Konsole and
  // Alacritty, which open at a fixed size rather than maximized. The size is only
  // clamped to the display the cursor is on.
  const { workAreaSize } = screen.getDisplayNearestPoint(screen.getCursorScreenPoint());
  const CHROME_MARGIN = 40; // title bar headroom; Wayland workArea can't see the panel
  const titlebar = readTitlebarMode();
  win = new BrowserWindow({
    useContentSize: true,
    width: Math.min(1000, workAreaSize.width),
    height: Math.min(690, workAreaSize.height - CHROME_MARGIN),
    title: `fly (${FLAVOR})`,
    // First-paint colour only; matches --color-bg in src/styles/tokens.css.
    backgroundColor: nativeTheme.shouldUseDarkColors ? '#15151b' : '#f7f7f8',
    // macOS: no native title bar — the traffic lights float over the control bar
    // (the renderer's `titlebar-overlay` class clears space for them).
    ...(process.platform === 'darwin'
      ? { titleBarStyle: 'hiddenInset', trafficLightPosition: { x: 16, y: 16 } }
      : {}),
    // Linux, opt-in (`mergeTitlebar`): either Electron's own window buttons,
    // placed where the system puts them, or traffic lights the renderer draws.
    ...(titlebar === 'system'
      ? { titleBarStyle: 'hidden', titleBarOverlay: titlebarColors() }
      : {}),
    ...(titlebar === 'lights' ? { frame: false } : {}),
    webPreferences: {
      preload: path.join(__dirname, 'preload.cjs'),
      // Read back by the preload (`window.fly.flavor`): the renderer shows the
      // flavor in the control bar now that macOS has no title bar to carry it.
      additionalArguments: [`--fly-flavor=${FLAVOR}`, `--fly-titlebar=${titlebar}`],
      contextIsolation: true,
      nodeIntegration: false,
      sandbox: true,
    },
  });
  if (process.platform === 'darwin') {
    // macOS keeps one app-level menu bar, and its Edit roles are what route
    // ⌘C/⌘V/⌘A into xterm's copy/paste handlers; ⌘Q/⌘H/⌘M come from the
    // app/window roles. No View menu: ⌘R must not reload the frontend.
    Menu.setApplicationMenu(
      Menu.buildFromTemplate([{ role: 'appMenu' }, { role: 'editMenu' }, { role: 'windowMenu' }])
    );
  } else {
    win.removeMenu();
  }
  if (titlebar === 'system') {
    const recolor = () => {
      if (!win.isDestroyed()) win.setTitleBarOverlay(titlebarColors());
    };
    nativeTheme.on('updated', recolor);
    win.on('closed', () => nativeTheme.removeListener('updated', recolor));
  }
  win.on('page-title-updated', (e) => e.preventDefault());
  win.on('focus', () => win.flashFrame(false)); // urgency cleared once the user looks (KTD4)
  const wc = win.webContents;

  // Quit-confirm flow (U5): the renderer owns the busy-agents confirm (the
  // shared destructive-confirm overlay); main only intercepts and forwards. `fly:close-now` is the renderer's verdict —
  // but a verdict needs a renderer that can answer (recovery, bug 3): a
  // crashed/hung/never-loaded one gets no say and the close proceeds; a
  // live one must ACK the request (preload-level, before any page script)
  // within CLOSE_ACK_MS or it is treated as dead. An ack carrying "no app
  // handler" (the crash or no-frontend page, a frontend that failed before wiring)
  // closes at once; "handler present" waits for the app's flow — on the
  // user's time, since the confirm is theirs to answer.
  const CLOSE_ACK_MS = 3000;
  win.on('close', (e) => {
    if (allowClose) return;
    const plan = closePlan({
      crashed: rendererCrashed(),
      hung: renderer.hung,
      loaded: renderer.loaded,
      onErrorPage,
    });
    if (plan === 'destroy') {
      console.error('[shell] closing without the renderer (it cannot answer)');
      allowClose = true;
      return; // let this close proceed
    }
    e.preventDefault();
    if (closePending?.ackTimer) clearTimeout(closePending.ackTimer);
    closePending = {
      ackTimer: setTimeout(() => {
        console.error('[shell] renderer never acknowledged the close — closing anyway');
        forceClose();
      }, CLOSE_ACK_MS),
    };
    sendToRenderer('fly:close-request');
  });
  ipcMain.on('fly:close-ack', (e, hasHandler) => {
    if (!fromShell(e) || !closePending) return;
    if (closePending.ackTimer) clearTimeout(closePending.ackTimer);
    if (!hasHandler) {
      forceClose(); // nobody will ever send fly:close-now
      return;
    }
    closePending = { ackTimer: null }; // live + wired: its verdict decides
  });
  ipcMain.on('fly:close-now', (e) => {
    if (!fromShell(e)) return;
    forceClose();
  });

  // Renderer-crash recovery (bug 1 of the 2026-08-22 incident): reload the
  // frontend when the render process dies. The core is untouched; the
  // reloaded frontend re-attaches to the live panes (`adopt_live_pane`).
  // Bounded by `reloads` so a renderer that dies on every load lands on
  // the crash page instead of a loop; a pending close on a dead renderer
  // can never get its verdict, so it closes instead.
  wc.on('render-process-gone', (_e, details) => {
    renderer.crashed = true;
    renderer.loaded = false;
    console.error(
      `[shell] renderer gone: reason=${details.reason} exitCode=${details.exitCode}`
    );
    if (quitting || allowClose || win.isDestroyed()) return;
    if (closePending) {
      console.error('[shell] close was waiting on the renderer — closing now');
      forceClose();
      return;
    }
    if (!needsRecovery({ reason: details.reason, loading: wc.isLoading() })) return;
    if (reloads.note(Date.now())) {
      console.error('[shell] reloading the frontend (core and panes untouched)');
      loadFrontend().catch((err) => console.error(`[shell] reload failed: ${err}`));
    } else {
      console.error(
        `[shell] renderer died ${reloads.max}× within ${reloads.windowMs / 1000}s — showing the crash page`
      );
      onErrorPage = true;
      win.loadFile('crashed.html').catch((err) =>
        console.error(`[shell] crash page failed: ${err}`)
      );
    }
  });
  wc.on('did-finish-load', () => {
    renderer.crashed = false;
    renderer.loaded = true;
    droppedLogged = false;
    sendFullscreen(); // a reload mid-fullscreen must not lose the state
  });
  // The traffic lights vanish in fullscreen; the renderer drops its gutter.
  const sendFullscreen = () =>
    sendToRenderer('fly:event', 'shell://fullscreen', win.isFullScreen());
  win.on('enter-full-screen', sendFullscreen);
  win.on('leave-full-screen', sendFullscreen);
  // Hung is not dead: a renderer busy with a huge synchronous write can trip
  // this and recover. Log, let a pending close through, otherwise wait —
  // a hung renderer's state is still the user's; a reload would discard it.
  wc.on('unresponsive', () => {
    renderer.hung = true;
    console.error('[shell] renderer unresponsive');
    if (closePending) forceClose();
  });
  wc.on('responsive', () => {
    renderer.hung = false;
    console.error('[shell] renderer responsive again');
  });
  // R on the crash page: one manual retry, budget forgiven.
  wc.on('before-input-event', (_e, input) => {
    if (!onErrorPage || input.type !== 'keyDown') return;
    if ((input.key || '').toLowerCase() !== 'r') return;
    onErrorPage = false;
    reloads.reset();
    reloads.note(Date.now());
    console.error('[shell] manual reload from the crash page');
    loadFrontend().catch((err) => console.error(`[shell] reload failed: ${err}`));
  });

  await loadFrontend();
});

// Packaged: the built frontend travels inside the asar (`frontend/`, copied
// from ../dist by the dist script — relative vite base, U7). Dev:
// FLY_SHELL_URL points at the Vite dev server; otherwise a built ../dist is
// loaded straight from the tree; with neither, an inert "no frontend build"
// page says what to do. Also the renderer-crash reload path — the same
// load, so recovery can never diverge from first launch.
function loadFrontend() {
  const url = process.env.FLY_SHELL_URL;
  if (url) return win.loadURL(url);
  if (app.isPackaged) return win.loadFile('frontend/index.html');
  const built = path.join(__dirname, '..', 'dist', 'index.html');
  if (fs.existsSync(built)) return win.loadFile(built);
  return win.loadFile('no-frontend.html');
}

// Ordered core shutdown on quit (migration U6): ask the core to run its
// ordered teardown (`backend::ordered_shutdown`) — clean-exit marker,
// interrupted-run closes, substrate DETACH — whether we spawned it or adopted it (quitting
// fly means quitting the backend; sessions survive on the tmux server either
// way). `core/shutdown` is primary; SIGTERM lands on the same flag in the
// core; SIGKILL after a deadline is the last resort for a wedged core.
let quitFlowDone = false;
app.on('before-quit', (e) => {
  if (quitFlowDone) return;
  e.preventDefault();
  quitFlowDone = true;
  quitting = true;
  if (rewireTimer) {
    clearTimeout(rewireTimer);
    rewireTimer = null;
  }
  const finish = () => app.quit();
  const askShutdown = invoke('core/shutdown').catch(() => {
    // Socket down or command refused — signal the core we own instead.
    if (coreChild) coreChild.kill('SIGTERM');
  });
  if (coreChild) {
    // Wait for the ordered exit; SIGKILL a core that never finishes.
    const deadline = setTimeout(() => {
      try {
        coreChild.kill('SIGKILL');
      } catch {}
      finish();
    }, 10_000);
    coreChild.once('exit', () => {
      clearTimeout(deadline);
      finish();
    });
  } else {
    // Adopted core: we can't watch its pid; give the request a beat to land.
    askShutdown.then(
      () => setTimeout(finish, 500),
      () => finish()
    );
  }
});

app.on('window-all-closed', () => app.quit());
