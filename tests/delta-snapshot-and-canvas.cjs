'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.resolve(__dirname, '..');

async function testBrowserDeltaHydration() {
  const listeners = new Map();
  let lastStream = null;
  class FakeEventSource {
    constructor(url) {
      this.url = url;
      this.closed = false;
      lastStream = this;
    }
    addEventListener(type, fn) {
      listeners.set(type, fn);
    }
    close() {
      this.closed = true;
    }
  }

  const fullModelUsage = [{ model: 'gpt-5', tokens: 12000, requests: 3 }];
  const fullRecent = [{ id: 'r1', model: 'gpt-5' }];
  const fullCallers = { k1: 'Alice' };
  const fullPrices = { 'gpt-5': { input: 2, output: 10, cacheRead: 0.2 } };

  const initialEnvelope = {
    instanceId: 'inst-1',
    bootId: 'boot-1',
    revision: 10,
    timezone: 'Asia/Shanghai',
    snapshot: {
      date: '2026-12-10',
      revision: 10,
      ledgerRevision: 5,
      sessions: [],
      modelUsage: fullModelUsage,
      recentRequests: fullRecent,
      callerKeyNames: fullCallers,
      modelPrices: fullPrices,
    },
  };

  const fetchImpl = async url => {
    if (url === '/api/v1/capabilities') {
      return { ok: true, status: 200, text: async () => JSON.stringify({ timezone: 'Asia/Shanghai' }) };
    }
    if (url === '/api/v1/snapshot') {
      return { ok: true, status: 200, text: async () => JSON.stringify(initialEnvelope) };
    }
    throw new Error(`unexpected fetch: ${url}`);
  };

  const window = { dispatchEvent() {} };
  const document = { hidden: false, documentElement: { dataset: {} }, addEventListener() {} };
  vm.runInNewContext(fs.readFileSync(path.join(root, 'ui/data-client.js'), 'utf8'), {
    window,
    document,
    Date,
    URLSearchParams,
    EventSource: FakeEventSource,
    fetch: fetchImpl,
    location: { search: '', origin: 'http://127.0.0.1:3425' },
    console,
    setTimeout,
    clearTimeout,
  });

  const data = window.HudData;
  const updates = [];
  const sourceChanges = [];
  await data.listen('route-update', snap => updates.push(snap));
  await data.listen('source-change', info => sourceChanges.push(info));

  const boot = await data.startup();
  assert.equal(boot.snapshot.modelUsage.length, 1);
  assert.equal(boot.snapshot.modelUsage[0].model, 'gpt-5');

  // 1. SSE delta snapshot with ledgerUnchanged: true hydrates from cached full snapshot with exact same references
  const cachedUsageRef = boot.snapshot.modelUsage;
  const cachedRecentRef = boot.snapshot.recentRequests;
  const cachedCallersRef = boot.snapshot.callerKeyNames;
  const cachedPricesRef = boot.snapshot.modelPrices;
  assert.ok(lastStream && listeners.has('snapshot'));
  listeners.get('snapshot')({
    data: JSON.stringify({
      instanceId: 'inst-1',
      bootId: 'boot-1',
      revision: 11,
      snapshot: {
        date: '2026-12-10',
        revision: 11,
        ledgerRevision: 5,
        ledgerUnchanged: true,
        sessions: [{ id: 's1' }],
      },
    }),
  });
  assert.equal(updates.length, 1);
  assert.equal(updates[0].revision, 11);
  assert.equal(updates[0].ledgerUnchanged, undefined, 'hydrated snapshot should not retain ledgerUnchanged flag');
  assert.equal(updates[0].modelUsage, cachedUsageRef, 'delta hydration should preserve cached modelUsage reference');
  assert.equal(updates[0].recentRequests, cachedRecentRef, 'delta hydration should preserve cached recentRequests reference');
  assert.equal(updates[0].callerKeyNames, cachedCallersRef, 'delta hydration should preserve cached callerKeyNames reference');
  assert.equal(updates[0].modelPrices, cachedPricesRef, 'delta hydration should preserve cached modelPrices reference');
  assert.equal(data.envelope.snapshot.modelUsage, cachedUsageRef, 'envelope snapshot should also be hydrated');

  // 2. Full snapshot with newer ledgerRevision updates cache
  listeners.get('snapshot')({
    data: JSON.stringify({
      instanceId: 'inst-1',
      bootId: 'boot-1',
      revision: 12,
      snapshot: {
        date: '2026-12-10',
        revision: 12,
        ledgerRevision: 6,
        sessions: [],
        modelUsage: [{ model: 'claude-4', tokens: 24000, requests: 4 }],
        recentRequests: [{ id: 'r2', model: 'claude-4' }],
        callerKeyNames: { k2: 'Bob' },
        modelPrices: { 'claude-4': { input: 3, output: 15, cacheRead: 0.3 } },
      },
    }),
  });
  assert.equal(updates.length, 2);
  const newUsageRef = updates[1].modelUsage;
  assert.equal(newUsageRef[0].model, 'claude-4');

  // 3. Switching bootId triggers source-change and clears cachedLedgerFields
  listeners.get('snapshot')({
    data: JSON.stringify({
      instanceId: 'inst-1',
      bootId: 'boot-2',
      revision: 1,
      snapshot: {
        date: '2026-12-10',
        revision: 1,
        ledgerRevision: 1,
        ledgerUnchanged: true,
        sessions: [],
      },
    }),
  });
  assert.equal(sourceChanges.length, 2, 'new bootId should emit source-change');
  assert.equal(updates.length, 3);
  assert.equal(updates[2].modelUsage, undefined, 'source-change must clear cached ledger fields');
}

async function testDesktopDeltaHydration() {
  const tauriHandlers = new Map();
  const initialUsage = [{ model: 'gemini-3', tokens: 50000, requests: 6 }];
  const initialRecent = [{ id: 'd1' }];
  const initialCallers = { c1: 'Carol' };
  const initialPrices = { 'gemini-3': { input: 1, output: 5, cacheRead: 0.1 } };

  const startupState = {
    visible: true,
    pinned: true,
    timezone: 'Asia/Shanghai',
    snapshot: {
      date: '2026-12-10',
      revision: 20,
      ledgerRevision: 8,
      sessions: [],
      modelUsage: initialUsage,
      recentRequests: initialRecent,
      callerKeyNames: initialCallers,
      modelPrices: initialPrices,
    },
  };

  const window = {
    __TAURI__: {
      core: { invoke: async command => { assert.equal(command, 'startup_state'); return startupState; } },
      event: { listen: async (name, handler) => { tauriHandlers.set(name, handler); return () => {}; } },
    },
    dispatchEvent() {},
  };
  const document = { hidden: false, documentElement: { dataset: {} }, addEventListener() {} };
  vm.runInNewContext(fs.readFileSync(path.join(root, 'ui/data-client.js'), 'utf8'), {
    window,
    document,
    Date,
    URLSearchParams,
    location: { search: '' },
    console,
  });

  const data = window.HudData;
  const updates = [];
  await data.listen('route-update', snap => updates.push(snap));

  // startup() populates cache
  const initial = await data.startup();
  assert.equal(initial.snapshot.modelUsage, initialUsage);

  // Desktop IPC route-update with ledgerUnchanged: true hydrates from startup cache
  tauriHandlers.get('route-update')({
    payload: {
      date: '2026-12-10',
      revision: 21,
      ledgerRevision: 8,
      ledgerUnchanged: true,
      sessions: [{ id: 'live-1' }],
    },
  });
  assert.equal(updates.length, 1);
  assert.equal(updates[0].modelUsage, initialUsage);
  assert.equal(updates[0].recentRequests, initialRecent);
  assert.equal(updates[0].callerKeyNames, initialCallers);
  assert.equal(updates[0].modelPrices, initialPrices);
  assert.equal(updates[0].ledgerUnchanged, undefined);

  // Desktop source-change clears cache
  tauriHandlers.get('source-change')({ payload: { mode: 'remote', remoteUrl: 'https://example.test', generation: 2 } });
  tauriHandlers.get('route-update')({
    payload: {
      date: '2026-12-10',
      revision: 1,
      ledgerRevision: 1,
      ledgerUnchanged: true,
      sessions: [],
    },
  });
  assert.equal(updates.length, 2);
  assert.equal(updates[1].modelUsage, undefined, 'desktop source-change must clear cached ledger fields');
}

async function testEmbedDeltaLedgerRevisionGuard() {
  let messageHandler = null;
  let startupCalls = 0;
  const fullV1 = {
    date: '2026-12-14',
    revision: 1,
    ledgerRevision: 7,
    ledgerBaseSeq: 1,
    modelUsage: [{ model: 'm1', tokens: 100 }],
    recentRequests: [{ id: 'r1', session: 'prior' }],
    callerKeyNames: { k: 'v1' },
    modelPrices: {},
    sessions: [],
  };
  const fullV2 = {
    date: '2026-12-14',
    revision: 3,
    ledgerRevision: 7,
    ledgerBaseSeq: 2,
    modelUsage: [{ model: 'm2', tokens: 200 }],
    recentRequests: [{ id: 'r2', session: 'canonical' }],
    callerKeyNames: { k: 'v2' },
    modelPrices: {},
    sessions: [],
  };
  const parent = {
    postMessage(msg) {
      if (msg.type === 'magpie-hud-bridge:startup') {
        startupCalls += 1;
        const snapshot = startupCalls === 1 ? fullV1 : fullV2;
        Promise.resolve().then(() => {
          messageHandler({
            source: parent,
            data: { type: 'magpie-hud-bridge:reply', id: msg.id, ok: true, result: { snapshot, visible: true } },
          });
        });
      }
    },
  };
  const window = {
    parent,
    addEventListener(name, fn) { if (name === 'message') messageHandler = fn; },
    dispatchEvent() {},
  };
  const document = { hidden: false, documentElement: { dataset: {} }, addEventListener() {} };
  vm.runInNewContext(fs.readFileSync(path.join(root, 'ui/data-client.js'), 'utf8'), {
    window,
    document,
    Date,
    URLSearchParams,
    location: { search: '?embed=1' },
    setTimeout,
    clearTimeout,
    console,
  });

  const data = window.HudData;
  const updates = [];
  await data.listen('route-update', snap => updates.push(snap));
  const init = await data.startup();
  assert.equal(init.snapshot.ledgerBaseSeq, 1);

  // 模拟同一 ledgerRevision=7 下因会话别名变化导致 ledgerBaseSeq 递增到 2，
  // 漏掉 rev=2 全量后收到 rev=3/ledgerBaseSeq=2 增量：必须拒绝拼旧账本并触发全量补齐。
  messageHandler({
    source: parent,
    data: {
      type: 'magpie-hud-bridge:event',
      event: 'route-update',
      payload: {
        date: '2026-12-14',
        revision: 3,
        ledgerRevision: 7,
        ledgerBaseSeq: 2,
        ledgerUnchanged: true,
        sessions: [],
      },
    },
  });
  assert.equal(updates.length, 0, 'mismatched ledgerBaseSeq delta must not emit corrupted snapshot');
  await new Promise(resolve => setImmediate(resolve));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(startupCalls, 2, 'mismatched delta must trigger full startup resync');
  assert.equal(updates.length, 1);
  assert.equal(updates[0].ledgerBaseSeq, 2);
  assert.deepEqual(updates[0].recentRequests, fullV2.recentRequests);
}

async function testModelUsageMemoization() {
  let tableReplaceCount = 0;
  let plotReplaceCount = 0;
  let spaceMeasureCount = 0;
  let sourceChangeListener = null;

  class Element {
    constructor(id = '') {
      this.id = id;
      this.children = [];
      this.hidden = false;
      this.dataset = {};
      this.style = {};
      this.handlers = {};
      this.clientWidth = 220;
      this.clientHeight = 120;
      this.offsetWidth = 312;
      this.offsetHeight = 200;
      this.isConnected = true;
      this.attrs = {};
      this.classList = { add() {}, remove() {} };
    }
    append(...children) {
      for (const child of children) child.parent = this;
      this.children.push(...children);
    }
    replaceChildren(...children) {
      if (this.id === 'model-usage-table-body') tableReplaceCount += 1;
      if (this.id === 'model-usage-plot') plotReplaceCount += 1;
      this.children = children;
    }
    get firstElementChild() { return this.children[0]; }
    get lastElementChild() { return this.children[this.children.length - 1]; }
    setAttribute(name, value) { this.attrs[name] = value; }
    removeAttribute(name) { delete this.attrs[name]; }
    addEventListener(name, handler) { this.handlers[name] = handler; }
    querySelectorAll(selector) { return selector === '.model-usage-cell' ? this.children.filter(c => c.dataset.model) : []; }
    querySelector() { return null; }
    remove() { if (this.parent) this.parent.children = this.parent.children.filter(c => c !== this); }
    getBoundingClientRect() {
      if (this.id === '.sidebar') spaceMeasureCount += 1;
      return { top: 0, bottom: 1000, left: 0, right: 220, width: 220, height: 120 };
    }
  }

  const elements = new Map();
  const element = id => {
    if (!elements.has(id)) elements.set(id, new Element(id));
    return elements.get(id);
  };
  element('model-usage-tooltip').hidden = true;
  const btns = ['tokens', 'cost', 'speed', 'taskTime'].map(m => {
    const el = new Element(m);
    el.dataset.modelMode = m;
    return el;
  });
  element('model-usage').querySelectorAll = () => btns;

  const window = {
    addEventListener() {},
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    HudData: {
      preview: false,
      invoke: () => Promise.resolve({ date: '2026-12-10', ledgerRevision: 1, rows: [], warnings: [] }),
      listen(event, fn) {
        if (event === 'source-change') sourceChangeListener = fn;
        return Promise.resolve(() => {});
      },
    },
  };
  const ctx = vm.createContext({
    window,
    Date,
    console,
    innerWidth: 1000,
    innerHeight: 1000,
    getComputedStyle: () => ({ rowGap: '0', paddingBottom: '0' }),
    document: {
      hidden: false,
      getElementById: element,
      querySelector: element,
      createElement: () => new Element(),
      createElementNS: () => new Element(),
      addEventListener() {},
    },
    ResizeObserver: class { observe() {} },
    requestAnimationFrame: () => 1,
    cancelAnimationFrame() {},
    setTimeout: () => 1,
    clearTimeout() {},
    setInterval: () => 1,
  });
  vm.runInContext(fs.readFileSync(path.join(root, 'ui/model-costs.js'), 'utf8'), ctx);
  vm.runInContext(fs.readFileSync(path.join(root, 'ui/model-usage.js'), 'utf8'), ctx);

  const sharedRows = [
    {
      model: 'gpt-5', effort: 'high', requests: 6, tokens: 100000,
      outputTokens: 12000, generationMs: 100000, speedSamples: 6,
      speedTpsX10: [800, 900, 1000, 1100, 1200, 1300],
      taskCount: 6, taskDurationMs: 60000, taskDurationSamples: 6,
      taskDurations: [8000, 9000, 10000, 11000, 12000, 13000],
    },
  ];
  const sharedPrices = { 'gpt-5': { input: 2, output: 10, cacheRead: 0.2 } };
  const baseCtx = { date: '2026-12-10', revision: 7, session: null, sourceKey: null, historical: false, modelPrices: sharedPrices };

  // Switch to speed mode (which calls iqrStats / sort)
  btns[2].handlers.click();
  window.hudModelUsage.update(sharedRows, '全部会话', baseCtx);
  const afterFirstTable = tableReplaceCount;
  const afterFirstPlot = plotReplaceCount;
  const afterFirstSpace = spaceMeasureCount;
  assert.ok(afterFirstTable >= 1 && afterFirstPlot >= 1);

  // Repeat 10 times with identical array reference + unchanged revision/context -> must short-circuit with zero work
  for (let i = 0; i < 10; i++) {
    window.hudModelUsage.update(sharedRows, '全部会话', { ...baseCtx });
  }
  assert.equal(tableReplaceCount, afterFirstTable, 'identical update must not re-render table');
  assert.equal(plotReplaceCount, afterFirstPlot, 'identical update must not re-render plot');
  assert.equal(spaceMeasureCount, afterFirstSpace, 'identical update must not re-measure layout');

  // Changing revision or scope must immediately re-render
  window.hudModelUsage.update(sharedRows, '会话 A', baseCtx);
  assert.ok(tableReplaceCount > afterFirstTable, 'scope change must trigger re-render');

  const afterScopeTable = tableReplaceCount;
  const updatedRows = [{ ...sharedRows[0], tokens: 200000 }];
  window.hudModelUsage.update(updatedRows, '会话 A', { ...baseCtx, revision: 8 });
  assert.ok(tableReplaceCount > afterScopeTable, 'revision + rows change must trigger re-render');

  // After source-change, update with same references must NOT short-circuit
  assert.equal(typeof sourceChangeListener, 'function');
  sourceChangeListener();
  const afterResetTable = tableReplaceCount;
  window.hudModelUsage.update(updatedRows, '会话 A', { ...baseCtx, revision: 8 });
  assert.ok(tableReplaceCount > afterResetTable, 'update after source-change must run in full');
}

function testCanvasLayerMarkupAndCss() {
  const html = fs.readFileSync(path.join(root, 'ui/index.html'), 'utf8');
  assert.match(
    html,
    /<svg id="route-lines" class="route-lines" aria-hidden="true"><\/svg>\s*<canvas id="route-lines-canvas" class="route-lines-canvas" aria-hidden="true"><\/canvas>/,
    'ui/index.html must place #route-lines-canvas right next to #route-lines'
  );
  assert.match(
    html,
    /<svg id="source-lines" class="source-lines" aria-hidden="true"><\/svg>\s*<canvas id="source-lines-canvas" class="source-lines-canvas" aria-hidden="true"><\/canvas>/,
    'ui/index.html must place #source-lines-canvas right next to #source-lines'
  );

  const css = fs.readFileSync(path.join(root, 'ui/hud.css'), 'utf8');
  assert.ok(
    css.includes('.route-lines-canvas{position:absolute;inset:0;width:100%;height:100%;pointer-events:none;z-index:0}'),
    'ui/hud.css must style .route-lines-canvas'
  );
  assert.ok(
    css.includes('.source-lines-canvas{position:absolute;inset:0;width:100%;height:100%;pointer-events:none;z-index:-1}'),
    'ui/hud.css must style .source-lines-canvas'
  );

  const hudJs = fs.readFileSync(path.join(root, 'ui/hud.js'), 'utf8');
  assert.ok(hudJs.includes('class FlowCanvasLayer'), 'ui/hud.js must implement FlowCanvasLayer');
  assert.ok(hudJs.includes("typeof Path2D === 'function'"), 'ui/hud.js must guard Path2D for graceful SVG fallback');
  assert.ok(hudJs.includes('stopFlowLoop()'), 'ui/hud.js must stop flow loop when idle or paused');
  assert.ok(hudJs.includes('usingGpu || now - lastFlowPaint >= 33'), 'ui/hud.js must run WebGL2 natively at full refresh rate and throttle 2D fallback to 30fps');
  assert.ok(html.includes('gpu-renderer.js'), 'ui/index.html must load shared WebGL2 renderer gpu-renderer.js');
}

(async () => {
  await testBrowserDeltaHydration();
  await testDesktopDeltaHydration();
  await testEmbedDeltaLedgerRevisionGuard();
  await testModelUsageMemoization();
  testCanvasLayerMarkupAndCss();
  console.log('Delta snapshot hydration, model-usage memoization, and canvas flow layer checks passed.');
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
