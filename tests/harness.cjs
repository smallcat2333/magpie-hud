'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { filter, aggregate } = require('../ui/details-data.js');
const config = require('../ui/source-icons.json');
const window = {};
const fetch = async () => ({ ok: true, json: async () => config });
vm.runInNewContext(fs.readFileSync(require.resolve('../ui/source-icons.js'), 'utf8'), { window, fetch });

(async () => {
  const icons = window.hudSourceIcons;
  await icons.ready;
  for (const { agents, icon } of config.rules) {
    assert.ok(fs.existsSync(path.join(__dirname, '../ui', icon)), icon);
    for (const alias of agents) {
      assert.equal(icons.name(alias), agents[0]);
      assert.equal(icons.match(alias), icon);
    }
  }
  assert.equal(icons.name('codeium/1.0'), 'Windsurf');
  assert.equal(icons.name('Codex_Desktop'), 'ChatGPT');
  assert.equal(icons.name('pi'), 'Pi');
  assert.equal(icons.match('pi'), 'icons/pi.svg');
  assert.equal(icons.match('pi-coding-agent/0.5'), 'icons/pi.svg');
  assert.equal(icons.match('amp'), 'icons/amp-color.svg');
  assert.equal(icons.match('droid'), 'icons/factory.svg');
  assert.equal(icons.match('openclaw'), 'icons/openclaw-color.svg');
  assert.equal(icons.match('openhands'), 'icons/openhands-color.svg');
  assert.equal(icons.match('hermes'), 'icons/hermesagent.svg');
  assert.equal(icons.match('zed'), 'icons/zed.svg');
  assert.equal(icons.match('vscode'), 'icons/vscode.svg');
  assert.equal(icons.match('warp'), 'icons/warp.svg');
  assert.equal(icons.match('junie'), 'icons/junie-color.svg');
  assert.equal(icons.match('kimi-code'), 'icons/kimi-color.svg');
  assert.equal(icons.match('omp'), 'icons/omp.svg');
  assert.equal(icons.match('omo'), 'icons/omo.svg');
  assert.equal(icons.match('t3code'), 'icons/t3code.svg');
  assert.equal(icons.name('my-client'), 'my-client');
  assert.equal(icons.name(''), '未知客户端');
  const rows = [['Windsurf', 'a'], ['codeium', 'b'], ['Cursor', 'a']].map(([alias, key], index) => {
    const agent = icons.name(alias);
    return { agent, sourceKey: JSON.stringify([agent, key]), tokens: 100 * (index + 1),
      input: 0, output: 0, cacheRead: 0, outcome: 'success' };
  });
  const sum = (...sources) => aggregate(filter(rows, { sourceKey: new Set(sources) })).tokens;
  assert.equal(sum('harness:Windsurf'), 300);
  assert.equal(sum(rows[0].sourceKey), 100);
  assert.equal(sum('harness:Windsurf', rows[0].sourceKey), 300);
  assert.equal(sum('harness:Cursor', rows[0].sourceKey), 400);
  console.log('Harness aliases, icons, caller scopes and cross-client filters passed.');
})().catch(error => { console.error(error); process.exitCode = 1; });
