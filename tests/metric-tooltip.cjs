'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function createHarness(options = {}) {
  class FakeElement {
    constructor(tag = 'div', ns = null) {
      this.tagName = String(tag).toUpperCase();
      this.ns = ns;
      this.className = '';
      this.textContent = '';
      this.children = [];
      this.hidden = false;
      this.dataset = {};
      this.style = {};
      this.attrs = {};
      this.handlers = {};
      this.scrollTop = 0;
      this.offsetWidth = 318;
      this.offsetHeight = 280;
      this.isConnected = true;
      this.parent = null;
      this._hovered = false;
      this._focused = false;
      this._rect = { left: 16, right: 170, top: 80, bottom: 120, width: 154, height: 40 };
    }
    append(...nodes) {
      for (const child of nodes) {
        if (child && typeof child === 'object') {
          child.parent = this;
          this.children.push(child);
        }
      }
    }
    replaceChildren(...nodes) {
      this.children = [];
      this.append(...nodes);
    }
    setAttribute(name, value) {
      this.attrs[name] = String(value);
      if (name === 'class') this.className = String(value);
    }
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(this.attrs, name) ? this.attrs[name] : null;
    }
    removeAttribute(name) {
      delete this.attrs[name];
    }
    addEventListener(type, fn) {
      if (!this.handlers[type]) this.handlers[type] = [];
      this.handlers[type].push(fn);
    }
    dispatch(type, event = {}) {
      const list = this.handlers[type] || [];
      for (const fn of list) fn(event);
    }
    matches(selector) {
      if (selector.includes(':hover') && this._hovered) return true;
      if (selector.includes(':focus') && this._focused) return true;
      return false;
    }
    contains(target) {
      if (target === this) return true;
      for (const child of this.children) {
        if (child.contains && child.contains(target)) return true;
      }
      return false;
    }
    closest(selector) {
      if (selector === '.metric' && this.className.split(/\s+/).includes('metric')) return this;
      return this.parent ? this.parent.closest(selector) : null;
    }
    getBoundingClientRect() {
      return { ...this._rect };
    }
    findAll(predicate, out = []) {
      if (predicate(this)) out.push(this);
      for (const child of this.children) child.findAll(predicate, out);
      return out;
    }
    collectText() {
      let result = this.textContent || '';
      for (const child of this.children) {
        const sub = child.collectText();
        if (sub) result = result ? `${result} ${sub}` : sub;
      }
      return result;
    }
  }

  const elements = new Map();
  const metricIds = [
    'tokens-metric', 'speed-metric', 'cost-metric', 'cache-metric',
    'calls-metric', 'average-metric', 'ttft-metric', 'task-time-metric',
  ];
  for (const id of metricIds) {
    const el = new FakeElement('div');
    el.id = id;
    el.className = 'metric';
    elements.set(id, el);
  }
  const tooltip = new FakeElement('div');
  tooltip.id = 'metric-tooltip';
  tooltip.className = 'metric-tooltip';
  tooltip.hidden = true;
  elements.set('metric-tooltip', tooltip);

  const docHandlers = {};
  const winHandlers = {};
  const dispatchedEvents = [];
  const dataListeners = new Map();
  const invokeCalls = [];
  const timers = new Map();
  let nextTimerId = 1;
  let nowMs = 1_000_000;

  class MockDate extends Date {
    static now() { return nowMs; }
  }

  class MockCustomEvent {
    constructor(type, init = {}) {
      this.type = type;
      this.detail = init.detail;
    }
  }

  const windowObj = {
    addEventListener(type, fn) {
      if (!winHandlers[type]) winHandlers[type] = [];
      winHandlers[type].push(fn);
    },
    dispatchEvent(evt) {
      dispatchedEvents.push(evt);
      for (const fn of winHandlers[evt.type] || []) fn(evt);
    },
    HudData: {
      preview: Boolean(options.preview),
      invoke(command, args) {
        return new Promise((resolve, reject) => {
          invokeCalls.push({ command, args, resolve, reject });
        });
      },
      listen(event, handler) {
        if (!dataListeners.has(event)) dataListeners.set(event, []);
        dataListeners.get(event).push(handler);
        return Promise.resolve(() => {});
      },
    },
  };

  const documentObj = {
    getElementById: id => elements.get(id) || null,
    createElement: tag => new FakeElement(tag),
    createElementNS: (ns, tag) => new FakeElement(tag, ns),
    addEventListener(type, fn) {
      if (!docHandlers[type]) docHandlers[type] = [];
      docHandlers[type].push(fn);
    },
  };

  const context = vm.createContext({
    window: windowObj,
    document: documentObj,
    Date: MockDate,
    CustomEvent: MockCustomEvent,
    innerWidth: options.innerWidth || 1080,
    innerHeight: options.innerHeight || 720,
    console,
    setTimeout(fn, ms) {
      const id = nextTimerId++;
      timers.set(id, { fn, due: nowMs + (ms || 0) });
      return id;
    },
    clearTimeout(id) {
      timers.delete(id);
    },
  });

  const src = fs.readFileSync(path.join(__dirname, '../ui/metric-tooltip.js'), 'utf8');
  vm.runInContext(src, context);

  return {
    api: windowObj.hudMetricTooltip,
    tooltip,
    elements,
    invokeCalls,
    dispatchedEvents,
    emitDoc(type, evt = {}) {
      for (const fn of docHandlers[type] || []) fn(evt);
    },
    emitWin(type, evt = {}) {
      for (const fn of winHandlers[type] || []) fn(evt);
    },
    emitData(type, payload) {
      for (const fn of dataListeners.get(type) || []) fn(payload);
    },
    advance(ms) {
      nowMs += ms;
      for (const [id, entry] of [...timers.entries()]) {
        if (entry.due <= nowMs) {
          timers.delete(id);
          entry.fn();
        }
      }
    },
  };
}

const flush = () => new Promise(resolve => setImmediate(resolve));

function sampleRecentDays() {
  return {
    endDate: '2026-12-10',
    days: [
      { date: '2026-12-04', tokens: 100_000_000, inputTokens: 3_000_000, outputTokens: 2_000_000, cacheReadTokens: 95_000_000, cacheDenominatorTokens: 98_000_000, cacheHitRate: 0.969, requests: 800, tokensPerSecond: 100.0, cost: 50.0, pricedRequests: 800, costPerCall: 0.0625, ttftMs: 1500, taskCount: 50, taskDurationMs: 140_000, taskModelMs: 100_000 },
      { date: '2026-12-05', tokens: 110_000_000, inputTokens: 3_500_000, outputTokens: 2_200_000, cacheReadTokens: 104_300_000, cacheDenominatorTokens: 107_800_000, cacheHitRate: 0.968, requests: 850, tokensPerSecond: 105.0, cost: 55.0, pricedRequests: 850, costPerCall: 0.0647, ttftMs: 1450, taskCount: 52, taskDurationMs: 135_000, taskModelMs: 98_000 },
      { date: '2026-12-06', tokens: 95_000_000, inputTokens: 3_000_000, outputTokens: 1_900_000, cacheReadTokens: 90_100_000, cacheDenominatorTokens: 93_100_000, cacheHitRate: 0.968, requests: 760, tokensPerSecond: 102.0, cost: 48.0, pricedRequests: 760, costPerCall: 0.0631, ttftMs: 1550, taskCount: 48, taskDurationMs: 145_000, taskModelMs: 102_000 },
      { date: '2026-12-07', tokens: 105_000_000, inputTokens: 3_200_000, outputTokens: 2_100_000, cacheReadTokens: 99_700_000, cacheDenominatorTokens: 102_900_000, cacheHitRate: 0.969, requests: 820, tokensPerSecond: 98.0, cost: 52.0, pricedRequests: 820, costPerCall: 0.0634, ttftMs: 1480, taskCount: 51, taskDurationMs: 138_000, taskModelMs: 99_000 },
      { date: '2026-12-08', tokens: 98_000_000, inputTokens: 3_100_000, outputTokens: 2_000_000, cacheReadTokens: 92_900_000, cacheDenominatorTokens: 96_000_000, cacheHitRate: 0.968, requests: 790, tokensPerSecond: 101.0, cost: 49.0, pricedRequests: 790, costPerCall: 0.0620, ttftMs: 1520, taskCount: 49, taskDurationMs: 142_000, taskModelMs: 101_000 },
      { date: '2026-12-09', tokens: 92_000_000, inputTokens: 2_900_000, outputTokens: 1_800_000, cacheReadTokens: 87_300_000, cacheDenominatorTokens: 90_200_000, cacheHitRate: 0.968, requests: 780, tokensPerSecond: 94.0, cost: 46.0, pricedRequests: 780, costPerCall: 0.0590, ttftMs: 1500, taskCount: 50, taskDurationMs: 140_000, taskModelMs: 100_000 },
      { date: '2026-12-10', tokens: 120_000_000, inputTokens: 4_000_000, outputTokens: 2_500_000, cacheReadTokens: 113_500_000, cacheDenominatorTokens: 117_500_000, cacheHitRate: 0.966, requests: 900, tokensPerSecond: 118.0, cost: 60.0, pricedRequests: 880, costPerCall: 0.0682, ttftMs: 1200, taskCount: 60, taskDurationMs: 120_000, taskModelMs: 88_000 },
    ],
    agentDays: [
      {
        agent: 'antigravity-desktop',
        callerKeyId: '',
        callerKeyName: '',
        days: [
          { date: '2026-12-04', tokens: 40_000_000, inputTokens: 1_200_000, outputTokens: 800_000, cacheReadTokens: 38_000_000, cacheDenominatorTokens: 39_200_000, cacheHitRate: 0.969, requests: 300, tokensPerSecond: 120.0, cost: 20.0, pricedRequests: 300, costPerCall: 0.0667, ttftMs: 1100, taskCount: 20, taskDurationMs: 90_000, taskModelMs: 65_000 },
          { date: '2026-12-05', tokens: 42_000_000, inputTokens: 1_300_000, outputTokens: 900_000, cacheReadTokens: 39_800_000, cacheDenominatorTokens: 41_100_000, cacheHitRate: 0.968, requests: 310, tokensPerSecond: 124.0, cost: 21.0, pricedRequests: 310, costPerCall: 0.0677, ttftMs: 1050, taskCount: 22, taskDurationMs: 88_000, taskModelMs: 64_000 },
          { date: '2026-12-10', tokens: 50_000_000, inputTokens: 1_600_000, outputTokens: 1_100_000, cacheReadTokens: 47_300_000, cacheDenominatorTokens: 48_900_000, cacheHitRate: 0.967, requests: 360, tokensPerSecond: 130.0, cost: 25.0, pricedRequests: 360, costPerCall: 0.0694, ttftMs: 980, taskCount: 25, taskDurationMs: 82_000, taskModelMs: 60_000 },
        ],
      },
      {
        agent: 'codex',
        callerKeyId: 'k1',
        callerKeyName: 'work',
        days: [
          { date: '2026-12-04', tokens: 60_000_000, inputTokens: 1_800_000, outputTokens: 1_200_000, cacheReadTokens: 57_000_000, cacheDenominatorTokens: 58_800_000, cacheHitRate: 0.969, requests: 500, tokensPerSecond: 90.0, cost: 30.0, pricedRequests: 500, costPerCall: 0.0600, ttftMs: 1700, taskCount: 30, taskDurationMs: 170_000, taskModelMs: 120_000 },
          { date: '2026-12-10', tokens: 70_000_000, inputTokens: 2_400_000, outputTokens: 1_400_000, cacheReadTokens: 66_200_000, cacheDenominatorTokens: 68_600_000, cacheHitRate: 0.965, requests: 540, tokensPerSecond: 108.0, cost: 35.0, pricedRequests: 520, costPerCall: 0.0673, ttftMs: 1350, taskCount: 35, taskDurationMs: 145_000, taskModelMs: 105_000 },
        ],
      },
    ],
  };
}

function sampleState(overrides = {}) {
  return {
    date: '2026-12-10',
    latestDate: '2026-12-10',
    scope: '全部会话',
    costError: '',
    historical: false,
    session: null,
    sourceKey: null,
    agentScope: '*',
    agentScopeLabel: '全部会话',
    revision: 12,
    daily: {
      tokens: 132_000_000,
      inputTokens: 4_500_000,
      outputTokens: 2_700_000,
      cacheReadTokens: 124_800_000,
      cacheDenominatorTokens: 129_300_000,
      cacheHitRate: 124_800_000 / 129_300_000,
      requests: 960,
      tokensPerSecond: 120.4,
      speedSamples: 920,
      cost: 64.5,
      pricedRequests: 930,
      unpricedRequests: 30,
      costPerCall: 64.5 / 930,
      ttftMs: 1180,
      ttftSamples: 860,
      taskCount: 64,
      taskDurationMs: 118_000,
      taskModelMs: 84_000,
    },
    modelUsage: [
      {
        model: 'claude-sonnet-4-6',
        outcome: 'success',
        requests: 520,
        tokens: 80_000_000,
        outputTokens: 1_500_000,
        generationMs: 12_000_000,
        speedSamples: 500,
        cacheReadTokens: 76_000_000,
        cacheDenominatorTokens: 78_500_000,
        ttftTotalMs: 560_000,
        ttftSamples: 500,
        taskCount: 36,
        taskDurationMs: 4_100_000,
        taskDurationSamples: 36,
        taskModelMs: 3_000_000,
        speedTpsX10: [920, 1080, 1180, 1260, 1340, 1480],
        ttftMsSamples: [820, 960, 1050, 1140, 1280, 1600],
        taskDurations: [62_000, 88_000, 105_000, 122_000, 145_000, 190_000],
        taskModelDurations: [45_000, 62_000, 74_000, 88_000, 102_000, 130_000],
      },
      {
        model: 'gpt-5.4',
        outcome: 'recovered',
        requests: 310,
        tokens: 42_000_000,
        outputTokens: 900_000,
        generationMs: 8_200_000,
        speedSamples: 300,
        cacheReadTokens: 39_500_000,
        cacheDenominatorTokens: 41_100_000,
        ttftTotalMs: 410_000,
        ttftSamples: 300,
        taskCount: 22,
        taskDurationMs: 2_800_000,
        taskDurationSamples: 22,
        taskModelMs: 1_950_000,
        speedTpsX10: [880, 990, 1090, 1150, 1210],
        ttftMsSamples: [980, 1200, 1350, 1490, 1800],
        taskDurations: [80_000, 102_000, 128_000, 152_000, 210_000],
        taskModelDurations: [55_000, 72_000, 89_000, 108_000, 140_000],
      },
      {
        model: 'gemini-3.1-pro',
        outcome: 'failed',
        requests: 95,
        tokens: 8_000_000,
        outputTokens: 250_000,
        generationMs: 1_650_000,
        speedSamples: 90,
        cacheReadTokens: 7_500_000,
        cacheDenominatorTokens: 7_750_000,
        ttftTotalMs: 85_000,
        ttftSamples: 60,
        taskCount: 6,
        taskDurationMs: 560_000,
        taskDurationSamples: 6,
        taskModelMs: 410_000,
        speedTpsX10: [1350, 1450, 1520, 1620],
        ttftMsSamples: [1100, 1320, 1480, 1700],
        taskDurations: [70_000, 88_000, 96_000, 115_000],
        taskModelDurations: [52_000, 64_000, 70_000, 85_000],
      },
      {
        model: 'gemini-3.1-pro',
        outcome: 'cancelled',
        requests: 35,
        tokens: 2_000_000,
        outputTokens: 50_000,
        cacheReadTokens: 1_800_000,
        cacheDenominatorTokens: 1_950_000,
      },
    ],
    modelPrices: {
      'claude-sonnet-4-6': { input: 3.0, output: 15.0, cacheRead: 0.3 },
      'gpt-5.4': { input: 2.5, output: 10.0, cacheRead: 0.25 },
      'gemini-3.1-pro': { input: 1.25, output: 5.0, cacheRead: 0.125 },
    },
    ...overrides,
  };
}

(async () => {
  // 1. All 8 metric cards render without error with rich data & 7-day SVG sparklines
  {
    const h = createHarness();
    h.api.update(sampleState());
    // Quiet prefetch fires after 600ms
    assert.equal(h.invokeCalls.length, 0, '初始更新不应立刻触发阻塞查询');
    h.advance(600);
    await flush();
    assert.equal(h.invokeCalls.length, 1, '600ms 空闲后应静默预取 query_recent_days');
    assert.equal(h.invokeCalls[0].command, 'query_recent_days');
    assert.deepEqual({ ...h.invokeCalls[0].args }, { date: '2026-12-10', days: 7 });

    h.invokeCalls[0].resolve(sampleRecentDays());
    await flush();

    const expectedCharts = {
      tokens: { tag: 'RECT', expectStack: true, expectBox: false, expectTop: false },
      speed: { tag: 'POLYLINE', expectStack: false, expectBox: true, expectTop: true },
      cost: { tag: 'RECT', expectStack: true, expectBox: false, expectTop: true },
      cache: { tag: 'POLYLINE', expectStack: true, expectBox: false, expectTop: true },
      calls: { tag: 'RECT', expectStack: true, expectBox: false, expectTop: false },
      average: { tag: 'RECT', expectStack: false, expectBox: false, expectTop: true },
      ttft: { tag: 'POLYLINE', expectStack: false, expectBox: true, expectTop: true },
      'task-time': { tag: 'POLYLINE', expectStack: true, expectBox: true, expectTop: true },
    };

    for (const [key, spec] of Object.entries(expectedCharts)) {
      h.api.show(key, true);
      assert.equal(h.tooltip.hidden, false, `${key} 卡片应显示`);
      assert.equal(h.tooltip.dataset.metric, key, `${key} 应写入 data-metric`);

      const text = h.tooltip.collectText();
      assert.ok(text.includes('近 7 日趋势'), `${key} 应包含近 7 日趋势`);
      assert.ok(text.includes('今天'), `${key} 7 日轴末位应标注今天`);
      assert.ok(text.includes('双击打开用量详情'), `${key} 应包含底部提示`);

      const svgs = h.tooltip.findAll(el => el.tagName === 'SVG');
      assert.equal(svgs.length, 1, `${key} 应渲染 1 个内联 SVG sparkline`);
      const shapes = svgs[0].findAll(el => el.tagName === spec.tag);
      assert.ok(shapes.length >= 1, `${key} SVG 应包含 ${spec.tag} 元素`);

      const stacks = h.tooltip.findAll(el => el.className.includes('mt-stack-bar'));
      assert.equal(stacks.length > 0, spec.expectStack, `${key} 堆叠条存在性不符`);

      const boxes = h.tooltip.findAll(el => el.className.includes('mt-boxplot'));
      assert.equal(boxes.length > 0, spec.expectBox, `${key} Q1-Q3 箱线图存在性不符`);

      const topRows = h.tooltip.findAll(el => el.className.includes('mt-model-row'));
      assert.equal(topRows.length > 0, spec.expectTop, `${key} Top 模型对比行存在性不符`);
      assert.ok(topRows.length <= 3, `${key} 最多显示 3 个 Top 模型`);
    }

    // Verify inputTokens fallback when daily.inputTokens is null/undefined
    const fallbackInput = h.api._internal.inputTokensOf({
      tokens: 10_000,
      outputTokens: 1_500,
      cacheReadTokens: 7_200,
    });
    assert.equal(fallbackInput, 1_300, '旧快照缺失 inputTokens 时应按 tokens - output - cacheRead 兜底');

    // Verify calls card displays outcomes + turns per task
    h.api.show('calls', true);
    const callsText = h.tooltip.collectText();
    assert.ok(callsText.includes('15.0 次/任务'), '调用次数卡应显示单任务均调用轮次');
    assert.ok(callsText.includes('重试恢复'), '调用次数卡应显示重试恢复分项');

    // Verify average card displays both chips
    h.api.show('average', true);
    const avgText = h.tooltip.collectText();
    assert.ok(avgText.includes('均次费用') && avgText.includes('单任务均费用'), '均次费用卡应显示双对比卡片');
  }

  // 2. 7-day agent projection (agentDays) + live overlay + session scope fallback
  {
    const h = createHarness();
    const { projectRecentDays } = h.api._internal;
    const raw = sampleRecentDays();

    // Agent-filtered projection using built-in sourceKey fallback
    const agyScope = JSON.stringify(['Antigravity Desktop', '']);
    const liveDaily = {
      tokens: 55_000_000,
      inputTokens: 1_800_000,
      outputTokens: 1_200_000,
      cacheReadTokens: 52_000_000,
      cacheDenominatorTokens: 53_800_000,
      cacheHitRate: 52_000_000 / 53_800_000,
      requests: 390,
      tokensPerSecond: 138.5,
      cost: 27.2,
      pricedRequests: 390,
      costPerCall: 27.2 / 390,
    };
    const projected = projectRecentDays(raw, {
      date: '2026-12-10',
      agentScope: agyScope,
      session: null,
      daily: liveDaily,
    }, { ttftMs: 910, taskMs: 79_000, taskCount: 28, taskModelMs: 58_000 });

    assert.equal(projected.isAgentFiltered, true);
    assert.equal(projected.days.length, 7, '投影后仍保留完整 7 个日期槽位');
    assert.equal(projected.days[0].tokens, 40_000_000, '2026-12-04 应只包含 Antigravity Desktop 的数据');
    assert.equal(projected.days[2].tokens, 0, '无该 Agent 数据的日期应补 0');
    const lastDay = projected.days[projected.days.length - 1];
    assert.equal(lastDay.tokens, 55_000_000, '活跃日期应实时叠加 live daily.tokens');
    assert.equal(lastDay.ttftMs, 910, '活跃日期应实时叠加 live ttftMs');
    assert.equal(lastDay.taskDurationMs, 79_000, '活跃日期应实时叠加 live taskDurationMs');

    // Session view should NOT overwrite full-day sparkline and should annotate scope transparently
    const sessionProjected = projectRecentDays(raw, {
      date: '2026-12-10',
      agentScope: '*',
      session: 'sess-123',
      daily: { tokens: 1234, requests: 2 },
    });
    assert.equal(sessionProjected.isSessionFallback, true);
    assert.equal(sessionProjected.days[6].tokens, 120_000_000, '单会话视图不应把单会话小数值覆盖到整日 7 天趋势');

    h.api.update(sampleState({ session: 'sess-123', scope: '当前会话 #1', agentScopeLabel: '全部会话' }));
    h.api.show('tokens', true);
    await flush();
    h.invokeCalls[0].resolve(raw);
    await flush();
    const sessText = h.tooltip.collectText();
    assert.ok(sessText.includes('近 7 日趋势（按全部会话）'), '单会话视图应清晰标注 7 日趋势口径');
    const deltaBadges = h.tooltip.findAll(el => el.className.includes('mt-delta'));
    assert.equal(deltaBadges.length, 0, '单会话视图不应拿单会话 hero 值与整日 6 日均值计算 delta');
  }

  // 3. Delta percentage calculation & semantic polarity
  {
    const h = createHarness();
    const { computeDelta } = h.api._internal;
    const prior = [
      { date: '2026-12-04', tokens: 100, requests: 10, tokensPerSecond: 100, cacheHitRate: 0.8, cost: 10, costPerCall: 0.1, ttftMs: 1000, taskDurationMs: 100_000 },
      { date: '2026-12-05', tokens: 100, requests: 10, tokensPerSecond: 100, cacheHitRate: 0.8, cost: 10, costPerCall: 0.1, ttftMs: 1000, taskDurationMs: 100_000 },
    ];

    // Higher is good: speed, cache
    const speedUp = computeDelta('speed', 120, prior);
    assert.equal(speedUp.toneClass, 'is-good');
    assert.equal(speedUp.label, '较前6日 +20%');

    const cacheDown = computeDelta('cache', 0.72, prior);
    assert.equal(cacheDown.toneClass, 'is-bad');
    assert.equal(cacheDown.label, '较前6日 -10%');

    // Lower is good: ttft, task-time, average
    const ttftDown = computeDelta('ttft', 800, prior);
    assert.equal(ttftDown.toneClass, 'is-good');
    assert.equal(ttftDown.label, '较前6日 -20%');

    const taskUp = computeDelta('task-time', 125_000, prior);
    assert.equal(taskUp.toneClass, 'is-bad');
    assert.equal(taskUp.label, '较前6日 +25%');

    const avgDown = computeDelta('average', 0.085, prior);
    assert.equal(avgDown.toneClass, 'is-good');
    assert.equal(avgDown.label, '较前6日 -15%');

    // Neutral: tokens, cost, calls
    for (const key of ['tokens', 'cost', 'calls']) {
      const val = key === 'calls' ? 13 : key === 'cost' ? 13 : 130;
      const d = computeDelta(key, val, prior);
      assert.equal(d.toneClass, 'is-neutral', `${key} 涨跌应保持中性`);
    }

    // Flat delta
    const flat = computeDelta('speed', 100.2, prior);
    assert.equal(flat.toneClass, 'is-neutral');
    assert.equal(flat.label, '较前6日 持平');
  }

  // 4. Graceful empty states, preview mode, backend error & interaction lifecycle
  {
    // Preview mode must not call invoke and must render gracefully
    const preview = createHarness({ preview: true });
    preview.api.update(sampleState({
      daily: { tokens: 0, requests: 0, pricedRequests: 0, unpricedRequests: 0, cost: null, ttftMs: null, ttftSamples: 0, taskCount: 0, taskDurationMs: null },
      modelUsage: [],
    }));
    preview.advance(1000);
    assert.equal(preview.invokeCalls.length, 0, '预览模式不应调用 query_recent_days');

    preview.api.show('ttft', true);
    assert.ok(preview.tooltip.collectText().includes('本地直采日志不含首响时间戳'), 'TTFT 0 样本应展示友好空态提示');
    assert.equal(preview.tooltip.findAll(el => el.tagName === 'SVG').length, 0, '无多日数据时应优雅隐藏趋势图');

    // Backend error degrades gracefully
    const errH = createHarness();
    errH.api.update(sampleState());
    errH.api.show('tokens', true);
    await flush();
    assert.equal(errH.invokeCalls.length, 1);
    errH.invokeCalls[0].reject(new Error('unsupported command'));
    await flush();
    assert.equal(errH.tooltip.hidden, false, '后端报错不应破坏已打开的卡片');
    assert.equal(errH.tooltip.findAll(el => el.tagName === 'SVG').length, 0, '后端报错时隐藏趋势图不崩溃');

    // Hover delay (140ms), instant switch (0ms), close coordination, hide delay (160ms), Escape, source-change reset
    const inter = createHarness();
    inter.api.update(sampleState());
    const tokensEl = inter.elements.get('tokens-metric');
    const speedEl = inter.elements.get('speed-metric');

    tokensEl._hovered = true;
    tokensEl.dispatch('pointerenter');
    assert.equal(inter.tooltip.hidden, true, '140ms 延迟内不应立即弹出');
    inter.advance(139);
    assert.equal(inter.tooltip.hidden, true);
    inter.advance(1);
    assert.equal(inter.tooltip.hidden, false, '到达 140ms 后应弹出');
    assert.equal(tokensEl.getAttribute('aria-describedby'), 'metric-tooltip');
    assert.ok(
      inter.dispatchedEvents.some(e => e.type === 'hud-close-tooltips' && e.detail?.except === 'metric'),
      '打开 metric-tooltip 时应广播 hud-close-tooltips 以关闭其他 tooltip',
    );

    // Instant switch when already open
    tokensEl._hovered = false;
    speedEl._hovered = true;
    speedEl.dispatch('pointerenter');
    assert.equal(inter.tooltip.dataset.metric, 'speed', '已打开时切换到另一指标应 0ms 即时切换');
    assert.equal(tokensEl.getAttribute('aria-describedby'), null, '前一个指标应移除 aria-describedby');
    assert.equal(speedEl.getAttribute('aria-describedby'), 'metric-tooltip');

    // Hide delay cancelled if pointer enters tooltip
    speedEl._hovered = false;
    speedEl.dispatch('pointerleave');
    inter.tooltip._hovered = true;
    inter.tooltip.dispatch('pointerenter');
    inter.advance(200);
    assert.equal(inter.tooltip.hidden, false, '指针移入 tooltip 后应取消隐藏');

    // Hide after leaving tooltip
    inter.tooltip._hovered = false;
    inter.tooltip.dispatch('pointerleave');
    inter.advance(160);
    assert.equal(inter.tooltip.hidden, true, '离开 tooltip 160ms 后应自动关闭');

    // Escape closes immediately
    inter.api.show('cost', true);
    assert.equal(inter.tooltip.hidden, false);
    inter.emitDoc('keydown', { key: 'Escape' });
    assert.equal(inter.tooltip.hidden, true, '按 Escape 应立即关闭');

    // source-change clears cache and hides
    inter.api.show('cost', true);
    await flush();
    inter.emitData('source-change');
    assert.equal(inter.tooltip.hidden, true, 'source-change 时应重置并关闭');
    inter.api.show('cost', true);
    await flush();
    assert.equal(inter.invokeCalls.length, 2, 'source-change 后应清除缓存重新请求 7 日数据');
  }

  console.log('metric-tooltip: all 8 cards, 7-day agent projection, delta polarity, empty states, and interactions passed.');
})();
