'use strict';

(() => {
  const validSpeed = value => Number.isFinite(value) && value >= 0;

  // 有实时估算时显示本轮速度，否则沿用已完成请求的读数。
  function cardSpeed(card, isLive) {
    if (isLive && validSpeed(card.liveTokensPerSecond)) {
      const value = card.liveTokensPerSecond;
      return { value, live: true, text: `≈${Math.round(value)} TPS` };
    }
    const value = validSpeed(card.tokensPerSecond) ? card.tokensPerSecond : null;
    return { value, live: false, text: value === null ? '-- TPS' : `${value.toFixed(1)} TPS` };
  }

  // 调用方按会话范围和活动状态筛选，缺少估算的卡片不计入路数。
  function aggregate(cards) {
    let tokensPerSecond = 0;
    let streams = 0;
    for (const { liveTokensPerSecond } of cards) {
      if (!validSpeed(liveTokensPerSecond)) continue;
      tokensPerSecond += liveTokensPerSecond;
      streams++;
    }
    return { tokensPerSecond, streams };
  }

  const speedInterval = 15_000;
  const trendInterval = 60_000;

  // 每个采样值延续到下一次采样，空闲时段以 0 计。
  function createAverage(startedAt, interval = speedInterval) {
    let deadline = startedAt + interval;
    let updatedAt = startedAt;
    let rate = null;
    let weighted = 0;
    let hasSample = false;

    return {
      get deadline() { return deadline; },
      record(now, nextRate = rate) {
        const elapsed = Math.min(now, deadline) - updatedAt;
        weighted += (rate ?? 0) * elapsed;
        hasSample ||= rate !== null && elapsed > 0;
        let average;
        if (now >= deadline) {
          // 休眠或后台限频跨过多个周期时，只展示最近一个完整周期。
          const skipped = Math.floor((now - deadline) / interval);
          average = skipped ? rate : hasSample ? weighted / interval : null;
          deadline += (skipped + 1) * interval;
          const remainder = now - (deadline - interval);
          weighted = (rate ?? 0) * remainder;
          hasSample = rate !== null && remainder > 0;
        }
        updatedAt = now;
        rate = nextRate;
        return average;
      },
    };
  }

  function relativeChange(previous, current) {
    if (previous === null || previous === current) return 0;
    return previous === 0 ? 1 : Math.max(-1, Math.min(1, (current - previous) / previous));
  }

  const trendCapacity = 30;
  const minuteOf = time => Math.floor(time / trendInterval) * trendInterval;

  // 休眠、断线和打开时的半分钟由完成记录回填。实时值只用于完整观测到的分钟。
  function createTrend(startedAt) {
    let deadline = minuteOf(startedAt) + trendInterval;
    let sampledAt = startedAt;
    let rate = null;
    let count = null;
    let covered = 0;
    let output = 0;
    let busy = 0;
    let hasRate = false;
    const points = new Map();

    function accumulate(elapsed) {
      if (elapsed <= 0 || count === null) return;
      covered += elapsed;
      output += (rate ?? 0) * elapsed;
      busy += count * elapsed;
      hasRate ||= rate !== null;
    }

    return {
      points,
      get deadline() { return deadline; },
      record(now, nextRate, nextCount) {
        const previousDeadline = deadline;
        const clockWentBack = now < sampledAt;
        const gap = clockWentBack || now - sampledAt > trendInterval;
        if (!gap) accumulate(Math.min(now, deadline) - sampledAt);
        if (now >= deadline || clockWentBack) {
          if (!gap && covered === trendInterval) {
            points.set(deadline, {
              tps: hasRate ? output / trendInterval : null,
              concurrency: busy / trendInterval,
            });
          }
          const end = minuteOf(now);
          for (const time of points.keys()) {
            if (time > end || time <= end - trendCapacity * trendInterval) points.delete(time);
          }
          deadline = end + trendInterval;
          covered = output = busy = 0;
          hasRate = false;
          if (!gap) accumulate(now - end);
        } else if (gap) {
          covered = output = busy = 0;
          hasRate = false;
        }
        sampledAt = now;
        if (gap) rate = count = null;
        if (nextRate !== undefined) rate = nextRate;
        if (nextCount !== undefined) count = nextCount;
        return deadline !== previousDeadline;
      },
    };
  }

  /** 输出按生成时段均摊，同一个会话重叠的主请求和子请求只算一次并发。 */
  function recentTrend(requests, live, now, hasLog) {
    const end = minuteOf(now);
    const from = end - trendCapacity * trendInterval;
    const buckets = Array.from({ length: trendCapacity }, () => ({ output: 0, busy: new Map() }));
    for (const { session, start, end: finish, firstToken, output } of requests) {
      if (!Number.isFinite(start) || !Number.isFinite(finish) || finish <= start || finish > now || !session) continue;
      const generationStart = Number.isFinite(firstToken) && firstToken >= start && firstToken < finish ? firstToken : start;
      for (let at = Math.max(from, minuteOf(start)); at < Math.min(finish, end); at += trendInterval) {
        const bucket = buckets[(at - from) / trendInterval];
        const stop = Math.min(finish, at + trendInterval);
        const generated = Math.max(0, stop - Math.max(at, generationStart));
        if (validSpeed(output)) bucket.output += output * generated / (finish - generationStart);
        if (!bucket.busy.has(session)) bucket.busy.set(session, []);
        bucket.busy.get(session).push([Math.max(start, at), stop]);
      }
    }
    return buckets.map(({ output, busy }, index) => {
      const end = from + (index + 1) * trendInterval;
      let occupied = 0;
      for (const intervals of busy.values()) {
        let last = end - trendInterval;
        for (const [start, stop] of intervals.sort((a, b) => a[0] - b[0])) {
          occupied += Math.max(0, stop - Math.max(last, start));
          last = Math.max(last, stop);
        }
      }
      const point = live.get(end);
      const recorded = hasLog || busy.size > 0;
      return {
        end,
        tps: point?.tps ?? (recorded ? output * 1000 / trendInterval : null),
        concurrency: point?.concurrency ?? (recorded ? occupied / trendInterval : null),
      };
    });
  }

  const tphWindowMs = 3_600_000;
  const tphShortWindowMs = 900_000;
  const tphWarmupSpanMs = 45 * 60_000;
  const tphNoiseFloor = 10_000_000;
  const tphLogK = 3;
  const tphLogScale = Math.log(1 + tphLogK);
  const tphPalette = [
    [-1, [124, 147, 173]],
    [0, [169, 201, 239]],
    [0.42, [230, 197, 143]],
    [0.72, [242, 147, 92]],
    [1, [236, 94, 101]],
  ];

  function windowTokens(requests, from, to) {
    let total = 0;
    let earliest = Infinity;
    for (const item of requests || []) {
      if (!item) continue;
      const start = item.start;
      const end = item.end;
      const rawTokens = validSpeed(item.tokens) ? item.tokens : validSpeed(item.output) ? item.output : 0;
      if (!rawTokens || !Number.isFinite(start) || !Number.isFinite(end)) continue;
      if (end <= from || start > to) continue;
      if (end <= start) {
        if (end >= from && end <= to) {
          total += rawTokens;
          if (end < earliest) earliest = end;
        }
        continue;
      }
      const clippedStart = Math.max(start, from);
      const overlap = Math.min(end, to) - clippedStart;
      if (overlap <= 0) continue;
      total += rawTokens * Math.min(1, overlap / (end - start));
      if (clippedStart < earliest) earliest = clippedStart;
    }
    return { total, earliest };
  }

  function tphLogScore(rate) {
    if (!Number.isFinite(rate) || rate === 0) return 0;
    const magnitude = Math.min(1, Math.log(1 + tphLogK * Math.abs(rate)) / tphLogScale);
    return rate > 0 ? magnitude : -magnitude;
  }

  function tphColorForScore(score) {
    const clamped = Math.max(-1, Math.min(1, Number.isFinite(score) ? score : 0));
    for (let i = 1; i < tphPalette.length; i++) {
      const [x0, c0] = tphPalette[i - 1];
      const [x1, c1] = tphPalette[i];
      if (clamped <= x1) {
        const t = x1 > x0 ? (clamped - x0) / (x1 - x0) : 0;
        const r = Math.round(c0[0] + (c1[0] - c0[0]) * t);
        const g = Math.round(c0[1] + (c1[1] - c0[1]) * t);
        const b = Math.round(c0[2] + (c1[2] - c0[2]) * t);
        return `rgb(${r}, ${g}, ${b})`;
      }
    }
    const last = tphPalette[tphPalette.length - 1][1];
    return `rgb(${last[0]}, ${last[1]}, ${last[2]})`;
  }

  /** 近 1 小时（滑动 60 分钟窗口）每小时 Token 速度（TPH，含输入 + 输出 + 缓存读取）。 */
  function recentTph(requests, now, hasLog) {
    if (!hasLog || !Number.isFinite(now)) return null;
    return windowTokens(requests, now - tphWindowMs, now).total;
  }

  /** 近 1 小时 TPH 与近 15 分钟动量趋势（对数平滑映射至旋转角度与灰蓝→黄红色阶）。 */
  function recentTphTrend(requests, now, hasLog) {
    if (!hasLog || !Number.isFinite(now)) return null;
    const hourWindow = windowTokens(requests, now - tphWindowMs, now);
    const tph = hourWindow.total;
    const shortTokens = windowTokens(requests, now - tphShortWindowMs, now).total;
    const shortTph = shortTokens * (tphWindowMs / tphShortWindowMs);
    if (tph <= 0 && shortTph <= 0) {
      return { tph: 0, shortTph: 0, rate: 0, rawRate: 0, score: 0, angle: 0, color: tphColorForScore(-1) };
    }
    const rawRate = (shortTph - tph) / Math.max(tph, tphNoiseFloor);
    let rate = rawRate;
    if (rawRate > 0) {
      const spanMs = hourWindow.earliest === Infinity ? 0 : Math.max(0, now - hourWindow.earliest);
      if (spanMs < tphWarmupSpanMs) {
        const confidence = Math.max(0, Math.min(1, (spanMs - tphShortWindowMs) / (tphWarmupSpanMs - tphShortWindowMs)));
        rate = rawRate * confidence;
      }
    }
    const score = tphLogScore(rate);
    return {
      tph,
      shortTph,
      rate,
      rawRate,
      score,
      angle: score === 0 ? 0 : -score * 90,
      color: tphColorForScore(score),
    };
  }

  window.hudLiveSpeed = { cardSpeed, aggregate, createAverage, createTrend, recentTrend, relativeChange, recentTph, recentTphTrend, tphLogScore, tphColorForScore };
})();
