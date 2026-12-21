'use strict';

// 两条共用时间轴的图分别按 TPS 和会话数缩放。
(() => {
  const root = document.getElementById('active-trend');
  const plot = root.querySelector('.active-trend-plot');
  const canvas = plot.querySelector('canvas');
  const context = canvas.getContext('2d');
  const [peakLabel, floorLabel, meanLabel] = plot.querySelectorAll('.active-trend-value');
  const readout = root.querySelector('output');
  const time = new Intl.DateTimeFormat('zh-CN', { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false });
  const padding = 5;
  const slots = 30;
  const windowMs = 60_000;
  const isSuspended = () => Boolean(document.hidden || window.HudData?.suspended);
  let points = [];
  let pointsSig = '';
  let selectedEnd = null;
  let lastPaintSig = '';
  let cachedW = 0;
  let cachedH = 0;
  let cachedDpr = 0;
  let dirtyWhileSuspended = false;
  let palette = null;

  const backBuilder = window.hudGpu?.PrimitiveBuilder ? new window.hudGpu.PrimitiveBuilder(512) : null;
  const dotBuilder = window.hudGpu?.PrimitiveBuilder ? new window.hudGpu.PrimitiveBuilder(128) : null;
  let ribbonBuf = null;

  function readPalette(force = false) {
    if (palette && !force) return palette;
    const style = getComputedStyle(root);
    const blue = style.getPropertyValue('--trend-blue').trim() || '#58a6ff';
    const red = style.getPropertyValue('--trend-red').trim() || '#ed919b';
    const surface = style.getPropertyValue('--surface').trim() || '#17191e';
    palette = {
      blue,
      red,
      surface,
      key: `${blue}|${red}|${surface}`,
    };
    return palette;
  }

  function computePointsSig(list) {
    if (!list || !list.length) return '';
    let s = String(list.length);
    for (let i = 0; i < list.length; i += 1) {
      const p = list[i];
      s += `|${p.end}:${p.tps === null ? 'n' : Math.round(p.tps * 10)}:${p.concurrency === null ? 'n' : Math.round(p.concurrency * 100)}`;
    }
    return s;
  }

  function syncCanvasSize(width, height) {
    const scale = window.hudGpu
      ? window.hudGpu.clampDpr(window.devicePixelRatio || 1)
      : Math.min(2, Math.max(1, window.devicePixelRatio || 1));
    const pw = Math.round(width * scale);
    const ph = Math.round(height * scale);
    if (canvas.width !== pw) canvas.width = pw;
    if (canvas.height !== ph) canvas.height = ph;
    cachedW = width;
    cachedH = height;
    cachedDpr = scale;
    return scale;
  }

  function guide(x1, x2, y1, y2) {
    context.beginPath();
    context.moveTo(x1, y1);
    context.lineTo(x2, y2);
    context.stroke();
  }

  function paintWebGL(width, height, scale, geom, colors) {
    const gpu = window.hudGpu;
    if (!gpu || !gpu.supported || !backBuilder || !dotBuilder) return false;
    const { step, x, barBase, barHeight, lineBase, countMax, y, selected, valid, peak, floor, mean, meanLineStart, dots, stems } = geom;

    backBuilder.reset();
    dotBuilder.reset();
    const parse = gpu.parseColor;
    const barDefaultTop = parse('#7a899e');
    const barDefaultBot = [barDefaultTop[0], barDefaultTop[1], barDefaultTop[2], 0.55];
    const barSelTop = parse('#a9c9ef');
    const barSelBot = [barSelTop[0], barSelTop[1], barSelTop[2], 0.72];

    for (let index = 0; index < points.length; index += 1) {
      const point = points[index];
      if (point.concurrency === null) continue;
      const bar = point.concurrency / countMax * barHeight;
      const barWidth = Math.max(1, step - 0.5);
      backBuilder.addRectGradient(
        x(index) - barWidth / 2,
        barBase - bar,
        barWidth,
        bar,
        index === selected ? barSelTop : barDefaultTop,
        index === selected ? barSelBot : barDefaultBot
      );
    }

    const blueRgba = parse(colors.blue);
    const areaTop = [blueRgba[0], blueRgba[1], blueRgba[2], 0.16];
    const areaBot = [blueRgba[0], blueRgba[1], blueRgba[2], 0.0];
    const ribbonEntries = [
      { points: [{ x: padding, y: lineBase, dist: 0 }, { x: width - padding, y: lineBase, dist: width - 2 * padding }], rgba: parse('#555b68'), baseOpacity: 0, dashOn: 0, dashPeriod: 0, speedPxPerSec: 0, lineWidth: 1, bornAtSec: 0 },
      { points: [{ x: padding, y: barBase, dist: 0 }, { x: width - padding, y: barBase, dist: width - 2 * padding }], rgba: parse('#555b68'), baseOpacity: 0, dashOn: 0, dashPeriod: 0, speedPxPerSec: 0, lineWidth: 1, bornAtSec: 0 },
    ];
    if (selected >= 0) {
      const sx = x(selected);
      ribbonEntries.push({
        points: [{ x: sx, y: 13, dist: 0 }, { x: sx, y: barBase, dist: Math.max(1, barBase - 13) }],
        rgba: parse('#9ba3b0'), baseOpacity: 0, dashOn: 0, dashPeriod: 0, speedPxPerSec: 0, lineWidth: 1, bornAtSec: 0,
      });
    }

    if (valid.length) {
      if (meanLineStart < width - padding) {
        const my = y(mean);
        ribbonEntries.push({
          points: [{ x: meanLineStart, y: my, dist: 0 }, { x: width - padding, y: my, dist: Math.max(1, width - padding - meanLineStart) }],
          rgba: parse('#9ba3b0'), baseOpacity: 0, dashOn: 3, dashPeriod: 6, speedPxPerSec: 0, lineWidth: 1, bornAtSec: 0,
        });
      }

      // 将连续 TPS 段落构建为光幕填充 + 抗锯齿折线
      let segment = [];
      let dist = 0;
      const flushSegment = () => {
        if (segment.length >= 2) {
          ribbonEntries.push({
            points: segment,
            rgba: blueRgba,
            baseOpacity: 0,
            dashOn: 0,
            dashPeriod: 0,
            speedPxPerSec: 0,
            lineWidth: 1.75,
            bornAtSec: 0,
          });
        }
        segment = [];
        dist = 0;
      };
      for (let index = 0; index < points.length; index += 1) {
        const point = points[index];
        if (point.tps === null) {
          flushSegment();
          continue;
        }
        const px = x(index);
        const py = y(point.tps);
        if (segment.length > 0) {
          const prev = segment[segment.length - 1];
          dist += Math.hypot(px - prev.x, py - prev.y);
          backBuilder.addQuadGradient(prev.x, prev.y, lineBase, px, py, lineBase, areaTop, areaBot);
        }
        segment.push({ x: px, y: py, dist });
      }
      flushSegment();

      for (let i = 0; i < stems.length; i += 1) {
        const stem = stems[i];
        ribbonEntries.push({
          points: [{ x: stem.x, y: stem.y1, dist: 0 }, { x: stem.x, y: stem.y2, dist: Math.max(1, Math.abs(stem.y2 - stem.y1)) }],
          rgba: parse(stem.color), baseOpacity: 0, dashOn: 0, dashPeriod: 0, speedPxPerSec: 0, lineWidth: 1, bornAtSec: 0,
        });
      }
      for (let i = 0; i < dots.length; i += 1) {
        const d = dots[i];
        dotBuilder.addDot(d.x, d.y, d.radius, parse(d.color));
      }
    }

    const built = gpu.buildRibbonGeometry(ribbonEntries, ribbonBuf);
    ribbonBuf = built.data;
    return gpu.renderTrendScene(context, width, height, scale, {
      backVerts: backBuilder.data,
      backCount: backBuilder.vertexCount,
      ribbonVerts: built.data,
      ribbonCount: built.vertexCount,
      dotVerts: dotBuilder.data,
      dotCount: dotBuilder.vertexCount,
      ringColor: parse(colors.surface),
    });
  }

  function paint(force = false) {
    if (isSuspended()) {
      dirtyWhileSuspended = true;
      return;
    }
    const { width, height } = canvas.getBoundingClientRect();
    if (!width || !height) return;
    const colors = readPalette(force);
    const scale = window.hudGpu
      ? window.hudGpu.clampDpr(window.devicePixelRatio || 1)
      : Math.min(2, Math.max(1, window.devicePixelRatio || 1));
    const selected = points.findIndex(point => point.end === selectedEnd);
    const paintSig = `${pointsSig}|sel:${selected}|${Math.round(width)}x${Math.round(height)}@${scale}|${colors.key}`;
    if (!force && paintSig === lastPaintSig) return;
    lastPaintSig = paintSig;
    dirtyWhileSuspended = false;

    syncCanvasSize(width, height);

    const step = (width - 2 * padding) / slots;
    const x = index => padding + (slots - points.length + index + .5) * step;
    const barBase = height - 2;
    const barHeight = 20;
    const lineBase = barBase - barHeight - 17;
    const yMax = Math.max(1, ...points.map(point => point.tps ?? 0));
    const countMax = Math.max(1, Math.ceil(Math.max(...points.map(point => point.concurrency ?? 0))));
    const y = value => lineBase - value / yMax * (lineBase - 20);
    const { blue, red, surface } = colors;

    const valid = points.filter(point => point.tps !== null);
    for (const label of [peakLabel, floorLabel, meanLabel]) label.hidden = !valid.length;

    let peak = 0;
    let floor = 0;
    let mean = 0;
    let meanLineStart = width;
    const dots = [];
    const stems = [];

    if (valid.length) {
      peak = Math.max(...valid.map(point => point.tps));
      floor = Math.min(...valid.map(point => point.tps));
      mean = valid.reduce((sum, point) => sum + point.tps, 0) / valid.length;
      const flat = peak === floor;
      peakLabel.hidden = flat;
      floorLabel.hidden = flat;
      const meanText = String(Math.round(mean));
      if (meanLabel.textContent !== meanText) meanLabel.textContent = meanText;
      meanLabel.style.top = `${y(mean)}px`;
      meanLineStart = meanLabel.offsetWidth ? meanLabel.offsetWidth + 5 : padding;

      for (let index = 0; index < points.length; index += 1) {
        const point = points[index];
        if (point.tps !== null && points[index - 1]?.tps == null && points[index + 1]?.tps == null) {
          dots.push({ x: x(index), y: y(point.tps), color: blue, radius: 2 });
        }
      }
      if (selected >= 0 && points[selected].tps !== null) {
        dots.push({ x: x(selected), y: y(points[selected].tps), color: '#e8edf6', radius: 3.5 });
      }
      for (const [label, value, labelY, color] of [
        [peakLabel, peak, 0, red], [floorLabel, floor, lineBase + 2, blue],
      ]) {
        if (label.hidden) continue;
        let index = -1;
        for (let i = points.length - 1; i >= 0; i -= 1) {
          if (points[i].tps === value) {
            index = i;
            break;
          }
        }
        const px = x(index);
        const valText = String(Math.round(value));
        if (label.textContent !== valText) label.textContent = valText;
        const halfWidth = label.offsetWidth / 2;
        label.style.left = `${Math.max(halfWidth, Math.min(width - halfWidth, px))}px`;
        label.style.top = `${labelY}px`;
        stems.push({ x: px, y1: label === peakLabel ? 13 : labelY, y2: y(value), color });
        dots.push({ x: px, y: y(value), color, radius: 3.5 });
      }
    }

    if (paintWebGL(width, height, scale, {
      step, x, barBase, barHeight, lineBase, countMax, y, selected, valid, peak, floor, mean, meanLineStart, dots, stems,
    }, colors)) {
      return;
    }

    // 2D Canvas 无损回退路径
    context.setTransform(scale, 0, 0, scale, 0, 0);
    context.clearRect(0, 0, width, height);

    for (let index = 0; index < points.length; index += 1) {
      const point = points[index];
      if (point.concurrency === null) continue;
      const bar = point.concurrency / countMax * barHeight;
      const barWidth = Math.max(1, step - .5);
      context.fillStyle = index === selected ? '#a9c9ef' : '#697688';
      context.fillRect(x(index) - barWidth / 2, barBase - bar, barWidth, bar);
    }
    context.lineWidth = 1;
    context.strokeStyle = '#555b68';
    guide(padding, width - padding, lineBase, lineBase);
    guide(padding, width - padding, barBase, barBase);
    if (selected >= 0) {
      context.strokeStyle = '#9ba3b0';
      guide(x(selected), x(selected), 13, barBase);
    }

    if (!valid.length) return;
    if (meanLineStart < width - padding) {
      context.strokeStyle = '#9ba3b0';
      context.setLineDash([3, 3]);
      guide(meanLineStart, width - padding, y(mean), y(mean));
      context.setLineDash([]);
    }

    context.strokeStyle = blue;
    context.lineWidth = 1.6;
    context.lineJoin = 'round';
    context.lineCap = 'round';
    context.beginPath();
    let connected = false;
    for (let index = 0; index < points.length; index += 1) {
      const point = points[index];
      if (point.tps === null) { connected = false; continue; }
      if (connected) context.lineTo(x(index), y(point.tps));
      else context.moveTo(x(index), y(point.tps));
      connected = true;
    }
    context.stroke();

    for (let i = 0; i < stems.length; i += 1) {
      const stem = stems[i];
      context.strokeStyle = stem.color;
      context.lineWidth = 1;
      guide(stem.x, stem.x, stem.y1, stem.y2);
    }
    for (let i = 0; i < dots.length; i += 1) {
      const d = dots[i];
      context.beginPath();
      context.arc(d.x, d.y, d.radius, 0, Math.PI * 2);
      context.fillStyle = d.color;
      context.strokeStyle = surface;
      context.lineWidth = 1;
      context.fill();
      context.stroke();
    }
  }

  function select(index, force = false) {
    const point = points[index];
    const nextEnd = point?.end ?? null;
    if (!force && nextEnd === selectedEnd && Boolean(point) !== readout.hidden) return;
    selectedEnd = nextEnd;
    readout.hidden = !point;
    if (point) {
      const speed = point.tps === null ? 'TPS —' : `${Math.round(point.tps)} TPS`;
      const count = point.concurrency === null ? '—' : point.concurrency.toFixed(1);
      readout.querySelector('strong').textContent = `${speed} · 并发 ${count}`;
      readout.querySelector('span').textContent = `${time.format(point.end - windowMs)}–${time.format(point.end)}`;
    }
    paint(force);
  }

  function selectPointer(event) {
    const rect = canvas.getBoundingClientRect();
    if (!rect.width) return;
    const slot = Math.floor((event.clientX - rect.left - padding) / (rect.width - 2 * padding) * slots);
    select(Math.min(points.length - 1, slot - slots + points.length));
  }

  plot.addEventListener('pointermove', selectPointer, { passive: true });
  plot.addEventListener('pointerdown', selectPointer, { passive: true });
  plot.addEventListener('pointerleave', () => { if (document.activeElement !== plot) select(-1); });
  plot.addEventListener('focus', () => { if (selectedEnd === null) select(points.length - 1); });
  plot.addEventListener('blur', () => select(-1));
  plot.addEventListener('keydown', event => {
    const at = points.findIndex(point => point.end === selectedEnd);
    const target = { ArrowLeft: Math.max(0, at - 1), ArrowRight: Math.min(points.length - 1, at + 1), Home: 0, End: points.length - 1, Escape: -1 };
    if (!Object.prototype.hasOwnProperty.call(target, event.key)) return;
    event.preventDefault();
    select(target[event.key]);
  });
  new ResizeObserver(() => {
    if (!isSuspended()) paint(true);
    else dirtyWhileSuspended = true;
  }).observe(canvas);
  const resumePaint = () => {
    if (!isSuspended() && dirtyWhileSuspended) paint(true);
  };
  document.addEventListener('visibilitychange', resumePaint);
  window.addEventListener('hud-visibility-change', resumePaint);
  window.hudGpu?.onContextChange(() => { if (!isSuspended()) paint(true); });

  window.hudLiveTrend = {
    update(history) {
      points = history;
      const nextSig = computePointsSig(points);
      const changed = nextSig !== pointsSig;
      pointsSig = nextSig;
      root.hidden = points.length === 0;
      const transit = root.closest('.transit');
      if (transit) transit.dataset.hasTrend = String(!root.hidden);
      if (root.hidden) {
        lastPaintSig = '';
        return;
      }
      if (changed) select(points.findIndex(point => point.end === selectedEnd), true);
    },
  };
})();
