'use strict';

(() => {
  const normalize = value => String(value || '').trim().toLowerCase().replace(/[\s_-]/g, '');
  const validPath = value => typeof value === 'string' && /^icons\/[a-z0-9][a-z0-9_-]*\.(svg|png|webp)$/i.test(value);
  const rules = new Map();
  const names = new Map();
  let fallback = 'icons/robot.svg';
  const ready = fetch('source-icons.json').then(response => {
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    return response.json();
  }).then(config => {
    if (config.version !== 1 || !Array.isArray(config.rules)) throw new Error('图标规则格式无效');
    if (validPath(config.fallback)) fallback = config.fallback;
    for (const rule of config.rules) {
      if (!validPath(rule?.icon) || !Array.isArray(rule?.agents)) continue;
      for (const agent of rule.agents) {
        if (typeof agent !== 'string' || !normalize(agent) || rules.has(normalize(agent))) continue;
        rules.set(normalize(agent), rule.icon);
        names.set(normalize(agent), rule.agents[0]);
      }
    }
  }).catch(error => console.warn('来源图标规则读取失败，使用默认机器人', error));
  const name = value => {
    const raw = String(value || '').trim();
    if (!raw || raw === 'Agent 未提供') return '未知客户端';
    return names.get(normalize(raw.replace(/\/\d.*$/, ''))) || raw;
  };
  window.hudSourceIcons = { ready, name, match: agent => rules.get(normalize(name(agent))), fallback: () => fallback };
})();
