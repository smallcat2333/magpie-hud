'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function loadFormatter() {
  const hudSource = fs.readFileSync(path.join(__dirname, '../ui/hud.js'), 'utf8');
  const iconMatch = hudSource.match(/function modelIcon\(model\)\s*\{[\s\S]*?\n  \}/);
  assert.ok(iconMatch, 'modelIcon should exist in ui/hud.js');

  class FakeElement {
    constructor(tag) {
      this.tagName = tag;
      this.className = '';
      this.dataset = {};
      this.attrs = {};
      this.children = [];
      this.textContent = '';
      this.title = '';
    }
    setAttribute(name, value) { this.attrs[name] = value; }
    append(...nodes) { this.children.push(...nodes); }
  }

  const window = {};
  const context = vm.createContext({
    window,
    document: { createElement: tag => new FakeElement(tag) },
  });
  window.hudModelIcon = vm.runInContext(`(${iconMatch[0]})`, context);
  vm.runInContext(fs.readFileSync(path.join(__dirname, '../ui/model-format.js'), 'utf8'), context);
  return { F: window.hudModelFormat, icon: window.hudModelIcon };
}

const { F, icon } = loadFormatter();

// 1. 简化模型名：剥离冗余品牌前缀、末尾 8 位日期、中转前缀与 Gemini 元素代次数字（如 4-neon -> neon）
const shortCases = [
  ['gemini-4-neon', 'neon'],
  ['gemini-4-carbon', 'carbon'],
  ['gemini-4-hydrogen', 'hydrogen'],
  ['gemini-4-hydrogen-tiered', 'hydrogen-tiered'],
  ['gemini-4-argon', 'argon'],
  ['gemini-helium', 'helium'],
  ['gemini-neon', 'neon'],
  ['google/gemini-4-neon', 'neon'],
  ['gemini-2.5-pro', '2.5-pro'],
  ['gemini-3.5-flash', '3.5-flash'],
  ['gemini-pro-orchestrator-neon', 'pro-orchestrator-neon'],
  ['gpt-6.2-sol', '6.2-sol'],
  ['gpt-5.4', '5.4'],
  ['o3', 'o3'],
  ['o4-mini', 'o4-mini'],
  ['claude-fable-5-2', 'fable-5-2'],
  ['claude-opus-4-6-20260205', 'opus-4-6'],
  ['claude-sonnet-4-5-20250929', 'sonnet-4-5'],
  ['deepseek-v4.1-flash', 'v4.1-flash'],
  ['deepseek-r1-20250528', 'r1'],
  ['muse-ember-1.1', 'ember-1.1'],
  ['opencode-go-muse-ember-1.1', 'ember-1.1'],
  ['opencode-go-gemini-4-neon', 'neon'],
  ['magpie/opencode-go/gpt-5.4', '5.4'],
  ['qwen3-coder', '3-coder'],
  ['其他', '其他'],
  ['服务模型未提供', '服务模型未提供'],
  ['正在选路', '正在选路'],
];

for (const [input, expected] of shortCases) {
  assert.equal(F.shortName(input), expected, `shortName(${JSON.stringify(input)})`);
  assert.equal(F.displayName(input), expected, `displayName(${JSON.stringify(input)})`);
}

// 纯品牌名 shortName 返回空串，displayName 回退原文避免界面留白
assert.equal(F.shortName('gemini', 'gemini-color'), '');
assert.equal(F.displayName('gemini', 'gemini-color'), 'gemini');

// 连字符形态中转前缀也识别实际模型品牌图标
assert.equal(icon('opencode-go-gemini-4-neon'), 'gemini-color');
assert.equal(icon('opencode-go-muse-ember-1.1'), 'muse-color');

// 2. Google 元素系列识别与小图标生成
for (const [model, sym, num, zh, group] of [
  ['gemini-4-neon', 'Ne', 10, '氖', 'noble'],
  ['gemini-4-carbon', 'C', 6, '碳', 'nonmetal'],
  ['gemini-4-hydrogen', 'H', 1, '氢', 'hydrogen'],
  ['gemini-4-hydrogen-tiered', 'H', 1, '氢', 'hydrogen'],
  ['gemini-helium', 'He', 2, '氦', 'noble'],
  ['gemini-4-argon', 'Ar', 18, '氩', 'noble'],
  ['gemini-pro-orchestrator-neon', 'Ne', 10, '氖', 'noble'],
]) {
  const el = F.elementFor(model);
  assert.deepEqual(
    el && { symbol: el.symbol, number: el.number, zh: el.zh, group: el.group },
    { symbol: sym, number: num, zh, group },
    `elementFor(${model})`,
  );
  const badge = F.createElementBadge(model, { size: 'xs' });
  assert.ok(badge, `createElementBadge(${model})`);
  assert.equal(badge.className, 'hud-model-element is-xs');
  assert.equal(badge.dataset.element, sym);
  assert.equal(badge.dataset.group, group);
  assert.equal(badge.attrs['aria-hidden'], 'true');
  assert.match(badge.title, new RegExp(`${zh}.*${sym}.*${num}`));
  assert.deepEqual(badge.children.map(c => c.textContent), [String(num), sym]);
}

// 非元素型 Gemini 模型与非 Google 模型不误触发元素小图标
for (const model of ['gemini-2.5-pro', 'gemini-3.5-flash', 'gpt-6.2-sol', 'claude-fable-5-2', 'deepseek-v4.1-flash', '其他', '']) {
  assert.equal(F.elementFor(model), null, `elementFor(${JSON.stringify(model)}) should be null`);
  assert.equal(F.createElementBadge(model), null, `createElementBadge(${JSON.stringify(model)}) should be null`);
}

console.log(`Model format test passed (${shortCases.length} naming cases + element badge checks).`);
