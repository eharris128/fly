// Linux title bar choice (opt-in), kept pure so it can be tested.
'use strict';

/** 'native' (default) | 'system' | 'lights', from the core's config.json text. */
function titlebarMode(platform, configText) {
  if (platform !== 'linux') return 'native';
  try {
    const cfg = JSON.parse(configText);
    if (cfg?.mergeTitlebar !== true) return 'native';
    return cfg.trafficLightButtons === true ? 'lights' : 'system';
  } catch {
    return 'native';
  }
}

module.exports = { titlebarMode };
