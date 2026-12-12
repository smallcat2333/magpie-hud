'use strict';

(() => {
  const SVG_NS = 'http://www.w3.org/2000/svg';
  const SHOW_DELAY_MS = 140;
  const HIDE_DELAY_MS = 160;
  const PREFETCH_DELAY_MS = 600;
  const CACHE_TTL_MS = 60_000;
  const ERROR_RETRY_MS = 15_000;

  const METRICS = {
    tokens: {
      id: 'tokens-metric',
      title: 'Token 用量',
      polarity: 'neutral',
      chart: 'bar',
      note: '输入 + 输出 + 缓存读（不含 cache_write 重复）',
    },
    speed: {
      id: 'speed-metric',
      title: 'TPS 输出速度',
      polarity: 'higher-good',
      chart: 'line',
      note: 'Σ输出 Token / Σ(总耗时 − 首字耗时)',
    },
    cost: {
      id: 'cost-metric',
      title: '费用估值',
      polarity: 'neutral',
      chart: 'bar',
      note: '网关美元等价费用与官方 API 估算定价',
    },
    cache: {
      id: 'cache-metric',
      title: '缓存命中率',
      polarity: 'higher-good',
      chart: 'line',
      note: '缓存读 / (新输入 + 缓存读)，按完成请求加权',
    },
    calls: {
      id: 'calls-metric',
      title: '调用次数',
      polarity: 'neutral',
      chart: 'bar',
      note: '含主会话与子 Agent，不含内部分类与中间重试',
    },
    average: {
      id: 'average-metric',
      title: '均次费用',
      polarity: 'lower-good',
      chart: 'bar',
      note: '当日费用 / 已定价调用，不计未定价请求',
    },
    ttft: {
      id: 'ttft-metric',
      title: 'TTFT 首字延迟',
      polarity: 'lower-good',
      chart: 'line',
      note: 'Q1–Q3 均值，仅统计经网关测量的成功请求',
    },
    'task-time': {
      id: 'task-time-metric',
      title: '单任务耗时',
      polarity: 'lower-good',
      chart: 'line',
      note: 'Q1–Q3 均值 = 纯模型净耗时 + 工具与等待',
    },
  };

  const METRIC_KEYS = Object.keys(METRICS);
  const INT_FMT = new Intl.NumberFormat('zh-CN');

  const node = (tag, className, text) => {
    const el = document.createElement(tag);
    if (className) el.className = className;
    if (text !== undefined) el.textContent = text;
    return el;
  };

  const svgNode = (tag, attrs) => {
    const el = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      for (const [key, val] of Object.entries(attrs)) {
        if (val !== undefined && val !== null) el.setAttribute(key, String(val));
      }
    }
    return el;
  };

  const clamp = (val, lo, hi) => Math.max(lo, Math.min(hi, val));

  const formatInt = value => Number.isFinite(value) ? INT_FMT.format(Math.round(value)) : '—';

  const formatCompactTokens = value => {
    if (!Number.isFinite(value) || value < 0) return '—';
    if (value >= 1e9) return `${(value / 1e9).toFixed(2)}B`;
    if (value >= 1e6) return `${(value / 1e6).toFixed(value >= 1e8 ? 1 : 2)}M`;
    if (value >= 1e3) return `${(value / 1e3).toFixed(1)}k`;
    return INT_FMT.format(Math.round(value));
  };

  const formatDollarsExact = (value, digits = 4) => {
    if (!Number.isFinite(value)) return '—';
    return `$${value.toFixed(digits)}`;
  };

  const formatDollarsCompact = value => {
    if (!Number.isFinite(value)) return '—';
    if (value === 0) return '$0.00';
    if (value < 0.01) return `$${value.toFixed(4)}`;
    if (value < 100) return `$${value.toFixed(2)}`;
    return `$${value.toFixed(1)}`;
  };

  const formatPct = (part, total) => {
    if (!Number.isFinite(part) || !Number.isFinite(total) || total <= 0) return '0%';
    const pct = (part / total) * 100;
    if (pct > 0 && pct < 0.1) return '<0.1%';
    return `${pct.toFixed(1)}%`;
  };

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

  const formatTps = value => Number.isFinite(value) ? `${value.toFixed(1)} tok/s` : '—';

  const formatMetricCompact = (metricKey, value) => {
    if (!Number.isFinite(value)) return '—';
    switch (metricKey) {
      case 'tokens': return formatCompactTokens(value);
      case 'speed': return `${value.toFixed(1)} TPS`;
      case 'cost': return formatDollarsCompact(value);
      case 'cache': return `${(value * 100).toFixed(1)}%`;
      case 'calls': return `${formatInt(value)} 次`;
      case 'average': return formatDollarsCompact(value);
      case 'ttft': return formatDuration(value);
      case 'task-time': return formatDuration(value);
      default: return String(value);
    }
  };

  const inputTokensOf = daily => {
    if (!daily) return 0;
    if (daily.inputTokens != null && Number.isFinite(Number(daily.inputTokens))) {
      return Math.max(0, Number(daily.inputTokens));
    }
    const total = Math.max(0, Number(daily.tokens) || 0);
    const output = Math.max(0, Number(daily.outputTokens) || 0);
    const cacheRead = Math.max(0, Number(daily.cacheReadTokens) || 0);
    return Math.max(0, total - output - cacheRead);
  };

  const quantile = (sorted, p) => {
    if (!sorted.length) return null;
    if (sorted.length === 1) return sorted[0];
    const pos = p * (sorted.length - 1);
    const lo = Math.floor(pos);
    const hi = Math.ceil(pos);
    return lo === hi ? sorted[lo] : sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo);
  };

  function computeBoxStats(values, { paired = null, allowZero = false, scale = 1 } = {}) {
    if (!Array.isArray(values) || !values.length) return null;
    const pairs = [];
    for (let i = 0; i < values.length; i++) {
      const raw = Number(values[i]);
      if (!Number.isFinite(raw) || (allowZero ? raw < 0 : raw <= 0)) continue;
      const v = raw / scale;
      let p = null;
      if (paired && i < paired.length && paired[i] !== null && paired[i] !== undefined) {
        const pv = Number(paired[i]);
        if (Number.isFinite(pv)) p = Math.max(0, pv / scale);
      }
      pairs.push([v, p]);
    }
    if (!pairs.length) return null;
    pairs.sort((a, b) => a[0] - b[0]);
    const sorted = pairs.map(entry => entry[0]);
    const min = sorted[0];
    const max = sorted[sorted.length - 1];
    const q1 = quantile(sorted, 0.25);
    const median = quantile(sorted, 0.5);
    const q3 = quantile(sorted, 0.75);
    let kept = pairs.filter(entry => entry[0] >= q1 && entry[0] <= q3);
    if (!kept.length) kept = pairs;
    const mean = kept.reduce((sum, entry) => sum + entry[0], 0) / kept.length;
    let pairedMean = null;
    if (paired) {
      const validPaired = kept.filter(entry => entry[1] !== null);
      if (validPaired.length) {
        pairedMean = validPaired.reduce((sum, entry) => sum + entry[1], 0) / validPaired.length;
      }
    }
    return { min, q1, median, mean, q3, max, pairedMean, kept: kept.length, count: pairs.length };
  }

  function sourceNameFallback(agent) {
    if (window.hudSourceIcons?.name) return window.hudSourceIcons.name(agent);
    const name = String(agent || '').trim();
    const key = name.toLowerCase().replace(/[\s_-]/g, '');
    if (key === 'claudedesktop') return 'Claude Desktop';
    if (key === 'claude' || key === 'claudecode') return 'Claude Code';
    if (key === 'antigravitydesktop') return 'Antigravity Desktop';
    if (key === 'antigravitycli' || key === 'agycli') return 'Antigravity CLI';
    if (key === 'codexdesktop' || key === 'chatgpt') return 'ChatGPT';
    if (key === 'codexcli') return 'Codex CLI';
    if (key === 'codex') return 'Codex';
    const known = {
      kiro: 'Kiro', cursor: 'Cursor', windsurf: 'Windsurf', codeium: 'Windsurf',
      trae: 'Trae', qoder: 'Qoder', codebuddy: 'CodeBuddy', roocode: 'Roo Code',
      roo: 'Roo Code', goose: 'Goose', kilocode: 'Kilo Code', kilo: 'Kilo Code',
      cline: 'Cline', opencode: 'OpenCode', cherrystudio: 'Cherry Studio',
      copilot: 'GitHub Copilot', geminicli: 'Gemini CLI', antigravity: 'Antigravity',
    };
    if (known[key]) return known[key];
    return name || 'Agent 未提供';
  }

  function sourceKeyFallback(source) {
    return JSON.stringify([sourceNameFallback(source.agent), source.callerKeyId || source.callerKeyName || '']);
  }

  function aggregateModels(modelUsage, modelPrices) {
    const rows = Array.isArray(modelUsage) ? modelUsage : [];
    const prices = modelPrices && typeof modelPrices === 'object' ? modelPrices : {};
    const map = new Map();
    const outcomes = { success: 0, recovered: 0, failed: 0, cancelled: 0 };
    const allSpeedTpsX10 = [];
    const allTtftMs = [];
    const allTaskDurations = [];
    const allTaskModelDurations = [];
    let totalTaskCount = 0;

    for (const row of rows) {
      if (!row || typeof row !== 'object') continue;
      const name = (row.model || '').trim() || '服务模型未提供';
      if (!map.has(name)) {
        map.set(name, {
          name,
          requests: 0,
          tokens: 0,
          inputTokens: 0,
          hasInputTokens: false,
          outputTokens: 0,
          generationMs: 0,
          speedSamples: 0,
          ttftTotalMs: 0,
          ttftSamples: 0,
          cacheReadTokens: 0,
          cacheDenominatorTokens: 0,
          taskCount: 0,
          taskDurationMs: 0,
          taskDurationSamples: 0,
          taskModelMs: 0,
          cost: 0,
          priced: 0,
          unpriced: 0,
          speedTpsX10: [],
          ttftMsSamples: [],
          taskDurations: [],
          taskModelDurations: [],
        });
      }
      const m = map.get(name);
      const reqs = Math.max(0, Number(row.requests) || 0);
      m.requests += reqs;
      m.tokens += Math.max(0, Number(row.tokens) || 0);
      if (row.inputTokens != null && Number.isFinite(Number(row.inputTokens))) {
        m.inputTokens += Math.max(0, Number(row.inputTokens));
        m.hasInputTokens = true;
      }
      m.outputTokens += Math.max(0, Number(row.outputTokens) || 0);
      m.generationMs += Math.max(0, Number(row.generationMs) || 0);
      m.speedSamples += Math.max(0, Number(row.speedSamples) || 0);
      m.ttftTotalMs += Math.max(0, Number(row.ttftTotalMs) || 0);
      m.ttftSamples += Math.max(0, Number(row.ttftSamples) || 0);
      m.cacheReadTokens += Math.max(0, Number(row.cacheReadTokens) || 0);
      m.cacheDenominatorTokens += Math.max(0, Number(row.cacheDenominatorTokens) || 0);
      const rowTasks = Math.max(0, Number(row.taskCount) || 0);
      m.taskCount += rowTasks;
      totalTaskCount += rowTasks;
      m.taskDurationMs += Math.max(0, Number(row.taskDurationMs) || 0);
      m.taskDurationSamples += Math.max(0, Number(row.taskDurationSamples) || 0);
      m.taskModelMs += Math.max(0, Number(row.taskModelMs) || 0);
      m.priced += Math.max(0, Number(row.priced) || 0);
      m.unpriced += Math.max(0, Number(row.unpriced) || 0);
      if (Number.isFinite(row.cost) && row.cost >= 0) m.cost += row.cost;

      if (Array.isArray(row.speedTpsX10)) {
        for (const s of row.speedTpsX10) {
          m.speedTpsX10.push(s);
          allSpeedTpsX10.push(s);
        }
      }
      if (Array.isArray(row.ttftMsSamples)) {
        for (const s of row.ttftMsSamples) {
          m.ttftMsSamples.push(s);
          allTtftMs.push(s);
        }
      }
      if (Array.isArray(row.taskDurations) && row.taskDurations.length) {
        const hasModel = Array.isArray(row.taskModelDurations) && row.taskModelDurations.length === row.taskDurations.length;
        for (let i = 0; i < row.taskDurations.length; i++) {
          const d = row.taskDurations[i];
          const md = hasModel ? row.taskModelDurations[i] : null;
          m.taskDurations.push(d);
          m.taskModelDurations.push(md);
          allTaskDurations.push(d);
          allTaskModelDurations.push(md);
        }
      }

      const rawOutcome = String(row.outcome || '').toLowerCase();
      if (rawOutcome === 'success') outcomes.success += reqs;
      else if (rawOutcome === 'recovered') outcomes.recovered += reqs;
      else if (rawOutcome === 'failed' || rawOutcome === 'error') outcomes.failed += reqs;
      else if (reqs > 0) outcomes.cancelled += reqs;
    }

    const models = [];
    for (const m of map.values()) {
      const speedBox = computeBoxStats(m.speedTpsX10, { scale: 10 });
      const speedMean = speedBox
        ? speedBox.mean
        : (m.generationMs > 0 ? (m.outputTokens * 1000) / m.generationMs : null);

      const ttftBox = computeBoxStats(m.ttftMsSamples, { allowZero: true });
      const ttftMean = ttftBox
        ? ttftBox.mean
        : (m.ttftSamples > 0 ? m.ttftTotalMs / m.ttftSamples : null);

      const taskBox = computeBoxStats(m.taskDurations, { paired: m.taskModelDurations });
      const taskMean = taskBox
        ? taskBox.mean
        : (m.taskDurationSamples > 0 ? m.taskDurationMs / m.taskDurationSamples : null);

      const cacheRate = m.cacheDenominatorTokens > 0
        ? m.cacheReadTokens / m.cacheDenominatorTokens
        : null;

      let estCost = null;
      let costIsEstimated = false;
      if (m.cost > 0 && m.priced > 0) {
        estCost = m.cost;
      } else {
        const price = prices[m.name];
        if (price && (Number(price.input) > 0 || Number(price.output) > 0 || Number(price.cacheRead) > 0)) {
          const cacheRead = m.cacheReadTokens;
          const output = m.outputTokens;
          const freshInput = m.hasInputTokens
            ? m.inputTokens
            : (m.cacheDenominatorTokens > 0
              ? Math.max(0, m.cacheDenominatorTokens - cacheRead)
              : Math.max(0, m.tokens - output - cacheRead));
          const computed = (
            freshInput * (Number(price.input) || 0)
            + output * (Number(price.output) || 0)
            + cacheRead * (Number(price.cacheRead) || 0)
          ) / 1e6;
          if (Number.isFinite(computed) && computed > 0) {
            estCost = computed;
            costIsEstimated = true;
          }
        }
      }

      const costPerCall = m.cost > 0 && m.priced > 0
        ? m.cost / m.priced
        : (estCost !== null && m.requests > 0 ? estCost / m.requests : null);

      models.push({
        ...m,
        speedMean,
        speedCount: m.speedSamples > 0 ? m.speedSamples : (speedBox ? speedBox.count : 0),
        ttftMean,
        ttftCount: m.ttftSamples > 0 ? m.ttftSamples : (ttftBox ? ttftBox.count : 0),
        taskMean,
        taskSamples: m.taskDurationSamples > 0 ? m.taskDurationSamples : (taskBox ? taskBox.count : 0),
        cacheRate,
        estCost,
        costIsEstimated,
        costPerCall,
      });
    }

    return {
      models,
      outcomes,
      totalTaskCount,
      speedBox: computeBoxStats(allSpeedTpsX10, { scale: 10 }),
      ttftBox: computeBoxStats(allTtftMs, { allowZero: true }),
      taskBox: computeBoxStats(allTaskDurations, { paired: allTaskModelDurations }),
    };
  }

  function extractDayValue(metricKey, day) {
    if (!day || typeof day !== 'object') return null;
    switch (metricKey) {
      case 'tokens':
        return Number.isFinite(day.tokens) ? Math.max(0, day.tokens) : null;
      case 'speed':
        return Number.isFinite(day.tokensPerSecond) && day.tokensPerSecond > 0 ? day.tokensPerSecond : null;
      case 'cost':
        return Number.isFinite(day.cost) && day.cost >= 0 ? day.cost : null;
      case 'cache':
        return Number.isFinite(day.cacheHitRate) && day.cacheHitRate >= 0 ? day.cacheHitRate : null;
      case 'calls':
        return Number.isFinite(day.requests) ? Math.max(0, day.requests) : null;
      case 'average':
        return Number.isFinite(day.costPerCall) && day.costPerCall > 0 ? day.costPerCall : null;
      case 'ttft':
        return Number.isFinite(day.ttftMs) && day.ttftMs >= 0 ? day.ttftMs : null;
      case 'task-time':
        return Number.isFinite(day.taskDurationMs) && day.taskDurationMs > 0 ? day.taskDurationMs : null;
      default:
        return null;
    }
  }

  function mergeAgentDaysForDate(date, matchingGroups) {
    let tokens = 0;
    let inputTokens = 0;
    let outputTokens = 0;
    let cacheReadTokens = 0;
    let cacheDenominatorTokens = 0;
    let requests = 0;
    let pricedRequests = 0;
    let taskCount = 0;
    let costSum = 0;
    let hasCost = false;
    let speedNum = 0;
    let speedDenom = 0;
    let speedFallbackSum = 0;
    let speedFallbackCount = 0;
    let ttftWeightedSum = 0;
    let ttftWeight = 0;
    let taskDurWeightedSum = 0;
    let taskModelWeightedSum = 0;
    let taskWeight = 0;
    let taskModelWeight = 0;

    for (const group of matchingGroups) {
      const list = Array.isArray(group.days) ? group.days : [];
      const day = list.find(item => item && item.date === date);
      if (!day) continue;
      const req = Math.max(0, Number(day.requests) || 0);
      const out = Math.max(0, Number(day.outputTokens) || 0);
      const tasks = Math.max(0, Number(day.taskCount) || 0);
      tokens += Math.max(0, Number(day.tokens) || 0);
      inputTokens += inputTokensOf(day);
      outputTokens += out;
      cacheReadTokens += Math.max(0, Number(day.cacheReadTokens) || 0);
      cacheDenominatorTokens += Math.max(0, Number(day.cacheDenominatorTokens) || 0);
      requests += req;
      pricedRequests += Math.max(0, Number(day.pricedRequests) || 0);
      taskCount += tasks;

      if (Number.isFinite(day.cost) && day.cost >= 0) {
        costSum += day.cost;
        hasCost = true;
      }
      if (Number.isFinite(day.tokensPerSecond) && day.tokensPerSecond > 0) {
        if (out > 0) {
          speedNum += out;
          speedDenom += out / day.tokensPerSecond;
        } else {
          speedFallbackSum += day.tokensPerSecond;
          speedFallbackCount += 1;
        }
      }
      if (Number.isFinite(day.ttftMs) && day.ttftMs >= 0) {
        const w = req > 0 ? req : 1;
        ttftWeightedSum += day.ttftMs * w;
        ttftWeight += w;
      }
      if (Number.isFinite(day.taskDurationMs) && day.taskDurationMs > 0) {
        const w = tasks > 0 ? tasks : 1;
        taskDurWeightedSum += day.taskDurationMs * w;
        taskWeight += w;
      }
      if (Number.isFinite(day.taskModelMs) && day.taskModelMs >= 0) {
        const w = tasks > 0 ? tasks : 1;
        taskModelWeightedSum += day.taskModelMs * w;
        taskModelWeight += w;
      }
    }

    const tokensPerSecond = speedDenom > 0
      ? speedNum / speedDenom
      : (speedFallbackCount > 0 ? speedFallbackSum / speedFallbackCount : null);

    return {
      date,
      tokens,
      inputTokens,
      outputTokens,
      cacheReadTokens,
      cacheDenominatorTokens,
      cacheHitRate: cacheDenominatorTokens > 0 ? cacheReadTokens / cacheDenominatorTokens : null,
      requests,
      tokensPerSecond,
      cost: hasCost ? costSum : (requests === 0 ? 0 : null),
      pricedRequests,
      costPerCall: hasCost && pricedRequests > 0 ? costSum / pricedRequests : null,
      ttftMs: ttftWeight > 0 ? ttftWeightedSum / ttftWeight : null,
      taskCount,
      taskDurationMs: taskWeight > 0 ? taskDurWeightedSum / taskWeight : null,
      taskModelMs: taskModelWeight > 0 ? taskModelWeightedSum / taskModelWeight : null,
    };
  }

  function projectRecentDays(raw, state, liveDerived = {}) {
    if (!raw || !Array.isArray(raw.days) || !raw.days.length) return null;
    const agentScope = state?.agentScope || '*';
    const isAgentFiltered = agentScope !== '*';
    const isSessionFallback = Boolean(state?.session);
    let projected;

    if (!isAgentFiltered) {
      projected = raw.days.map(day => ({ ...day }));
    } else {
      const agentDays = Array.isArray(raw.agentDays) ? raw.agentDays : [];
      const matching = typeof state?.filterAgent === 'function'
        ? state.filterAgent(agentDays)
        : agentDays.filter(group => agentScope.startsWith('harness:')
          ? 'harness:' + sourceNameFallback(group.agent) === agentScope
          : sourceKeyFallback(group) === agentScope);
      projected = raw.days.map(day => mergeAgentDaysForDate(day.date, matching));
    }

    // 实时叠加当前活跃日期的统计值（仅在非单会话模式下，避免把单会话值覆盖进整日趋势）。
    if (!isSessionFallback && state?.date && state?.daily) {
      const idx = projected.findIndex(day => day.date === state.date);
      if (idx >= 0) {
        const cur = projected[idx];
        const d = state.daily;
        projected[idx] = {
          ...cur,
          tokens: Number.isFinite(d.tokens) ? d.tokens : cur.tokens,
          inputTokens: inputTokensOf(d),
          outputTokens: Number.isFinite(d.outputTokens) ? d.outputTokens : cur.outputTokens,
          cacheReadTokens: Number.isFinite(d.cacheReadTokens) ? d.cacheReadTokens : cur.cacheReadTokens,
          cacheDenominatorTokens: Number.isFinite(d.cacheDenominatorTokens) ? d.cacheDenominatorTokens : cur.cacheDenominatorTokens,
          cacheHitRate: Number.isFinite(d.cacheHitRate) ? d.cacheHitRate : cur.cacheHitRate,
          requests: Number.isFinite(d.requests) ? d.requests : cur.requests,
          tokensPerSecond: Number.isFinite(d.tokensPerSecond) ? d.tokensPerSecond : cur.tokensPerSecond,
          cost: d.cost !== undefined ? d.cost : cur.cost,
          pricedRequests: Number.isFinite(d.pricedRequests) ? d.pricedRequests : cur.pricedRequests,
          costPerCall: Number.isFinite(d.costPerCall) ? d.costPerCall : cur.costPerCall,
          ttftMs: liveDerived.ttftMs != null ? liveDerived.ttftMs : (Number.isFinite(d.ttftMs) ? d.ttftMs : cur.ttftMs),
          taskCount: liveDerived.taskCount > 0 ? liveDerived.taskCount : (Number.isFinite(d.taskCount) ? d.taskCount : cur.taskCount),
          taskDurationMs: liveDerived.taskMs != null ? liveDerived.taskMs : (Number.isFinite(d.taskDurationMs) ? d.taskDurationMs : cur.taskDurationMs),
          taskModelMs: liveDerived.taskModelMs != null ? liveDerived.taskModelMs : (Number.isFinite(d.taskModelMs) ? d.taskModelMs : cur.taskModelMs),
        };
      }
    }

    return { days: projected, isAgentFiltered, isSessionFallback };
  }

  function computeDelta(metricKey, currentVal, priorDays) {
    if (!Number.isFinite(currentVal) || !Array.isArray(priorDays) || !priorDays.length) return null;
    const isCountMetric = metricKey === 'tokens' || metricKey === 'cost' || metricKey === 'calls';
    const valid = [];
    for (const day of priorDays) {
      const v = extractDayValue(metricKey, day);
      if (!Number.isFinite(v)) continue;
      if (isCountMetric) {
        const active = day.requests != null ? day.requests > 0 : v > 0;
        if (!active) continue;
      }
      valid.push(v);
    }
    if (!valid.length) return null;
    const priorMean = valid.reduce((sum, v) => sum + v, 0) / valid.length;
    if (!Number.isFinite(priorMean) || priorMean <= 0) return null;
    const pct = ((currentVal - priorMean) / priorMean) * 100;
    if (!Number.isFinite(pct)) return null;

    const polarity = METRICS[metricKey]?.polarity || 'neutral';
    let toneClass = 'is-neutral';
    let label;
    if (Math.abs(pct) < 0.5) {
      label = '较前6日 持平';
    } else {
      const rounded = Math.abs(pct) >= 10 ? Math.round(pct) : Number(pct.toFixed(1));
      const sign = rounded > 0 ? '+' : '';
      label = `较前6日 ${sign}${rounded}%`;
      if (polarity === 'higher-good') toneClass = pct > 0 ? 'is-good' : 'is-bad';
      else if (polarity === 'lower-good') toneClass = pct < 0 ? 'is-good' : 'is-bad';
    }
    return { pct, priorMean, label, toneClass, priorCount: valid.length };
  }

  function renderStackBar(segments) {
    const total = segments.reduce((sum, seg) => sum + Math.max(0, Number(seg.value) || 0), 0);
    const bar = node('div', 'mt-stack-bar');
    for (const seg of segments) {
      const val = Math.max(0, Number(seg.value) || 0);
      const pct = total > 0 ? (val / total) * 100 : 0;
      const el = node('span', `mt-stack-seg${val > 0 ? ' is-nonzero' : ''}`);
      el.dataset.seg = seg.key;
      el.style.width = `${pct.toFixed(2)}%`;
      bar.append(el);
    }
    return bar;
  }

  function renderTaskBoxPlot(box, { compact = false } = {}) {
    return renderBoxPlot(box, formatDuration, { q1Label: 'P25', meanLabel: '盒内均耗时', q3Label: 'P75', compact });
  }

  function renderBoxPlot(box, formatVal, { q1Label = 'Q1', meanLabel = '均值', q3Label = 'Q3', compact = false } = {}) {
    const wrap = node('div', 'mt-boxplot');
    const head = node('div', 'mt-section-head');
    if (compact) {
      wrap.setAttribute('role', 'group');
      wrap.setAttribute('aria-label', 'Q1–Q3 分布区间');
      head.append(
        node('span', 'mt-section-meta', `最短 ${formatVal(box.min)}`),
        node('span', 'mt-section-meta', `最长 ${formatVal(box.max)}`),
      );
    } else {
      head.append(
        node('span', 'mt-section-title', 'Q1–Q3 分布区间'),
        node('span', 'mt-section-meta', `范围 ${formatVal(box.min)} – ${formatVal(box.max)}`),
      );
    }
    const track = node('div', 'mt-box-track');
    track.append(node('span', 'mt-box-rail'));

    const span = box.max - box.min;
    const posOf = v => span > 0 ? clamp(((v - box.min) / span) * 100, 0, 100) : 50;
    const minP = posOf(box.min);
    const q1P = posOf(box.q1);
    const meanP = posOf(box.mean);
    const q3P = posOf(box.q3);
    const maxP = posOf(box.max);

    const whisker = node('span', 'mt-box-whisker');
    whisker.style.left = `${minP.toFixed(2)}%`;
    whisker.style.width = `${Math.max(0, maxP - minP).toFixed(2)}%`;
    track.append(whisker);

    for (const edge of [minP, maxP]) {
      const cap = node('span', 'mt-box-cap');
      cap.style.left = `${edge.toFixed(2)}%`;
      track.append(cap);
    }

    const iqr = node('span', 'mt-box-iqr');
    iqr.style.left = `${q1P.toFixed(2)}%`;
    iqr.style.width = `${Math.max(0, q3P - q1P).toFixed(2)}%`;
    track.append(iqr);

    const meanTick = node('span', 'mt-box-mean');
    meanTick.style.left = `${meanP.toFixed(2)}%`;
    track.append(meanTick);

    const stats = node('div', 'mt-box-stats');
    for (const [label, val] of [
      [q1Label, formatVal(box.q1)],
      [meanLabel, formatVal(box.mean)],
      [q3Label, formatVal(box.q3)],
    ]) {
      const cell = node('div', 'mt-box-stat');
      cell.append(node('span', '', label), node('strong', '', val));
      stats.append(cell);
    }

    wrap.append(head, track, stats);
    return wrap;
  }

  function renderTopModels(title, rows, { maxVal, metaText = '' } = {}) {
    if (!rows.length) return null;
    const section = node('div', 'mt-section');
    const head = node('div', 'mt-section-head');
    head.append(node('span', 'mt-section-title', title));
    if (metaText) head.append(node('span', 'mt-section-meta', metaText));
    section.append(head);

    const list = node('div', 'mt-model-list');
    const denom = maxVal > 0 ? maxVal : rows.reduce((best, r) => Math.max(best, r.value || 0), 0);
    for (const row of rows.slice(0, 3)) {
      const item = node('div', 'mt-model-row');
      const rowHead = node('div', 'mt-model-head');
      const nameEl = node('span', 'mt-model-name', row.name);
      const valEl = node('span', 'mt-model-val', row.valueText);
      if (row.subText) valEl.append(node('span', 'mt-model-sub', row.subText));
      rowHead.append(nameEl, valEl);

      const bar = node('div', 'mt-model-bar');
      const fill = node('span', 'mt-model-fill');
      const pct = denom > 0 ? clamp((row.value / denom) * 100, 4, 100) : 0;
      fill.style.width = `${pct.toFixed(1)}%`;
      bar.append(fill);

      item.append(rowHead, bar);
      list.append(item);
    }
    section.append(list);
    return section;
  }

  function renderSparklineSection(metricKey, recentEntry, projected, delta, state) {
    const section = node('div', 'mt-spark-section');
    const titleText = projected?.isSessionFallback
      ? `近 7 日趋势（按${state.agentScopeLabel || '全部来源'}）`
      : '近 7 日趋势';
    const head = node('div', 'mt-section-head');
    head.append(node('span', 'mt-section-title', titleText));
    if (delta && Number.isFinite(delta.priorMean)) {
      head.append(node('span', 'mt-section-meta', `前6日均 ${formatMetricCompact(metricKey, delta.priorMean)}`));
    }
    section.append(head);

    if (recentEntry?.status === 'loading' && !projected) {
      section.append(node('div', 'mt-spark-loading', '正在读取近 7 日趋势…'));
      return section;
    }

    if (!projected || !projected.days || projected.days.length < 2) {
      return null;
    }

    const days = projected.days;
    const values = days.map(day => extractDayValue(metricKey, day));
    const validValues = values.filter(v => Number.isFinite(v));
    if (!validValues.length) return null;

    const priorMean = delta?.priorMean ?? null;
    const W = 286;
    const H = 50;
    const padX = 4;
    const padTop = 6;
    const padBottom = 4;
    const plotW = W - padX * 2;
    const plotH = H - padTop - padBottom;
    const baseY = H - padBottom;
    const chartType = METRICS[metricKey]?.chart || 'bar';

    const svg = svgNode('svg', {
      class: 'mt-spark-svg',
      viewBox: `0 0 ${W} ${H}`,
      'aria-hidden': 'true',
    });

    const activeIdx = (() => {
      if (state?.date) {
        const found = days.findIndex(day => day.date === state.date);
        if (found >= 0) return found;
      }
      return days.length - 1;
    })();

    if (chartType === 'bar') {
      const maxVal = Math.max(...validValues, Number.isFinite(priorMean) ? priorMean : 0, 1e-9);
      const slotW = plotW / days.length;
      const barW = Math.min(26, Math.max(10, slotW * 0.62));

      if (Number.isFinite(priorMean) && priorMean > 0) {
        const yMean = clamp(baseY - (priorMean / maxVal) * plotH, padTop, baseY);
        svg.append(svgNode('line', {
          class: 'mt-spark-mean',
          x1: padX,
          y1: yMean.toFixed(2),
          x2: W - padX,
          y2: yMean.toFixed(2),
        }));
      }

      for (let i = 0; i < days.length; i++) {
        const v = values[i];
        const x = padX + i * slotW + (slotW - barW) / 2;
        const isActive = i === activeIdx;
        if (!Number.isFinite(v) || v <= 0) {
          svg.append(svgNode('rect', {
            class: `mt-spark-bar is-empty${isActive ? ' is-active' : ''}`,
            x: x.toFixed(2),
            y: (baseY - 2).toFixed(2),
            width: barW.toFixed(2),
            height: '2',
            rx: '1',
          }));
        } else {
          const h = Math.max(3, (v / maxVal) * plotH);
          svg.append(svgNode('rect', {
            class: `mt-spark-bar${isActive ? ' is-active' : ''}`,
            x: x.toFixed(2),
            y: (baseY - h).toFixed(2),
            width: barW.toFixed(2),
            height: h.toFixed(2),
            rx: '2.5',
          }));
        }
      }
    } else {
      const allForScale = Number.isFinite(priorMean) ? [...validValues, priorMean] : [...validValues];
      let minV = Math.min(...allForScale);
      let maxV = Math.max(...allForScale);
      if (maxV - minV < 1e-9) {
        const pad = maxV > 0 ? maxV * 0.15 : 1;
        minV = Math.max(0, minV - pad);
        maxV = maxV + pad;
      } else {
        const span = maxV - minV;
        minV = Math.max(0, minV - span * 0.15);
        maxV = maxV + span * 0.12;
      }
      const range = Math.max(1e-9, maxV - minV);
      const xOf = i => days.length === 1 ? W / 2 : padX + 6 + (i / (days.length - 1)) * (plotW - 12);
      const yOf = v => clamp(baseY - ((v - minV) / range) * plotH, padTop, baseY);

      if (Number.isFinite(priorMean)) {
        const yMean = yOf(priorMean);
        svg.append(svgNode('line', {
          class: 'mt-spark-mean',
          x1: padX,
          y1: yMean.toFixed(2),
          x2: W - padX,
          y2: yMean.toFixed(2),
        }));
      }

      // 将连续非空点切分为段，分别绘制折线和面积填充。
      const segments = [];
      let currentSeg = [];
      for (let i = 0; i < days.length; i++) {
        const v = values[i];
        if (Number.isFinite(v)) {
          currentSeg.push({ i, x: xOf(i), y: yOf(v), v });
        } else if (currentSeg.length) {
          segments.push(currentSeg);
          currentSeg = [];
        }
      }
      if (currentSeg.length) segments.push(currentSeg);

      for (const seg of segments) {
        if (seg.length >= 2) {
          const lineCoords = seg.map(pt => `${pt.x.toFixed(2)},${pt.y.toFixed(2)}`).join(' ');
          const firstPt = seg[0];
          const lastPt = seg[seg.length - 1];
          const areaCoords = `${firstPt.x.toFixed(2)},${baseY} ${lineCoords} ${lastPt.x.toFixed(2)},${baseY}`;
          svg.append(svgNode('polygon', { class: 'mt-spark-area', points: areaCoords }));
          svg.append(svgNode('polyline', { class: 'mt-spark-line', points: lineCoords }));
        }
      }

      for (const seg of segments) {
        for (const pt of seg) {
          const isActive = pt.i === activeIdx;
          svg.append(svgNode('circle', {
            class: `mt-spark-dot${isActive ? ' is-active' : ''}`,
            cx: pt.x.toFixed(2),
            cy: pt.y.toFixed(2),
            r: isActive ? '3.3' : '2.2',
          }));
        }
      }
    }

    const firstDay = days[0];
    const midDay = days[Math.floor((days.length - 1) / 2)];
    const lastDay = days[days.length - 1];
    const labelDate = day => {
      if (!day?.date) return '';
      if (state?.latestDate && day.date === state.latestDate) return '今天';
      return day.date.slice(5);
    };

    const axis = node('div', 'mt-spark-axis');
    axis.append(
      node('span', '', labelDate(firstDay)),
      node('span', '', labelDate(midDay)),
      node('span', '', labelDate(lastDay)),
    );

    section.append(svg, axis);
    return section;
  }

  function buildMetricContent(metricKey, state, recentEntry) {
    const cfg = METRICS[metricKey];
    const daily = state?.daily || {};
    const scope = state?.scope || '全部会话';
    const agg = aggregateModels(state?.modelUsage, state?.modelPrices);
    const taskCount = agg.totalTaskCount || Math.max(0, Number(daily.taskCount) || 0);
    const liveTtftMs = agg.ttftBox ? agg.ttftBox.mean : (Number.isFinite(daily.ttftMs) ? daily.ttftMs : null);
    const liveTtftCount = Math.max(0, Number(daily.ttftSamples) || 0) || (agg.ttftBox ? agg.ttftBox.count : 0);
    const liveTaskMs = agg.taskBox ? agg.taskBox.mean : (Number.isFinite(daily.taskDurationMs) ? daily.taskDurationMs : null);
    const liveTaskModelMs = agg.taskBox && agg.taskBox.pairedMean !== null
      ? agg.taskBox.pairedMean
      : (Number.isFinite(daily.taskModelMs) ? daily.taskModelMs : null);

    const projected = recentEntry?.data
      ? projectRecentDays(recentEntry.data, state, {
        ttftMs: liveTtftMs,
        taskCount,
        taskMs: liveTaskMs,
        taskModelMs: liveTaskModelMs,
      })
      : null;

    const priorDays = projected?.days && projected.days.length > 1
      ? projected.days.slice(0, projected.days.length - 1)
      : [];

    let currentNumeric = null;
    if (metricKey === 'tokens') currentNumeric = Number.isFinite(daily.tokens) ? daily.tokens : null;
    else if (metricKey === 'speed') currentNumeric = Number.isFinite(daily.tokensPerSecond) ? daily.tokensPerSecond : null;
    else if (metricKey === 'cost') currentNumeric = Number.isFinite(daily.cost) ? daily.cost : null;
    else if (metricKey === 'cache') currentNumeric = Number.isFinite(daily.cacheHitRate) ? daily.cacheHitRate : null;
    else if (metricKey === 'calls') currentNumeric = Number.isFinite(daily.requests) ? daily.requests : null;
    else if (metricKey === 'average') currentNumeric = Number.isFinite(daily.costPerCall) ? daily.costPerCall : null;
    else if (metricKey === 'ttft') currentNumeric = liveTtftMs;
    else if (metricKey === 'task-time') currentNumeric = liveTaskMs;

    // 查看单会话时，当前 hero 值是单会话口径，不与整日 6 日均值算 delta 以防口径误导。
    const delta = !state?.session ? computeDelta(metricKey, currentNumeric, priorDays) : null;

    // 1. Header
    const header = node('div', 'mt-header');
    header.append(node('strong', 'mt-title', cfg.title), node('span', 'mt-scope', scope));

    let sampleText = '';
    if (metricKey === 'tokens') sampleText = `${formatInt(daily.requests || 0)} 次`;
    else if (metricKey === 'speed') sampleText = `${formatInt(daily.speedSamples || agg.speedBox?.count || 0)} 条有效`;
    else if (metricKey === 'cost') sampleText = `${formatInt((daily.pricedRequests || 0) + (daily.unpricedRequests || 0) || (daily.requests || 0))} 次请求`;
    else if (metricKey === 'cache') sampleText = daily.cacheDenominatorTokens > 0 ? `${formatCompactTokens(daily.cacheDenominatorTokens)} 输入` : '暂无输入';
    else if (metricKey === 'calls') sampleText = taskCount > 0 ? `共 ${formatInt(taskCount)} 任务` : `${formatInt(daily.requests || 0)} 次`;
    else if (metricKey === 'average') sampleText = `${formatInt(daily.pricedRequests || 0)} 次已定价`;
    else if (metricKey === 'ttft') sampleText = `${formatInt(liveTtftCount)} 条样本`;
    else if (metricKey === 'task-time') sampleText = `共 ${formatInt(taskCount)} 任务`;
    header.append(node('span', 'mt-sample-count', sampleText));

    // 2. Hero Row
    const hero = node('div', 'mt-hero');
    const heroValueWrap = node('div', 'mt-hero-value-wrap');
    let heroText = '—';
    let heroUnit = '';
    if (metricKey === 'tokens') {
      heroText = Number.isFinite(daily.tokens) ? formatInt(daily.tokens) : '—';
      heroUnit = 'Token';
    } else if (metricKey === 'speed') {
      heroText = Number.isFinite(daily.tokensPerSecond) ? daily.tokensPerSecond.toFixed(1) : '—';
      heroUnit = 'tok/s';
    } else if (metricKey === 'cost') {
      heroText = Number.isFinite(daily.cost) ? formatDollarsExact(daily.cost, 4) : '未定价';
      heroUnit = Number.isFinite(daily.cost) ? 'USD' : '';
    } else if (metricKey === 'cache') {
      heroText = Number.isFinite(daily.cacheHitRate) ? `${(daily.cacheHitRate * 100).toFixed(1)}%` : '—';
    } else if (metricKey === 'calls') {
      heroText = Number.isFinite(daily.requests) ? formatInt(daily.requests) : '0';
      heroUnit = '次';
    } else if (metricKey === 'average') {
      heroText = Number.isFinite(daily.costPerCall) ? formatDollarsExact(daily.costPerCall, 4) : '—';
      heroUnit = Number.isFinite(daily.costPerCall) ? 'USD/次' : '';
    } else if (metricKey === 'ttft') {
      heroText = formatDuration(liveTtftMs);
    } else if (metricKey === 'task-time') {
      heroText = formatDuration(liveTaskMs);
    }
    heroValueWrap.append(node('strong', 'mt-hero-value', heroText));
    if (heroUnit) heroValueWrap.append(node('span', 'mt-hero-unit', heroUnit));
    hero.append(heroValueWrap);

    const badges = node('div', 'mt-badges');
    if ((metricKey === 'cost' || metricKey === 'average') && state?.costError) {
      badges.append(node('span', 'mt-warn-pill', daily.cost == null ? '未读取' : '旧读数'));
    }
    if (delta) {
      badges.append(node('span', `mt-delta ${delta.toneClass}`, delta.label));
    }
    if (badges.children.length) hero.append(badges);

    const parts = [header, hero];

    // 3. Metric-Specific Composition / Distribution Visual
    if (metricKey === 'tokens') {
      const totalTokens = Math.max(0, Number(daily.tokens) || 0);
      const outputTokens = Math.max(0, Number(daily.outputTokens) || 0);
      const cacheReadTokens = Math.max(0, Number(daily.cacheReadTokens) || 0);
      const inputTokens = inputTokensOf(daily);
      const sumParts = cacheReadTokens + inputTokens + outputTokens;

      if (totalTokens > 0 || sumParts > 0) {
        const sec = node('div', 'mt-section');
        const head = node('div', 'mt-section-head');
        head.append(node('span', 'mt-section-title', 'Token 构成拆分'), node('span', 'mt-section-meta', `合计 ${formatCompactTokens(totalTokens || sumParts)}`));
        sec.append(head, renderStackBar([
          { key: 'cache', value: cacheReadTokens },
          { key: 'input', value: inputTokens },
          { key: 'output', value: outputTokens },
        ]));
        const grid = node('div', 'mt-legend-grid');
        for (const [seg, label, val] of [
          ['cache', '缓存读', cacheReadTokens],
          ['input', '新输入', inputTokens],
          ['output', '输出', outputTokens],
        ]) {
          const card = node('div', 'mt-legend-card');
          const lbl = node('span', 'mt-legend-label');
          const dot = node('i', 'mt-dot');
          dot.dataset.seg = seg;
          lbl.append(dot, node('span', '', label));
          card.append(lbl, node('strong', 'mt-legend-val', formatCompactTokens(val)), node('span', 'mt-legend-pct', formatPct(val, sumParts)));
          grid.append(card);
        }
        sec.append(grid);
        parts.push(sec);
      } else {
        const sec = node('div', 'mt-section');
        sec.append(node('div', 'mt-empty', '当前范围暂无 Token 记录。'));
        parts.push(sec);
      }
    } else if (metricKey === 'speed') {
      if (agg.speedBox) {
        const sec = node('div', 'mt-section');
        sec.append(renderBoxPlot(agg.speedBox, v => `${v.toFixed(1)}`, { q1Label: 'Q1', meanLabel: '盒内均值 (TPS)', q3Label: 'Q3' }));
        parts.push(sec);
      } else if (!Number.isFinite(daily.tokensPerSecond)) {
        const sec = node('div', 'mt-section');
        sec.append(node('div', 'mt-empty', '暂无有效的输出速度样本。'));
        parts.push(sec);
      }
      const speedModels = agg.models
        .filter(m => Number.isFinite(m.speedMean) && m.speedMean > 0)
        .sort((a, b) => b.speedMean - a.speedMean || b.tokens - a.tokens)
        .slice(0, 3)
        .map(m => ({
          name: m.name,
          value: m.speedMean,
          valueText: formatTps(m.speedMean),
          subText: m.speedCount > 0 ? `· ${m.speedCount}条` : '',
        }));
      const topSection = renderTopModels('Top 3 模型输出速度', speedModels);
      if (topSection) parts.push(topSection);
    } else if (metricKey === 'cost') {
      const priced = Math.max(0, Number(daily.pricedRequests) || 0);
      const unpriced = Math.max(0, Number(daily.unpricedRequests) || 0);
      const covTotal = priced + unpriced;
      if (covTotal > 0) {
        const sec = node('div', 'mt-section');
        const head = node('div', 'mt-section-head');
        head.append(node('span', 'mt-section-title', '定价覆盖率'), node('span', 'mt-section-meta', formatPct(priced, covTotal)));
        sec.append(head, renderStackBar([
          { key: 'priced', value: priced },
          { key: 'unpriced', value: unpriced },
        ]));
        const inline = node('div', 'mt-inline-legend');
        for (const [seg, label, cnt] of [
          ['priced', '已定价', priced],
          ['unpriced', '未定价', unpriced],
        ]) {
          const item = node('span', 'mt-inline-item');
          const dot = node('i', 'mt-dot');
          dot.dataset.seg = seg;
          item.append(dot, node('span', '', `${label} `), node('strong', '', `${formatInt(cnt)} 次`));
          inline.append(item);
        }
        sec.append(inline);
        parts.push(sec);
      } else {
        const sec = node('div', 'mt-section');
        sec.append(node('div', 'mt-empty', '等待 Magpie 费用或模型定价数据。'));
        parts.push(sec);
      }

      const costModels = agg.models
        .filter(m => Number.isFinite(m.estCost) && m.estCost > 0)
        .sort((a, b) => b.estCost - a.estCost || b.tokens - a.tokens);
      if (costModels.length) {
        const estSum = costModels.reduce((sum, m) => sum + m.estCost, 0);
        const anyEst = costModels.some(m => m.costIsEstimated);
        const topCost = costModels.slice(0, 3).map(m => ({
          name: m.name,
          value: m.estCost,
          valueText: formatDollarsCompact(m.estCost),
          subText: `(${formatPct(m.estCost, estSum)})`,
        }));
        const topSection = renderTopModels(anyEst ? 'Top 3 模型估算费用占比' : 'Top 3 模型费用占比', topCost, { maxVal: costModels[0].estCost });
        if (topSection) parts.push(topSection);
      } else if (agg.models.length) {
        const fallbackModels = [...agg.models]
          .filter(m => (m.priced || m.requests) > 0)
          .sort((a, b) => (b.priced || b.requests) - (a.priced || a.requests))
          .slice(0, 3)
          .map(m => ({
            name: m.name,
            value: m.priced || m.requests,
            valueText: `${formatInt(m.priced || m.requests)} 次`,
            subText: m.priced > 0 ? '已定价' : '调用',
          }));
        const topSection = renderTopModels('主要模型调用分布', fallbackModels, { metaText: '暂无分模型单价' });
        if (topSection) parts.push(topSection);
      }
    } else if (metricKey === 'cache') {
      const cacheRead = Math.max(0, Number(daily.cacheReadTokens) || 0);
      const cacheDenom = Math.max(0, Number(daily.cacheDenominatorTokens) || 0);
      const freshInput = cacheDenom > 0 ? Math.max(0, cacheDenom - cacheRead) : inputTokensOf(daily);
      const denom = cacheRead + freshInput;
      if (denom > 0) {
        const sec = node('div', 'mt-section');
        const head = node('div', 'mt-section-head');
        head.append(node('span', 'mt-section-title', '输入缓存构成'), node('span', 'mt-section-meta', `总输入 ${formatCompactTokens(denom)}`));
        sec.append(head, renderStackBar([
          { key: 'cache', value: cacheRead },
          { key: 'input', value: freshInput },
        ]));
        const grid = node('div', 'mt-legend-grid cols-2');
        for (const [seg, label, val] of [
          ['cache', '缓存命中', cacheRead],
          ['input', '新输入', freshInput],
        ]) {
          const card = node('div', 'mt-legend-card');
          const lbl = node('span', 'mt-legend-label');
          const dot = node('i', 'mt-dot');
          dot.dataset.seg = seg;
          lbl.append(dot, node('span', '', label));
          card.append(lbl, node('strong', 'mt-legend-val', formatCompactTokens(val)), node('span', 'mt-legend-pct', formatPct(val, denom)));
          grid.append(card);
        }
        sec.append(grid);
        parts.push(sec);
      } else {
        const sec = node('div', 'mt-section');
        sec.append(node('div', 'mt-empty', '暂无有效缓存输入记录。'));
        parts.push(sec);
      }
      const cacheModels = agg.models
        .filter(m => Number.isFinite(m.cacheRate) && m.cacheDenominatorTokens > 0)
        .sort((a, b) => b.cacheRate - a.cacheRate || b.cacheDenominatorTokens - a.cacheDenominatorTokens)
        .slice(0, 3)
        .map(m => ({
          name: m.name,
          value: m.cacheRate,
          valueText: `${(m.cacheRate * 100).toFixed(1)}%`,
          subText: `· ${formatCompactTokens(m.cacheReadTokens)}`,
        }));
      const topSection = renderTopModels('Top 3 模型缓存命中率', cacheModels, { maxVal: 1 });
      if (topSection) parts.push(topSection);
    } else if (metricKey === 'calls') {
      const { success, recovered, failed, cancelled } = agg.outcomes;
      const outTotal = success + recovered + failed + cancelled;
      const sec = node('div', 'mt-section');
      if (outTotal > 0) {
        const head = node('div', 'mt-section-head');
        const okRate = formatPct(success + recovered, outTotal);
        head.append(node('span', 'mt-section-title', '调用结果分布'), node('span', 'mt-section-meta', `成功率 ${okRate}`));
        sec.append(head, renderStackBar([
          { key: 'success', value: success },
          { key: 'recovered', value: recovered },
          { key: 'failed', value: failed },
          { key: 'cancelled', value: cancelled },
        ]));
        const inline = node('div', 'mt-inline-legend');
        const items = [
          ['success', '成功', success],
          ['recovered', '重试恢复', recovered],
          ['failed', '失败', failed],
          ['cancelled', '取消', cancelled],
        ];
        for (const [seg, label, val] of items) {
          if (val <= 0 && seg !== 'success') continue;
          const item = node('span', 'mt-inline-item');
          const dot = node('i', 'mt-dot');
          dot.dataset.seg = seg;
          item.append(dot, node('span', '', `${label} `), node('strong', '', formatInt(val)));
          inline.append(item);
        }
        sec.append(inline);
      } else {
        sec.append(node('div', 'mt-empty', '当前范围暂无调用结果明细。'));
      }

      const chips = node('div', 'mt-chips');
      const turnsPerTask = taskCount > 0 && daily.requests > 0 ? `${(daily.requests / taskCount).toFixed(1)} 次/任务` : '—';
      const successRate = outTotal > 0 ? formatPct(success + recovered, outTotal) : '—';
      for (const [label, val, tone] of [
        ['单任务均调用轮次', turnsPerTask, true],
        ['请求成功率', successRate, false],
      ]) {
        const chip = node('div', 'mt-chip');
        chip.append(node('span', 'mt-chip-label', label), node('strong', `mt-chip-value${tone ? ' is-tone' : ''}`, val));
        chips.append(chip);
      }
      sec.append(chips);
      parts.push(sec);
    } else if (metricKey === 'average') {
      const sec = node('div', 'mt-section');
      const chips = node('div', 'mt-chips');
      const perCall = Number.isFinite(daily.costPerCall) ? `${formatDollarsExact(daily.costPerCall, 4)} /次` : '—';
      const perTaskNum = Number.isFinite(daily.cost) && taskCount > 0 ? daily.cost / taskCount : null;
      const perTask = perTaskNum !== null ? `${formatDollarsCompact(perTaskNum)} /任务` : '—';
      for (const [label, val, tone] of [
        ['均次费用', perCall, true],
        ['单任务均费用', perTask, false],
      ]) {
        const chip = node('div', 'mt-chip');
        chip.append(node('span', 'mt-chip-label', label), node('strong', `mt-chip-value${tone ? ' is-tone' : ''}`, val));
        chips.append(chip);
      }
      sec.append(chips);
      parts.push(sec);

      const avgModels = agg.models
        .filter(m => Number.isFinite(m.costPerCall) && m.costPerCall > 0)
        .sort((a, b) => b.costPerCall - a.costPerCall || b.requests - a.requests)
        .slice(0, 3)
        .map(m => ({
          name: m.name,
          value: m.costPerCall,
          valueText: `${formatDollarsExact(m.costPerCall, 4)}/次`,
          subText: `· ${formatInt(m.priced || m.requests)}次`,
        }));
      const topSection = renderTopModels('Top 3 高均次费用模型', avgModels);
      if (topSection) parts.push(topSection);
      else if (!Number.isFinite(daily.costPerCall)) {
        const emptySec = node('div', 'mt-section');
        emptySec.append(node('div', 'mt-empty', '暂无可用的已定价调用，等待费用读数。'));
        parts.push(emptySec);
      }
    } else if (metricKey === 'ttft') {
      if (agg.ttftBox) {
        const sec = node('div', 'mt-section');
        sec.append(renderBoxPlot(agg.ttftBox, formatDuration, { q1Label: 'Q1', meanLabel: '盒内均值', q3Label: 'Q3' }));
        parts.push(sec);
      } else if (liveTtftMs === null) {
        const sec = node('div', 'mt-section');
        sec.append(node('div', 'mt-empty', '暂无经网关测量的首响样本（本地直采日志不含首响时间戳）。'));
        parts.push(sec);
      }
      const ttftModels = agg.models
        .filter(m => Number.isFinite(m.ttftMean) && m.ttftMean >= 0 && m.ttftCount > 0)
        .sort((a, b) => b.ttftMean - a.ttftMean || b.ttftCount - a.ttftCount)
        .slice(0, 3)
        .map(m => ({
          name: m.name,
          value: m.ttftMean,
          valueText: formatDuration(m.ttftMean),
          subText: `· ${m.ttftCount}条`,
        }));
      const topSection = renderTopModels('Top 3 模型 TTFT 延迟', ttftModels);
      if (topSection) parts.push(topSection);
    } else if (metricKey === 'task-time') {
      if (liveTaskMs !== null && liveTaskMs > 0) {
        if (liveTaskModelMs !== null && liveTaskModelMs >= 0) {
          const modelPart = Math.min(liveTaskMs, Math.max(0, liveTaskModelMs));
          const waitPart = Math.max(0, liveTaskMs - modelPart);
          const splitSec = node('div', 'mt-section');
          const head = node('div', 'mt-section-head');
          head.append(node('span', 'mt-section-title', '耗时构成拆分'), node('span', 'mt-section-meta', `均耗时 ${formatDuration(liveTaskMs)}`));
          splitSec.append(head, renderStackBar([
            { key: 'model', value: modelPart },
            { key: 'wait', value: waitPart },
          ]));
          const grid = node('div', 'mt-legend-grid cols-2');
          for (const [seg, label, val] of [
            ['model', '纯模型净耗时', modelPart],
            ['wait', '工具与等待', waitPart],
          ]) {
            const card = node('div', 'mt-legend-card');
            const lbl = node('span', 'mt-legend-label');
            const dot = node('i', 'mt-dot');
            dot.dataset.seg = seg;
            lbl.append(dot, node('span', '', label));
            card.append(lbl, node('strong', 'mt-legend-val', formatDuration(val)), node('span', 'mt-legend-pct', formatPct(val, liveTaskMs)));
            grid.append(card);
          }
          splitSec.append(grid);
          parts.push(splitSec);
        }
        if (agg.taskBox) {
          const boxSec = node('div', 'mt-section');
          boxSec.append(renderTaskBoxPlot(agg.taskBox));
          parts.push(boxSec);
        }
      } else {
        const sec = node('div', 'mt-section');
        sec.append(node('div', 'mt-empty', '暂无已完成的单任务耗时样本。'));
        parts.push(sec);
      }
      const taskModels = agg.models
        .filter(m => Number.isFinite(m.taskMean) && m.taskMean > 0)
        .sort((a, b) => b.taskMean - a.taskMean || b.taskCount - a.taskCount)
        .slice(0, 3)
        .map(m => ({
          name: m.name,
          value: m.taskMean,
          valueText: formatDuration(m.taskMean),
          subText: m.taskCount > 0 ? `· ${m.taskCount}任务` : '',
        }));
      const topSection = renderTopModels('Top 3 模型单任务耗时', taskModels);
      if (topSection) parts.push(topSection);
    }

    // 4. 7-Day Mini Trend Sparkline
    const sparkSec = renderSparklineSection(metricKey, recentEntry, projected, delta, state);
    if (sparkSec) parts.push(sparkSec);

    // 5. Footer
    const footer = node('div', 'mt-footer');
    footer.append(
      node('span', 'mt-footer-note', cfg.note),
      node('span', 'mt-footer-hint', '双击打开用量详情'),
    );
    parts.push(footer);

    return parts;
  }

  // Controller state
  const tooltip = typeof document !== 'undefined' ? document.getElementById('metric-tooltip') : null;
  const triggers = new Map();
  if (typeof document !== 'undefined') {
    for (const key of METRIC_KEYS) {
      const el = document.getElementById(METRICS[key].id);
      if (el) triggers.set(key, el);
    }
  }

  let currentState = null;
  let activeKey = null;
  let showTimer = 0;
  let hideTimer = 0;
  let prefetchTimer = 0;
  let prefetchedOnce = false;
  let sourceGeneration = 0;
  const recentCache = new Map();
  const recentPending = new Map();

  const cacheKeyFor = date => `${date}|${sourceGeneration}`;

  function getRecentEntry(date) {
    if (!date) return null;
    return recentCache.get(cacheKeyFor(date)) || null;
  }

  function fetchRecentDays(date) {
    if (!date) return Promise.resolve(null);
    const isPreview = Boolean(window.HudData?.preview);
    if (isPreview && typeof window.hudRecentDaysPreviewQuery !== 'function') {
      return Promise.resolve(null);
    }
    if (!isPreview && typeof window.HudData?.invoke !== 'function') {
      return Promise.resolve(null);
    }

    const key = cacheKeyFor(date);
    const cached = recentCache.get(key);
    const now = Date.now();
    if (cached) {
      if (cached.status === 'ready' && now - cached.at < CACHE_TTL_MS) return Promise.resolve(cached.data);
      if (cached.status === 'error' && now - cached.at < ERROR_RETRY_MS) return Promise.resolve(null);
    }
    if (recentPending.has(key)) return recentPending.get(key);

    recentCache.set(key, { status: 'loading', data: cached?.data || null, at: now });
    const reqGen = sourceGeneration;
    const task = Promise.resolve().then(() => (
      isPreview
        ? window.hudRecentDaysPreviewQuery(date, 7)
        : window.HudData.invoke('query_recent_days', { date, days: 7 })
    )).then(data => {
      if (reqGen !== sourceGeneration) return null;
      if (data && Array.isArray(data.days)) {
        recentCache.set(key, { status: 'ready', data, at: Date.now() });
        if (recentCache.size > 16) recentCache.delete(recentCache.keys().next().value);
        if (activeKey && tooltip && !tooltip.hidden && currentState?.date === date) {
          renderActive();
          positionTooltip();
        }
        return data;
      }
      recentCache.set(key, { status: 'error', data: cached?.data || null, at: Date.now() });
      if (activeKey && tooltip && !tooltip.hidden && currentState?.date === date) {
        renderActive();
        positionTooltip();
      }
      return null;
    }).catch(() => {
      if (reqGen !== sourceGeneration) return null;
      recentCache.set(key, { status: 'error', data: cached?.data || null, at: Date.now() });
      if (activeKey && tooltip && !tooltip.hidden && currentState?.date === date) {
        renderActive();
        positionTooltip();
      }
      return null;
    }).finally(() => {
      recentPending.delete(key);
    });

    recentPending.set(key, task);
    return task;
  }

  function positionTooltip() {
    if (!tooltip || tooltip.hidden || !activeKey) return;
    const trigger = triggers.get(activeKey);
    if (!trigger) return;
    const anchor = trigger.getBoundingClientRect();
    const width = tooltip.offsetWidth || 318;
    const height = tooltip.offsetHeight || 240;
    const vw = typeof innerWidth === 'number' ? innerWidth : 1000;
    const vh = typeof innerHeight === 'number' ? innerHeight : 800;

    let left = anchor.right + 10;
    let top = anchor.top - 8;

    if (left + width > vw - 8) {
      if (anchor.left - width - 10 >= 8) {
        left = anchor.left - width - 10;
      } else {
        left = anchor.left;
        const belowTop = anchor.bottom + 8;
        if (belowTop + height <= vh - 8) {
          top = belowTop;
        } else if (anchor.top - height - 8 >= 8) {
          top = anchor.top - height - 8;
        } else {
          top = belowTop;
        }
      }
    }

    left = clamp(left, 8, Math.max(8, vw - width - 8));
    top = clamp(top, 8, Math.max(8, vh - height - 8));
    tooltip.style.left = `${Math.round(left)}px`;
    tooltip.style.top = `${Math.round(top)}px`;
  }

  function renderActive() {
    if (!tooltip || !activeKey || !currentState) return;
    const scroll = tooltip.scrollTop || 0;
    tooltip.dataset.metric = activeKey;
    const recentEntry = getRecentEntry(currentState.date);
    const parts = buildMetricContent(activeKey, currentState, recentEntry);
    tooltip.replaceChildren(...parts);
    tooltip.scrollTop = scroll;
  }

  function hide() {
    clearTimeout(showTimer);
    showTimer = 0;
    clearTimeout(hideTimer);
    hideTimer = 0;
    if (activeKey) {
      triggers.get(activeKey)?.removeAttribute('aria-describedby');
    }
    activeKey = null;
    if (tooltip) tooltip.hidden = true;
  }

  function show(metricKey, immediate = false) {
    if (!tooltip || !METRICS[metricKey] || !currentState) return;
    clearTimeout(showTimer);
    showTimer = 0;
    clearTimeout(hideTimer);
    hideTimer = 0;

    // 悬停时如果尚未预取，立即触发 7 日数据拉取。
    if (currentState.date) {
      clearTimeout(prefetchTimer);
      prefetchTimer = 0;
      fetchRecentDays(currentState.date);
    }

    const openNow = () => {
      const trigger = triggers.get(metricKey);
      if (!trigger || trigger.isConnected === false || !currentState) return;
      if (activeKey && activeKey !== metricKey) {
        triggers.get(activeKey)?.removeAttribute('aria-describedby');
        tooltip.scrollTop = 0;
      }
      if (typeof window !== 'undefined' && typeof window.dispatchEvent === 'function' && typeof CustomEvent === 'function') {
        window.dispatchEvent(new CustomEvent('hud-close-tooltips', { detail: { except: 'metric' } }));
      }
      activeKey = metricKey;
      renderActive();
      tooltip.hidden = false;
      trigger.setAttribute('aria-describedby', 'metric-tooltip');
      positionTooltip();
    };

    if (immediate || !tooltip.hidden) openNow();
    else showTimer = setTimeout(openNow, SHOW_DELAY_MS);
  }

  function scheduleHide() {
    clearTimeout(showTimer);
    showTimer = 0;
    clearTimeout(hideTimer);
    hideTimer = setTimeout(() => {
      hideTimer = 0;
      const hoveringTooltip = Boolean(tooltip?.matches?.(':hover'));
      const activeTrigger = activeKey ? triggers.get(activeKey) : null;
      const hoveringTrigger = Boolean(activeTrigger?.matches?.(':hover, :focus'));
      if (!hoveringTooltip && !hoveringTrigger) hide();
    }, HIDE_DELAY_MS);
  }

  function reset() {
    sourceGeneration += 1;
    recentCache.clear();
    recentPending.clear();
    clearTimeout(prefetchTimer);
    prefetchTimer = 0;
    prefetchedOnce = false;
    hide();
  }

  function update(nextState) {
    if (!nextState || typeof nextState !== 'object') return;
    const prevDate = currentState?.date || '';
    currentState = nextState;

    if (nextState.date && !prefetchedOnce && !window.HudData?.preview) {
      prefetchedOnce = true;
      clearTimeout(prefetchTimer);
      prefetchTimer = setTimeout(() => {
        prefetchTimer = 0;
        if (currentState?.date) fetchRecentDays(currentState.date);
      }, PREFETCH_DELAY_MS);
    } else if (nextState.date && nextState.date !== prevDate && activeKey && tooltip && !tooltip.hidden) {
      fetchRecentDays(nextState.date);
    }

    if (activeKey && tooltip && !tooltip.hidden) {
      renderActive();
      positionTooltip();
    }
  }

  if (tooltip && typeof document !== 'undefined') {
    for (const [key, trigger] of triggers.entries()) {
      trigger.addEventListener('pointerenter', () => show(key, false));
      trigger.addEventListener('pointerleave', scheduleHide);
      trigger.addEventListener('focusin', () => show(key, true));
      trigger.addEventListener('focusout', scheduleHide);
      trigger.addEventListener('dblclick', hide);
    }
    tooltip.addEventListener('pointerenter', () => {
      clearTimeout(hideTimer);
      hideTimer = 0;
    });
    tooltip.addEventListener('pointerleave', scheduleHide);
    document.addEventListener('keydown', event => {
      if (event.key === 'Escape') hide();
    });
    document.addEventListener('pointerdown', event => {
      if (!tooltip || tooltip.hidden) return;
      const target = event.target;
      if (tooltip.contains?.(target)) return;
      if (target?.closest?.('.metric')) return;
      hide();
    });
    document.addEventListener('scroll', event => {
      if (!tooltip || tooltip.hidden) return;
      if (!tooltip.contains?.(event.target)) hide();
    }, true);
    window.addEventListener?.('blur', hide);
    window.addEventListener?.('resize', positionTooltip);
    window.addEventListener?.('hud-close-tooltips', event => {
      if (event?.detail?.except !== 'metric') hide();
    });
    window.HudData?.listen?.('source-change', reset);
  }

  const api = {
    renderTaskBoxPlot,
    update,
    show,
    hide,
    reset,
    _internal: {
      METRICS,
      inputTokensOf,
      computeBoxStats,
      aggregateModels,
      extractDayValue,
      projectRecentDays,
      computeDelta,
      buildMetricContent,
      fetchRecentDays,
      getRecentEntry,
    },
  };

  if (typeof module !== 'undefined') module.exports = api;
  if (typeof window !== 'undefined') window.hudMetricTooltip = api;
})();
