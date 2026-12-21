'use strict';

/**
 * 共享离屏 WebGL2（GLSL 300 es）GPU 渲染引擎。
 *
 * 设计要点：
 * 1. 全页最多创建 1 个离屏 WebGL2 上下文，经 2D Canvas `drawImage` 合成到多个目标画布，
 *    避免触发 Chromium ~16 个 WebGL 上下文上限。
 * 2. 路由流光连线、30 分钟实时趋势图（折线 + 柱状 + 发光节点）、决策路径能量球均采用
 *    解析 SDF 抗锯齿着色器渲染；静态几何仅在数据/尺寸变化时打包上传 VBO，动画帧仅更新 u_time。
 * 3. 原生高刷直出（不加 30/60fps 锁），DPR 封顶 <= 2，页面隐藏/休眠/reduced-motion/无活跃动效时
 *    彻底取消 rAF（0% CPU 空转）。
 * 4. 严格防御单测 Mock 环境与 webglcontextlost，不可用时返回 false 让调用方无缝回退 2D/SVG。
 */
(() => {
  const MAX_DPR = 2;
  const COLOR_CACHE = new Map();

  function clampDpr(raw) {
    const value = Number(raw);
    if (!Number.isFinite(value) || value <= 1) return 1;
    return Math.min(MAX_DPR, value);
  }

  function parseColor(input, fallback = [0.6, 0.78, 1, 1]) {
    if (!input || typeof input !== 'string') return fallback;
    const key = input.trim().toLowerCase();
    if (!key) return fallback;
    const cached = COLOR_CACHE.get(key);
    if (cached) return cached;

    let rgba = null;
    if (key[0] === '#') {
      const hex = key.slice(1);
      if (hex.length === 3 || hex.length === 4) {
        const r = parseInt(hex[0] + hex[0], 16);
        const g = parseInt(hex[1] + hex[1], 16);
        const b = parseInt(hex[2] + hex[2], 16);
        const a = hex.length === 4 ? parseInt(hex[3] + hex[3], 16) / 255 : 1;
        if (!Number.isNaN(r) && !Number.isNaN(g) && !Number.isNaN(b) && !Number.isNaN(a)) {
          rgba = [r / 255, g / 255, b / 255, a];
        }
      } else if (hex.length === 6 || hex.length === 8) {
        const r = parseInt(hex.slice(0, 2), 16);
        const g = parseInt(hex.slice(2, 4), 16);
        const b = parseInt(hex.slice(4, 6), 16);
        const a = hex.length === 8 ? parseInt(hex.slice(6, 8), 16) / 255 : 1;
        if (!Number.isNaN(r) && !Number.isNaN(g) && !Number.isNaN(b) && !Number.isNaN(a)) {
          rgba = [r / 255, g / 255, b / 255, a];
        }
      }
    } else if (key.startsWith('rgb')) {
      const nums = key.match(/[\d.]+%?/g);
      if (nums && nums.length >= 3) {
        const ch = v => (v.endsWith('%') ? parseFloat(v) / 100 : parseFloat(v) / 255);
        const alpha = v => (v.endsWith('%') ? parseFloat(v) / 100 : parseFloat(v));
        const r = ch(nums[0]);
        const g = ch(nums[1]);
        const b = ch(nums[2]);
        const a = nums.length >= 4 ? alpha(nums[3]) : 1;
        if (Number.isFinite(r) && Number.isFinite(g) && Number.isFinite(b) && Number.isFinite(a)) {
          rgba = [
            Math.max(0, Math.min(1, r)),
            Math.max(0, Math.min(1, g)),
            Math.max(0, Math.min(1, b)),
            Math.max(0, Math.min(1, a)),
          ];
        }
      }
    }
    const result = rgba || fallback;
    if (COLOR_CACHE.size > 128) COLOR_CACHE.clear();
    COLOR_CACHE.set(key, result);
    return result;
  }

  /**
   * 解析 HUD 使用的 SVG 路径（支持 M / L / C 绝对命令），离散为带累积弧长的折线点序列。
   * 返回数组：[{ x, y, dist }, ...]
   */
  function sampleSvgPath(d) {
    if (!d || typeof d !== 'string') return [];
    const tokens = d.match(/[MLC]|[-+]?(?:\d+\.?\d*|\.\d+)(?:e[-+]?\d+)?/gi);
    if (!tokens || tokens.length < 3) return [];

    const points = [];
    let i = 0;
    let cmd = '';
    let cx = 0;
    let cy = 0;
    let totalDist = 0;

    const pushPoint = (x, y) => {
      if (points.length === 0) {
        points.push({ x, y, dist: 0 });
        return;
      }
      const prev = points[points.length - 1];
      const seg = Math.hypot(x - prev.x, y - prev.y);
      if (seg < 0.05) return;
      totalDist += seg;
      points.push({ x, y, dist: totalDist });
    };

    const nextNum = () => (i < tokens.length ? parseFloat(tokens[i++]) : NaN);

    while (i < tokens.length) {
      const tok = tokens[i];
      if (/^[MLC]$/i.test(tok)) {
        cmd = tok.toUpperCase();
        i += 1;
      }
      if (cmd === 'M') {
        const x = nextNum();
        const y = nextNum();
        if (!Number.isFinite(x) || !Number.isFinite(y)) break;
        cx = x;
        cy = y;
        pushPoint(cx, cy);
        cmd = 'L';
      } else if (cmd === 'L') {
        const x = nextNum();
        const y = nextNum();
        if (!Number.isFinite(x) || !Number.isFinite(y)) break;
        cx = x;
        cy = y;
        pushPoint(cx, cy);
      } else if (cmd === 'C') {
        const x1 = nextNum();
        const y1 = nextNum();
        const x2 = nextNum();
        const y2 = nextNum();
        const x3 = nextNum();
        const y3 = nextNum();
        if (
          !Number.isFinite(x1) || !Number.isFinite(y1) ||
          !Number.isFinite(x2) || !Number.isFinite(y2) ||
          !Number.isFinite(x3) || !Number.isFinite(y3)
        ) break;
        const chord = Math.hypot(x3 - cx, y3 - cy);
        const hull = Math.hypot(x1 - cx, y1 - cy) + Math.hypot(x2 - x1, y2 - y1) + Math.hypot(x3 - x2, y3 - y2);
        const estLen = (chord + hull) * 0.5;
        const steps = Math.max(8, Math.min(48, Math.ceil(estLen / 5)));
        const x0 = cx;
        const y0 = cy;
        for (let s = 1; s <= steps; s += 1) {
          const t = s / steps;
          const mt = 1 - t;
          const mt2 = mt * mt;
          const t2 = t * t;
          const px = mt2 * mt * x0 + 3 * mt2 * t * x1 + 3 * mt * t2 * x2 + t2 * t * x3;
          const py = mt2 * mt * y0 + 3 * mt2 * t * y1 + 3 * mt * t2 * y2 + t2 * t * y3;
          pushPoint(px, py);
        }
        cx = x3;
        cy = y3;
      } else {
        i += 1;
      }
    }
    return points;
  }

  /**
   * 将一组折线展开为抗锯齿 Ribbon 三角形网格。
   * 每个顶点 16 个 float：
   *   [0..1]   pos (x, y) CSS px
   *   [2..3]   normal (nx, ny)
   *   [4]      side (-1 or +1)
   *   [5]      dist (沿路径弧长 CSS px)
   *   [6]      totalLen (整条路径长度 CSS px)
   *   [7]      halfWidth (基础半宽 CSS px)
   *   [8..11]  color (r, g, b, baseAlpha)
   *   [12]     dashOn (实线段长，0 表示纯实线)
   *   [13]     dashPeriod (虚线周期)
   *   [14]     speedPxPerSec (流动速度)
   *   [15]     bornAtSec (入场脉冲起点秒，0 表示无入场脉冲；负值编码决策粒子模式)
   */
  const RIBBON_STRIDE_FLOATS = 16;

  function buildRibbonGeometry(entries, outBuffer) {
    let totalSegments = 0;
    for (let e = 0; e < entries.length; e += 1) {
      const pts = entries[e].points;
      if (pts && pts.length >= 2) totalSegments += pts.length - 1;
    }
    if (totalSegments === 0) return { data: outBuffer || new Float32Array(0), vertexCount: 0 };

    const neededFloats = totalSegments * 6 * RIBBON_STRIDE_FLOATS;
    const data = outBuffer && outBuffer.length >= neededFloats
      ? outBuffer
      : new Float32Array(Math.max(neededFloats, 1024));

    let offset = 0;
    const writeVertex = (
      x, y, nx, ny, side, dist, totalLen, halfW,
      r, g, b, baseA, dashOn, dashPeriod, speed, bornAtSec
    ) => {
      data[offset++] = x;
      data[offset++] = y;
      data[offset++] = nx;
      data[offset++] = ny;
      data[offset++] = side;
      data[offset++] = dist;
      data[offset++] = totalLen;
      data[offset++] = halfW;
      data[offset++] = r;
      data[offset++] = g;
      data[offset++] = b;
      data[offset++] = baseA;
      data[offset++] = dashOn;
      data[offset++] = dashPeriod;
      data[offset++] = speed;
      data[offset++] = bornAtSec;
    };

    for (let e = 0; e < entries.length; e += 1) {
      const entry = entries[e];
      const pts = entry.points;
      if (!pts || pts.length < 2) continue;
      const n = pts.length;
      const totalLen = pts[n - 1].dist || 1;
      const halfW = Math.max(0.4, (entry.lineWidth || 2) * 0.5);
      const col = entry.rgba;
      const r = col[0];
      const g = col[1];
      const b = col[2];
      const baseA = entry.baseOpacity || 0;
      const dashOn = entry.dashOn || 0;
      const dashPeriod = entry.dashPeriod || 0;
      const speed = entry.speedPxPerSec || 0;
      const bornAtSec = entry.bornAtSec || 0;

      // 预计算每个顶点的平滑 miter 法线，避免折角撕裂
      let prevNx = 0;
      let prevNy = 0;
      for (let k = 0; k < n - 1; k += 1) {
        const p0 = pts[k];
        const p1 = pts[k + 1];
        const dx = p1.x - p0.x;
        const dy = p1.y - p0.y;
        const segLen = Math.hypot(dx, dy);
        if (segLen < 1e-4) continue;
        const snx = -dy / segLen;
        const sny = dx / segLen;

        let n0x = snx;
        let n0y = sny;
        if (k > 0 && (prevNx !== 0 || prevNy !== 0)) {
          const mx = prevNx + snx;
          const my = prevNy + sny;
          const ml = Math.hypot(mx, my);
          if (ml > 0.25) {
            const dot = Math.max(0.5, (mx / ml) * snx + (my / ml) * sny);
            const scale = Math.min(1.6, 1 / dot);
            n0x = (mx / ml) * scale;
            n0y = (my / ml) * scale;
          }
        }

        let n1x = snx;
        let n1y = sny;
        if (k + 2 < n) {
          const p2 = pts[k + 2];
          const ndx = p2.x - p1.x;
          const ndy = p2.y - p1.y;
          const nlen = Math.hypot(ndx, ndy);
          if (nlen >= 1e-4) {
            const nnx = -ndy / nlen;
            const nny = ndx / nlen;
            const mx = snx + nnx;
            const my = sny + nny;
            const ml = Math.hypot(mx, my);
            if (ml > 0.25) {
              const dot = Math.max(0.5, (mx / ml) * snx + (my / ml) * sny);
              const scale = Math.min(1.6, 1 / dot);
              n1x = (mx / ml) * scale;
              n1y = (my / ml) * scale;
            }
          }
        }
        prevNx = snx;
        prevNy = sny;

        // 两三角形构成一个 quad：(p0-, p0+, p1+) 和 (p0-, p1+, p1-)
        writeVertex(p0.x, p0.y, n0x, n0y, -1, p0.dist, totalLen, halfW, r, g, b, baseA, dashOn, dashPeriod, speed, bornAtSec);
        writeVertex(p0.x, p0.y, n0x, n0y, +1, p0.dist, totalLen, halfW, r, g, b, baseA, dashOn, dashPeriod, speed, bornAtSec);
        writeVertex(p1.x, p1.y, n1x, n1y, +1, p1.dist, totalLen, halfW, r, g, b, baseA, dashOn, dashPeriod, speed, bornAtSec);

        writeVertex(p0.x, p0.y, n0x, n0y, -1, p0.dist, totalLen, halfW, r, g, b, baseA, dashOn, dashPeriod, speed, bornAtSec);
        writeVertex(p1.x, p1.y, n1x, n1y, +1, p1.dist, totalLen, halfW, r, g, b, baseA, dashOn, dashPeriod, speed, bornAtSec);
        writeVertex(p1.x, p1.y, n1x, n1y, -1, p1.dist, totalLen, halfW, r, g, b, baseA, dashOn, dashPeriod, speed, bornAtSec);
      }
    }
    return { data, vertexCount: offset / RIBBON_STRIDE_FLOATS };
  }

  // ==================== GLSL 300 es Shaders ====================

  const RIBBON_VS = `#version 300 es
precision highp float;

layout(location = 0) in vec2 a_pos;
layout(location = 1) in vec2 a_normal;
layout(location = 2) in float a_side;
layout(location = 3) in float a_dist;
layout(location = 4) in float a_totalLen;
layout(location = 5) in float a_halfWidth;
layout(location = 6) in vec4 a_color;
layout(location = 7) in vec4 a_anim; // x: dashOn, y: dashPeriod, z: speedPxPerSec, w: bornAtSec (or <0 packetStart)

uniform vec2 u_resolution;
uniform float u_time;
uniform float u_reduced;
uniform float u_aaPad;

out float v_cross;
out float v_dist;
out float v_totalLen;
out float v_halfWidth;
out vec4 v_color;
out vec4 v_anim;
out float v_pulseAlpha;
out float v_expandHalfW;

void main() {
  float halfW = a_halfWidth;
  float pulseAlpha = 1.0;

  if (u_reduced < 0.5 && a_anim.w > 0.0) {
    float age = u_time - a_anim.w;
    if (age >= 0.0 && age < 0.32) {
      float t = age / 0.32;
      float extra = halfW * 0.5;
      if (t < 0.4) {
        float p = t / 0.4;
        pulseAlpha = 0.3 + 0.7 * p;
        halfW += extra * p;
      } else {
        float p = (t - 0.4) / 0.6;
        pulseAlpha = 1.0 - 0.14 * p;
        halfW += extra * (1.0 - p);
      }
    }
  }

  // 为发光光球/抗锯齿边缘留出足够外扩余量
  float extraPad = a_anim.w < -0.5 ? max(u_aaPad, 4.5) : u_aaPad;
  float expand = halfW + extraPad;
  vec2 pos = a_pos + a_normal * (a_side * expand);
  vec2 clip = (pos / u_resolution) * 2.0 - 1.0;
  gl_Position = vec4(clip.x, -clip.y, 0.0, 1.0);

  v_cross = a_side * expand;
  v_dist = a_dist;
  v_totalLen = a_totalLen;
  v_halfWidth = halfW;
  v_color = a_color;
  v_anim = a_anim;
  v_pulseAlpha = pulseAlpha;
  v_expandHalfW = expand;
}
`;

  const RIBBON_FS = `#version 300 es
precision highp float;

in float v_cross;
in float v_dist;
in float v_totalLen;
in float v_halfWidth;
in vec4 v_color;
in vec4 v_anim;
in float v_pulseAlpha;
in float v_expandHalfW;

uniform float u_time;
uniform float u_reduced;
uniform float u_pxSize;

out vec4 outColor;

void main() {
  float aa = max(0.65, u_pxSize * 0.9);
  float absCross = abs(v_cross);

  // 模式 B：决策路由能量球（bornAtSec < -0.5，绝对值编码起点时间 + 1.0）
  if (v_anim.w < -0.5) {
    float startSec = -v_anim.w - 1.0;
    float progress = (u_time - startSec) / 1.0;
    // 基础细线
    float lineCov = 1.0 - smoothstep(v_halfWidth - aa, v_halfWidth + aa, absCross);
    float baseA = v_color.a * lineCov;
    vec3 col = v_color.rgb * baseA;
    float alpha = baseA;

    if (u_reduced < 0.5 && progress >= 0.0 && progress <= 1.0) {
      float headDist = progress * v_totalLen;
      float delta = headDist - v_dist;
      float fade = smoothstep(0.0, 0.12, progress) * (1.0 - smoothstep(0.82, 1.0, progress));
      // 能量核心圆球（半径 ~2.2px）
      float orbDist = length(vec2(delta, v_cross));
      float core = (1.0 - smoothstep(1.8, 2.7, orbDist)) * fade;
      float halo = exp(-orbDist * orbDist * 0.18) * 0.55 * fade;
      // 柔和拖尾（14px 长）
      float trailAlong = (delta >= 0.0 && delta <= 16.0) ? (1.0 - delta / 16.0) : 0.0;
      float trail = trailAlong * trailAlong * lineCov * 0.72 * fade;
      float glowA = clamp(core + halo + trail, 0.0, 1.0);
      vec3 glowCol = mix(v_color.rgb, vec3(1.0), core * 0.45);
      // 预乘 alpha 叠加
      col = glowCol * glowA + col * (1.0 - glowA);
      alpha = glowA + alpha * (1.0 - glowA);
    }
    if (alpha < 0.002) discard;
    outColor = vec4(col, alpha);
    return;
  }

  // 模式 A：标准拓扑连线 & 虚线流光
  float edgeCov = 1.0 - smoothstep(v_halfWidth - aa, v_halfWidth + aa, absCross);
  if (edgeCov <= 0.001) discard;

  float dashOn = v_anim.x;
  float dashPeriod = v_anim.y;
  float speed = v_anim.z;

  float dashMask = 1.0;
  float headBoost = 0.0;
  if (dashPeriod > 0.5 && dashOn > 0.1) {
    float shift = u_reduced > 0.5 ? 0.0 : (u_time * speed);
    float phase = mod(v_dist - shift, dashPeriod);
    // 圆角胶囊端头：在 dashOn 两端做柔和羽化
    float leftFade = smoothstep(0.0, aa * 1.4, phase);
    float rightFade = 1.0 - smoothstep(dashOn - aa * 1.4, dashOn, phase);
    dashMask = leftFade * rightFade;
    if (u_reduced < 0.5) {
      // 流光前沿微亮，增强高刷视觉锐度
      float headNorm = clamp(phase / max(dashOn, 1.0), 0.0, 1.0);
      headBoost = pow(headNorm, 3.0) * 0.22 * dashMask;
    }
  }

  float baseAlpha = v_color.a * v_pulseAlpha;
  float strokeAlpha = dashMask * v_pulseAlpha;
  // 在底线之上叠加流光虚线（预乘 alpha）
  float finalAlpha = clamp(max(baseAlpha, strokeAlpha), 0.0, 1.0) * edgeCov;
  if (finalAlpha < 0.002) discard;
  vec3 finalRgb = mix(v_color.rgb, vec3(1.0), headBoost);
  outColor = vec4(finalRgb * finalAlpha, finalAlpha);
}
`;

  // 通用 2D 图元（渐变填充多边形 / 圆角柱 / 发光圆点）着色器
  const PRIM_VS = `#version 300 es
precision highp float;

layout(location = 0) in vec2 a_pos;
layout(location = 1) in vec4 a_color;
layout(location = 2) in vec4 a_uvKind; // x,y: local uv (-1..1), z: kind (0=solid, 1=circle+ring, 2=roundedRect), w: param

uniform vec2 u_resolution;

out vec4 v_color;
out vec4 v_uvKind;

void main() {
  vec2 clip = (a_pos / u_resolution) * 2.0 - 1.0;
  gl_Position = vec4(clip.x, -clip.y, 0.0, 1.0);
  v_color = a_color;
  v_uvKind = a_uvKind;
}
`;

  const PRIM_FS = `#version 300 es
precision highp float;

in vec4 v_color;
in vec4 v_uvKind;

uniform vec4 u_ringColor;
uniform float u_pxSize;

out vec4 outColor;

void main() {
  float kind = v_uvKind.z;
  if (kind < 0.5) {
    // 纯色/渐变三角片
    float a = v_color.a;
    if (a < 0.002) discard;
    outColor = vec4(v_color.rgb * a, a);
    return;
  }
  if (kind < 1.5) {
    // 抗锯齿发光节点：uv 在 [-1, 1]，w 为像素半径（含 1px 描边）
    float radPx = max(2.0, v_uvKind.w);
    float distPx = length(v_uvKind.xy) * radPx;
    float innerR = max(1.0, radPx - 1.15);
    float aa = max(0.65, u_pxSize * 0.9);
    float outerCov = 1.0 - smoothstep(radPx - aa, radPx, distPx);
    if (outerCov <= 0.002) discard;
    float innerCov = 1.0 - smoothstep(innerR - aa, innerR + aa * 0.3, distPx);
    vec3 rgb = mix(u_ringColor.rgb, v_color.rgb, innerCov);
    float a = outerCov * v_color.a;
    outColor = vec4(rgb * a, a);
    return;
  }
  // kind >= 1.5: 顶部微圆角柱子，uv.x in [0, w], uv.y in [0, h], w=radius
  float a = v_color.a;
  if (a < 0.002) discard;
  outColor = vec4(v_color.rgb * a, a);
}
`;

  function compileShader(gl, type, source) {
    const shader = gl.createShader(type);
    if (!shader) return null;
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
      gl.deleteShader(shader);
      return null;
    }
    return shader;
  }

  function createProgram(gl, vsSrc, fsSrc) {
    const vs = compileShader(gl, gl.VERTEX_SHADER, vsSrc);
    const fs = compileShader(gl, gl.FRAGMENT_SHADER, fsSrc);
    if (!vs || !fs) {
      if (vs) gl.deleteShader(vs);
      if (fs) gl.deleteShader(fs);
      return null;
    }
    const program = gl.createProgram();
    if (!program) {
      gl.deleteShader(vs);
      gl.deleteShader(fs);
      return null;
    }
    gl.attachShader(program, vs);
    gl.attachShader(program, fs);
    gl.linkProgram(program);
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
      gl.deleteProgram(program);
      return null;
    }
    return program;
  }

  /**
   * 单共享离屏 WebGL2 渲染器实例
   */
  class SharedWebGL2Engine {
    constructor() {
      this.canvas = null;
      this.gl = null;
      this.supported = false;
      this.lost = false;
      this.eventSuspended = false;
      this.ribbonProg = null;
      this.ribbonLocs = null;
      this.ribbonVao = null;
      this.ribbonVbo = null;
      this.ribbonLayerVbos = new Map();
      this.primProg = null;
      this.primLocs = null;
      this.primVao = null;
      this.primVbo = null;
      this.listeners = new Set();
      this.animCallbacks = new Map();
      this.rafId = 0;
      this.epoch = typeof performance !== 'undefined' ? performance.now() : Date.now();
      this.reducedQuery = typeof window !== 'undefined' && typeof window.matchMedia === 'function'
        ? window.matchMedia('(prefers-reduced-motion: reduce)')
        : { matches: false, addEventListener() {} };

      this._initContext();
      this._bindLifecycle();
    }

    _initContext() {
      if (typeof document === 'undefined' || typeof document.createElement !== 'function') return;
      if (typeof WebGL2RenderingContext !== 'function') return;
      const canvas = document.createElement('canvas');
      if (!canvas || typeof canvas.getContext !== 'function') return;
      let gl = null;
      try {
        gl = canvas.getContext('webgl2', {
          alpha: true,
          antialias: false,
          depth: false,
          stencil: false,
          premultipliedAlpha: true,
          preserveDrawingBuffer: false,
          powerPreference: 'high-performance',
        });
      } catch {
        gl = null;
      }
      if (!gl || !(gl instanceof WebGL2RenderingContext)) return;
      this.canvas = canvas;
      this.gl = gl;
      if (!this._buildResources()) {
        this.gl = null;
        this.canvas = null;
        return;
      }
      this.supported = true;
      this.lost = false;
      canvas.addEventListener('webglcontextlost', event => {
        event.preventDefault();
        this.lost = true;
        this.supported = false;
        this._stopRaf();
        this._notifyContextChange(false);
      });
      canvas.addEventListener('webglcontextrestored', () => {
        this.lost = false;
        if (this._buildResources()) {
          this.supported = true;
          this._notifyContextChange(true);
          this.syncLoop();
        }
      });
    }

    _buildResources() {
      const gl = this.gl;
      if (!gl) return false;
      const ribbonProg = createProgram(gl, RIBBON_VS, RIBBON_FS);
      const primProg = createProgram(gl, PRIM_VS, PRIM_FS);
      if (!ribbonProg || !primProg) {
        if (ribbonProg) gl.deleteProgram(ribbonProg);
        if (primProg) gl.deleteProgram(primProg);
        return false;
      }
      this.ribbonProg = ribbonProg;
      this.ribbonLocs = {
        resolution: gl.getUniformLocation(ribbonProg, 'u_resolution'),
        time: gl.getUniformLocation(ribbonProg, 'u_time'),
        reduced: gl.getUniformLocation(ribbonProg, 'u_reduced'),
        aaPad: gl.getUniformLocation(ribbonProg, 'u_aaPad'),
        pxSize: gl.getUniformLocation(ribbonProg, 'u_pxSize'),
      };
      this.ribbonVao = gl.createVertexArray();
      this.ribbonVbo = gl.createBuffer();
      this.ribbonLayerVbos.clear();
      this._bindRibbonAttribs(this.ribbonVbo);

      this.primProg = primProg;
      this.primLocs = {
        resolution: gl.getUniformLocation(primProg, 'u_resolution'),
        ringColor: gl.getUniformLocation(primProg, 'u_ringColor'),
        pxSize: gl.getUniformLocation(primProg, 'u_pxSize'),
      };
      this.primVao = gl.createVertexArray();
      this.primVbo = gl.createBuffer();
      gl.bindVertexArray(this.primVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, this.primVbo);
      const pStride = 10 * 4;
      gl.enableVertexAttribArray(0); gl.vertexAttribPointer(0, 2, gl.FLOAT, false, pStride, 0);
      gl.enableVertexAttribArray(1); gl.vertexAttribPointer(1, 4, gl.FLOAT, false, pStride, 8);
      gl.enableVertexAttribArray(2); gl.vertexAttribPointer(2, 4, gl.FLOAT, false, pStride, 24);
      gl.bindVertexArray(null);

      gl.enable(gl.BLEND);
      gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
      return true;
    }

    _bindRibbonAttribs(vbo) {
      const gl = this.gl;
      gl.bindVertexArray(this.ribbonVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
      const rStride = RIBBON_STRIDE_FLOATS * 4;
      gl.enableVertexAttribArray(0); gl.vertexAttribPointer(0, 2, gl.FLOAT, false, rStride, 0);
      gl.enableVertexAttribArray(1); gl.vertexAttribPointer(1, 2, gl.FLOAT, false, rStride, 8);
      gl.enableVertexAttribArray(2); gl.vertexAttribPointer(2, 1, gl.FLOAT, false, rStride, 16);
      gl.enableVertexAttribArray(3); gl.vertexAttribPointer(3, 1, gl.FLOAT, false, rStride, 20);
      gl.enableVertexAttribArray(4); gl.vertexAttribPointer(4, 1, gl.FLOAT, false, rStride, 24);
      gl.enableVertexAttribArray(5); gl.vertexAttribPointer(5, 1, gl.FLOAT, false, rStride, 28);
      gl.enableVertexAttribArray(6); gl.vertexAttribPointer(6, 4, gl.FLOAT, false, rStride, 32);
      gl.enableVertexAttribArray(7); gl.vertexAttribPointer(7, 4, gl.FLOAT, false, rStride, 48);
    }

    _bindLifecycle() {
      if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') {
        document.addEventListener('visibilitychange', () => this.syncLoop());
      }
      if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
        window.addEventListener('hud-visibility-change', event => {
          if (typeof event?.detail?.suspended === 'boolean') {
            this.eventSuspended = event.detail.suspended;
          }
          this.syncLoop();
        });
      }
      if (this.reducedQuery && typeof this.reducedQuery.addEventListener === 'function') {
        this.reducedQuery.addEventListener('change', () => this.syncLoop(true));
      }
    }

    onContextChange(fn) {
      this.listeners.add(fn);
      return () => this.listeners.delete(fn);
    }

    _notifyContextChange(available) {
      for (const fn of this.listeners) {
        try { fn(available); } catch {}
      }
    }

    isSuspended() {
      return Boolean(
        this.eventSuspended
        || (typeof document !== 'undefined' && document.hidden)
        || (typeof window !== 'undefined' && window.HudData?.suspended)
      );
    }

    isReduced() {
      return Boolean(this.reducedQuery?.matches);
    }

    elapsedSec(now) {
      return ((now ?? performance.now()) - this.epoch) / 1000;
    }

    ensureOffscreenSize(pw, ph) {
      if (!this.canvas || !this.gl) return false;
      if (pw <= 0 || ph <= 0) return false;
      // 只扩容不频繁缩容，避免不同尺寸子画布交替绘制时频繁重分配 GPU 后备缓冲
      if (this.canvas.width < pw) this.canvas.width = pw;
      if (this.canvas.height < ph) this.canvas.height = ph;
      return true;
    }

    _prepareViewport(pw, ph) {
      const gl = this.gl;
      if (!this.ensureOffscreenSize(pw, ph)) return false;
      // WebGL 坐标系原点在左下，将渲染视口贴齐离屏画布左上角 (0, canvas.height - ph)，
      // 这样 drawImage(shared, 0, 0, pw, ph, ...) 即可精确取左上区域。
      const yOffset = this.canvas.height - ph;
      gl.enable(gl.SCISSOR_TEST);
      gl.viewport(0, yOffset, pw, ph);
      gl.scissor(0, yOffset, pw, ph);
      gl.clearColor(0, 0, 0, 0);
      gl.clear(gl.COLOR_BUFFER_BIT);
      return true;
    }

    _blitToTarget(targetCtx, pw, ph) {
      const gl = this.gl;
      gl.disable(gl.SCISSOR_TEST);
      if (typeof targetCtx.drawImage !== 'function') return false;
      targetCtx.setTransform(1, 0, 0, 1, 0, 0);
      targetCtx.clearRect(0, 0, pw, ph);
      targetCtx.drawImage(this.canvas, 0, 0, pw, ph, 0, 0, pw, ph);
      return true;
    }

    /**
     * 渲染一组打包好的 Ribbon 网格到目标 2D Canvas（零额外 WebGL 上下文）。
     * 若传入 cacheKey 与 version，则纯动画帧直接复用驻留 GPU 的 VBO，零 CPU→GPU 传输。
     */
    renderRibbons(targetCtx, cssW, cssH, dpr, vertexData, vertexCount, nowSec, isReduced, cacheKey = '', version = -1) {
      if (!this.supported || this.lost || !targetCtx || vertexCount <= 0) return false;
      const pw = Math.round(cssW * dpr);
      const ph = Math.round(cssH * dpr);
      if (pw <= 0 || ph <= 0) return false;
      if (!this._prepareViewport(pw, ph)) return false;

      const gl = this.gl;
      gl.useProgram(this.ribbonProg);
      let vbo = this.ribbonVbo;
      let needsUpload = true;
      if (cacheKey) {
        let entry = this.ribbonLayerVbos.get(cacheKey);
        if (!entry) {
          entry = { vbo: gl.createBuffer(), version: -1 };
          this.ribbonLayerVbos.set(cacheKey, entry);
        }
        vbo = entry.vbo;
        if (entry.version === version && version >= 0) {
          needsUpload = false;
        } else {
          entry.version = version;
        }
      }
      this._bindRibbonAttribs(vbo);
      if (needsUpload) {
        gl.bufferData(
          gl.ARRAY_BUFFER,
          vertexData.subarray(0, vertexCount * RIBBON_STRIDE_FLOATS),
          gl.DYNAMIC_DRAW
        );
      }
      gl.uniform2f(this.ribbonLocs.resolution, cssW, cssH);
      gl.uniform1f(this.ribbonLocs.time, nowSec);
      gl.uniform1f(this.ribbonLocs.reduced, isReduced ? 1.0 : 0.0);
      gl.uniform1f(this.ribbonLocs.aaPad, Math.max(1.25, 1.5 / dpr));
      gl.uniform1f(this.ribbonLocs.pxSize, 1.0 / dpr);
      gl.drawArrays(gl.TRIANGLES, 0, vertexCount);
      gl.bindVertexArray(null);

      return this._blitToTarget(targetCtx, pw, ph);
    }

    /**
     * 混合渲染 2D 图元（背景柱状/光幕/圆点）+ 抗锯齿折线（用于 30 分钟实时 TPS 趋势图）。
     */
    renderTrendScene(targetCtx, cssW, cssH, dpr, scene) {
      if (!this.supported || this.lost || !targetCtx) return false;
      const pw = Math.round(cssW * dpr);
      const ph = Math.round(cssH * dpr);
      if (pw <= 0 || ph <= 0) return false;
      if (!this._prepareViewport(pw, ph)) return false;

      const gl = this.gl;
      const pxSize = 1.0 / dpr;

      // 1) 背景柱状图 + 折线下方柔和渐变光幕
      if (scene.backVerts && scene.backCount > 0) {
        gl.useProgram(this.primProg);
        gl.bindVertexArray(this.primVao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this.primVbo);
        gl.bufferData(gl.ARRAY_BUFFER, scene.backVerts.subarray(0, scene.backCount * 10), gl.DYNAMIC_DRAW);
        gl.uniform2f(this.primLocs.resolution, cssW, cssH);
        gl.uniform4fv(this.primLocs.ringColor, scene.ringColor);
        gl.uniform1f(this.primLocs.pxSize, pxSize);
        gl.drawArrays(gl.TRIANGLES, 0, scene.backCount);
      }

      // 2) 引导线、均值虚线、TPS 主折线
      if (scene.ribbonVerts && scene.ribbonCount > 0) {
        gl.useProgram(this.ribbonProg);
        this._bindRibbonAttribs(this.ribbonVbo);
        gl.bufferData(
          gl.ARRAY_BUFFER,
          scene.ribbonVerts.subarray(0, scene.ribbonCount * RIBBON_STRIDE_FLOATS),
          gl.DYNAMIC_DRAW
        );
        gl.uniform2f(this.ribbonLocs.resolution, cssW, cssH);
        gl.uniform1f(this.ribbonLocs.time, 0);
        gl.uniform1f(this.ribbonLocs.reduced, 1.0);
        gl.uniform1f(this.ribbonLocs.aaPad, Math.max(1.1, 1.4 / dpr));
        gl.uniform1f(this.ribbonLocs.pxSize, pxSize);
        gl.drawArrays(gl.TRIANGLES, 0, scene.ribbonCount);
      }

      // 3) 峰值/谷值/选中发光节点（叠在折线之上）
      if (scene.dotVerts && scene.dotCount > 0) {
        gl.useProgram(this.primProg);
        gl.bindVertexArray(this.primVao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this.primVbo);
        gl.bufferData(gl.ARRAY_BUFFER, scene.dotVerts.subarray(0, scene.dotCount * 10), gl.DYNAMIC_DRAW);
        gl.uniform2f(this.primLocs.resolution, cssW, cssH);
        gl.uniform4fv(this.primLocs.ringColor, scene.ringColor);
        gl.uniform1f(this.primLocs.pxSize, pxSize);
        gl.drawArrays(gl.TRIANGLES, 0, scene.dotCount);
      }

      gl.bindVertexArray(null);
      return this._blitToTarget(targetCtx, pw, ph);
    }

    /**
     * 统一高刷 rAF 动画调度注册表。
     * 注册的回调返回 true 表示仍需下一帧，返回 false 自动注销。
     */
    setAnimator(key, callback) {
      if (typeof callback === 'function') {
        this.animCallbacks.set(key, callback);
      } else {
        this.animCallbacks.delete(key);
      }
      this.syncLoop();
    }

    _stopRaf() {
      if (this.rafId) {
        cancelAnimationFrame(this.rafId);
        this.rafId = 0;
      }
    }

    syncLoop(forceStaticPaint = false) {
      if (this.animCallbacks.size === 0 || this.isSuspended()) {
        this._stopRaf();
        return;
      }
      if (this.isReduced()) {
        this._stopRaf();
        if (forceStaticPaint) {
          const now = performance.now();
          for (const [, cb] of this.animCallbacks) {
            try { cb(now, true); } catch {}
          }
        }
        return;
      }
      if (!this.rafId && typeof requestAnimationFrame === 'function') {
        const tick = now => {
          this.rafId = 0;
          if (this.isSuspended() || this.animCallbacks.size === 0) return;
          const reduced = this.isReduced();
          let anyNeedNext = false;
          for (const [key, cb] of [...this.animCallbacks]) {
            let keep = false;
            try { keep = Boolean(cb(now, reduced)); } catch { keep = false; }
            if (!keep) this.animCallbacks.delete(key);
            else anyNeedNext = true;
          }
          if (anyNeedNext && !reduced && !this.isSuspended() && this.animCallbacks.size > 0) {
            this.rafId = requestAnimationFrame(tick);
          }
        };
        this.rafId = requestAnimationFrame(tick);
      }
    }
  }

  /**
   * 面向路径流光图层的几何缓存包装（同时支持路由连线与决策粒子流）：
   * 仅在路径集合增删改时重算贝塞尔细分并重建 Float32Array，纯动画帧零分配零重建。
   */
  class RibbonBatchCache {
    constructor() {
      this.entries = new Map();
      this.dirty = false;
      this.buffer = null;
      this.vertexCount = 0;
      this.version = 0;
    }

    get size() {
      return this.entries.size;
    }

    has(key) {
      return this.entries.has(key);
    }

    upsert(key, spec) {
      let item = this.entries.get(key);
      const rgba = parseColor(spec.strokeColor);
      if (!item) {
        item = {
          key,
          d: spec.d,
          points: sampleSvgPath(spec.d),
          rgba,
          strokeColor: spec.strokeColor,
          baseOpacity: spec.baseOpacity || 0,
          dashOn: spec.dashOn || 0,
          dashPeriod: spec.dashPeriod || 0,
          speedPxPerSec: spec.speedPxPerSec || 0,
          lineWidth: spec.lineWidth || 2,
          bornAtSec: spec.bornAtSec || 0,
        };
        this.entries.set(key, item);
        this.dirty = true;
        return;
      }
      let changed = false;
      if (item.d !== spec.d) {
        item.d = spec.d;
        item.points = sampleSvgPath(spec.d);
        changed = true;
      }
      if (
        item.strokeColor !== spec.strokeColor ||
        item.baseOpacity !== (spec.baseOpacity || 0) ||
        item.dashOn !== (spec.dashOn || 0) ||
        item.dashPeriod !== (spec.dashPeriod || 0) ||
        item.speedPxPerSec !== (spec.speedPxPerSec || 0) ||
        item.lineWidth !== (spec.lineWidth || 2) ||
        (spec.forceBornAt && item.bornAtSec !== (spec.bornAtSec || 0))
      ) {
        item.strokeColor = spec.strokeColor;
        item.rgba = rgba;
        item.baseOpacity = spec.baseOpacity || 0;
        item.dashOn = spec.dashOn || 0;
        item.dashPeriod = spec.dashPeriod || 0;
        item.speedPxPerSec = spec.speedPxPerSec || 0;
        item.lineWidth = spec.lineWidth || 2;
        if (spec.forceBornAt) item.bornAtSec = spec.bornAtSec || 0;
        changed = true;
      }
      if (changed) this.dirty = true;
    }

    prune(activeKeys) {
      for (const key of this.entries.keys()) {
        if (!activeKeys.has(key)) {
          this.entries.delete(key);
          this.dirty = true;
        }
      }
    }

    clear() {
      if (this.entries.size === 0 && this.vertexCount === 0) return;
      this.entries.clear();
      this.vertexCount = 0;
      this.dirty = false;
      this.version += 1;
    }

    rebuildIfNeeded() {
      if (!this.dirty) return;
      const list = [];
      for (const item of this.entries.values()) list.push(item);
      const built = buildRibbonGeometry(list, this.buffer);
      this.buffer = built.data;
      this.vertexCount = built.vertexCount;
      this.dirty = false;
      this.version += 1;
    }
  }

  /**
   * 为 2D 图元（柱状图、渐变区域、SDF 发光节点）提供可复用 Float32Array 构建器。
   */
  class PrimitiveBuilder {
    constructor(initialFloats = 1024) {
      this.data = new Float32Array(initialFloats);
      this.vertexCount = 0;
    }

    reset() {
      this.vertexCount = 0;
    }

    _ensure(extraVerts) {
      const needed = (this.vertexCount + extraVerts) * 10;
      if (needed <= this.data.length) return;
      const next = new Float32Array(Math.max(needed, this.data.length * 2));
      next.set(this.data);
      this.data = next;
    }

    _push(x, y, r, g, b, a, u, v, kind, param) {
      let o = this.vertexCount * 10;
      this.data[o++] = x;
      this.data[o++] = y;
      this.data[o++] = r;
      this.data[o++] = g;
      this.data[o++] = b;
      this.data[o++] = a;
      this.data[o++] = u;
      this.data[o++] = v;
      this.data[o++] = kind;
      this.data[o++] = param;
      this.vertexCount += 1;
    }

    addRectGradient(x, y, w, h, topRgba, bottomRgba) {
      if (w <= 0 || h <= 0) return;
      this._ensure(6);
      const x1 = x + w;
      const y1 = y + h;
      const [tr, tg, tb, ta] = topRgba;
      const [br, bg, bb, ba] = bottomRgba || topRgba;
      this._push(x, y, tr, tg, tb, ta, 0, 0, 0, 0);
      this._push(x1, y, tr, tg, tb, ta, 1, 0, 0, 0);
      this._push(x1, y1, br, bg, bb, ba, 1, 1, 0, 0);
      this._push(x, y, tr, tg, tb, ta, 0, 0, 0, 0);
      this._push(x1, y1, br, bg, bb, ba, 1, 1, 0, 0);
      this._push(x, y1, br, bg, bb, ba, 0, 1, 0, 0);
    }

    addQuadGradient(x0, y0Top, y0Bot, x1, y1Top, y1Bot, topRgba, bottomRgba) {
      this._ensure(6);
      const [tr, tg, tb, ta] = topRgba;
      const [br, bg, bb, ba] = bottomRgba;
      this._push(x0, y0Top, tr, tg, tb, ta, 0, 0, 0, 0);
      this._push(x1, y1Top, tr, tg, tb, ta, 1, 0, 0, 0);
      this._push(x1, y1Bot, br, bg, bb, ba, 1, 1, 0, 0);
      this._push(x0, y0Top, tr, tg, tb, ta, 0, 0, 0, 0);
      this._push(x1, y1Bot, br, bg, bb, ba, 1, 1, 0, 0);
      this._push(x0, y0Bot, br, bg, bb, ba, 0, 1, 0, 0);
    }

    addDot(cx, cy, radius, rgba) {
      const r = Math.max(1.5, radius) + 1.15;
      this._ensure(6);
      const [cr, cg, cb, ca] = rgba;
      this._push(cx - r, cy - r, cr, cg, cb, ca, -1, -1, 1, r);
      this._push(cx + r, cy - r, cr, cg, cb, ca, 1, -1, 1, r);
      this._push(cx + r, cy + r, cr, cg, cb, ca, 1, 1, 1, r);
      this._push(cx - r, cy - r, cr, cg, cb, ca, -1, -1, 1, r);
      this._push(cx + r, cy + r, cr, cg, cb, ca, 1, 1, 1, r);
      this._push(cx - r, cy + r, cr, cg, cb, ca, -1, 1, 1, r);
    }
  }

  const engine = new SharedWebGL2Engine();

  window.hudGpu = {
    MAX_DPR,
    clampDpr,
    parseColor,
    sampleSvgPath,
    buildRibbonGeometry,
    RibbonBatchCache,
    PrimitiveBuilder,
    get supported() { return engine.supported && !engine.lost; },
    get activeAnimators() { return engine.animCallbacks.size; },
    get running() { return Boolean(engine.rafId); },
    elapsedSec: now => engine.elapsedSec(now),
    onContextChange: fn => engine.onContextChange(fn),
    renderRibbons: (targetCtx, cssW, cssH, dpr, data, count, nowSec, isReduced, cacheKey, version) =>
      engine.renderRibbons(targetCtx, cssW, cssH, dpr, data, count, nowSec, isReduced, cacheKey, version),
    renderTrendScene: (targetCtx, cssW, cssH, dpr, scene) =>
      engine.renderTrendScene(targetCtx, cssW, cssH, dpr, scene),
    setAnimator: (key, cb) => engine.setAnimator(key, cb),
    syncLoop: force => engine.syncLoop(force),
    shaders: { RIBBON_VS, RIBBON_FS, PRIM_VS, PRIM_FS },
  };
})();
