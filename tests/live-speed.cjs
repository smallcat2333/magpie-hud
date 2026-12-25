'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const window = {};
const script = path.join(__dirname, '../ui/live-speed.js');
vm.runInNewContext(fs.readFileSync(script, 'utf8'), { window }, { filename: script });
const { cardSpeed, aggregate, createAverage, relativeChange } = window.hudLiveSpeed;

const running = { liveTokensPerSecond: 82.3, liveOutputTokens: 1234, tokensPerSecond: 42.6 };
const fallback = { value: 42.6, live: false, text: '42.6 TPS' };
assert.deepEqual({ ...cardSpeed(running, true) }, { value: 82.3, live: true, text: '≈82 TPS' });
assert.deepEqual({ ...cardSpeed(running, false) }, fallback);
assert.deepEqual({ ...cardSpeed({ tokensPerSecond: 42.6 }, true) }, fallback);
assert.deepEqual({ ...cardSpeed({ liveTokensPerSecond: 0 }, true) }, { value: 0, live: true, text: '≈0 TPS' });
assert.deepEqual({ ...cardSpeed({ liveTokensPerSecond: 15.5 }, true) }, { value: 15.5, live: true, text: '≈16 TPS' });
assert.deepEqual({ ...cardSpeed({}, true) }, { value: null, live: false, text: '-- TPS' });
assert.deepEqual({ ...cardSpeed({ liveTokensPerSecond: 15 }, false) }, { value: null, live: false, text: '-- TPS' });

const invalid = [NaN, Infinity, -Infinity, -1, '12.5', null, undefined];
for (const value of invalid) {
  assert.deepEqual({ ...cardSpeed({ ...running, liveTokensPerSecond: value }, true) }, fallback);
  assert.deepEqual({ ...cardSpeed({ tokensPerSecond: value }, false) }, { value: null, live: false, text: '-- TPS' });
}

assert.deepEqual({ ...aggregate([]) }, { tokensPerSecond: 0, streams: 0 });
assert.deepEqual({ ...aggregate([{}, { tokensPerSecond: 42.6 }]) }, { tokensPerSecond: 0, streams: 0 });
assert.deepEqual({ ...aggregate([
  { liveTokensPerSecond: 41.25 }, { liveTokensPerSecond: 11.5 }, { liveTokensPerSecond: 0 },
  { tokensPerSecond: 999 }, {}, ...invalid.map(liveTokensPerSecond => ({ liveTokensPerSecond })),
]) }, { tokensPerSecond: 52.75, streams: 3 });

// 非等间隔采样按实际持续时间计权（默认 15 秒窗口），中途请求结束照常计入空闲时段。
const windowed = createAverage(100);
assert.equal(windowed.deadline, 15_100);
assert.equal(windowed.record(100, 100), undefined);
assert.equal(windowed.record(5_100, 200), undefined);
assert.equal(windowed.record(10_100, 0), undefined);
assert.equal(windowed.record(15_099), undefined);
assert.equal(windowed.record(15_100), 100);
assert.equal(windowed.record(30_100), 0);

// 窗口边界与延迟定时器都不能把新采样应用到前一个窗口。
const delayed = createAverage(0);
delayed.record(0, 80);
assert.equal(delayed.record(18_000, 140), 80);
assert.equal(delayed.record(30_000), 128);
assert.equal(delayed.record(78_000, null), 140);
assert.equal(delayed.deadline, 90_000);
assert.equal(delayed.record(90_000), 140 * 3_000 / 15_000);
assert.equal(delayed.record(105_000), null);

for (const [previous, current, expected] of [
  [null, 100, 0], [100, 100, 0], [100, 125, .25], [100, 50, -.5],
  [100, 0, -1], [100, 200, 1], [100, 450, 1], [0, 0, 0], [0, 100, 1],
]) {
  assert.equal(relativeChange(previous, current), expected);
}

const { createTrend, recentTrend, recentTph, recentTphTrend, tphLogScore, tphColorForScore } = window.hudLiveSpeed;
const minute = 60_000;
const plain = points => structuredClone(points);

// 打开时立即从磁盘生成 30 格，输出从首字开始，并发从请求开始。
const requests = [
  { session: 'a', start: 0, firstToken: minute, end: 2 * minute, output: 120 },
  { session: 'a', start: 30_000, end: 90_000, output: 60 },
  { session: 'b', start: 30_000, end: 90_000, output: 0 },
];
const initial = plain(recentTrend(requests, new Map(), 2 * minute + 1, true));
assert.equal(initial.length, 30);
assert.deepEqual(initial.slice(-2), [
  { end: minute, tps: 0.5, concurrency: 1.5 },
  { end: 2 * minute, tps: 2.5, concurrency: 1.5 },
]);
assert.deepEqual(initial.at(-3), { end: 0, tps: 0, concurrency: 0 });
// 超长请求仍回填，但只遍历图中的 30 格。
const long = recentTrend([{ session: 'a', start: 0, end: 90 * minute, output: 5400 }], new Map(), 90 * minute, true);
assert.equal(long[0].end, 61 * minute);
assert.equal(long.at(-1).tps, 1);

// 零值也入图，空闲超过 30 分钟后仍逐分钟推移。
const trend = createTrend(30_000);
trend.record(30_000, 100, 2);
assert.equal(trend.record(minute, 0, 0), true);
assert.equal(trend.points.has(minute), false);
for (let i = 2; i <= 42; i++) assert.equal(trend.record(i * minute), true);
assert.equal(trend.points.size, 30);
const idle = plain(recentTrend([], trend.points, 42 * minute, false));
assert.deepEqual(idle[0], { end: 13 * minute, tps: 0, concurrency: 0 });
assert.deepEqual(idle.at(-1), { end: 42 * minute, tps: 0, concurrency: 0 });

// 睡眠时不把旧读数延伸到间隔里，回来后的完整分钟继续记。
assert.equal(trend.record(75 * minute, 40, 2), true);
assert.equal(trend.points.size, 0);
assert.deepEqual(plain(recentTrend([], trend.points, 75 * minute, false)).at(-1),
  { end: 75 * minute, tps: null, concurrency: null });
assert.equal(trend.record(76 * minute), true);
assert.deepEqual({ ...trend.points.get(76 * minute) }, { tps: 40, concurrency: 2 });
const weighted = createTrend(0);
weighted.record(0, 40, 2);
assert.equal(weighted.record(30_000, 20, 1), false);
weighted.record(60_005);
assert.deepEqual({ ...weighted.points.get(minute) }, { tps: 30, concurrency: 1.5 });
weighted.record(2 * minute);
assert.deepEqual({ ...weighted.points.get(2 * minute) }, { tps: 20, concurrency: 1 });

// 近 1 小时每小时 Token 速度（TPH）：统计滑动 60 分钟窗口内总 Token，跨边界按时长占比均摊。
const hour = 60 * minute;
const tphNow = 10 * hour;
assert.equal(recentTph([], tphNow, false), null);
assert.equal(recentTph([], tphNow, true), 0);
const tphSamples = [
  // 超出 1 小时窗口：忽略
  { start: tphNow - hour - 10 * minute, end: tphNow - hour - minute, tokens: 999_000 },
  // 跨 1 小时左边界：一半落在窗口内 -> 计 500_000
  { start: tphNow - hour - 5 * minute, end: tphNow - hour + 5 * minute, tokens: 1_000_000 },
  // 完全落在窗口内 -> 计 2_500_000
  { start: tphNow - 20 * minute, end: tphNow - 19 * minute, tokens: 2_500_000, output: 10_000 },
  // 无耗时（end === start）但有总 Token -> 计 300_000
  { start: tphNow - 5 * minute, end: tphNow - 5 * minute, tokens: 300_000 },
  // 旧格式无 tokens 字段 -> 回退 output 计 12_000
  { start: tphNow - 2 * minute, end: tphNow - minute, output: 12_000 },
];
assert.equal(Math.round(recentTph(tphSamples, tphNow, true)), 3_312_000);

// 对数趋势曲线：0% 水平(0°)，±100% 及以上满格(∓90°)，中间平滑递增（凹函数，中低区间更灵敏）。
assert.equal(tphLogScore(0), 0);
assert.equal(tphLogScore(1), 1);
assert.equal(tphLogScore(3), 1);
assert.equal(tphLogScore(-1), -1);
assert.equal(tphLogScore(-2), -1);
assert.ok(tphLogScore(0.25) > 0.35 && tphLogScore(0.25) < 0.45, '25% 增速应平滑落在约 0.40');
assert.ok(tphLogScore(0.5) > 0.60 && tphLogScore(0.5) < 0.72, '50% 增速应平滑落在约 0.66');
assert.equal(tphLogScore(-0.5), -tphLogScore(0.5), '对数曲线正负对称');

// 色阶端点：冷却灰蓝 -> 平稳淡蓝 -> 爆发绯红
assert.equal(tphColorForScore(-1), 'rgb(124, 147, 173)');
assert.equal(tphColorForScore(0), 'rgb(169, 201, 239)');
assert.equal(tphColorForScore(1), 'rgb(236, 94, 101)');

// recentTphTrend：无日志返回 null，全零落在灰蓝静止水平态
assert.equal(recentTphTrend([], tphNow, false), null);
const zeroTrend = recentTphTrend([], tphNow, true);
assert.equal(zeroTrend.tph, 0);
assert.equal(zeroTrend.angle, 0);
assert.equal(zeroTrend.color, 'rgb(124, 147, 173)');

// 满 60 分钟平稳消耗（每 15 分钟 50M -> 1h=200M，近 15m 折算=200M -> rate=0, angle=0）
const steadySamples = [0, 15, 30, 45].map(offset => ({
  start: tphNow - (offset + 15) * minute,
  end: tphNow - offset * minute,
  tokens: 50_000_000,
}));
const steadyTrend = recentTphTrend(steadySamples, tphNow, true);
assert.equal(Math.round(steadyTrend.tph), 200_000_000);
assert.equal(Math.round(steadyTrend.shortTph), 200_000_000);
assert.equal(steadyTrend.rate, 0);
assert.equal(steadyTrend.angle, 0);
assert.equal(steadyTrend.color, 'rgb(169, 201, 239)');

// 明显加速爆发：前 45m 合计 50M，近 15m 飙至 100M（1h=150M，近 15m 折算=400M -> rate=+167% -> 满格 ↑ -90° 绯红）
const surgeSamples = [
  { start: tphNow - 60 * minute, end: tphNow - 15 * minute, tokens: 50_000_000 },
  { start: tphNow - 15 * minute, end: tphNow, tokens: 100_000_000 },
];
const surgeTrend = recentTphTrend(surgeSamples, tphNow, true);
assert.equal(Math.round(surgeTrend.tph), 150_000_000);
assert.equal(Math.round(surgeTrend.shortTph), 400_000_000);
assert.equal(surgeTrend.score, 1);
assert.equal(surgeTrend.angle, -90);
assert.equal(surgeTrend.color, 'rgb(236, 94, 101)');

// 温和升温：前 45m 合计 120M，近 15m 跑 60M（1h=180M，近 15m 折算=240M -> rate=+33.3%，平滑上翘且偏暖黄）
const warmSamples = [
  { start: tphNow - 60 * minute, end: tphNow - 15 * minute, tokens: 120_000_000 },
  { start: tphNow - 15 * minute, end: tphNow, tokens: 60_000_000 },
];
const warmTrend = recentTphTrend(warmSamples, tphNow, true);
assert.ok(warmTrend.angle < -35 && warmTrend.angle > -55, `预期温和上翘角度，实际 ${warmTrend.angle}`);

// 停火冷却：前 45m 有 120M，近 15m 为 0 -> rate=-100% -> 满格 ↓ +90° 灰蓝
const coolSamples = [
  { start: tphNow - 60 * minute, end: tphNow - 15 * minute, tokens: 120_000_000 },
];
const coolTrend = recentTphTrend(coolSamples, tphNow, true);
assert.equal(coolTrend.score, -1);
assert.equal(coolTrend.angle, 90);
assert.equal(coolTrend.color, 'rgb(124, 147, 173)');

// 冷启动防假爆红：刚开工 5 分钟（全部请求在最近 15 分钟内），不因 4x 折算而飙红
const coldStartSamples = [
  { start: tphNow - 5 * minute, end: tphNow, tokens: 30_000_000 },
];
const coldStartTrend = recentTphTrend(coldStartSamples, tphNow, true);
assert.equal(coldStartTrend.rate, 0);
assert.equal(coldStartTrend.angle, 0);
assert.equal(coldStartTrend.color, 'rgb(169, 201, 239)');

// 底噪保护：1h 极低体量（前 45m 0.5M + 近 15m 1M -> tph=1.5M, shortTph=4M），被 10M 底噪缓冲，不会冲上满红
const lowNoiseSamples = [
  { start: tphNow - 55 * minute, end: tphNow - 20 * minute, tokens: 500_000 },
  { start: tphNow - 10 * minute, end: tphNow, tokens: 1_000_000 },
];
const lowNoiseTrend = recentTphTrend(lowNoiseSamples, tphNow, true);
assert.ok(lowNoiseTrend.score < 0.45, `极低体量不应冲高，实际 score=${lowNoiseTrend.score}`);

console.log('live-speed tests passed');
