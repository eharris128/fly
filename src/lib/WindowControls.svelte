<script lang="ts">
  // Linux traffic lights: the window is frameless (electron/main.js), so these
  // stand in for the native ones macOS floats over the control bar.
  import { windowControl } from "./transport";

  let focused = $state(document.hasFocus());

  // Like native window buttons, a click must not take focus from the terminal or
  // an open overlay, or the next Enter would press the button again.
  const keepFocus = (e: MouseEvent) => e.preventDefault();
</script>

<svelte:window onfocus={() => (focused = true)} onblur={() => (focused = false)} />

<div class="lights" class:blurred={!focused}>
  <button tabindex="-1" onmousedown={keepFocus} class="close" title="close" aria-label="close window" onclick={() => windowControl("close")}>
    <svg viewBox="0 0 16 16"><path d="M5 5l6 6M11 5l-6 6" /></svg>
  </button>
  <button tabindex="-1" onmousedown={keepFocus} class="min" title="minimize" aria-label="minimize window" onclick={() => windowControl("minimize")}>
    <svg viewBox="0 0 16 16"><path d="M4.5 8h7" /></svg>
  </button>
  <button tabindex="-1" onmousedown={keepFocus} class="max" title="maximize" aria-label="maximize window" onclick={() => windowControl("toggle-maximize")}>
    <svg viewBox="0 0 16 16"><path d="M8 4.5v7M4.5 8h7" /></svg>
  </button>
</div>

<style>
  /* Above any overlay backdrop, as native window buttons would be. */
  .lights {
    position: fixed;
    top: 0;
    left: 10px;
    z-index: 2147483647;
    display: flex;
    align-items: center;
    gap: 10px;
    height: calc(var(--size-control) + var(--space-3));
    -webkit-app-region: no-drag;
  }
  button {
    width: 14px;
    height: 14px;
    padding: 0;
    border: none;
    border-radius: 50%;
    cursor: default;
  }
  .close {
    background: var(--color-window-close);
  }
  .min {
    background: var(--color-window-minimize);
  }
  .max {
    background: var(--color-window-maximize);
  }
  /* Fullscreen drops the gutter (main.ts), and the lights with it. */
  :global(:root:not(.titlebar-overlay)) .lights {
    display: none;
  }
  .blurred:not(:hover) button {
    background: var(--color-window-inactive);
  }
  svg {
    display: block;
    width: 100%;
    height: 100%;
    fill: none;
    stroke: var(--color-window-glyph);
    stroke-width: 1.5;
    stroke-linecap: round;
    opacity: 0;
  }
  .lights:hover svg {
    opacity: 1;
  }
</style>
