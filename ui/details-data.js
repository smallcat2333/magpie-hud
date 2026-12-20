'use strict';

(() => {
  const costIndexes = new WeakMap();
  function costIndex(costs) {
    if (!costIndexes.has(costs)) {
      const index = new Map();
      for (const group of costs) for (const id of group.rowIds) index.set(id, group);
      costIndexes.set(costs, index);
    }
    return costIndexes.get(costs);
  }
  function aggregate(rows, costs = []) {
    const result = { calls: rows.length, tokens: 0, input: 0, output: 0, cacheRead: 0,
      generation: 0, speedOutput: 0, samples: 0, priced: 0, cost: null,
      success: 0, failed: 0, cancelled: 0, unknown: 0 };
    const index = costs.length ? costIndex(costs) : null;
    const ids = index ? new Set() : null;
    const candidates = index ? new Set() : null;
    for (let i = 0; i < rows.length; i++) {
      const row = rows[i];
      result.tokens += row.tokens; result.input += row.input; result.output += row.output; result.cacheRead += row.cacheRead;
      result[row.outcome in result ? row.outcome : 'unknown'] += 1;
      if (row.generationMs > 0) { result.generation += row.generationMs; result.speedOutput += row.output; result.samples++; }
      if (index) {
        ids.add(row.id);
        const group = index.get(row.id);
        if (group) candidates.add(group);
      }
    }
    if (candidates) {
      for (const group of candidates) {
        const list = group.rowIds;
        if (list.length === 1) {
          result.cost = (result.cost ?? 0) + group.cost;
          result.priced += group.priced;
        } else if (list.length > 1) {
          let all = true;
          for (let j = 0; j < list.length; j++) if (!ids.has(list[j])) { all = false; break; }
          if (all) {
            result.cost = (result.cost ?? 0) + group.cost;
            result.priced += group.priced;
          }
        }
      }
    }
    if (!rows.length) result.cost = 0;
    result.speed = result.generation ? result.speedOutput * 1000 / result.generation : null;
    result.cache = result.input + result.cacheRead ? 100 * result.cacheRead / (result.input + result.cacheRead) : null;
    result.average = result.priced ? result.cost / result.priced : null;
    return result;
  }
  function group(rows, key, costs) {
    const bins = new Map();
    for (let i = 0; i < rows.length; i++) {
      const row = rows[i];
      const k = key(row);
      let list = bins.get(k);
      if (!list) { list = []; bins.set(k, list); }
      list.push(row);
    }
    const out = [];
    for (const [k, members] of bins) out.push({ key: k, rows: members, stats: aggregate(members, costs) });
    return out;
  }
  function cycleMatch(cycle, row) {
    if (row.provider !== cycle.provider || !(row.timestamp >= cycle.start && row.timestamp < cycle.end)) return false;
    if (!cycle.localSource) return !row.localSource && row.account === cycle.account;
    if (!row.localSource) return false;
    if (cycle.modelPool == null) return true;
    const thirdParty = /^(claude|gpt|o1|o3|o4|codex)/i.test(row.model);
    return cycle.modelPool === 'claude-gpt' ? thirdParty : cycle.modelPool === 'gemini' && !thirdParty;
  }
  function cycleVisible(cycle, filters) {
    if (filters.provider.size && !filters.provider.has(cycle.provider)) return false;
    if (!filters.accountKey.size) return true;
    const accounts = !cycle.localSource ? [cycle.account]
      : cycle.provider === 'codex' ? ['ChatGPT', 'Codex Desktop', 'Codex CLI', 'Codex VS Code', 'Codex']
      : ['Antigravity Desktop', 'Antigravity CLI'];
    return accounts.some(account => filters.accountKey.has(JSON.stringify([cycle.provider, account])));
  }
  function cycleEstimate(remaining, stats) {
    const used = remaining == null ? null : Math.min(100, Math.max(0, 100 - remaining));
    const estimate = stats && stats.cost != null && used >= 1 ? stats.cost * 100 / used : null;
    return {used, estimate};
  }
  function filter(rows, filters, session = '', cycle = null) {
    const activeFilters = Object.entries(filters).filter(([, values]) => values.size > 0);
    return rows.filter(r => {
      if (session && r.session !== session) return false;
      for (let i = 0; i < activeFilters.length; i++) {
        const [field, values] = activeFilters[i];
        if (field === 'sourceKey' && values.has('harness:' + r.agent)) continue;
        if (!values.has(r[field])) return false;
      }
      return !cycle || cycleMatch(cycle, r);
    });
  }
  function requestPage(rows, costs = [], { metric = 'tokens', sort = 'time', descending = true, page = 0, pageSize = 30 } = {}) {
    const key = sort === 'value' ? metric : sort;
    const prices = (key === 'cost' || key === 'average') ? costIndex(costs) : null;
    const value = row => {
      if (key === 'time' || key === 'label') return row.timestamp;
      if (key === 'calls') return 1;
      if (key === 'speed') return row.generationMs > 0 ? row.output * 1000 / row.generationMs : null;
      if (key === 'cache') return row.input + row.cacheRead > 0 ? row.cacheRead * 100 / (row.input + row.cacheRead) : null;
      if (key === 'cost' || key === 'average') {
        const group = prices.get(row.id);
        if (!group || group.rowIds.length !== 1) return null;
        return key === 'average' ? (group.priced ? group.cost / group.priced : null) : group.cost;
      }
      return row[key];
    };
    const ordered = rows.map(row => ({ row, value: value(row) }));
    ordered.sort((a,b) => {
      if (a.value == null) return b.value == null ? 0 : 1;
      if (b.value == null) return -1;
      const comparison = typeof a.value === 'string' ? a.value.localeCompare(b.value, 'zh-CN') : a.value - b.value;
      return descending ? -comparison : comparison;
    });
    const selected = Math.max(0, Math.min(page, Math.max(0, Math.ceil(rows.length / pageSize) - 1)));
    return { rows: ordered.slice(selected * pageSize, (selected + 1) * pageSize).map(entry => entry.row), page: selected, total: rows.length };
  }
  const api = { aggregate, group, filter, requestPage, cycleVisible, cycleEstimate };
  if (typeof module !== 'undefined') module.exports = api;
  else window.usageDetailsData = api;
})();
