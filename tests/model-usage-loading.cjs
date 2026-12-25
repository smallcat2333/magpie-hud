'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function panel(options = {}) {
  class Element {
    constructor() { this.children = []; this.hidden = false; this.dataset = {}; this.style = {}; this.handlers = {}; this.clientWidth = 220; this.clientHeight = 120; this.offsetWidth = 312; this.offsetHeight = 200; this.scrollTop = 0; this.isConnected = true; this.attrs = {}; this.classList = { add() {}, remove() {} }; }
    append(...children) {
      for (const child of children) child.parent = this;
      this.children.push(...children);
    }
    replaceChildren(...children) { this.children = children; }
    get firstElementChild() { return this.children[0]; }
    get lastElementChild() { return this.children[this.children.length - 1]; }
    setAttribute(name, value) { this.attrs[name] = value; }
    removeAttribute(name) { delete this.attrs[name]; }
    addEventListener(name, handler) { this.handlers[name] = handler; }
    querySelectorAll(selector) { return selector === '.model-usage-cell' ? this.children.filter(child => child.dataset.model) : []; }
    querySelector() { return null; }
    remove() { this.parent.children = this.parent.children.filter(child => child !== this); }
    getBoundingClientRect() { return { top: 0, bottom: 1000, left: 0, right: 220, width: 220, height: 120 }; }
  }
  const elements = new Map();
  const element = id => {
    if (!elements.has(id)) elements.set(id, new Element());
    return elements.get(id);
  };
  element('model-usage-tooltip').hidden = true;
  const cost = new Element(); cost.dataset.modelMode = 'cost';
  const tokens = new Element(); tokens.dataset.modelMode = 'tokens';
  const speed = new Element(); speed.dataset.modelMode = 'speed';
  const taskTime = new Element(); taskTime.dataset.modelMode = 'taskTime';
  element('model-usage').querySelectorAll = () => [tokens, cost, speed, taskTime];
  const calls = [], intervals = [], timers = new Map();
  let nextTimerId = 1;
  let clock = 100_000;
  class Clock extends Date { static now() { return clock; } }
  const storage = options.storage || new Map();
  const window = {
    addEventListener() {},
    localStorage: {
      getItem: key => storage.has(key) ? storage.get(key) : null,
      setItem: (key, val) => storage.set(key, String(val)),
      removeItem: key => storage.delete(key),
    },
    hudModelIcon(name) {
      const lower = String(name || '').toLowerCase();
      if (lower.includes('gemini')) return 'gemini-color';
      if (lower.includes('claude')) return 'claude-color';
      if (lower.includes('gpt')) return 'openai';
      return null;
    },
    HudData: {
      preview: false,
      invoke(command, args) {
        assert.equal(command, 'query_model_costs');
        return new Promise((resolve, reject) => calls.push({ args, resolve, reject }));
      },
      listen() { return Promise.resolve(() => {}); },
    },
  };
  const context = vm.createContext({ window, Date: Clock, console, innerWidth: 1000, innerHeight: 1000, getComputedStyle: () => ({ rowGap: '0', paddingBottom: '0' }),
    document: { hidden: false, getElementById: element, querySelector: element, createElement: () => new Element(), createElementNS: () => new Element(), addEventListener() {} },
    ResizeObserver: class { observe() {} }, requestAnimationFrame: () => 1, cancelAnimationFrame() {},
    setTimeout: (fn, ms) => { const id = nextTimerId++; timers.set(id, { fn, due: clock + (ms || 0) }); return id; },
    clearTimeout: id => { timers.delete(id); },
    setInterval: (fn, ms) => { intervals.push({ fn, ms }); return 1; },
  });
  const helper = path.join(__dirname, '../ui/model-costs.js');
  if (fs.existsSync(helper)) vm.runInContext(fs.readFileSync(helper, 'utf8'), context);
  const formatter = path.join(__dirname, '../ui/model-format.js');
  if (fs.existsSync(formatter)) vm.runInContext(fs.readFileSync(formatter, 'utf8'), context);
  vm.runInContext(fs.readFileSync(path.join(__dirname, '../ui/model-usage.js'), 'utf8'), context);
  vm.runInContext(fs.readFileSync(path.join(__dirname, '../ui/metric-tooltip.js'), 'utf8'), context);
  const update = (revision, session = null, extra = {}, rows = []) => window.hudModelUsage.update(rows, '测试范围', {
    date: '2026-11-06', revision, session, sourceKey: null, ...extra,
  });
  const modeButtons = { tokens, cost, speed, taskTime };
  return { calls, update, elements, modeButtons, storage,
    clickCost: () => cost.handlers.click(), clickTokens: () => tokens.handlers.click(),
    clickSpeed: () => speed.handlers.click(), clickTaskTime: () => taskTime.handlers.click(),
    rightClickMode: name => modeButtons[name].handlers.contextmenu({ preventDefault() {} }),
    advanceTimers(ms) {
      clock += ms;
      for (const [id, entry] of [...timers.entries()]) {
        if (entry.due <= clock) { timers.delete(id); entry.fn(); }
      }
    },
    tick(ms) { clock += ms; for (const { fn } of intervals) fn(); } };
}
const flush = () => new Promise(resolve => setImmediate(resolve));
const result = (revision = 1, cost = 1.25, date = '2026-11-06') => ({ date, ledgerRevision: revision,
  rows: [{ model: 'Example Model', effort: 'high', cost, priced: 1, unpriced: 0, unmatched: 0 }], warnings: [] });
const summary = app => app.elements.get('model-usage-summary').textContent;
const modelColors = app => Object.fromEntries(app.elements.get('model-usage-plot').children
  .filter(cell => cell.dataset.model).map(cell => [cell.dataset.model, cell.style.backgroundColor]));

// 小模型合并后，“其他”本身过窄也不能把能正常显示的次大模型吞掉。
{
  const app = panel();
  const plot = app.elements.get('model-usage-plot');
  plot.clientWidth = 140;
  plot.clientHeight = 310;
  app.update(1, null, {}, [
    { model: 'gpt-6.3-astra', tokens: 46_000_000, requests: 400 },
    { model: 'gemini-4-neon', tokens: 4_378_699, requests: 55 },
    { model: 'gpt-6.2-sol', tokens: 402_493, requests: 3 },
  ]);
  assert.deepEqual(plot.children.map(cell => cell.dataset.model), ['gpt-6.3-astra', 'gemini-4-neon', '其他']);
  assert.match(plot.children[1].attrs['aria-label'], /4\.4M Token/);
  assert.equal(plot.children[2]._model.tokens, 402_493);
}

// 首次出现的顺序、历史范围和累计出现过的模型数都不影响颜色。
{
  const model = (name, tokens = 1000) => ({ model: name, tokens, requests: 1 });
  const today = panel();
  const historical = panel();
  const first = model('gpt-6.1-sol');
  const second = model('gpt-6.2-sol');
  today.update(1, null, {}, [first, model(second.model, 2000)]);
  const colors = modelColors(today);
  historical.update(1, null, { historical: true }, [model(first.model, 2000), second]);
  assert.deepEqual(modelColors(historical), colors);
  assert.notEqual(colors[first.model], colors[second.model]);
  const hue = color => Number(color.match(/^oklch\(\d+% 0\.14 (\d+)\)$/)[1]);
  assert.ok(Math.abs(hue(colors[first.model]) - hue(colors[second.model])) <= 16);

  const newModels = new Set();
  for (let i = 1; i <= 12; i++) {
    const name = `quasar-${i}-pro`;
    today.update(i + 1, null, {}, [model(name)]);
    const color = modelColors(today)[name];
    assert.match(color, /^oklch\(/);
    newModels.add(color);
  }
  assert.ok(newModels.size > 10);
}

(async () => {
  const active = panel();
  for (let revision = 1; revision <= 20; revision++) active.update(revision);
  await flush();
  assert.equal(active.calls.length, 1, '20 次账本追加只能产生一个同范围在途查询');
  active.calls[0].resolve(result(1));
  await flush();
  active.clickCost(); await flush();
  assert.match(summary(active), /1\.25/, 'revision 已增长仍展示精确匹配的旧行费用');
  active.update(21); await flush();
  assert.match(summary(active), /1\.25/, '追加记录不清空已有费用');
  active.tick(29_999); await flush();
  assert.equal(active.calls.length, 1, '完成后 30 秒以内不重新查询');
  active.tick(1); await flush();
  assert.equal(active.calls.length, 2);
  active.clickTokens(); active.clickCost();
  assert.match(summary(active), /1\.25/, '后台查询尚未结束，切回费用也应立即显示上次结果');
  active.update(22); active.tick(30_000); await flush();
  assert.equal(active.calls.length, 2, '慢查询运行期间节拍不会叠加请求');
  active.calls[1].reject(new Error('temporary failure')); await flush();
  assert.match(summary(active), /1\.25/, '查询失败保留已有费用');
  active.clickCost(); await flush();
  assert.equal(active.calls.length, 3, '用户点击费用可以立即重试失败请求');
  active.calls[2].resolve(result(22, 2.5)); await flush();
  assert.match(summary(active), /2\.50/);

  const switching = panel();
  switching.update(1, 'A'); await flush();
  switching.update(1, 'B'); await flush();
  switching.update(20, 'A'); await flush();
  assert.equal(switching.calls.length, 2, '切走再切回同范围复用在途查询');
  switching.calls[1].resolve(result(1, 99)); await flush();
  switching.clickCost(); await flush();
  assert.doesNotMatch(summary(switching), /99/, '其他范围的慢响应不能污染当前范围');
  switching.calls[0].resolve(result(1, 3)); await flush();
  assert.match(summary(switching), /3\.00/);
  switching.update(2, 'B'); await flush();
  assert.match(summary(switching), /99\.00/, '切回已完成范围可直接展示缓存');
  assert.equal(switching.calls.length, 2);

  const history = panel();
  history.update(0, null, { date: '2026-11-05', historical: true, sourceKey: 'example' }); await flush();
  assert.equal(history.calls[0].args.date, '2026-11-05');
  assert.equal(history.calls[0].args.sourceKey, 'example');
  history.calls[0].resolve(result(0, 5, '2026-11-06')); await flush();
  history.clickCost(); await flush();
  assert.doesNotMatch(summary(history), /5\.00/, '不同日期的结果仍然拒绝');
  history.calls[1].resolve(result(0, 6, '2026-11-05')); await flush();
  assert.match(summary(history), /6\.00/);
  history.clickTokens(); await flush();
  history.update(0, null, { date: '2026-11-04', historical: true, sourceKey: null }, []); await flush();
  assert.match(summary(history), /2026-11-04/, '切换到无记录的历史日期也必须刷新日期文案');
  history.update(0, null, { date: '2026-11-03', historical: true, sourceKey: null }, []); await flush();
  assert.match(summary(history), /2026-11-03/, '连续切换两个空日期时日期文案同步更新');

  // 悬浮图卡在 Token 模式下同时展示所选模型的 Token、费用、TPS、缓存命中率与每百万定价，并附带当日最低到最高对比进度条。
  const collectText = el => [el.textContent || '', ...(el.children || []).map(collectText)].filter(Boolean).join(' ');
  const findAll = (el, pred, out = []) => {
    if (pred(el)) out.push(el);
    for (const child of el.children || []) findAll(child, pred, out);
    return out;
  };
  const hover = panel();
  hover.update(1, null, {
    modelPrices: {
      'gemini-4-neon': { input: 3, output: 15, cacheRead: 0.15 },
      'claude-fable-5-2': { input: 8, output: 40, cacheRead: 0.2 },
    },
  }, [{
    model: 'gemini-4-neon', effort: 'high', requests: 2, tokens: 62_700_000,
    outputTokens: 12_000, generationMs: 100_000, speedSamples: 2,
    ttftTotalMs: 1000, ttftSamples: 2, ttftMsSamples: [400, 600],
    cacheReadTokens: 945_000, cacheDenominatorTokens: 1_000_000,
  }, {
    model: 'claude-fable-5-2', effort: 'high', requests: 1, tokens: 12_000_000,
    outputTokens: 6_000, generationMs: 100_000, speedSamples: 1,
    ttftTotalMs: 2500, ttftSamples: 1, ttftMsSamples: [2500],
    cacheReadTokens: 500_000, cacheDenominatorTokens: 1_000_000,
  }, {
    model: 'gateway-only-model', effort: 'high', requests: 1, tokens: 5_000_000,
    outputTokens: 0, generationMs: 0, speedSamples: 0,
  }, {
    model: 'unconfigured-model', effort: 'medium', requests: 1, tokens: 10_000_000,
    outputTokens: 0, generationMs: 0, speedSamples: 0,
  }]);
  await flush();
  hover.calls[0].resolve({
    date: '2026-11-06', ledgerRevision: 1,
    rows: [
      { model: 'gemini-4-neon', effort: 'high', cost: 12.34, priced: 2, unpriced: 0, unmatched: 0 },
      { model: 'claude-fable-5-2', effort: 'high', cost: 24.68, priced: 1, unpriced: 0, unmatched: 0 },
      { model: 'gateway-only-model', effort: 'high', cost: 4.56, priced: 1, unpriced: 0, unmatched: 0 },
    ],
    warnings: [],
  });
  await flush();
  const cells = hover.elements.get('model-usage-plot').children;
  const neonCell = cells.find(cell => cell.dataset.model === 'gemini-4-neon');
  neonCell.handlers.pointerenter();
  const neonTooltip = hover.elements.get('model-usage-tooltip');
  const neonTip = collectText(neonTooltip);
  assert.match(neonTip, /62\.7M/, '悬浮卡应展示 Token');
  assert.match(neonTip, /\$12\.34/, 'Token 模式下悬浮卡也应展示已加载的费用');
  assert.match(neonTip, /120\.0/, '悬浮卡应展示 TPS');
  assert.match(neonTip, /500ms/, '悬浮卡应展示 TTFT');
  assert.match(neonTip, /94\.5%/, '悬浮卡应展示缓存命中率');
  assert.match(neonTip, /输入\s+\$3.*输出\s+\$15.*缓存\s+\$0\.15/, '悬浮卡应展示每百万 Token 定价');
  const neonBars = findAll(neonTooltip, el => el.className?.includes('model-usage-bar-fill'));
  assert.equal(neonBars.length, 9, '6 个指标 + 3 项定价（输入/输出/缓存）应各有 1 条内嵌对比进度条');
  assert.equal(neonBars[0].style.width, '100.0%', 'Token 最高的模型应占满 0-最高 进度条（100.0%）');
  assert.equal(neonBars[1].style.width, '50.0%', '费用 $12.34 相对当日最高 $24.68 应为 50.0%');
  assert.equal(neonBars[2].style.width, '40.0%', 'TPS 120.0 按 0-300 刻度应为 40.0%');
  assert.equal(neonBars[3].style.width, '10.0%', 'TTFT 500ms 按 0-5.0s 刻度应为 10.0%');
  assert.equal(neonBars[4].style.width, '94.5%', '缓存 94.5% 按 0-100% 刻度应为 94.5%');
  assert.equal(neonBars[5].style.width, '100.0%', '调用 2 次相对当日最高 2 次应为 100.0%');
  assert.equal(neonBars[6].style.width, '30.0%', '输入单价 $3 按 0-$10 刻度应为 30.0%');
  assert.equal(neonBars[7].style.width, '30.0%', '输出单价 $15 按 0-$50 刻度应为 30.0%');
  assert.equal(neonBars[8].style.width, '15.0%', '缓存单价 $0.15 按 0-$1 刻度应为 15.0%');
  const neonMetrics = findAll(neonTooltip, el => el.className === 'model-usage-metric');
  assert.deepEqual(neonMetrics.map(el => el.dataset.tone), ['tokens', 'cost', 'speed', 'ttft', 'cache', 'calls'], '6 个指标格应绑定与顶部统计一致的色系标识');
  assert.match(neonMetrics[0].title, /今日最高：62\.7M/, 'Token 悬停提示应展示 0 到当日最高');
  assert.match(neonMetrics[2].title, /刻度：0\.0 – 300\.0/, 'TPS 悬停提示应展示 0 到 300 刻度');
  assert.match(neonMetrics[3].title, /刻度：0ms – 5\.0s/, 'TTFT 悬停提示应展示 0 到 5.0s 刻度');
  assert.match(neonMetrics[4].title, /刻度：0\.0% – 100\.0%/, '缓存悬停提示应展示 0% 到 100% 刻度');
  const neonPricingItems = findAll(neonTooltip, el => el.className === 'model-usage-pricing-item');
  assert.deepEqual(neonPricingItems.map(el => el.dataset.tone), ['pricing', 'pricing', 'pricing'], '3 项定价格应绑定统一定价色系标识');
  assert.match(neonPricingItems[0].title, /刻度：\$0 – \$10/, '输入单价悬停提示应展示 0-$10 刻度');

  const gwCell = cells.find(cell => cell.dataset.model === 'gateway-only-model');
  gwCell.handlers.pointerenter();
  const gwTip = collectText(hover.elements.get('model-usage-tooltip'));
  assert.match(gwTip, /\$4\.56/, '网关计费模型应展示费用');
  assert.match(gwTip, /定价\/1M\s+网关计费/, '有网关费用但本地无单价的模型应提示网关计费');

  const unconfiguredCell = cells.find(cell => cell.dataset.model === 'unconfigured-model');
  unconfiguredCell.handlers.pointerenter();
  const unconfiguredTip = collectText(hover.elements.get('model-usage-tooltip'));
  assert.match(unconfiguredTip, /定价\/1M\s+未配置/, '无定价配置的模型应显示未配置');

  // Token 模式下应展示模型小图标与前置化学元素徽章，且模型名按 FC 规范简化；TPS 和单任务耗时页签应以水平柱状图展示全部满阈值模型。
  const neonIcons = findAll(neonCell, el => el.className === 'model-usage-icon');
  assert.equal(neonIcons.length, 1, 'Token 面积块应展示模型小图标');
  assert.equal(neonIcons[0].src, 'icons/gemini-color.svg');
  const neonTitleChildren = neonCell.firstElementChild.firstElementChild.children;
  assert.equal(neonTitleChildren[0].className, 'model-usage-icon');
  assert.equal(neonTitleChildren[1].className, 'hud-model-element is-xs', 'Google 元素小图标应紧跟品牌图标位于简化模型名最前面');
  assert.equal(neonTitleChildren[1].dataset.element, 'Ne');
  assert.equal(neonTitleChildren[2].textContent, 'neon', 'gemini-4-neon 应简化展示为 neon');

  const barsApp = panel();
  // 即使容器高度仅 100px，也应独立展示全部 4 个满 5 任务的模型并支持滚动，不再合并为「其他」。
  // 只有 taskCount >= 5 的模型才进入 TPS / 耗时统计；样本采用箱线图 Q1–Q3 均值剔除两端异常点。
  barsApp.elements.get('model-usage-plot').clientHeight = 100;
  barsApp.update(1, null, {}, [
    // neon: TPS 样本含极低(10)和极高(900)异常点，Q1-Q3 保留 [180, 200, 220] => 200.0 TPS；耗时含极值(1s, 600s)，Q1-Q3 保留 [50s, 60s, 70s] => 60.0s
    { model: 'gemini-4-neon', effort: 'high', requests: 10, tokens: 200_000, outputTokens: 20_000, generationMs: 100_000, speedSamples: 5,
      speedTpsX10: [100, 1800, 2000, 2200, 9000], ttftTotalMs: 2000, ttftSamples: 5, ttftMsSamples: [100, 350, 400, 450, 9000],
      taskCount: 5, taskDurationMs: 781_000, taskDurationSamples: 5, taskModelMs: 200_000, taskModelRawMs: 300_000,
      taskDurations: [1_000, 50_000, 60_000, 70_000, 600_000], taskModelDurations: [500, 20_000, 25_000, 30_000, 124_500],
      taskModelRawDurations: [500, 30_000, 37_500, 45_000, 187_000] },
    // claude: Q1-Q3 TPS = 150.0；Q1-Q3 TTFT = 1.5s；Q1-Q3 耗时 = 40.0s
    { model: 'claude-fable-5-2', effort: 'high', requests: 5, tokens: 100_000, outputTokens: 15_000, generationMs: 100_000, speedSamples: 5,
      speedTpsX10: [200, 1400, 1500, 1600, 5000], ttftTotalMs: 7500, ttftSamples: 5, ttftMsSamples: [300, 1400, 1500, 1600, 8000],
      taskCount: 5, taskDurationMs: 200_000, taskDurationSamples: 5, taskModelMs: 100_000,
      taskDurations: [5_000, 35_000, 40_000, 45_000, 300_000], taskModelDurations: [2_000, 15_000, 20_000, 25_000, 90_000] },
    // gpt: Q1-Q3 TPS = 60.0；Q1-Q3 耗时 = 30.0s
    { model: 'gpt-6.2-sol', effort: 'high', requests: 5, tokens: 50_000, outputTokens: 6_000, generationMs: 100_000, speedSamples: 5,
      speedTpsX10: [100, 550, 600, 650, 4000], taskCount: 5, taskDurationMs: 150_000, taskDurationSamples: 5, taskModelMs: 75_000,
      taskDurations: [2_000, 25_000, 30_000, 35_000, 200_000], taskModelDurations: [1_000, 12_000, 15_000, 18_000, 80_000] },
    // custom-small: Q1-Q3 TPS = 40.0；Q1-Q3 耗时 = 10.0s（模型 5.0s / 原始模型 7.5s => 并发 1.5x）
    { model: 'custom-small', effort: 'medium', requests: 10, tokens: 20_000, outputTokens: 4_000, generationMs: 100_000, speedSamples: 5,
      speedTpsX10: [50, 350, 400, 450, 3000], taskCount: 5, taskDurationMs: 50_000, taskDurationSamples: 5, taskModelMs: 25_000, taskModelRawMs: 37_500,
      taskDurations: [1_000, 8_000, 10_000, 12_000, 180_000], taskModelDurations: [500, 4_000, 5_000, 6_000, 70_000],
      taskModelRawDurations: [500, 6_000, 7_500, 9_000, 105_000] },
    // below-threshold: 仅 4 个任务（即使极快 500 TPS / 2s），不得进入 TPS 或耗时排行
    { model: 'below-threshold', effort: 'high', requests: 4, tokens: 40_000, outputTokens: 20_000, generationMs: 40_000, speedSamples: 4,
      speedTpsX10: [5000, 5000, 5000, 5000], taskCount: 4, taskDurationMs: 8_000, taskDurationSamples: 4, taskModelMs: 4_000,
      taskDurations: [2_000, 2_000, 2_000, 2_000], taskModelDurations: [1_000, 1_000, 1_000, 1_000] },
  ]);
  await flush();
  barsApp.clickSpeed();
  await flush();
  const speedPlot = barsApp.elements.get('model-usage-plot');
  assert.equal(speedPlot.dataset.chart, 'bars', 'TPS 模式应使用水平柱状图');
  assert.equal(speedPlot.children.length, 4, 'TPS 模式应独立展示全部满 5 个任务的模型，不合并「其他」');
  assert.deepEqual(speedPlot.children.map(r => r.dataset.model), ['gemini-4-neon', 'claude-fable-5-2', 'gpt-6.2-sol', 'custom-small']);
  const speedFirstIcons = findAll(speedPlot.children[0], el => el.className === 'model-usage-icon');
  assert.equal(speedFirstIcons[0].src, 'icons/gemini-color.svg', 'TPS 柱条最前面应展示模型小图标');
  const speedHeadChildren = speedPlot.children[0].firstElementChild.children;
  assert.equal(speedHeadChildren[1].className, 'hud-model-element is-xs', 'TPS 柱条 Google 元素小图标应排在模型名前面');
  assert.equal(speedHeadChildren[1].dataset.element, 'Ne');
  assert.equal(speedHeadChildren[2].textContent, 'neon', 'TPS 柱条 gemini-4-neon 应简化展示为 neon');
  assert.equal(speedPlot.children[1].firstElementChild.children[1].textContent, 'fable-5-2', 'claude-fable-5-2 应简化展示为 fable-5-2');
  assert.equal(speedPlot.children[2].firstElementChild.children[1].textContent, '6.2-sol', 'gpt-6.2-sol 应简化展示为 6.2-sol');
  assert.match(collectText(speedPlot.children[0]), /200\.0.*400ms/, 'neon 的 Q1-Q3 均值应同时展示 200.0 TPS 与 400ms TTFT');
  const speedDualTracks = findAll(speedPlot.children[0], el => el.className === 'model-usage-bar-track');
  assert.equal(speedDualTracks.length, 2, 'TPS 页签每行应渲染双条轨道（TPS + TTFT）');
  assert.deepEqual(speedDualTracks.map(el => el.dataset.metric), ['tps', 'ttft']);
  assert.match(collectText(speedPlot.children[2]), /60\.0/, '第 3 个模型 gpt-6.2-sol 应单独展示 60.0 TPS');
  assert.match(collectText(speedPlot.children[3]), /40\.0/, '第 4 个模型 custom-small 应单独展示 40.0 TPS');

  const barsTooltip = barsApp.elements.get('model-usage-tooltip');
  speedPlot.children[0].handlers.pointerenter();
  assert.equal(findAll(barsTooltip, el => el.className === 'mt-boxplot').length, 1, '非耗时页签有单任务样本时也应同步展示箱线图');
  // 锚点滚出可视区时应自动关闭悬浮卡；切换页签时应复位滚动条。
  speedPlot.scrollTop = 48;
  speedPlot.getBoundingClientRect = () => ({ top: 100, bottom: 200, left: 0, right: 220, width: 220, height: 100 });
  speedPlot.children[0].getBoundingClientRect = () => ({ top: 40, bottom: 69, left: 0, right: 220, width: 220, height: 29 });
  speedPlot.handlers.scroll();
  assert.equal(barsTooltip.hidden, true, '悬停行滚出可视区后应关闭悬浮卡');
  barsApp.clickTaskTime();
  await flush();
  assert.equal(speedPlot.scrollTop, 0, '切换到耗时页签时应复位滚动位置');
  assert.equal(speedPlot.dataset.chart, 'bars', '单任务耗时模式应使用水平柱状图');
  assert.equal(speedPlot.children.length, 4, '单任务耗时应独立展示全部满 5 个任务的模型，不合并「其他」');
  // 耗时越短越优（升序）：custom-small 10.0s、gpt-6.2-sol 30.0s、claude-fable-5-2 40.0s、gemini-4-neon 60.0s
  assert.deepEqual(speedPlot.children.map(r => r.dataset.model), ['custom-small', 'gpt-6.2-sol', 'claude-fable-5-2', 'gemini-4-neon']);
  assert.match(collectText(speedPlot.children[0]), /10\.0s/, 'custom-small 应剔除 1s/180s 异常点得到 Q1-Q3 均值 10.0s');
  const taskSegs = findAll(speedPlot.children[0], el => el.className === 'model-usage-bar-seg');
  assert.deepEqual(taskSegs.map(el => el.dataset.seg), ['model', 'wait'], '耗时柱条应拆分为模型净耗时与工具/等待双色段');
  assert.equal(taskSegs[0].style.width, '50.0%');
  assert.equal(taskSegs[1].style.width, '50.0%');
  assert.match(collectText(speedPlot.children[2]), /40\.0s/, 'claude-fable-5-2 应单独展示 40.0s');
  assert.match(collectText(speedPlot.children[3]), /1m00s/, 'gemini-4-neon 应单独展示 1m00s');
  speedPlot.children[0].handlers.pointerenter();
  const taskTip = collectText(barsApp.elements.get('model-usage-tooltip'));
  assert.match(taskTip, /单任务均值\s+5 个任务 · 均 2\.0 轮/, '悬浮卡应展示单任务均值区块、任务数与均轮次');
  assert.match(taskTip, /耗时\s+10\.0s/, '悬浮卡应展示单任务 Q1-Q3 耗时');
  assert.match(taskTip, /模型 5\.0s \(50%\)/, '悬浮卡应展示双色拆解模型净耗时');
  assert.match(taskTip, /并发 1\.5x/, '悬浮卡应展示模型并发倍率');
  assert.match(taskTip, /工具\/等待 5\.0s \(50%\)/, '悬浮卡应展示工具/等待耗时');
  assert.match(taskTip, /Token\s+4\.0k/, '悬浮卡应展示单任务均 Token');
  assert.match(taskTip, /工具\/等待 5\.0s \(50%\) 最短 1\.0s 最长 3m00s P25 8\.0s 盒内均耗时 10\.0s P75 12\.0s 定价\/1M/);
  const [meanTick] = findAll(barsTooltip, el => el.className === 'mt-box-mean');
  assert.equal(meanTick.style.left, '5.03%', '均值标记应按完整样本范围定位');
  speedPlot.children[3].handlers.pointerenter();
  assert.match(collectText(barsTooltip), /最短 1\.0s 最长 10m00s .*盒内均耗时 1m00s/, '底部模型应展示各自独立的样本分布');
  // 同一模式下列表重排刷新时保留当前滚动位置。
  speedPlot.scrollTop = 36;
  barsApp.update(2, null, {}, [
    { model: 'summary-only', tokens: 1000, taskCount: 5, taskDurationSamples: 5, taskDurationMs: 50_000 },
  ]);
  assert.equal(speedPlot.scrollTop, 36, '同一柱状图模式下刷新重绘应保留滚动位置');
  speedPlot.children[0].handlers.pointerenter();
  assert.equal(findAll(barsTooltip, el => el.className === 'mt-boxplot').length, 0, '只有汇总值时不显示分布');

  // 同一悬停期间模拟刷新和明细暂缺，卡片不能来回收缩，数值仍须更新。
  const live = panel();
  const livePlot = live.elements.get('model-usage-plot');
  const liveTip = live.elements.get('model-usage-tooltip');
  const refresh = (revision, details, session = null) => live.update(revision, session, {}, [
    { model: 'live', requests: revision, tokens: 1000, taskCount: 5, taskDurationSamples: 5,
      taskDurationMs: 60_000, taskDurations: details ? [1000, 8000, 10000, 12000, 180000] : [] },
    { model: 'other', tokens: 500, taskCount: 5, taskDurationSamples: 5, taskDurationMs: 100_000 },
  ]);
  refresh(1, true);
  live.clickTaskTime();
  const anchor = livePlot.firstElementChild;
  anchor.handlers.focus();
  liveTip.offsetHeight = 540;
  liveTip.scrollTop = 30;
  refresh(2, false);
  assert.equal(livePlot.firstElementChild, anchor, '保留焦点按钮');
  assert.equal(liveTip.style.minHeight, '540px');
  assert.equal(liveTip.scrollTop, 30);
  assert.match(collectText(liveTip), /均耗时 12\.0s/);
  refresh(3, true);
  assert.match(collectText(liveTip), /盒内均耗时 10\.0s/);
  assert.equal(liveTip.style.minHeight, '540px');
  livePlot.children[1].handlers.pointerenter();
  assert.equal(liveTip.style.minHeight, '', '换模型重新测量');
  assert.equal(liveTip.scrollTop, 0);
  refresh(4, true);
  // 切会话会同步触发费用状态更新及二次渲染，模拟新内容的自然高度。
  Object.defineProperty(liveTip, 'offsetHeight', { get: () => Math.max(300, parseFloat(liveTip.style.minHeight) || 0) });
  liveTip.scrollTop = 25;
  refresh(5, true, 'other-session');
  assert.equal(liveTip.offsetHeight, 300, '切换会话不继承旧高度');
  assert.equal(liveTip.scrollTop, 0);

  // 所有模型任务数均不足 5 个时，TPS 与耗时页签应明确提示门槛。
  const emptyThreshold = panel();
  emptyThreshold.update(1, null, {}, [
    { model: 'gemini-4-neon', effort: 'high', requests: 3, tokens: 10_000, outputTokens: 3000, generationMs: 30_000, speedSamples: 3,
      speedTpsX10: [900, 1000, 1100], taskCount: 3, taskDurationMs: 30_000, taskDurationSamples: 3, taskDurations: [8_000, 10_000, 12_000] },
  ]);
  await flush();
  emptyThreshold.clickSpeed();
  await flush();
  assert.equal(emptyThreshold.elements.get('model-usage-plot').dataset.chart, 'empty');
  assert.match(collectText(emptyThreshold.elements.get('model-usage-plot')), /满 5 个任务后进入 TPS 统计/);
  emptyThreshold.clickTaskTime();
  await flush();
  assert.equal(emptyThreshold.elements.get('model-usage-plot').dataset.chart, 'empty');
  assert.match(collectText(emptyThreshold.elements.get('model-usage-plot')), /满 5 个任务后进入耗时统计/);

  // 无人干预 1 分钟轮播 + 右键 Pin 持久化 + 切页签/再次右键取消。
  const sharedStorage = new Map();
  const carousel = panel({ storage: sharedStorage });
  carousel.update(1, null, {}, [{ model: 'gemini-4-neon', effort: 'high', requests: 1, tokens: 1000, outputTokens: 100, generationMs: 1000, speedSamples: 1, taskCount: 1, taskDurationMs: 5000, taskDurationSamples: 1 }]);
  await flush();
  assert.equal(carousel.modeButtons.tokens.attrs['aria-pressed'], 'true');
  carousel.advanceTimers(60_000);
  assert.equal(carousel.modeButtons.cost.attrs['aria-pressed'], 'true', '无人干预 1 分钟应自动切到下一个页签（费用）');
  carousel.advanceTimers(60_000);
  assert.equal(carousel.modeButtons.speed.attrs['aria-pressed'], 'true', '再过 1 分钟切到 TPS');
  // 右键 Pin 住 taskTime：立即切到 taskTime、加重标注、写入持久化、停止轮播。
  carousel.rightClickMode('taskTime');
  assert.equal(carousel.modeButtons.taskTime.attrs['aria-pressed'], 'true');
  assert.equal(carousel.modeButtons.taskTime.dataset.pinned, 'true');
  assert.equal(sharedStorage.get('magpie-hud.model-usage.pinnedMode'), 'taskTime');
  carousel.advanceTimers(180_000);
  assert.equal(carousel.modeButtons.taskTime.attrs['aria-pressed'], 'true', 'Pin 住后 3 分钟仍保持在固定页签');
  // 重新打开实例可恢复持久化 Pin。
  const restored = panel({ storage: sharedStorage });
  assert.equal(restored.modeButtons.taskTime.attrs['aria-pressed'], 'true', '重启后恢复长期固定的页签');
  assert.equal(restored.modeButtons.taskTime.dataset.pinned, 'true');
  // 切换别的页签取消 Pin，并恢复 1 分钟轮播。
  restored.clickTokens();
  assert.equal(restored.modeButtons.taskTime.dataset.pinned, 'false', '切换别的页签应取消固定');
  assert.equal(sharedStorage.has('magpie-hud.model-usage.pinnedMode'), false);
  restored.advanceTimers(60_000);
  assert.equal(restored.modeButtons.cost.attrs['aria-pressed'], 'true', '取消固定后恢复 1 分钟轮播');
  // 再次右键同一页签也可取消固定。
  restored.rightClickMode('speed');
  assert.equal(restored.modeButtons.speed.dataset.pinned, 'true');
  restored.rightClickMode('speed');
  assert.equal(restored.modeButtons.speed.dataset.pinned, 'false', '再次右键应取消固定');
  restored.advanceTimers(60_000);
  assert.equal(restored.modeButtons.taskTime.attrs['aria-pressed'], 'true', '再次右键取消固定后恢复轮播');

  console.log('Model cost loading: concurrency, revisions, cooldown, scope switches, retry, tooltip metrics and date isolation passed.');
})().catch(error => { console.error(error); process.exitCode = 1; });
