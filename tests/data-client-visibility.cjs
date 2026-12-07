'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const tauriHandlers = new Map();
const docListeners = new Map();
const winEvents = [];

class FakeCustomEvent {
  constructor(type, init) {
    this.type = type;
    this.detail = init?.detail;
  }
}

const document = {
  hidden: false,
  documentElement: { dataset: {} },
  addEventListener(type, fn) {
    docListeners.set(type, fn);
  },
};

const state = {
  visible: true,
  timezone: 'Asia/Shanghai',
  serverNow: '2026-11-08T09:00:00Z',
  snapshot: { date: '2026-11-08' },
};

const window = {
  __TAURI__: {
    core: { invoke: async command => { assert.equal(command, 'startup_state'); return state; } },
    event: { listen: async (name, handler) => { tauriHandlers.set(name, handler); return () => {}; } },
  },
  dispatchEvent(event) {
    winEvents.push(event);
  },
};

vm.runInNewContext(fs.readFileSync(require('node:path').join(__dirname, '../ui/data-client.js'), 'utf8'), {
  window,
  Date,
  URLSearchParams,
  CustomEvent: FakeCustomEvent,
  location: { search: '' },
  document,
  console,
});

(async () => {
  const data = window.HudData;
  const received = [];
  await data.listen('hud-visibility', payload => received.push(payload));

  assert.equal(data.suspended, false);
  assert.equal(document.documentElement.dataset.hudSuspended, 'false');

  // 1. 桌面侧通知完全遮挡/隐藏 -> 进入休眠
  tauriHandlers.get('hud-visibility')({ payload: { visible: false } });
  assert.equal(data.suspended, true);
  assert.equal(document.documentElement.dataset.hudSuspended, 'true');
  assert.equal(received.length, 1);
  assert.equal(received[0].visible, false);
  assert.equal(received[0].suspended, true);
  assert.equal(winEvents.at(-1).type, 'hud-visibility-change');
  assert.equal(winEvents.at(-1).detail.suspended, true);

  // 重复下发相同状态不重复派发事件
  tauriHandlers.get('hud-visibility')({ payload: { visible: false } });
  assert.equal(received.length, 1);

  // 2. 桌面侧恢复可见 -> 立即唤醒
  tauriHandlers.get('hud-visibility')({ payload: { visible: true } });
  assert.equal(data.suspended, false);
  assert.equal(document.documentElement.dataset.hudSuspended, 'false');
  assert.equal(received.length, 2);
  assert.equal(received[1].visible, true);
  assert.equal(received[1].suspended, false);

  // 3. 浏览器/WebView document.hidden = true 也能独立触发休眠
  document.hidden = true;
  docListeners.get('visibilitychange')();
  assert.equal(data.suspended, true);
  assert.equal(document.documentElement.dataset.hudSuspended, 'true');

  // 同时被桌面标记不可见时，仅 document.hidden 恢复还不能提前唤醒
  tauriHandlers.get('hud-visibility')({ payload: { visible: false } });
  document.hidden = false;
  docListeners.get('visibilitychange')();
  assert.equal(data.suspended, true, '桌面端仍处于遮挡状态时应保持休眠');

  // startup_state.visible = true 同步恢复
  await data.startup();
  assert.equal(data.suspended, false);
  assert.equal(document.documentElement.dataset.hudSuspended, 'false');

  console.log('Data client visibility: desktop occlusion, document.hidden and resume passed.');
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
