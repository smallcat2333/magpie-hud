'use strict';

// 今日账本的模型分布；费用仅在选中该口径时按需查询。
(() => {
  const section = document.getElementById('model-usage');
  const sidebar = document.querySelector('.sidebar');
  const quota = document.querySelector('.quota');
  const plot = document.getElementById('model-usage-plot');
  const summary = document.getElementById('model-usage-summary');
  const table = document.getElementById('model-usage-table-body');
  const tooltip = document.getElementById('model-usage-tooltip');
  const ns = 'http://www.w3.org/2000/svg';
  // 系列决定主色相，具体型号再用名称哈希生成附近的色相和明度。
  const familyHues = new Map([
    ['gpt', 255], ['claude', 48], ['deepseek', 354], ['gemini', 170],
    ['qwen', 300], ['grok', 110], ['llama', 205], ['mistral', 75], ['glm', 145], ['kimi', 325],
  ]);
  const effortColors = { low: '#9ccfff', medium: '#8dd7b0', high: '#e6cf89', xhigh: '#f2b17c', max: '#ef97ab', ultra: '#e4acdf', none: '#969aa5' };
  const effortOrder = ['none', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'];
  const format = new Intl.NumberFormat('zh-CN');
  const compact = value => value >= 1e6 ? `${(value / 1e6).toFixed(1)}M` : value >= 1e3 ? `${(value / 1e3).toFixed(1)}k` : format.format(value);
  const MODES = ['tokens', 'cost', 'speed', 'taskTime'];
  const MODE_LABELS = { tokens: 'Token', cost: '费用', speed: 'TPS', taskTime: '单任务平均耗时' };
  const MIN_STAT_TASKS = 5;
  const CAROUSEL_MS = 60_000;
  const PIN_STORAGE_KEY = 'magpie-hud.model-usage.pinnedMode';
  const readPinned = () => {
    try {
      const saved = window.localStorage?.getItem(PIN_STORAGE_KEY);
      return MODES.includes(saved) ? saved : null;
    } catch { return null; }
  };
  const writePinned = value => {
    try {
      if (value) window.localStorage?.setItem(PIN_STORAGE_KEY, value);
      else window.localStorage?.removeItem(PIN_STORAGE_KEY);
    } catch {}
  };
  let rows = [], scope = '', pinnedMode = readPinned(), mode = pinnedMode || 'tokens';
  let selected = null, hideTimer = 0, carouselTimer = 0, interacting = false, layoutFrame = 0, lastRender = '', currentRanges = null;
  let context = { date: '', session: null, sourceKey: null, revision: 0, historical: false, modelPrices: {} };
  let costState = { key: '', status: 'idle', hasData: false, rows: [], warnings: [] };
  const node = (tag, className, text) => {
    const element = document.createElement(tag);
    if (className) element.className = className;
    if (text !== undefined) element.textContent = text;
    return element;
  };
  // 箱线图分位数（线性插值）与 Q1–Q3 盒内均值：去掉两端异常点，仅对落在 [Q1, Q3] 的样本求均值。
  const quantile = (sorted, p) => {
    if (!sorted.length) return null;
    if (sorted.length === 1) return sorted[0];
    const pos = p * (sorted.length - 1);
    const lo = Math.floor(pos);
    const hi = Math.ceil(pos);
    return lo === hi ? sorted[lo] : sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo);
  };
  const iqrStats = (values, paired = null) => {
    const pairs = [];
    for (let i = 0; i < values.length; i++) {
      const v = Number(values[i]);
      if (!Number.isFinite(v) || v <= 0) continue;
      const rawPaired = paired && i < paired.length ? paired[i] : null;
      const p = rawPaired !== null && rawPaired !== undefined && Number.isFinite(Number(rawPaired))
        ? Math.max(0, Number(rawPaired))
        : null;
      pairs.push([v, p]);
    }
    if (!pairs.length) return null;
    pairs.sort((a, b) => a[0] - b[0]);
    const sorted = pairs.map(entry => entry[0]);
    const q1 = quantile(sorted, 0.25);
    const q3 = quantile(sorted, 0.75);
    let kept = pairs.filter(([v]) => v >= q1 && v <= q3);
    if (!kept.length) kept = pairs;
    const mean = kept.reduce((sum, [v]) => sum + v, 0) / kept.length;
    let pairedMean = null;
    if (paired) {
      const validPaired = kept.filter(([, p]) => p !== null);
      if (validPaired.length) {
        pairedMean = validPaired.reduce((sum, [, p]) => sum + p, 0) / validPaired.length;
      }
    }
    return { mean, pairedMean, q1, q3, kept: kept.length, total: pairs.length };
  };
  const speedStats = item => {
    if (item._speedStats !== undefined) return item._speedStats;
    let result = null;
    if (item.speedTpsX10?.length) {
      const stats = iqrStats(item.speedTpsX10);
      if (stats) {
        result = { ...stats, mean: stats.mean / 10, q1: stats.q1 / 10, q3: stats.q3 / 10 };
      }
    } else if (item.generationMs > 0) {
      result = {
        mean: item.outputTokens * 1000 / item.generationMs,
        q1: null, q3: null, kept: item.speedSamples, total: item.speedSamples,
      };
    }
    item._speedStats = result;
    return result;
  };
  const taskDurationStats = item => {
    if (item._taskDurationStats !== undefined) return item._taskDurationStats;
    let result = null;
    if (item.taskDurations?.length) {
      result = iqrStats(item.taskDurations, item.taskModelDurations);
    } else if (item.taskDurationSamples > 0) {
      result = {
        mean: item.taskDurationMs / item.taskDurationSamples,
        pairedMean: item.taskModelMs / item.taskDurationSamples,
        q1: null, q3: null, kept: item.taskDurationSamples, total: item.taskDurationSamples,
      };
    }
    item._taskDurationStats = result;
    return result;
  };
  const meetsStatThreshold = item => item.taskCount >= MIN_STAT_TASKS;
  // TPS 与单任务耗时均优先使用箱线图 Q1–Q3 盒内均值（去极值），缺少明细样本时回退加权/算术均值。
  const speed = item => speedStats(item)?.mean ?? null;
  const avgTaskDuration = item => taskDurationStats(item)?.mean ?? null;
  const avgTaskModelDuration = item => taskDurationStats(item)?.pairedMean ?? null;
  const avgTaskTokens = item => item.taskCount > 0 ? item.tokens / item.taskCount : null;
  const avgTaskCost = item => item.taskCount > 0 && item.priced > 0 ? item.cost / item.taskCount : null;
  const isBarMode = () => mode === 'speed' || mode === 'taskTime';
  const measure = item => {
    const value = mode === 'cost' ? item.cost
      : mode === 'speed' ? speed(item)
      : mode === 'taskTime' ? avgTaskDuration(item)
      : item.tokens;
    return Number.isFinite(value) ? Math.max(0, value) : 0;
  };
  const number = value => Number.isFinite(value) ? format.format(value) : '—';
  const dollars = value => Number.isFinite(value) ? `$${value.toFixed(value > 0 && value < .01 ? 4 : 2)}` : '—';
  const rateDollars = value => Number.isFinite(value) ? `$${Number(value.toFixed(4))}` : '—';
  const formatDuration = ms => {
    if (!Number.isFinite(ms) || ms < 0) return '—';
    if (ms < 1000) return `${Math.round(ms)}ms`;
    if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
    const totalSec = Math.round(ms / 1000);
    if (totalSec < 3600) {
      const min = Math.floor(totalSec / 60);
      const sec = totalSec % 60;
      return `${min}m${String(sec).padStart(2, '0')}s`;
    }
    const totalMin = Math.round(totalSec / 60);
    return `${Math.floor(totalMin / 60)}h${String(totalMin % 60).padStart(2, '0')}m`;
  };
  const speedText = item => speed(item) === null ? 'TPS 未记录' : `${speed(item).toFixed(1)} TPS`;
  const taskTimeText = item => avgTaskDuration(item) === null ? '耗时未记录' : `均 ${formatDuration(avgTaskDuration(item))}`;
  const cacheRate = item => item.cacheDenominatorTokens > 0 ? item.cacheReadTokens / item.cacheDenominatorTokens : null;
  const cacheText = item => cacheRate(item) === null ? '—' : `${(cacheRate(item) * 100).toFixed(1)}%`;
  const metricText = item => mode === 'cost' ? dollars(item.priced ? item.cost : null)
    : mode === 'speed' ? speedText(item)
    : mode === 'taskTime' ? taskTimeText(item)
    : `${compact(item.tokens)} Token`;
  const percent = (part, total) => total > 0 ? `${(part * 100 / total).toFixed(1)}%` : '—';
  const createModelIcon = name => {
    if (!name || name === '其他' || typeof window.hudModelIcon !== 'function') return null;
    const family = window.hudModelIcon(name);
    if (!family) return null;
    const img = node('img', 'model-usage-icon');
    img.src = `icons/${family}.svg`;
    img.alt = '';
    img.setAttribute('aria-hidden', 'true');
    return img;
  };
  const effortLabel = effort => {
    const value = (effort || '').trim();
    if (!value || value === '强度未提供') return '未记录';
    const canonical = value.toLowerCase();
    return effortOrder.includes(canonical) ? canonical === 'none' ? 'None' : canonical[0].toUpperCase() + canonical.slice(1) : value;
  };
  const makeEmpty = name => ({ name, requests: 0, tokens: 0, outputTokens: 0, generationMs: 0, speedSamples: 0,
    unknownTokenRequests: 0, cacheReadTokens: 0, cacheDenominatorTokens: 0,
    taskCount: 0, taskDurationMs: 0, taskDurationSamples: 0, taskModelMs: 0,
    speedTpsX10: [], taskDurations: [], taskModelDurations: [],
    cost: 0, priced: 0, unpriced: 0, unmatched: 0, outcomes: {}, efforts: new Map(), members: [] });
  const addAmounts = (target, row) => {
    for (const key of ['requests', 'tokens', 'outputTokens', 'generationMs', 'speedSamples', 'unknownTokenRequests', 'cacheReadTokens', 'cacheDenominatorTokens', 'taskCount', 'taskDurationMs', 'taskDurationSamples', 'taskModelMs', 'priced', 'unpriced', 'unmatched']) {
      target[key] += Math.max(0, Number(row[key]) || 0);
    }
    if (Number.isFinite(row.cost) && row.cost >= 0) target.cost += row.cost;
    if (Array.isArray(row.speedTpsX10) && row.speedTpsX10.length) {
      for (const sample of row.speedTpsX10) target.speedTpsX10.push(sample);
    }
    if (Array.isArray(row.taskDurations) && row.taskDurations.length) {
      const hasModel = Array.isArray(row.taskModelDurations) && row.taskModelDurations.length === row.taskDurations.length;
      for (let i = 0; i < row.taskDurations.length; i++) {
        target.taskDurations.push(row.taskDurations[i]);
        target.taskModelDurations.push(hasModel ? row.taskModelDurations[i] : null);
      }
    }
    target._speedStats = undefined;
    target._taskDurationStats = undefined;
  };
  const getEffort = (model, name) => {
    if (!model.efforts.has(name)) model.efforts.set(name, makeEmpty(name));
    return model.efforts.get(name);
  };
  function collect(input) {
    const models = new Map();
    for (const row of input) {
      const name = (row.model || '').trim() || '服务模型未提供';
      if (!models.has(name)) models.set(name, makeEmpty(name));
      const model = models.get(name);
      addAmounts(model, row);
      const outcome = row.outcome || 'unknown';
      model.outcomes[outcome] = (model.outcomes[outcome] || 0) + Math.max(0, Number(row.requests) || 0);
      addAmounts(getEffort(model, effortLabel(row.effort)), row);
    }
    const mergeCosts = mode === 'cost' ? costState.hasData : (costState.hasData && costState.key === scopeKey());
    if (mergeCosts) {
      // 后端已按会话别名和来源精确筛选，再按模型与强度合计。
      for (const row of costState.rows) {
        const name = (row.model || '').trim() || '服务模型未提供';
        // 费用口径保留仅费用存在的模型；Token/TPS 口径只把费用挂到已有模型，供悬浮图卡展示。
        if (!models.has(name)) {
          if (mode !== 'cost') continue;
          models.set(name, makeEmpty(name));
        }
        const model = models.get(name);
        const expense = { cost: row.cost, priced: row.priced, unpriced: row.unpriced, unmatched: row.unmatched };
        addAmounts(model, expense);
        addAmounts(getEffort(model, effortLabel(row.effort)), expense);
      }
    }
    return [...models.values()];
  }
  function sumModels(items) {
    const result = makeEmpty('其他');
    // 已合并的组继续展平，悬停时展示每个真实模型及其强度。
    result.members = items.flatMap(item => item.members.length ? item.members : [item]);
    for (const item of result.members) {
      addAmounts(result, item);
      for (const [key, value] of Object.entries(item.outcomes)) result.outcomes[key] = (result.outcomes[key] || 0) + value;
      for (const [name, effort] of item.efforts) addAmounts(getEffort(result, name), effort);
    }
    return result;
  }
  function hashName(name) {
    let hash = 2166136261;
    for (let i = 0; i < name.length; i++) hash = Math.imul(hash ^ name.charCodeAt(i), 16777619);
    return (hash ^ (hash >>> 16)) >>> 0;
  }
  function colorFor(name) {
    if (name === '其他' || name === '服务模型未提供') return '#626b7a';
    // 去掉供应商路径；未知系列用版本号之前的名称推断，例如 aurora-2 和 aurora-3。
    const normalized = name.trim().toLowerCase();
    const parts = normalized.split('/');
    const model = parts[parts.length - 1] || normalized;
    const prefix = model.split(/[-_.:\d]/, 1)[0];
    const family = model.split(/[-_.:]?v?\d/, 1)[0] || model;
    const baseHue = familyHues.get(prefix) ?? (hashName(family) % 360);
    const hash = hashName(model);
    const hue = (baseHue + (hash % 17) - 8 + 360) % 360;
    const lightness = 51 + ((hash >>> 16) % 15);
    return `oklch(${lightness}% 0.14 ${hue})`;
  }
  // 按面积二分；优先保留每个能单独展示的模型，其余汇入同一个“其他”。
  function rectangles(items, x, y, width, height) {
    if (!items.length || width <= 0 || height <= 0) return [];
    if (items.length === 1) return [{ item: items[0], x, y, width, height }];
    const total = items.reduce((sum, item) => sum + measure(item), 0);
    let split = 1, cumulative = measure(items[0]), best = Math.abs(cumulative - total / 2);
    for (let index = 2; index < items.length; index++) {
      cumulative += measure(items[index - 1]);
      const distance = Math.abs(cumulative - total / 2);
      if (distance < best) { best = distance; split = index; }
    }
    const first = items.slice(0, split), second = items.slice(split);
    const ratio = first.reduce((sum, item) => sum + measure(item), 0) / total;
    // 最后一条过窄时沿另一方向分割，仍保留精确面积。
    let horizontal = width >= height;
    const span = horizontal ? width : height;
    const cross = horizontal ? height : width;
    if (items.length === 2 && Math.min(span * ratio, span * (1 - ratio)) < 20
        && Math.min(cross * ratio, cross * (1 - ratio)) >= 20) horizontal = !horizontal;
    if (horizontal) {
      const side = width * ratio;
      return [...rectangles(first, x, y, side, height), ...rectangles(second, x + side, y, width - side, height)];
    }
    const side = height * ratio;
    return [...rectangles(first, x, y, width, side), ...rectangles(second, x, y + side, width, height - side)];
  }
  function layoutModels(models, width, height) {
    const ordered = models.filter(item => measure(item) > 0)
      .sort((a, b) => measure(b) - measure(a) || a.name.localeCompare(b.name));
    let visible = ordered.slice(0, 5), combined = ordered.slice(5);
    for (;;) {
      const displayed = combined.length ? [...visible, sumModels(combined)] : [...visible];
      const rects = rectangles(displayed, 0, 0, width, height);
      const tiny = rects.filter(rect => rect.width < 20 || rect.height < 20);
      if (!tiny.length) return rects;
      let smallest = tiny.filter(rect => rect.item.name !== '其他')
        .sort((a, b) => measure(a.item) - measure(b.item))[0];
      if (!smallest && visible.length > 1) {
        const candidate = visible[visible.length - 1];
        smallest = rects.find(rect => rect.item === candidate);
      }
      // 最后一个小组可能不足 20px，保留真实面积并提供键盘访问。
      if (!smallest || visible.length <= 1) return rects;
      visible = visible.filter(item => item !== smallest.item);
      combined.push(smallest.item);
    }
  }
  const BAR_ROW_HEIGHT = 27;
  const BAR_ROW_GAP = 5;
  const compareModels = (a, b) => (mode === 'taskTime' ? measure(a) - measure(b) : measure(b) - measure(a)) || a.name.localeCompare(b.name);
  // 水平柱状图按容器高度自动决定 Top N，仅统计满 5 个任务的模型，超出项合并为「其他」并取 Q1–Q3 均值；耗时按越短越优升序排列。
  function layoutBars(models, height) {
    const ordered = models.filter(item => meetsStatThreshold(item) && measure(item) > 0)
      .sort(compareModels);
    if (!ordered.length) return [];
    const effectiveHeight = height > 0 ? height : 153;
    const maxRows = Math.max(2, Math.floor((effectiveHeight + BAR_ROW_GAP) / (BAR_ROW_HEIGHT + BAR_ROW_GAP)));
    const displayed = ordered.length > maxRows
      ? [...ordered.slice(0, maxRows - 1), sumModels(ordered.slice(maxRows - 1))]
      : ordered;
    const maxVal = displayed.reduce((best, item) => Math.max(best, measure(item)), 0);
    return displayed.map(item => ({
      item,
      value: measure(item),
      percent: maxVal > 0 ? Math.max(4, Math.min(100, (measure(item) / maxVal) * 100)) : 0,
    }));
  }
  function updateSpace() {
    layoutFrame = 0;
    const wide = document.getElementById('hud').dataset.layout === 'wide';
    const style = getComputedStyle(sidebar);
    const gap = parseFloat(style.rowGap) || 0;
    const paddingBottom = parseFloat(style.paddingBottom) || 0;
    const sidebarBottom = sidebar.getBoundingClientRect().bottom;
    const quotaRect = quota.getBoundingClientRect();
    const combined = sidebarBottom - quotaRect.top - paddingBottom;
    const reserved = sidebar.dataset.modelUsageReserved === 'true';
    const forceShow = innerHeight > 900 || (wide && combined >= (reserved ? 245 : 260));
    sidebar.dataset.modelUsageReserved = String(forceShow);
    if (!forceShow && !wide) {
      section.hidden = true;
      closeTooltip();
      return;
    }
    const available = sidebarBottom - quotaRect.bottom - gap - paddingBottom;
    // 预留模式必须显示（额度区内部滚动）；较矮窗口仍按剩余空间判断。
    const show = forceShow || (section.hidden ? available >= 180 : available >= 170);
    if (section.hidden === show) {
      section.hidden = !show;
      if (!show) closeTooltip();
      else { render(true); loadCosts(); }
    }
  }
  function scheduleSpace() {
    updateSpace();
    if (!layoutFrame) layoutFrame = requestAnimationFrame(updateSpace);
  }
  function closeTooltip() {
    clearTimeout(hideTimer);
    selected = null;
    tooltip.hidden = true;
    plot.querySelectorAll('[aria-describedby]').forEach(cell => cell.removeAttribute('aria-describedby'));
    scheduleCarousel();
  }
  function scheduleClose() {
    clearTimeout(hideTimer);
    hideTimer = setTimeout(() => {
      if (!tooltip.matches(':hover') && !plot.querySelector('.model-usage-cell:hover, .model-usage-cell:focus, .model-usage-bar-row:hover, .model-usage-bar-row:focus')) closeTooltip();
    }, 220);
  }
  function positionTooltip(cell) {
    if (!cell?.isConnected || tooltip.hidden) return;
    const anchor = cell.getBoundingClientRect(), width = tooltip.offsetWidth, height = tooltip.offsetHeight;
    let left = anchor.right + 12;
    if (left + width > innerWidth - 8) left = anchor.left - width - 12;
    left = Math.max(8, Math.min(innerWidth - width - 8, left));
    const top = Math.max(8, Math.min(innerHeight - height - 8, anchor.top - 4));
    tooltip.style.left = `${left}px`;
    tooltip.style.top = `${top}px`;
  }
  const scopeKey = () => JSON.stringify([context.date, context.session || null, context.sourceKey || null, Boolean(context.historical)]);
  const costIsStale = () => costState.hasData && (costState.status !== 'ready' || costState.key !== scopeKey());
  const costAvailable = () => mode === 'cost' ? costState.hasData : (costState.hasData && costState.key === scopeKey());
  const costSummaryText = model => {
    if (costAvailable()) return model.priced ? dollars(model.cost) : '未定价';
    if (costState.status === 'loading') return '读取中…';
    return '—';
  };
  const maxOf = values => {
    let max = -Infinity, count = 0;
    for (const v of values) {
      if (!Number.isFinite(v) || v < 0) continue;
      if (v > max) max = v;
      count++;
    }
    return count > 0 ? { min: 0, max, count } : null;
  };
  function computeRanges(models) {
    const hasCosts = costAvailable();
    const qualified = models.filter(meetsStatThreshold);
    const durationPool = qualified.length ? qualified : models;
    return {
      tokens: maxOf(models.filter(m => m.tokens > 0).map(m => m.tokens)),
      cost: hasCosts ? maxOf(models.filter(m => m.priced > 0).map(m => m.cost)) : null,
      speed: { min: 0, max: 300, fixed: true },
      cache: { min: 0, max: 1, fixed: true },
      taskDuration: maxOf(durationPool.map(avgTaskDuration).filter(v => v !== null && v > 0)),
      taskTokens: maxOf(models.map(avgTaskTokens).filter(v => v !== null && v > 0)),
      taskCost: hasCosts ? maxOf(models.map(avgTaskCost).filter(v => v !== null && v > 0)) : null,
      priceInput: { min: 0, max: 10, fixed: true },
      priceOutput: { min: 0, max: 50, fixed: true },
      priceCache: { min: 0, max: 1, fixed: true },
    };
  }
  const barPercent = (value, range) => {
    if (!Number.isFinite(value) || !range) return null;
    if (range.max <= range.min) return value > range.min ? 100 : 0;
    return Math.max(0, Math.min(100, ((value - range.min) / (range.max - range.min)) * 100));
  };
  function attachInsetBar(host, value, range, formatBound, tone, dayPrefix) {
    const pct = barPercent(value, range);
    if (pct === null || !range) return;
    const fill = node('span', 'model-usage-bar-fill');
    fill.setAttribute('aria-hidden', 'true');
    fill.style.width = `${pct.toFixed(1)}%`;
    fill.dataset.tone = tone;
    if (pct <= 0) fill.classList.add('is-zero');
    host.append(fill);
    const rangeHint = range.fixed
      ? `刻度：${formatBound(range.min)} – ${formatBound(range.max)}`
      : `${dayPrefix}最高：${formatBound(range.max)}（0 – ${formatBound(range.max)}）`;
    host.title = host.title ? `${host.title}\n${rangeHint}` : rangeHint;
  }
  function renderTooltip(model, total, ranges = currentRanges) {
    const value = measure(model);
    const dayPrefix = context.historical ? context.date : '今日';
    const title = node('h3', '', model.name);
    const descText = mode === 'taskTime'
      ? `${dayPrefix} 单任务 Q1–Q3 均耗时 ${formatDuration(avgTaskDuration(model))} · 共 ${number(model.taskCount)} 个任务`
      : mode === 'speed'
      ? `${dayPrefix} ${metricText(model)}${model.speedSamples ? ` · Q1–Q3（${number(model.speedSamples)} 次样本）` : ''}`
      : `${dayPrefix} ${metricText(model)} · 占当前范围 ${percent(value, total)}`;
    const desc = node('p', 'model-usage-tooltip-meta', descText);
    const summaryBox = node('div', 'model-usage-tooltip-summary');
    const metrics = node('div', 'model-usage-tooltip-metrics');
    const addMetric = (label, text, hint, barValue, range, formatBound, tone) => {
      const cell = node('div', 'model-usage-metric');
      cell.dataset.tone = tone;
      if (hint) cell.title = hint;
      attachInsetBar(cell, barValue, range, formatBound, tone, dayPrefix);
      const head = node('div', 'model-usage-metric-head');
      const valueClass = barValue === null ? 'model-usage-metric-value is-muted' : 'model-usage-metric-value';
      head.append(node('span', 'model-usage-metric-label', label), node('strong', valueClass, text));
      cell.append(head);
      metrics.append(cell);
    };
    const modelSpeedStats = speedStats(model);
    const modelSpeed = modelSpeedStats?.mean ?? null;
    const modelCache = cacheRate(model);
    const modelCost = costAvailable() && model.priced > 0 ? model.cost : null;
    const costHint = costAvailable() && (model.unpriced || model.unmatched)
      ? `已定价 ${number(model.priced)} · 未定价 ${number(model.unpriced)} · 未匹配 ${number(model.unmatched)}`
      : '';
    const speedHint = modelSpeed === null
      ? ''
      : modelSpeedStats?.q1 !== null
        ? `${modelSpeed.toFixed(1)} token/s · Q1–Q3：${modelSpeedStats.q1.toFixed(1)} – ${modelSpeedStats.q3.toFixed(1)}（保留 ${modelSpeedStats.kept}/${modelSpeedStats.total}）`
        : `${modelSpeed.toFixed(1)} token/s`;
    const cacheHint = model.cacheDenominatorTokens > 0
      ? `缓存读取 ${compact(model.cacheReadTokens)} / ${compact(model.cacheDenominatorTokens)}`
      : '';
    addMetric('Token', compact(model.tokens), `${number(model.tokens)} Token`, model.tokens > 0 ? model.tokens : null, ranges?.tokens, compact, 'tokens');
    addMetric('费用', costSummaryText(model), costHint, modelCost, ranges?.cost, dollars, 'cost');
    addMetric('TPS', modelSpeed === null ? '—' : modelSpeed.toFixed(1), speedHint, modelSpeed, ranges?.speed, v => v.toFixed(1), 'speed');
    addMetric('缓存', cacheText(model), cacheHint, modelCache, ranges?.cache, v => `${(v * 100).toFixed(1)}%`, 'cache');
    summaryBox.append(metrics);
    if (model.taskCount > 0) {
      const taskBox = node('div', 'model-usage-tooltip-pricing');
      const taskHead = node('div', 'model-usage-pricing-head');
      const taskCountLabel = model.taskCount < MIN_STAT_TASKS
        ? `${number(model.taskCount)} 个任务 · 满 ${MIN_STAT_TASKS} 个入排行`
        : `${number(model.taskCount)} 个任务`;
      taskHead.append(
        node('span', 'model-usage-pricing-label', '单任务均值'),
        node('span', 'model-usage-pricing-value is-muted', taskCountLabel),
      );
      taskBox.append(taskHead);
      const taskGrid = node('div', 'model-usage-pricing-grid');
      const durStats = taskDurationStats(model);
      const durAvg = durStats?.mean ?? null;
      const modelDurAvg = durStats?.pairedMean ?? null;
      const tokAvg = avgTaskTokens(model);
      const costAvg = costAvailable() ? avgTaskCost(model) : null;
      const durHintParts = [];
      if (durAvg !== null && modelDurAvg !== null) {
        durHintParts.push(`纯模型均耗时 ${formatDuration(modelDurAvg)} · 工具/等待 ${formatDuration(Math.max(0, durAvg - modelDurAvg))}`);
      }
      if (durStats?.q1 !== null && durStats?.q3 !== null && durStats) {
        durHintParts.push(`Q1–Q3：${formatDuration(durStats.q1)} – ${formatDuration(durStats.q3)}（保留 ${durStats.kept}/${durStats.total}）`);
      }
      const durHint = durHintParts.join('\n');
      for (const [label, text, barVal, range, fmt, tone, hint] of [
        ['耗时', formatDuration(durAvg), durAvg, ranges?.taskDuration, formatDuration, 'taskTime', durHint],
        ['Token', tokAvg === null ? '—' : compact(Math.round(tokAvg)), tokAvg, ranges?.taskTokens, v => compact(Math.round(v)), 'tokens', tokAvg === null ? '' : `均 ${number(Math.round(tokAvg))} Token`],
        ['费用', costAvg === null ? '—' : dollars(costAvg), costAvg, ranges?.taskCost, dollars, 'cost', ''],
      ]) {
        const item = node('div', 'model-usage-pricing-item');
        item.dataset.tone = tone;
        if (hint) item.title = hint;
        attachInsetBar(item, barVal, range, fmt, tone, dayPrefix);
        const row = node('div', 'model-usage-pricing-item-head');
        const numClass = barVal === null ? 'model-usage-pricing-num is-muted' : 'model-usage-pricing-num';
        row.append(node('span', 'model-usage-metric-label', label), node('strong', numClass, text));
        item.append(row);
        taskGrid.append(item);
      }
      taskBox.append(taskGrid);
      summaryBox.append(taskBox);
    }
    if (!model.members.length) {
      const price = context.modelPrices?.[model.name] || null;
      const pricingBox = node('div', 'model-usage-tooltip-pricing');
      const pricingHead = node('div', 'model-usage-pricing-head');
      pricingHead.append(node('span', 'model-usage-pricing-label', price?.tiered ? '定价/1M (基础档)' : '定价/1M'));
      if (price) {
        pricingBox.append(pricingHead);
        const grid = node('div', 'model-usage-pricing-grid');
        for (const [label, val, range] of [
          ['输入', price.input, ranges?.priceInput],
          ['输出', price.output, ranges?.priceOutput],
          ['缓存', price.cacheRead, ranges?.priceCache],
        ]) {
          const item = node('div', 'model-usage-pricing-item');
          item.dataset.tone = 'pricing';
          attachInsetBar(item, val, range, rateDollars, 'pricing', dayPrefix);
          const row = node('div', 'model-usage-pricing-item-head');
          row.append(node('span', 'model-usage-metric-label', label), node('strong', 'model-usage-pricing-num', rateDollars(val)));
          item.append(row);
          grid.append(item);
        }
        pricingBox.append(grid);
      } else if (costAvailable() && model.priced > 0) {
        const valueNode = node('span', 'model-usage-pricing-value is-muted', '网关计费');
        valueNode.title = '费用由 Magpie 网关返回，本地定价表未收录单价';
        pricingHead.append(valueNode);
        pricingBox.append(pricingHead);
      } else {
        pricingHead.append(node('span', 'model-usage-pricing-value is-muted', '未配置'));
        pricingBox.append(pricingHead);
      }
      summaryBox.append(pricingBox);
    }
    const content = [title, desc, summaryBox];
    if (model.unknownTokenRequests && mode === 'tokens') content.push(node('p', 'model-usage-tooltip-meta', '部分请求未记录输入或输出 Token，占比按已知用量统计'));
    if (mode === 'cost') {
      if (costIsStale()) content.push(node('p', 'model-usage-tooltip-meta', costState.status === 'error' ? '费用更新失败，暂显示上次结果' : '费用正在更新，暂显示上次结果'));
      content.push(node('p', 'model-usage-tooltip-meta', `已定价 ${number(model.priced)} · 未定价 ${number(model.unpriced)} · 未匹配 ${number(model.unmatched)}；只计算已知费用`));
    }
    if (model.members.length) {
      const heading = node('p', 'model-usage-tooltip-meta', isBarMode()
        ? `合并 ${model.members.length} 个模型，顶部柱条取 Q1–Q3 均值`
        : model.members.length > 1 ? `合并 ${model.members.length} 个模型；其中过小的份额已并入` : '面积过小，已合并显示');
      const list = node('ul', 'model-usage-tooltip-list');
      for (const item of [...model.members].sort(compareModels)) {
        const li = node('li');
        li.append(node('span', '', item.name), node('span', '', isBarMode() ? metricText(item) : `${metricText(item)} · ${percent(measure(item), value)}`));
        list.append(li);
      }
      content.push(heading, list);
    }
    {
      const value = measure(model);
      const items = [...model.efforts.values()].sort((a, b) => {
        const x = effortOrder.indexOf(a.name.toLowerCase()), y = effortOrder.indexOf(b.name.toLowerCase());
        return (x < 0 ? 99 : x) - (y < 0 ? 99 : y) || a.name.localeCompare(b.name);
      });
      const breakdown = node('div', 'model-usage-breakdown');
      const wrap = node('div', 'model-usage-donut-wrap');
      const svg = document.createElementNS(ns, 'svg'); svg.classList.add('model-usage-donut'); svg.setAttribute('viewBox', '0 0 84 84'); svg.setAttribute('aria-hidden', 'true');
      const background = document.createElementNS(ns, 'circle'); background.setAttribute('cx', '42'); background.setAttribute('cy', '42'); background.setAttribute('r', '31'); background.setAttribute('fill', 'none'); background.setAttribute('stroke', '#525862'); background.setAttribute('stroke-width', '10'); svg.append(background);
      const legend = node('div', 'model-usage-legend');
      // 强度速度/耗时的占比以各强度均值之和为分母；模型整体仍按样本加权。
      const effortTotal = items.reduce((sum, item) => sum + measure(item), 0);
      let offset = 0;
      const circumference = 2 * Math.PI * 31;
      for (const item of items) {
        const amount = measure(item), fraction = effortTotal > 0 ? amount / effortTotal : 0;
        const color = effortColors[item.name.toLowerCase()] || '#9297a3';
        if (fraction > 0) {
          const circle = document.createElementNS(ns, 'circle');
          for (const [key, val] of Object.entries({ cx: '42', cy: '42', r: '31', fill: 'none', stroke: color, 'stroke-width': '10', 'stroke-dasharray': `${fraction * circumference} ${circumference}`, 'stroke-dashoffset': `${-offset * circumference}` })) circle.setAttribute(key, val);
          svg.append(circle); offset += fraction;
        }
        const line = node('div', 'model-usage-legend-row');
        const swatch = node('i'); swatch.style.backgroundColor = color;
        line.append(swatch, node('span', 'model-usage-legend-name', item.name), node('span', 'model-usage-legend-value', `${metricText(item)} · ${percent(amount, effortTotal)}`)); legend.append(line);
      }
      const centerText = mode === 'cost' ? dollars(model.priced ? model.cost : null)
        : mode === 'speed' ? (speed(model) === null ? '—' : speed(model).toFixed(1))
        : mode === 'taskTime' ? formatDuration(avgTaskDuration(model))
        : compact(value);
      const centerLabel = mode === 'cost' ? '费用' : mode === 'speed' ? 'TPS' : mode === 'taskTime' ? '均耗时' : 'Token';
      const center = node('div', 'model-usage-center'); center.append(node('strong', '', centerText), node('span', '', centerLabel));
      wrap.append(svg, center); breakdown.append(wrap, legend);
      const explanation = mode === 'speed' ? '强度 TPS 相对占比 · 按各强度 TPS 之和计算'
        : mode === 'taskTime' ? '各强度单任务均耗时相对占比 · 按强度均耗时之和计算'
        : mode === 'cost' ? '强度占比 · 按模型已知费用计算'
        : '强度占比 · 以此模型的 Token 为分母';
      content.push(node('p', 'model-usage-tooltip-meta', explanation), breakdown);
    }
    if (mode === 'speed') content.push(node('p', 'model-usage-outcomes', model.name === '其他'
      ? `「其他」TPS = 其余满 ${MIN_STAT_TASKS} 个任务模型在箱线图 Q1–Q3 区间内的均值（去除异常点）。生成窗口不足 1 秒且超过 2000 token/s 的样本已排除。`
      : `TPS = 有效成功请求速度在箱线图 Q1–Q3 区间内的均值（去除异常点）；满 ${MIN_STAT_TASKS} 个任务后进入统计。生成窗口不足 1 秒且超过 2000 token/s 的样本已排除。`));
    if (mode === 'taskTime') content.push(node('p', 'model-usage-outcomes', model.name === '其他'
      ? `「其他」为其余满 ${MIN_STAT_TASKS} 个任务模型的单轮墙钟耗时 Q1–Q3 均值（去除异常点，含工具执行与等待）。`
      : `单任务耗时 = 单轮首末墙钟跨度在箱线图 Q1–Q3 区间内的均值（去除异常点，含工具执行与等待）；满 ${MIN_STAT_TASKS} 个任务后进入统计。`));
    tooltip.replaceChildren(...content);
  }
  function openTooltip(cell, model, total) {
    clearTimeout(hideTimer);
    plot.querySelectorAll('[aria-describedby]').forEach(other => other.removeAttribute('aria-describedby'));
    selected = model.name;
    renderTooltip(model, total, currentRanges);
    tooltip.hidden = false;
    cell.setAttribute('aria-describedby', tooltip.id);
    positionTooltip(cell);
    if (!costAvailable() && costState.status !== 'loading') loadCosts(costState.status === 'error');
  }
  function render(force = false) {
    const models = collect(rows);
    const total = models.reduce((sum, item) => sum + measure(item), 0);
    const key = JSON.stringify([mode, scope, context.date, context.historical, context.modelPrices, plot.clientHeight, rows, costState]);
    if (!force && key === lastRender) return;
    lastRender = key;
    currentRanges = computeRanges(models);
    const hasScopeCosts = costAvailable();
    table.replaceChildren(...models.map(item => {
      const tr = node('tr');
      for (const text of [item.name, number(item.tokens), hasScopeCosts ? dollars(item.priced ? item.cost : null) : '未加载', speed(item) === null ? '—' : `${speed(item).toFixed(1)} TPS`, formatDuration(avgTaskDuration(item))]) tr.append(node('td', '', text));
      return tr;
    }));
    const unknownTokens = models.some(item => item.unknownTokenRequests > 0);
    summary.title = mode === 'speed' ? `水平柱条按箱线图 Q1–Q3 TPS 对比（至少 ${MIN_STAT_TASKS} 个任务入榜），超出高度自动合并为「其他」`
      : mode === 'taskTime' ? `水平柱条按单任务 Q1–Q3 耗时对比（至少 ${MIN_STAT_TASKS} 个任务入榜），超出高度自动合并为「其他」`
      : mode === 'cost' ? (costState.warnings || []).join('；')
      : unknownTokens ? '部分请求未记录 Token，仅展示已知用量' : '';
    summary.textContent = mode === 'cost' ? costState.status === 'loading' && !costState.hasData ? '正在匹配费用…' : costState.status === 'error' && !costState.hasData ? '费用读取失败，点击费用重试' : `已知费用 ${dollars(models.some(item => item.priced) ? total : null)}${models.some(item => item.unmatched || item.unpriced) ? ' · 部分未定价' : ''}`
      : mode === 'speed' ? `${context.historical ? context.date : '今日'} · 模型 TPS 排行`
      : mode === 'taskTime' ? `${context.historical ? context.date : '今日'} · 单任务平均耗时`
      : `${context.historical ? context.date : '今日'} · ${compact(total)} Token${unknownTokens ? ' · 部分未知' : ''}`;
    if (section.hidden) return;
    if (mode === 'cost' && !costState.hasData) {
      if (costState.status === 'loading') {
        plot.dataset.chart = 'empty';
        plot.replaceChildren(node('div', 'model-usage-empty', '正在读取费用…'));
        closeTooltip(); return;
      }
      if (costState.status === 'error') {
        plot.dataset.chart = 'empty';
        plot.replaceChildren(node('div', 'model-usage-empty', '费用读取失败，点击费用重试'));
        closeTooltip(); return;
      }
      if (costState.status !== 'ready') {
        plot.dataset.chart = 'empty';
        plot.replaceChildren(node('div', 'model-usage-empty', '请选择费用'));
        closeTooltip(); return;
      }
    }
    const sorted = models
      .filter(item => (!isBarMode() || meetsStatThreshold(item)) && measure(item) > 0)
      .sort(compareModels);
    if (!sorted.length) {
      const hasBelowThreshold = isBarMode() && models.some(item => measure(item) > 0);
      const message = mode === 'cost' ? models.some(item => item.priced) ? '已知费用为 $0.00' : '暂无可用的已定价费用'
        : mode === 'speed' ? hasBelowThreshold ? `满 ${MIN_STAT_TASKS} 个任务后进入 TPS 统计` : models.length ? '暂无可用的 TPS' : '暂无已完成请求'
        : mode === 'taskTime' ? hasBelowThreshold ? `满 ${MIN_STAT_TASKS} 个任务后进入耗时统计` : models.length ? '暂无可用的任务耗时' : '暂无已完成请求'
        : models.length ? '暂无已记录 Token' : '暂无已完成请求';
      plot.dataset.chart = 'empty';
      plot.replaceChildren(node('div', 'model-usage-empty', message));
      closeTooltip(); return;
    }
    if (isBarMode()) {
      plot.dataset.chart = 'bars';
      const bars = layoutBars(sorted, plot.clientHeight);
      const rendered = [];
      for (const { item, value, percent: barPct } of bars) {
        const row = node('button', 'model-usage-bar-row');
        row.type = 'button';
        row.dataset.model = item.name;
        row._model = item;
        row._total = total;
        const head = node('div', 'model-usage-bar-head');
        const icon = createModelIcon(item.name);
        if (icon) head.append(icon);
        head.append(
          node('strong', 'model-usage-bar-name', item.name),
          node('span', 'model-usage-bar-val', mode === 'speed' ? value.toFixed(1) : formatDuration(value)),
        );
        head.lastElementChild.dataset.tone = mode === 'speed' ? 'speed' : 'taskTime';
        const track = node('div', 'model-usage-bar-track');
        const meter = node('span', 'model-usage-bar-meter');
        meter.style.width = `${barPct.toFixed(1)}%`;
        meter.style.backgroundColor = colorFor(item.name);
        track.append(meter);
        row.append(head, track);
        row.setAttribute('aria-label', `${item.name}，${metricText(item)}`);
        row.addEventListener('pointerenter', () => openTooltip(row, row._model, row._total));
        row.addEventListener('focus', () => openTooltip(row, row._model, row._total));
        row.addEventListener('pointerleave', scheduleClose);
        row.addEventListener('blur', scheduleClose);
        rendered.push(row);
      }
      plot.replaceChildren(...rendered);
      if (selected) {
        const current = bars.find(bar => bar.item.name === selected)?.item;
        const anchor = rendered.find(row => row.dataset.model === selected);
        if (current && anchor) { renderTooltip(current, total, currentRanges); positionTooltip(anchor); }
        else closeTooltip();
      }
      return;
    }
    if (plot.dataset.chart !== 'treemap') {
      plot.replaceChildren();
    }
    plot.dataset.chart = 'treemap';
    // 清理上一次空/加载状态，再按当前尺寸计算比例。
    plot.querySelector('.model-usage-empty')?.remove();
    const rects = layoutModels(sorted, plot.clientWidth, plot.clientHeight);
    const existing = new Map([...plot.querySelectorAll('.model-usage-cell')].map(cell => [cell.dataset.model, cell]));
    for (const { item, x, y, width, height } of rects) {
      let cell = existing.get(item.name);
      if (!cell) {
        cell = node('button', 'model-usage-cell'); cell.type = 'button'; cell.dataset.model = item.name;
        const label = node('div', 'model-usage-cell-label');
        const heading = node('div', 'model-usage-cell-title');
        const icon = createModelIcon(item.name);
        if (icon) heading.append(icon);
        heading.append(node('strong'));
        label.append(heading, node('span')); cell.append(label);
        cell.addEventListener('pointerenter', () => openTooltip(cell, cell._model, cell._total));
        cell.addEventListener('focus', () => openTooltip(cell, cell._model, cell._total));
        cell.addEventListener('pointerleave', scheduleClose); cell.addEventListener('blur', scheduleClose);
        plot.append(cell);
      }
      existing.delete(item.name); cell._model = item; cell._total = total;
      Object.assign(cell.style, { left: `${x + 1}px`, top: `${y + 1}px`, width: `${Math.max(0, width - 2)}px`, height: `${Math.max(0, height - 2)}px`, backgroundColor: colorFor(item.name) });
      const labelWidth = Math.max(0, width - 8);
      const labelHeight = Math.max(0, height - 8);
      cell.dataset.small = String(labelHeight < 14 || labelWidth < 8);
      cell.dataset.singleLine = String(labelHeight < 28);
      cell.dataset.compact = String(labelHeight < 56);
      const label = cell.firstElementChild;
      label.style.width = `${labelWidth}px`;
      label.firstElementChild.lastElementChild.textContent = item.name;
      label.lastElementChild.textContent = mode === 'tokens' ? `${compact(item.tokens)} ${percent(measure(item), total)}`
        : `$${dollars(item.priced ? item.cost : null).slice(1)} ${percent(measure(item), total)}`;
      cell.setAttribute('aria-label', `${item.name}，${metricText(item)}，占比 ${percent(measure(item), total)}`);
    }
    existing.forEach(cell => cell.remove());
    if (selected) {
      const current = rects.find(rect => rect.item.name === selected)?.item;
      const cell = [...plot.children].find(item => item.dataset.model === selected);
      if (current && cell) { renderTooltip(current, total, currentRanges); positionTooltip(cell); }
      else closeTooltip();
    }
  }
  const costReader = window.hudModelCosts.create({
    query: scope => window.HudData.invoke('query_model_costs', {
      session: scope.session, sourceKey: scope.sourceKey, date: scope.historical ? scope.date : null,
    }),
    changed(state) { costState = state; render(true); },
  });
  function loadCosts(force = false) {
    if (section.hidden || !context.date || window.HudData.preview) { render(); return; }
    const pending = costReader.load(force);
    render();
    return pending;
  }
  setInterval(() => { if (!window.HudData?.suspended) loadCosts(); }, 30000);
  const modeButtons = [...section.querySelectorAll('[data-model-mode]')];
  function syncModeButtons() {
    for (const button of modeButtons) {
      const btnMode = button.dataset.modelMode;
      const isActive = btnMode === mode;
      const isPinned = btnMode === pinnedMode;
      button.setAttribute('aria-pressed', String(isActive));
      button.dataset.pinned = String(isPinned);
      const base = MODE_LABELS[btnMode] || button.textContent || btnMode;
      button.title = isPinned
        ? `${base} · 已固定（右键或切换其他页签取消）`
        : `${base}（右键固定，无人干预每分钟轮播）`;
    }
  }
  function triggerSwapMotion() {
    if (document.hidden || window.HudData?.suspended) return;
    plot.classList?.remove?.('is-swapping');
    void plot.offsetWidth;
    plot.classList?.add?.('is-swapping');
  }
  function canCarousel() {
    if (pinnedMode || interacting || section.hidden || !tooltip.hidden) return false;
    if (document.hidden || window.HudData?.suspended) return false;
    return true;
  }
  function scheduleCarousel() {
    clearTimeout(carouselTimer);
    carouselTimer = 0;
    if (!canCarousel()) return;
    carouselTimer = setTimeout(() => {
      carouselTimer = 0;
      if (!canCarousel()) return;
      if (section.matches?.(':hover') || tooltip.matches?.(':hover')) {
        scheduleCarousel();
        return;
      }
      const next = MODES[(MODES.indexOf(mode) + 1) % MODES.length];
      applyMode(next, { animate: true });
    }, CAROUSEL_MS);
  }
  function setPinnedMode(nextPinned) {
    pinnedMode = nextPinned;
    writePinned(pinnedMode);
    syncModeButtons();
    scheduleCarousel();
  }
  function applyMode(nextMode, { animate = false } = {}) {
    const changed = nextMode !== mode;
    mode = nextMode;
    syncModeButtons();
    if (changed && animate) triggerSwapMotion();
    if (mode === 'cost') loadCosts(costState.status === 'error');
    else render(true);
    scheduleCarousel();
  }
  for (const button of modeButtons) {
    button.addEventListener('click', () => {
      const nextMode = button.dataset.modelMode;
      const switched = nextMode !== mode;
      // 切换到别的页签时自动取消固定，恢复无人干预轮播。
      if (switched && pinnedMode && pinnedMode !== nextMode) {
        pinnedMode = null;
        writePinned(null);
      }
      applyMode(nextMode, { animate: switched });
    });
    button.addEventListener('contextmenu', event => {
      event?.preventDefault?.();
      const targetMode = button.dataset.modelMode;
      if (pinnedMode === targetMode) {
        setPinnedMode(null);
      } else {
        const switched = targetMode !== mode;
        pinnedMode = targetMode;
        writePinned(pinnedMode);
        applyMode(targetMode, { animate: switched });
      }
    });
  }
  section.addEventListener('pointerenter', () => { interacting = true; clearTimeout(carouselTimer); carouselTimer = 0; });
  section.addEventListener('pointerleave', () => { interacting = false; scheduleCarousel(); });
  tooltip.addEventListener('pointerenter', () => { interacting = true; clearTimeout(hideTimer); clearTimeout(carouselTimer); carouselTimer = 0; });
  tooltip.addEventListener('pointerleave', () => { interacting = false; scheduleClose(); scheduleCarousel(); });
  const syncCarouselVisibility = () => {
    if (document.hidden || window.HudData?.suspended) {
      clearTimeout(carouselTimer);
      carouselTimer = 0;
    } else {
      scheduleCarousel();
    }
  };
  document.addEventListener('visibilitychange', syncCarouselVisibility);
  window.addEventListener('hud-visibility-change', syncCarouselVisibility);
  syncModeButtons();
  scheduleCarousel();
  window.addEventListener('resize', () => { scheduleSpace(); render(true); });
  window.addEventListener('blur', closeTooltip);
  document.addEventListener('keydown', event => { if (event.key === 'Escape') closeTooltip(); });
  const observer = new ResizeObserver(scheduleSpace); observer.observe(sidebar); observer.observe(quota);
  const plotObserver = new ResizeObserver(() => render(true)); plotObserver.observe(plot);
  window.hudModelUsage = {
    update(data, currentScope, nextContext) {
      rows = Array.isArray(data) ? data : [];
      scope = currentScope || '全部会话';
      context = { date: '', session: null, sourceKey: null, revision: 0, historical: false, modelPrices: {}, ...nextContext };
      const dayLabel = context.historical ? context.date : '今日';
      plot.setAttribute('aria-label', `${dayLabel}模型使用比例`);
      document.querySelector('.model-usage-table caption').textContent = `${dayLabel}模型使用明细`;
      costReader.update(context);
      scheduleSpace();
      loadCosts();
      scheduleCarousel();
    },
  };
  window.HudData.listen('source-change', () => {
    costReader.reset();
    costState = { key: '', status: 'idle', hasData: false, rows: [], warnings: [] };
    render(true);
  });
})();
