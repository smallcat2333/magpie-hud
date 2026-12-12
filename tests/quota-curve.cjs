'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const window = {};
vm.runInNewContext(fs.readFileSync(path.join(__dirname, '../ui/quota-curve.js'), 'utf8'), { window });
const { series, paths, describe } = window.hudQuotaCurve;
const hour = 3600000;
const now = 4 * hour;
const short = samples => series(samples, 0, 5 * hour, now);

for (const samples of [[], [[6000, 34]], [[-1, 1], [6000, 34], [15000, 50]]]) {
  const data = short(samples);
  assert.equal(paths(data).line, '');
  assert.match(describe(data, 1000, now), /缺失历史/);
  assert.match(describe(data, now + 1, now), /尚未/);
}

const data = short([[600, 2], [720, 3], [780, 3], [3600, 7], [3720, 7.5]]);
assert.equal(data.intervals.length, 4);
assert.equal(data.intervals[0].rate, 30);
assert.equal(data.intervals[1].rate, 0);
assert.equal(data.intervals[2].rate, null);
assert.match(describe(data, 750000, now), /均速 0%/);
assert.match(describe(data, 1000000, now), /速度未知.*增量 \+4%/);
assert.match(describe(data, 3900000, now), /缺失历史/);
const drawing = paths(data);
for (const shape of Object.values(drawing)) assert.equal(shape.split('M').length, 3);
assert.doesNotMatch(drawing.line, /NaN|Infinity/);
const drop = short([[60, 50], [120, 3]]);
assert.equal(paths(drop).line, '');
assert.match(describe(drop, 90000, now), /回落/);

const weekly = series([[0, 0], [600, 2], [3000, 10], [3600, 10]], 0, 168 * hour, now);
assert.equal(weekly.intervals[1].rate, null);
assert.match(describe(weekly, 1800000, now), /增量 \+8%/);
assert.equal(weekly.intervals[2].rate, 0);
console.log('Quota charts: gaps, observed zero, counter decrease, stale and future samples passed.');
