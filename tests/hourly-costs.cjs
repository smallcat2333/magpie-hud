'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');

function panel(options = {}) {
  const elements = new Map(), handlers = {}, calls = [], timers = new Map();
  let now = options.now ?? 100_000, timerId = 0;

  class Clock extends Date { static now() { return now; } getHours() { return this.getUTCHours(); } }
  class Element {
    constructor() { this.children = []; this.hidden = false; this.attrs = {}; }
    append(...values) { this.children.push(...values); }
    replaceChildren(...values) { this.children = values; }
    addEventListener() {}
    setAttribute(name, value) { this.attrs[name] = String(value); }
    removeAttribute(name) { delete this.attrs[name]; if (name === 'title') delete this.title; }
    getContext() { return {}; }
  }
  const element = name => {
    if (!elements.has(name)) elements.set(name, new Element());
    return elements.get(name);
  };
  const window = {
    addEventListener: (name, fn) => { handlers[name] = fn; },
    HudData: {
      preview: false, generation: 1,
      invoke(command, args) {
        assert.equal(command, 'query_hourly_costs');
        return new Promise((resolve, reject) => calls.push({ args, resolve, reject }));
      },
      listen(event, fn) { handlers[event] = fn; return Promise.resolve(() => {}); },
      now: () => now,
      timeZone: () => options.zone || 'UTC',
      today: () => options.today || new Intl.DateTimeFormat('en-CA', { timeZone: 'UTC', year: 'numeric', month: '2-digit', day: '2-digit' }).format(new Date()),
    },
  };
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, '../ui/hourly.js'), 'utf8'), {
    window, Date: Clock, Intl, console,
    document: { getElementById: element, querySelector: element, createElement: () => new Element() },
    ResizeObserver: class { observe() {} },
    setTimeout: (fn, ms) => { const id = ++timerId; timers.set(id, { fn, ms, at: now + ms }); return id; },
    clearTimeout: id => timers.delete(id),
  });
  const today = window.HudData.today();
  return {
    calls, today,
    update(sourceKey = 'A', date = today) { handlers['hud-hourly-update']({ detail: {
      date, sourceKey, scope: sourceKey || '全部', hourly: Array.from({ length: 24 }, () => ({ tokens: 100, cost: sourceKey ? null : 9 })),
    } }); },
    row(hour = 0) { return element('#hourly-table tbody').children[hour].children.map(cell => cell.textContent).join('|'); },
    title: () => element('hourly-plot').title,
    ariaLabel: () => element('hourly-plot').attrs['aria-label'] || '',
    tick(ms) {
      now += ms;
      for (const [id, timer] of [...timers]) {
        if (timer.ms > 0 && timer.at <= now) { timers.delete(id); timer.fn(); }
      }
    },
  };
}
const flush = () => new Promise(resolve => setImmediate(resolve));
const prices = (date, cost, partial = false) => ({ date, fetchFailed: false, hours: Array.from({ length: 24 }, () => ({
  cost, requests: 5, priced: partial ? 3 : 5, unpriced: partial ? 1 : 0, unmatched: partial ? 1 : 0,
})) });

(async () => {
  const app = panel();
  for (let i = 0; i < 20; i++) app.update();
  assert.equal(app.calls.length, 1, '连续快照复用在途查询');
  app.calls[0].resolve(prices(app.today, 1.25, true)); await flush();
  assert.match(app.row(), /1\.250000（已知金额）；已定价 3\/5/);
  app.update();
  assert.equal(app.calls.length, 1, '完成后缓存命中不重复调用');
  app.tick(60_010); await flush();
  assert.equal(app.calls.length, 2);
  app.calls[1].reject(new Error('offline')); await flush();
  assert.match(app.row(), /1\.250000/, '更新失败保留原来源费用');
  assert.match(app.ariaLabel(), /更新失败/);
  assert.equal(app.title(), undefined, '24h 图表已有自定义浮窗，不应设置原生 title');
  app.update('B'); app.update('C');
  app.calls[3].resolve(prices(app.today, 3)); await flush();
  app.calls[2].resolve(prices(app.today, 999)); await flush();
  assert.match(app.row(), /3\.000000/, '晚到的 B 不能覆盖 C');
  app.update('B'); assert.match(app.row(), /999\.000000/, '切回 B 立即使用自己的缓存');
  app.update(null); assert.match(app.row(), /9\.000000/, '全局继续使用网关原序列');
  const count = app.calls.length;
  app.tick(300_000); assert.equal(app.calls.length, count, '全局不进行来源费用轮询');
  app.update('history', '2025-01-01');
  app.calls.at(-1).resolve(prices('2025-01-01', 0)); await flush();
  app.tick(299_999); assert.equal(app.calls.length, count + 1, '历史缓存五分钟');
  app.tick(1); assert.equal(app.calls.length, count + 2);
  const remote = panel({ now: Date.parse('2026-11-08T08:00:00Z'), today: '2026-11-08', zone: 'Asia/Shanghai' });
  remote.update(null);
  assert.match(remote.row(15), /100/, 'UTC 客户端 8 点仍显示上海服务端 15 点已有数据');
  assert.match(remote.row(16), /100/, '采集端当前小时可见');
  assert.doesNotMatch(remote.row(17), /100/, '采集端未来小时留空');

  function renderExtremes(hourly) {
    const elements = new Map(), handlers = {}, timers = new Map();
    let timerId = 0;
    class Node {
      constructor(tag = '') { this.tag = tag; this.children = []; this.attrs = {}; this.dataset = {}; this.style = {}; this.listeners = {}; this.clientWidth = 220; this.clientHeight = 96; }
      append(...values) {
        for (const v of values) {
          if (v && v.isFragment) this.children.push(...v.children);
          else this.children.push(v);
        }
      }
      replaceChildren(...values) { this.children = []; this.append(...values); }
      addEventListener(name, fn) { this.listeners[name] = fn; }
      getBoundingClientRect() { return { left: 0, width: this.clientWidth }; }
      setAttribute(name, value) { this.attrs[name] = String(value); }
      getAttribute(name) { return this.attrs[name]; }
      removeAttribute(name) { delete this.attrs[name]; }
      querySelector(sel) {
        if (sel === '.hourly-cursor') return this.children.find(c => c.attrs.class === 'hourly-cursor') || null;
        if (sel === '.hourly-cost') return this.children.find(c => c.attrs.class === 'hourly-cost') || null;
        return null;
      }
      querySelectorAll(sel) {
        if (sel === '.hourly-bar') return this.children.filter(c => c.attrs.class === 'hourly-bar');
        return [];
      }
      getContext() { return { font: '', measureText: text => ({ width: String(text).length * 5 }) }; }
    }
    const el = name => { if (!elements.has(name)) elements.set(name, new Node(name)); return elements.get(name); };
    const window = {
      addEventListener: (name, fn) => { handlers[name] = fn; },
      hudMotion: { enabled: () => false, animate() {} },
      HudData: { preview: true, generation: 1, invoke: async () => null, listen: () => Promise.resolve(() => {}), now: () => Date.parse('2026-12-25T20:00:00Z'), timeZone: () => 'UTC', today: () => '2026-12-25' },
    };
    vm.runInNewContext(fs.readFileSync(path.join(__dirname, '../ui/hourly.js'), 'utf8'), {
      window, Date, Intl, console,
      getComputedStyle: () => ({ getPropertyValue: () => '', fontFamily: 'sans-serif' }),
      document: {
        getElementById: el, querySelector: el,
        createElement: tag => new Node(tag),
        createElementNS: (_, tag) => new Node(tag),
        createDocumentFragment: () => Object.assign(new Node('#frag'), { isFragment: true }),
      },
      ResizeObserver: class { observe() {} },
      setTimeout: (fn, ms) => { const id = ++timerId; timers.set(id, { fn, ms }); return id; },
      clearTimeout: id => timers.delete(id),
    });
    handlers['hud-hourly-update']({ detail: { date: '2026-12-25', sourceKey: null, scope: '全部', hourly } });
    for (const [id, timer] of [...timers]) {
      if (timer.ms === 0) { timers.delete(id); timer.fn(); }
    }
    const svg = el('hourly-chart');
    const plot = el('hourly-plot');
    const tooltip = el('hourly-tooltip');
    return {
      extremes: svg.children.filter(c => c.attrs.class === 'hourly-extreme').map(c => ({
        series: c.attrs['data-series'], extreme: c.attrs['data-extreme'], text: c.textContent,
      })),
      dots: svg.children.filter(c => c.attrs.class === 'hourly-dot').length,
      tooltipFor(hour) {
        const slot = (plot.clientWidth - 6) / 24;
        plot.listeners.pointermove({ clientX: 3 + (hour + 0.5) * slot });
        return tooltip.textContent;
      },
    };
  }

  const mixed = Array.from({ length: 24 }, (_, hour) => (
    hour === 9 ? { tokens: 12_000_000, cost: 2.5 }
    : hour === 15 ? { tokens: 361_000_000, cost: 111 }
    : hour === 18 ? { tokens: 180_000_000, cost: 45 }
    : { tokens: 0, cost: 0 }
  ));
  const mixedRes = renderExtremes(mixed);
  assert.deepEqual(mixedRes.extremes, [
    { series: 'tokens', extreme: 'max', text: '361M' },
    { series: 'tokens', extreme: 'min', text: '12M' },
    { series: 'cost', extreme: 'max', text: '$111' },
    { series: 'cost', extreme: 'min', text: '$2.50' },
  ], '有零值空闲时段时应忽略 0，标注非零最低与最高');
  assert.equal(mixedRes.dots, 2, '仅在非零最高与非零最低费用点绘制圆点');

  const allZero = Array.from({ length: 24 }, () => ({ tokens: 0, cost: 0 }));
  const zeroRes = renderExtremes(allZero);
  assert.deepEqual(zeroRes.extremes, [], '全零时段不应绘制 0 或 $0.00 极值标签');
  assert.equal(zeroRes.dots, 0, '全零时段不应绘制费用圆点');

  const singlePositive = Array.from({ length: 24 }, (_, hour) => (
    hour === 10 ? { tokens: 5_000_000, cost: 0.004 } : { tokens: 0, cost: 0 }
  ));
  const singleRes = renderExtremes(singlePositive);
  assert.deepEqual(singleRes.extremes, [
    { series: 'tokens', extreme: 'max', text: '5M' },
    { series: 'cost', extreme: 'max', text: '<$0.01' },
  ], '仅单个非零时段时只标最高不重复标最低');
  assert.equal(singleRes.dots, 1);

  const tooltipHours = Array.from({ length: 24 }, (_, hour) => (
    hour === 0 ? { tokens: 2_793_360, cost: 2.093139 }
    : hour === 1 ? { tokens: 18_200_000, cost: 12.5 }
    : hour === 2 ? { tokens: 2_260, cost: 0.002 }
    : hour === 3 ? { tokens: 500, cost: 0.0001 }
    : hour === 4 ? { tokens: 0, cost: 0 }
    : { tokens: null, cost: null }
  ));
  const tooltipRes = renderExtremes(tooltipHours);
  assert.match(tooltipRes.tooltipFor(0), /^00:00–01:00\n2\.79M Token\n\$2\.093139 USD$/);
  assert.match(tooltipRes.tooltipFor(1), /^01:00–02:00\n18\.2M Token\n\$12\.500000 USD$/);
  assert.match(tooltipRes.tooltipFor(2), /^02:00–03:00\n2\.26K Token\n\$0\.002000 USD$/);
  assert.match(tooltipRes.tooltipFor(3), /^03:00–04:00\n500 Token\n\$0\.000100 USD$/);
  assert.match(tooltipRes.tooltipFor(4), /^04:00–05:00\n0 Token\n\$0\.000000 USD$/);
  assert.match(tooltipRes.tooltipFor(5), /^05:00–06:00\n— Token\n金额未提供$/);

  console.log('hourly-costs: cache, in-flight dedupe, scope isolation, partial coverage, failure retention, history TTL, remote timezone and non-zero extremes passed');
})().catch(error => { console.error(error); process.exitCode = 1; });
