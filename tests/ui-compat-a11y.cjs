'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
const uiDir = path.join(root, 'ui');

for (const file of fs.readdirSync(uiDir).filter(name => name.endsWith('.js')).sort()) {
  const src = fs.readFileSync(path.join(uiDir, file), 'utf8');
  assert.equal(/\.\s*at\s*\(/.test(src), false, `ui/${file} 不应依赖 Array.prototype.at()`);
  assert.equal(/\.\s*findLastIndex\s*\(/.test(src), false, `ui/${file} 不应依赖 Array.prototype.findLastIndex()`);
}
for (const file of fs.readdirSync(uiDir).filter(name => name.endsWith('.css')).sort()) {
  const css = fs.readFileSync(path.join(uiDir, file), 'utf8');
  assert.equal(/:has\s*\(/.test(css), false, `ui/${file} 不应依赖 :has() 选择器`);
}

const indexHtml = fs.readFileSync(path.join(uiDir, 'index.html'), 'utf8');
for (const id of ['tokens-metric', 'speed-metric', 'cost-metric', 'cache-metric', 'calls-metric', 'average-metric', 'ttft-metric', 'task-time-metric']) {
  const pattern = new RegExp(`id="${id}"[^>]*role="button"[^>]*tabindex="0"`);
  assert.ok(pattern.test(indexHtml), `ui/index.html 中 #${id} 必须具备 role="button" 和 tabindex="0"`);
}

const hudJs = fs.readFileSync(path.join(uiDir, 'hud.js'), 'utf8');
assert.equal(/button\.setAttribute\('role',\s*'listitem'\)/.test(hudJs), false, '路由卡 button 不应被覆写为 role="listitem"');
assert.ok(/group\.setAttribute\('role',\s*'listitem'\)/.test(hudJs), 'session-group 应作为 role="list" 下的 listitem');
assert.ok(/aria-activedescendant/.test(hudJs), 'Agent 选择器应同步 aria-activedescendant');
assert.ok(/event\.key === 'Enter' \|\| event\.key === ' '/.test(hudJs), '指标容器键盘操作应同时支持 Enter 与 Space');
const updateCardBlock = hudJs.match(/function updateCardInPlace\([\s\S]*?\n  \}/)?.[0] || '';
assert.ok(updateCardBlock, 'ui/hud.js 应存在 updateCardInPlace');
assert.equal(/\b(?:button|metrics|clock)\.title\s*=/.test(updateCardBlock), false, 'updateCardInPlace 不应给已绑定请求履历卡片的路由卡重新写入原生 title');
const hourlyJs = fs.readFileSync(path.join(uiDir, 'hourly.js'), 'utf8');
assert.equal(/\bplot\.title\s*=/.test(hourlyJs), false, 'hourly.js 已有自定义浮窗，不应设置 plot.title');
const datesJs = fs.readFileSync(path.join(uiDir, 'dates.js'), 'utf8');
assert.equal(/\b(?:button|daysGrid)\.title\s*=/.test(datesJs), false, 'dates.js 日历已有实时读数条，不应重复设置日期格子与网格原生 title');

const hudCss = fs.readFileSync(path.join(uiDir, 'hud.css'), 'utf8');
const reducedLine = hudCss.split(/\r?\n/).find(line => line.includes('@media(prefers-reduced-motion:reduce)')) || '';
assert.ok(
  reducedLine.includes('.branch.running') && reducedLine.includes('animation:none!important'),
  'prefers-reduced-motion 应降级持续流动连线动画'
);
assert.ok(
  reducedLine.includes('.request-spinner') && reducedLine.includes('animation:none!important'),
  'prefers-reduced-motion 应降级加载旋转动画'
);

const historyJs = fs.readFileSync(path.join(uiDir, 'history.js'), 'utf8');
assert.ok(historyJs.includes('coveredStartDate') && historyJs.includes('scanBudgetBytes'), 'history.js 应读取实际覆盖日期与扫描预算');

console.log('ui-compat-a11y: WebKit compatibility, ARIA semantics, reduced-motion, and history coverage passed.');
