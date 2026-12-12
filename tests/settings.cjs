'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const read = file => fs.readFileSync(path.join(__dirname, '../ui', file), 'utf8');
const flush = () => new Promise(resolve => setImmediate(resolve));

// Run the real HUD bindings without starting the route renderer or touching login items.
function setup(shell) {
  const nodes = new Map();
  const byId = id => nodes.get(id);
  const document = Object.assign(new EventTarget(), { getElementById: byId, querySelectorAll: () => [] });
  for (const [tag, id] of read('index.html').matchAll(/<[^>]+\bid="([^"]+)"[^>]*>/g)) {
    const attrs = new Map([...tag.matchAll(/([\w-]+)="([^"]*)"/g)].map(([, k, v]) => [k, v]));
    nodes.set(id, Object.assign(new EventTarget(), {
      hidden: /\bhidden\b/.test(tag),
      getAttribute: key => attrs.get(key),
      setAttribute: (key, value) => attrs.set(key, value),
      focus() { document.activeElement = this; },
    }));
  }
  byId('connection-form').elements = Object.assign([], { mode: [] });
  const calls = [];
  let enabled = false;
  const window = Object.assign(new EventTarget(), {
    hudSourceIcons: { ready: new Promise(() => {}) },
    matchMedia: () => ({ matches: true }),
    HudData: { shell, preview: !shell, listen() {}, connectionSettings: async () => ({ mode: 'local' }) },
    __TAURI__: {
      webviewWindow: { getCurrentWebviewWindow: () => ({ isAlwaysOnTop: async () => true }) },
      core: { invoke: async (command, args) => {
        calls.push(command);
        if (command === 'set_pinned') return args.pinned;
        assert.equal(command, 'autostart');
        if (args) {
          if (window.denyWrite) throw Error('denied');
          enabled = args.enabled;
        }
        return enabled;
      } },
    },
  });
  vm.runInNewContext(read('hud.js'), { document, window, performance });
  return {
    window, calls, byId,
    pressed: id => byId(id).getAttribute('aria-pressed'),
    click: async id => { byId(id).dispatchEvent(new Event('click')); await flush(); },
  };
}

(async () => {
  const { click, pressed, byId, window, calls } = setup(true);
  assert.deepEqual(calls, []);
  await click('settings');
  assert.equal(byId('connection-panel').hidden, true);
  assert.equal(pressed('pin'), 'true');
  assert.equal(pressed('autostart'), 'false');
  await click('autostart');
  await click('settings-close');
  await click('settings');
  assert.equal(pressed('autostart'), 'true');
  window.denyWrite = true;
  await click('autostart');
  assert.equal(pressed('autostart'), 'true');
  assert.match(byId('autostart-error').textContent, /denied/);
  window.denyWrite = false;
  await click('autostart');
  assert.equal(pressed('autostart'), 'false');
  assert.equal(byId('autostart-error').textContent, '');
  await click('pin');
  assert.equal(pressed('pin'), 'false');
  await click('connection-tab');
  byId('connection-key').value = 'draft';
  await click('general-tab');
  await click('connection-tab');
  assert.equal(byId('connection-key').value, 'draft');
  await click('settings-close');
  assert.equal(byId('connection-key').value, '');
  const browser = setup(false);
  await browser.click('settings');
  await browser.click('connection-tab');
  assert.equal(browser.byId('connection-browser').hidden, false);
  assert.deepEqual(browser.calls, []);
  console.log('Settings: desktop switches, failed write, connection draft and browser isolation passed.');
})().catch(error => { console.error(error); process.exitCode = 1; });
