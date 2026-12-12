'use strict';

(() => {
  const HOUR = 3600000;
  const charts = new WeakMap();
  const format = new Intl.NumberFormat('zh-CN', { maximumFractionDigits: 2 });
  const when = new Intl.DateTimeFormat('zh-CN', {
    month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', hour12: false,
  });

  // 只有相邻、同周期且单调的读数才能估算区间速度。时间缺口保留两端的净增量。
  function series(samples, start, period, now) {
    const maxGap = period > 7 * 24 * HOUR ? 2 * HOUR : period >= 24 * HOUR ? 20 * 60000 : 5 * 60000;
    const intervals = [];
    let previous = null;
    for (const point of samples || []) {
      if (!Array.isArray(point)) continue;
      const [seconds, used] = point;
      const time = seconds * 1000;
      if (!Number.isFinite(seconds) || !Number.isFinite(used) || used < 0 || used > 100
          || time < start || time > Math.min(start + period, now) || (previous && time <= previous.time)) continue;
      if (previous) {
        const delta = used - previous.used, dt = time - previous.time;
        const rate = dt <= maxGap && delta >= 0 ? delta * HOUR / dt : null;
        intervals.push({ from: previous.time, to: time, delta, rate, used });
      }
      previous = { time, used };
    }
    return { start, period, intervals };
  }

  // 每段三次贝塞尔的四个纵坐标均值等于区间平均速度，填色面积保持真实增量。
  // 相邻区间以较小的速率衔接，断档处重新起笔。
  function paths({ start, period, intervals }) {
    const x = t => Math.round((t - start) * 10000 / period) / 10;
    const curves = [];
    let peak = 0;
    intervals.forEach(({ from, to, rate }, i) => {
      if (rate === null) return;
      const before = intervals[i - 1]?.rate, after = intervals[i + 1]?.rate;
      const left = Math.min(rate, before ?? rate), right = Math.min(rate, after ?? rate);
      const mid = 2 * rate - (left + right) / 2;
      peak = Math.max(peak, mid);
      curves.push({ a: x(from), b: x(to), left, right, mid, first: before == null, last: after == null });
    });
    const y = v => Math.round(100 * (9.35 - 8.6 * v / (peak || 1))) / 100;
    let line = '', area = '', background = '', origin;
    for (const { a, b, left, right, mid, first, last } of curves) {
      if (first) origin = a;
      const c = (b - a) / 3;
      const segment = (first ? 'M' + a + ' ' + y(left) : '') +
        'C' + (a + c).toFixed(2) + ' ' + y(mid) + ' ' + (b - c).toFixed(2) + ' ' + y(mid) + ' ' + b + ' ' + y(right);
      line += segment;
      area += segment;
      if (last) {
        area += 'V10H' + origin + 'Z';
        background += 'M' + origin + ' 0H' + b + 'V10H' + origin + 'Z';
      }
    }
    return { line, area, background };
  }

  function describe(data, time, now) {
    if (time > now) return '尚未到达该时段';
    const value = data.intervals.find(p => time >= p.from && time <= p.to);
    if (!value) return '缺失历史 · 没有连续读数';
    if (value.rate === null) {
      return value.delta < 0 ? '读数回落 · 速度未知' :
        '缺失历史 · 速度未知　整段增量 +' + format.format(value.delta) + '%';
    }
    const rate = value.rate > 0 && value.rate < .01 ? '<0.01' : format.format(value.rate);
    return when.format(value.to) + '　均速 ' + rate + '% / 小时　累计 ' + format.format(value.used) + '%';
  }

  function svgElement(name, attributes) {
    const el = document.createElementNS('http://www.w3.org/2000/svg', name);
    for (const [key, value] of Object.entries(attributes)) el.setAttribute(key, value);
    return el;
  }

  function mount(track, span, period, reset, meta) {
    const prior = charts.get(track);
    if (!Number.isFinite(reset) || !Number.isFinite(period) || period <= 0 || track.dataset.unknown !== 'false') {
      if (prior) {
        prior.chart.remove();
        track.classList.remove('has-curve');
        charts.delete(track);
      }
      return;
    }
    if (prior?.samples === span.samples && prior?.reset === reset && prior.period === period) return;
    const key = JSON.stringify([reset, period, span.samples]);
    if (prior?.key === key) {
      prior.samples = span.samples;
      return;
    }
    const data = series(span.samples, reset - period, period, window.HudData.now());
    const chart = document.createElement('span');
    chart.className = 'quota-curve';
    chart.setAttribute('aria-hidden', 'true');
    const { line, area, background } = paths(data);
    if (line) {
      const svg = svgElement('svg', { viewBox: '0 0 1000 10', preserveAspectRatio: 'none' });
      svg.append(svgElement('path', { d: background, class: 'curve-known' }),
        svgElement('path', { d: area, class: 'curve-area' }),
        svgElement('path', { d: line, class: 'curve-line', 'vector-effect': 'non-scaling-stroke' }));
      chart.append(svg);
    }
    if (meta) {
      const probe = event => {
        const box = chart.getBoundingClientRect();
        const t = Math.max(0, Math.min(1, (event.clientX - box.left) / box.width));
        chart.style.setProperty('--cursor', t * 100 + '%');
        meta.dataset.reading = describe(data, data.start + t * period, window.HudData.now());
      };
      const clear = () => {
        chart.style.removeProperty('--cursor');
        delete meta.dataset.reading;
      };
      chart.addEventListener('pointermove', probe);
      chart.addEventListener('pointerdown', probe);
      chart.addEventListener('pointerleave', clear);
      chart.addEventListener('pointercancel', clear);
    }
    track.classList.add('has-curve');
    if (prior) prior.chart.replaceWith(chart);
    else track.prepend(chart);
    charts.set(track, { chart, key, samples: span.samples, reset, period });
  }

  window.hudQuotaCurve = { mount, series, paths, describe };
})();
