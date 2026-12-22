// The crash and no-frontend pages have no app to draw the title bar. With a
// merged title bar this gives them a drag strip and, for traffic lights (a
// frameless window), the buttons. With the native title bar it does nothing.
'use strict';

const mode = window.fly?.titlebar;
if (mode === 'system' || mode === 'lights') {
  const bar = document.createElement('div');
  bar.style.cssText =
    'position:fixed;top:0;left:0;right:0;height:43px;display:flex;align-items:center;gap:10px;padding-left:10px;-webkit-app-region:drag';
  if (mode === 'lights') {
    for (const [action, color] of [
      ['close', '#ff5f57'],
      ['minimize', '#febc2e'],
      ['toggle-maximize', '#28c840'],
    ]) {
      const b = document.createElement('button');
      b.title = action === 'toggle-maximize' ? 'maximize' : action;
      b.style.cssText = `width:14px;height:14px;padding:0;border:none;border-radius:50%;background:${color};-webkit-app-region:no-drag`;
      b.onclick = () => window.fly.windowControl(action);
      bar.append(b);
    }
  }
  document.body.append(bar);
}
