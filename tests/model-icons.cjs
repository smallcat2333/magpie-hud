'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const hudSource = fs.readFileSync(path.join(__dirname, '../ui/hud.js'), 'utf8');
const match = hudSource.match(/function modelIcon\(model\)\s*\{[\s\S]*?\n  \}/);
assert.ok(match, 'modelIcon(model) should exist in ui/hud.js');

const modelIcon = vm.runInNewContext(`(${match[0]})`);

// 1. Every icon name referenced in modelIcon must exist under ui/icons/ and have no raw currentColor
const iconNames = [...match[0].matchAll(/\[\s*'([^']+)'\s*,/g)].map(m => m[1]);
assert.ok(iconNames.length > 70, `expected >70 icon families, got ${iconNames.length}`);
for (const name of new Set(iconNames)) {
  const filePath = path.join(__dirname, '../ui/icons', `${name}.svg`);
  assert.ok(fs.existsSync(filePath), `missing SVG file: ui/icons/${name}.svg`);
  const svg = fs.readFileSync(filePath, 'utf8');
  assert.ok(!svg.includes('currentColor'), `SVG ui/icons/${name}.svg should fix currentColor to #f2f0f2`);
}

// 2. Muse & gateway-prefixed leaf precedence
const cases = [
  ['muse-ember-1.1', 'muse-color'],
  ['meta/muse-ember-1.1', 'muse-color'],
  ['magpie/opencode-go/muse-ember-1.1', 'muse-color'],
  ['openrouter/anthropic/claude-opus-5-5', 'claude-color'],
  ['magpie/opencode-go/unknown-model', 'opencode'],
  ['magpie/auto', 'magpie'],
  ['amazon/nova-pro-v1', 'nova-color'],
  ['nova-2-lite', 'nova-color'],
  ['bytedance/seed-2.0-mini', 'bytedance-color'],
  ['bytedance/ui-tars-1.5-7b', 'bytedance-color'],
  ['volcengine/doubao-seed-2.0', 'doubao-color'],
  ['microsoft/phi-4-reasoning', 'microsoft-color'],
  ['google/lyria-3-pro-preview', 'google-color'],
  ['google/gemini-4-neon', 'gemini-color'],
  ['google/gemma-3-27b', 'gemma-color'],
  ['inclusionai/ling-1t', 'ling-color'],
  ['ring-2.5-1t', 'ling-color'],
  ['ibm-granite/granite-4.0-h-micro', 'ibm'],
  ['upstage/solar-pro-3', 'upstage-color'],
  ['liquid/lfm-2.5-1.2b-thinking', 'liquid'],
  ['reka/reka-edge', 'reka'],
  ['arcee-ai/trinity-large-thinking', 'arcee-color'],
  ['inception/mercury-2', 'inception'],
  ['ai21/jamba-large-1.7', 'ai21'],
  ['kwaipilot/kat-coder-pro', 'kwaipilot-color'],
  ['sensetime/sensenova-v6', 'sensenova-color'],
  ['sakana/fugu-1.0', 'sakana-color'],
  ['morph/morph-v3-fast', 'morph-color'],
  ['vercel/v0-1.5-md', 'v0'],
  ['vercel/custom-router', 'vercel'],
  ['cerebras/custom-model', 'cerebras-color'],
  ['sambanova/custom-model', 'sambanova-color'],
  ['deepinfra/custom-model', 'deepinfra-color'],
  ['novita/custom-model', 'novita-color'],
  ['mistralai/ministral-8b-2512', 'mistral-color'],
  ['mistralai/voxtral-small-24b', 'mistral-color'],
  ['tencent/hy-mt2-7b', 'hunyuan-color'],
  ['stepfun/step-3.5-flash', 'stepfun-color'],
  ['z-ai/glm-5.1', 'zai'],
  ['x-ai/grok-4', 'grok'],
  ['x-ai/custom', 'xai'],
  ['minimax/abab6.5s-chat', 'minimax-color'],
  ['meituan/longcat-flash-chat', 'longcat'],
  ['cohere/aya-vision-32b', 'cohere-color'],
  ['openai/o5-mini', 'openai'],
  ['anthropic/custom-model', 'claude-color'],
  ['', null],
];

for (const [input, expected] of cases) {
  assert.equal(modelIcon(input), expected, `modelIcon(${JSON.stringify(input)})`);
}

console.log(`Model icons test passed (${cases.length} cases, ${new Set(iconNames).size} SVG families verified).`);
