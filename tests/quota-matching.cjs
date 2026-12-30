'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const uiDir = path.join(__dirname, '../ui');
const hudSource = fs.readFileSync(path.join(uiDir, 'hud.js'), 'utf8');

function extractBlock(source, marker, endMarker) {
  const start = source.indexOf(marker);
  assert.notEqual(start, -1, `missing marker: ${marker}`);
  const end = source.indexOf(endMarker, start);
  assert.notEqual(end, -1, `missing end marker: ${endMarker}`);
  return source.slice(start, end);
}

const renderQuotasCode = extractBlock(
  hudSource,
  '  function renderQuotas(sessions, forceOrder) {',
  "\n  byId('quota-scope').addEventListener"
);
const helpersCode = extractBlock(
  hudSource,
  '  const LOCAL_CODEX_ACCOUNTS = new Set(',
  '\n  function quotaIcon(provider)'
);

function makeElement(tag = 'div') {
  const attrs = new Map();
  const children = [];
  const el = {
    tagName: tag.toUpperCase(),
    className: '',
    textContent: '',
    title: '',
    hidden: false,
    scrollTop: 0,
    dataset: {},
    parentElement: null,
    get firstChild() { return children[0] || null; },
    get previousElementSibling() {
      if (!this.parentElement) return null;
      const siblings = this.parentElement._children;
      const idx = siblings.indexOf(this);
      return idx > 0 ? siblings[idx - 1] : null;
    },
    _children: children,
    append(...nodes) {
      for (const node of nodes) {
        if (node.parentElement) node.remove();
        node.parentElement = this;
        children.push(node);
      }
    },
    insertBefore(node, ref) {
      if (node.parentElement) node.remove();
      node.parentElement = this;
      const idx = ref ? children.indexOf(ref) : -1;
      if (idx === -1) children.push(node);
      else children.splice(idx, 0, node);
    },
    remove() {
      if (!this.parentElement) return;
      const siblings = this.parentElement._children;
      const idx = siblings.indexOf(this);
      if (idx !== -1) siblings.splice(idx, 1);
      this.parentElement = null;
    },
    querySelector(sel) {
      if (sel.startsWith('.')) {
        const cls = sel.slice(1);
        return children.find(c => c.className === cls) || null;
      }
      return null;
    },
    setAttribute(k, v) { attrs.set(k, String(v)); },
    getAttribute(k) { return attrs.get(k); },
    removeAttribute(k) { attrs.delete(k); },
  };
  return el;
}

function createHarness() {
  const list = makeElement('div');
  const scope = { value: 'current' };
  const freshness = makeElement('span');
  const quotaViews = new Map();
  const rendered = [];
  const state = { snapshot: { quotas: [], quotaError: '' } };

  const context = {
    Map, Set, Date, Math, Number, String, Boolean, JSON, Array, Infinity,
    performance: { now: () => 1000 },
    document: { createElement: tag => makeElement(tag) },
    window: {
      hudMotion: { capture: () => null, layout: () => {} },
    },
    byId: id => (id === 'quota-list' ? list : id === 'quota-scope' ? scope : id === 'quota-freshness' ? freshness : null),
    quotaViews,
    quotaTooltipView: null,
    quotaRenderKey: '',
    lastQuotaLayoutKey: '',
    get snapshot() { return state.snapshot; },
    windowRank: () => 1,
    hideQuotaTooltip: () => {},
    createQuotaItem: () => ({ item: makeElement('div') }),
    updateQuotaWindow: view => { rendered.push(view.entry); },
    updateQuotaClocks: () => {},
  };

  vm.runInNewContext(`${helpersCode}\n${renderQuotasCode}\nthis.renderQuotas = renderQuotas;\nthis.quotaRouteAccount = quotaRouteAccount;`, context);
  return {
    list,
    scope,
    quotaViews,
    rendered,
    setSnapshot(next) { state.snapshot = next; },
    render(sessions, forceOrder = false) {
      rendered.length = 0;
      context.renderQuotas(sessions, forceOrder);
      return [...rendered];
    },
    quotaRouteAccount: context.quotaRouteAccount,
  };
}

const localCodexQuota = {
  provider: 'codex',
  name: 'ChatGPT',
  user: 'ChatGPT',
  kind: 'subscription',
  plan: 'plus',
  windows: [
    { name: '5h', used: 24, remaining: 76, resetsAt: '2026-12-20T18:05:51Z' },
    { name: '每周', used: 4, remaining: 96, resetsAt: '2026-12-27T02:00:43Z' },
  ],
  balance: '15528.25 积分',
  readAt: '2026-12-20T14:44:18Z',
};

const gatewayCodexQuota = {
  provider: 'codex',
  name: 'Codex Gateway',
  user: 'alice@example.com',
  kind: 'subscription',
  plan: 'pro',
  windows: [{ name: '5h', used: 10, remaining: 90, resetsAt: '2026-12-20T18:00:00Z' }],
  readAt: '2026-12-20T14:40:00Z',
};

// 1) Codex CLI route in default "current" scope matches local ChatGPT quota.
{
  const h = createHarness();
  h.setSnapshot({ quotas: [localCodexQuota], quotaError: '' });
  const entries = h.render([
    { routes: [{ provider: 'codex', account: 'Codex CLI', model: 'gpt-6.3-astra' }], subagents: [] },
  ]);
  assert.equal(entries.length, 1);
  assert.equal(entries[0].quota, localCodexQuota);
  assert.equal(entries[0].card.account, 'ChatGPT');
  assert.deepEqual([...entries[0].models], ['gpt-6.3-astra']);
  assert.equal(entries[0].key, JSON.stringify(['codex', 'ChatGPT', '']));
}

// 2) Codex CLI + ChatGPT Desktop + Codex VS Code merge into one local quota entry with all models.
{
  const h = createHarness();
  h.setSnapshot({ quotas: [localCodexQuota], quotaError: '' });
  const entries = h.render([
    {
      routes: [
        { provider: 'codex', account: 'Codex CLI', model: 'gpt-6.3-astra' },
        { provider: 'codex', account: 'ChatGPT', model: 'gpt-6.2-sol' },
        { provider: 'codex', account: 'Codex VS Code', model: 'gpt-5.4' },
      ],
      subagents: [],
    },
  ]);
  assert.equal(entries.length, 1);
  assert.equal(entries[0].quota, localCodexQuota);
  assert.deepEqual([...entries[0].models], ['gpt-6.3-astra', 'gpt-6.2-sol', 'gpt-5.4']);
}

// 3) Magpie gateway OAuth codex account must NOT falsely match local ChatGPT quota.
{
  const h = createHarness();
  h.setSnapshot({ quotas: [localCodexQuota], quotaError: '' });
  const entries = h.render([
    { routes: [{ provider: 'codex', account: 'alice@example.com', model: 'gpt-6.3-astra' }], subagents: [] },
  ]);
  assert.equal(entries.length, 0);
}

// 4) Local Codex CLI and gateway OAuth codex coexist independently without cross-matching.
{
  const h = createHarness();
  h.setSnapshot({ quotas: [localCodexQuota, gatewayCodexQuota], quotaError: '' });
  const entries = h.render([
    {
      routes: [
        { provider: 'codex', account: 'Codex CLI', model: 'gpt-6.3-astra' },
        { provider: 'codex', account: 'alice@example.com', model: 'gpt-5.4' },
      ],
      subagents: [],
    },
  ]);
  assert.equal(entries.length, 2);
  assert.equal(entries[0].quota, localCodexQuota);
  assert.equal(entries[1].quota, gatewayCodexQuota);
}

// 5) details-data cycleVisible recognizes all local Codex accounts and still isolates gateway accounts.
{
  const detailsData = require('../ui/details-data.js');
  const cycle = { provider: 'codex', account: 'ChatGPT (本机)', localSource: true };
  for (const account of ['ChatGPT', 'Codex Desktop', 'Codex CLI', 'Codex VS Code', 'Codex']) {
    const filters = { provider: new Set(), accountKey: new Set([JSON.stringify(['codex', account])]) };
    assert.equal(detailsData.cycleVisible(cycle, filters), true, `expected ${account} to match local codex cycle`);
  }
  const gwFilters = { provider: new Set(), accountKey: new Set([JSON.stringify(['codex', 'alice@example.com'])]) };
  assert.equal(detailsData.cycleVisible(cycle, gwFilters), false);
}

// 6) Unreadable quotas (0 windows / no finite reading and no balance) are hidden in both current & all scopes.
{
  const h = createHarness();
  const unreadableSignedOut = {
    provider: 'workbuddy',
    name: 'WorkBuddy',
    user: 'account455',
    kind: 'subscription',
    plan: 'Free plan',
    windows: [],
    balance: null,
    error: 'WorkBuddy refused this account\'s sign-in (401)',
    readAt: '2026-12-25T19:13:42+08:00',
  };
  const unreadableBlankWindow = {
    provider: 'workbuddy',
    name: 'WorkBuddy',
    user: 'account904',
    kind: 'subscription',
    windows: [{ name: '额度', used: null, remaining: null, unlimited: false }],
    balance: '   ',
    error: 'empty quota',
  };
  const readableBalanceOnly = {
    provider: 'deepseek',
    name: 'DeepSeek',
    user: 'bal@example.com',
    kind: 'balance',
    windows: [],
    balance: '$12.50',
  };
  const readableMixedWindows = {
    provider: 'workbuddy',
    name: 'WorkBuddy',
    user: 'account268',
    kind: 'subscription',
    windows: [
      { name: '空窗口', used: null, remaining: null },
      { name: '积分', used: 0, remaining: 100, limit: 500, amount: 0 },
    ],
  };
  const readableStaleQuota = {
    provider: 'antigravity',
    name: 'Gemini',
    user: '',
    kind: 'subscription',
    windows: [{ name: '5h', used: 27.3, remaining: 72.7 }],
    error: 'transient timeout',
  };
  const readableUnlimited = {
    provider: 'claude',
    name: 'Claude',
    user: 'pro@example.com',
    kind: 'subscription',
    windows: [{ name: '5h', unlimited: true }],
  };

  h.setSnapshot({
    quotas: [
      unreadableSignedOut,
      unreadableBlankWindow,
      readableBalanceOnly,
      readableMixedWindows,
      readableStaleQuota,
      readableUnlimited,
    ],
    quotaError: '',
  });
  h.scope.value = 'all';
  const entries = h.render([]);
  assert.deepEqual(
    entries.map(e => e.quota.user || e.quota.name),
    ['bal@example.com', 'account268', 'Gemini', 'pro@example.com']
  );
  assert.equal(entries[1].windows.length, 1);
  assert.equal(entries[1].windows[0].name, '积分');

  // Also hidden when matched directly in current scope.
  h.scope.value = 'current';
  const currentEntries = h.render([
    {
      routes: [
        { provider: 'workbuddy', account: 'account455', model: 'deepseek-v4.1-flash' },
        { provider: 'workbuddy', account: 'account268', model: 'deepseek-v4.1-flash' },
      ],
      subagents: [],
    },
  ]);
  assert.deepEqual(currentEntries.map(e => e.quota.user), ['account268']);
}

console.log('quota-matching: local Codex CLI / Desktop / VS Code quota matching and gateway isolation passed.');
