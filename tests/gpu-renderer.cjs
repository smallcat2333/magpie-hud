'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.resolve(__dirname, '..');
const gpuSrc = fs.readFileSync(path.join(root, 'ui/gpu-renderer.js'), 'utf8');
const trendSrc = fs.readFileSync(path.join(root, 'ui/live-trend.js'), 'utf8');

function createFakeGlClass() {
  class FakeWebGL2RenderingContext {
    constructor() {
      this.VERTEX_SHADER = 0x8b31;
      this.FRAGMENT_SHADER = 0x8b30;
      this.COMPILE_STATUS = 0x8b81;
      this.LINK_STATUS = 0x8b82;
      this.ARRAY_BUFFER = 0x8892;
      this.FLOAT = 0x1406;
      this.BLEND = 0x0be2;
      this.ONE = 1;
      this.ONE_MINUS_SRC_ALPHA = 0x0303;
      this.SCISSOR_TEST = 0x0c11;
      this.COLOR_BUFFER_BIT = 0x4000;
      this.DYNAMIC_DRAW = 0x88e8;
      this.TRIANGLES = 0x0004;

      this.bufferDataCalls = 0;
      this.drawArraysCalls = 0;
      this.programBuilds = 0;
      this.uniforms = new Map();
      this.nextId = 1;
      this.failCompile = false;
    }
    createShader(type) { return { id: this.nextId++, type, src: '' }; }
    shaderSource(shader, src) { shader.src = src; }
    compileShader(shader) { shader.compiled = !this.failCompile && srcLooksValidGlsl300(shader.src); }
    getShaderParameter(shader, pname) { return pname === this.COMPILE_STATUS ? Boolean(shader.compiled) : true; }
    deleteShader() {}
    createProgram() { return { id: this.nextId++, shaders: [] }; }
    attachShader(prog, shader) { prog.shaders.push(shader); }
    linkProgram(prog) {
      prog.linked = prog.shaders.length === 2 && prog.shaders.every(s => s.compiled);
      if (prog.linked) this.programBuilds += 1;
    }
    getProgramParameter(prog, pname) { return pname === this.LINK_STATUS ? Boolean(prog.linked) : true; }
    deleteProgram() {}
    getUniformLocation(prog, name) { return { prog: prog.id, name }; }
    createVertexArray() { return { id: this.nextId++ }; }
    bindVertexArray() {}
    createBuffer() { return { id: this.nextId++ }; }
    bindBuffer() {}
    enableVertexAttribArray() {}
    vertexAttribPointer() {}
    enable() {}
    disable() {}
    blendFunc() {}
    viewport() {}
    scissor() {}
    clearColor() {}
    clear() {}
    useProgram() {}
    bufferData() { this.bufferDataCalls += 1; }
    uniform1f(loc, v) { if (loc) this.uniforms.set(loc.name, v); }
    uniform2f(loc, a, b) { if (loc) this.uniforms.set(loc.name, [a, b]); }
    uniform4fv(loc, v) { if (loc) this.uniforms.set(loc.name, v); }
    drawArrays() { this.drawArraysCalls += 1; }
  }
  return FakeWebGL2RenderingContext;
}

function srcLooksValidGlsl300(src) {
  return typeof src === 'string' && src.trimStart().startsWith('#version 300 es') && src.includes('void main()');
}

function loadGpuEnv({ withWebGL2 = true, fakeGlInstance = null, reduced = false } = {}) {
  const FakeGL = createFakeGlClass();
  let webgl2Creations = 0;
  const offscreenListeners = new Map();
  let offscreenCanvas = null;
  let gl = null;

  const docListeners = new Map();
  const winListeners = new Map();
  const reducedListeners = [];
  const rafQueue = new Map();
  let nextRaf = 1;
  let nowMs = 1000;

  const document = {
    hidden: false,
    addEventListener(name, fn) { docListeners.set(name, fn); },
    createElement(tag) {
      assert.equal(tag, 'canvas');
      offscreenCanvas = {
        width: 0,
        height: 0,
        addEventListener(name, fn) { offscreenListeners.set(name, fn); },
        getContext(type) {
          if (type !== 'webgl2') return null;
          webgl2Creations += 1;
          if (!withWebGL2) return null;
          gl = fakeGlInstance || new FakeGL();
          return gl;
        },
      };
      return offscreenCanvas;
    },
  };

  const reducedMedia = {
    matches: reduced,
    addEventListener(_name, fn) { reducedListeners.push(fn); },
  };

  const window = {
    HudData: { suspended: false },
    matchMedia: () => reducedMedia,
    addEventListener(name, fn) { winListeners.set(name, fn); },
  };

  const context = {
    window,
    document,
    performance: { now: () => nowMs },
    requestAnimationFrame(cb) {
      const id = nextRaf++;
      rafQueue.set(id, cb);
      return id;
    },
    cancelAnimationFrame(id) {
      rafQueue.delete(id);
    },
    Float32Array,
    Map,
    Set,
    Math,
    Number,
    Array,
    RegExp,
    parseFloat,
    parseInt,
    console,
  };
  if (withWebGL2) context.WebGL2RenderingContext = FakeGL;

  vm.runInNewContext(gpuSrc, context);
  return {
    gpu: window.hudGpu,
    getGl: () => gl,
    getWebgl2Creations: () => webgl2Creations,
    offscreenCanvas: () => offscreenCanvas,
    offscreenListeners,
    docListeners,
    winListeners,
    reducedMedia,
    reducedListeners,
    rafQueue,
    document,
    window,
    setNow(v) { nowMs = v; },
    stepRaf(deltaMs = 5.55) { // 180Hz frame step (~5.55ms)
      nowMs += deltaMs;
      const entries = [...rafQueue.entries()];
      rafQueue.clear();
      for (const [, cb] of entries) cb(nowMs);
    },
  };
}

function testFallbackAndMockDefense() {
  // 1. No WebGL2RenderingContext at all -> graceful fallback, zero throws
  const noGl = loadGpuEnv({ withWebGL2: false });
  assert.equal(noGl.gpu.supported, false);
  assert.equal(noGl.getWebgl2Creations(), 0);

  // 2. Non-WebGL2 mock object returned by getContext -> safely rejected
  const badMock = loadGpuEnv({ withWebGL2: true, fakeGlInstance: { fake: true } });
  assert.equal(badMock.gpu.supported, false);

  // 3. DPR clamping <= 2
  assert.equal(noGl.gpu.clampDpr(1), 1);
  assert.equal(noGl.gpu.clampDpr(1.5), 1.5);
  assert.equal(noGl.gpu.clampDpr(2), 2);
  assert.equal(noGl.gpu.clampDpr(3), 2);
  assert.equal(noGl.gpu.clampDpr(4), 2);
  assert.equal(noGl.gpu.clampDpr(NaN), 1);

  // 4. Color parsing (HEX 3/6, CSS 4 rgb with slash)
  const hex3 = [...noGl.gpu.parseColor('#fff')];
  assert.deepEqual(hex3, [1, 1, 1, 1]);
  const css4 = [...noGl.gpu.parseColor('rgb(190 192 205 / 0.2)')];
  assert.ok(Math.abs(css4[0] - 190 / 255) < 1e-4 && Math.abs(css4[3] - 0.2) < 1e-4);
}

function testSingleContextVboCacheAnd180HzLoop() {
  const env = loadGpuEnv({ withWebGL2: true });
  const { gpu } = env;
  assert.equal(gpu.supported, true);
  assert.equal(env.getWebgl2Creations(), 1, 'must allocate strictly one shared WebGL2 context');

  const gl = env.getGl();
  assert.equal(gl.programBuilds, 2, 'must compile both ribbon and primitive GLSL 300 es programs');

  // Verify SVG path sampling and ribbon batching
  const batch = new gpu.RibbonBatchCache();
  batch.upsert('r1', {
    d: 'M10 20C60 20 80 80 140 80',
    strokeColor: '#38bdf8',
    baseOpacity: 0.35,
    dashOn: 6,
    dashPeriod: 14,
    speedPxPerSec: 28,
    lineWidth: 2,
    bornAtSec: 0,
  });
  batch.rebuildIfNeeded();
  assert.ok(batch.vertexCount >= 48, 'cubic bezier must be tessellated into smooth ribbon triangles');
  const v1 = batch.version;

  let blitCount = 0;
  const targetCtx = {
    setTransform() {},
    clearRect() {},
    drawImage() { blitCount += 1; },
  };

  // Frame 1: uploads VBO once and draws
  assert.equal(gpu.renderRibbons(targetCtx, 400, 300, 2, batch.buffer, batch.vertexCount, 0.1, false, 'route-flow', v1), true);
  assert.equal(gl.bufferDataCalls, 1);
  assert.equal(gl.drawArraysCalls, 1);
  assert.equal(blitCount, 1);

  // Frames 2..11 (180Hz native animation frames): ZERO bufferData uploads, only uniform u_time + drawArrays
  for (let f = 2; f <= 11; f += 1) {
    assert.equal(gpu.renderRibbons(targetCtx, 400, 300, 2, batch.buffer, batch.vertexCount, f * 0.00555, false, 'route-flow', v1), true);
  }
  assert.equal(gl.bufferDataCalls, 1, 'pure animation frames must reuse cached GPU VBO with zero uploads');
  assert.equal(gl.drawArraysCalls, 11);
  assert.equal(blitCount, 11);

  // Changing path increments version and uploads exactly once more
  batch.upsert('r1', {
    d: 'M10 20C60 20 80 120 180 120',
    strokeColor: '#38bdf8',
    baseOpacity: 0.35,
    dashOn: 6,
    dashPeriod: 14,
    speedPxPerSec: 28,
    lineWidth: 2,
  });
  batch.rebuildIfNeeded();
  assert.ok(batch.version > v1);
  gpu.renderRibbons(targetCtx, 400, 300, 2, batch.buffer, batch.vertexCount, 0.2, false, 'route-flow', batch.version);
  assert.equal(gl.bufferDataCalls, 2);

  // Native 180Hz rAF scheduler + zero-CPU sleep when hidden / reduced / idle
  let ticks = 0;
  let keepRunning = true;
  gpu.setAnimator('test-flow', () => {
    ticks += 1;
    return keepRunning;
  });
  assert.equal(gpu.running, true);
  env.stepRaf(5.55);
  env.stepRaf(5.55);
  env.stepRaf(5.55);
  assert.equal(ticks, 3, 'animator must run at native 180Hz frame cadence without 33ms lock');

  // Hide document -> rAF immediately cancelled (0% idle CPU)
  env.document.hidden = true;
  env.docListeners.get('visibilitychange')();
  assert.equal(gpu.running, false);
  env.stepRaf(16);
  assert.equal(ticks, 3, 'hidden tab must never tick rAF');

  // Unhide -> resumes seamlessly
  env.document.hidden = false;
  env.docListeners.get('visibilitychange')();
  assert.equal(gpu.running, true);
  env.stepRaf(5.55);
  assert.equal(ticks, 4);

  // Host hud-visibility-change event with suspended:true -> immediately cancels rAF
  env.winListeners.get('hud-visibility-change')({ detail: { suspended: true } });
  assert.equal(gpu.running, false);
  env.stepRaf(16);
  assert.equal(ticks, 4, 'suspended host event must halt rAF immediately');
  env.winListeners.get('hud-visibility-change')({ detail: { suspended: false } });
  assert.equal(gpu.running, true);

  // Animator finishes -> auto-unregisters and cancels rAF
  keepRunning = false;
  env.stepRaf(5.55);
  assert.equal(ticks, 5);
  assert.equal(gpu.running, false);
  assert.equal(gpu.activeAnimators, 0);
}

function testContextLostAndRestored() {
  const env = loadGpuEnv({ withWebGL2: true });
  const { gpu } = env;
  const changes = [];
  gpu.onContextChange(avail => changes.push(avail));

  let prevented = false;
  env.offscreenListeners.get('webglcontextlost')({ preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(gpu.supported, false);
  assert.deepEqual(changes, [false]);

  env.offscreenListeners.get('webglcontextrestored')();
  assert.equal(gpu.supported, true);
  assert.deepEqual(changes, [false, true]);
  assert.equal(env.getGl().programBuilds, 4, 'restored context must rebuild GLSL programs cleanly');
}

function testLiveTrendSignatureCacheAndZeroRedundantDraws() {
  let gpuDrawCalls = 0;
  let widthWrites = 0;
  let styleReads = 0;
  const plotListeners = new Map();

  const makeEl = () => ({
    hidden: false,
    textContent: '',
    offsetWidth: 24,
    style: {},
    dataset: {},
    querySelector: () => makeEl(),
    querySelectorAll: () => [makeEl(), makeEl(), makeEl()],
    closest: () => ({ dataset: {} }),
    addEventListener(name, fn) { plotListeners.set(name, fn); },
  });

  const readoutStrong = makeEl();
  const readoutSpan = makeEl();
  const readout = {
    hidden: true,
    querySelector: sel => (sel === 'strong' ? readoutStrong : readoutSpan),
  };

  let cw = 0;
  let ch = 0;
  const canvas = {
    get width() { return cw; },
    set width(v) { widthWrites += 1; cw = v; },
    get height() { return ch; },
    set height(v) { ch = v; },
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 160, height: 80 }),
    getContext: () => ({
      setTransform() {}, clearRect() {}, drawImage() {}, beginPath() {}, moveTo() {}, lineTo() {},
      stroke() {}, fill() {}, arc() {}, fillRect() {}, setLineDash() {},
    }),
  };

  const labels = [makeEl(), makeEl(), makeEl()];
  const plot = {
    querySelector: sel => (sel === 'canvas' ? canvas : null),
    querySelectorAll: () => labels,
    addEventListener(name, fn) { plotListeners.set(name, fn); },
  };
  const rootEl = {
    hidden: true,
    querySelector: sel => (sel === '.active-trend-plot' ? plot : readout),
    closest: () => ({ dataset: {} }),
  };

  const env = loadGpuEnv({ withWebGL2: true });
  const realRenderTrend = env.gpu.renderTrendScene;
  env.gpu.renderTrendScene = (...args) => {
    gpuDrawCalls += 1;
    return realRenderTrend(...args);
  };

  const trendWin = {
    devicePixelRatio: 3, // should be clamped to 2
    hudGpu: env.gpu,
    HudData: { suspended: false },
    addEventListener() {},
  };
  const trendDoc = {
    hidden: false,
    activeElement: null,
    getElementById: id => (id === 'active-trend' ? rootEl : null),
    addEventListener() {},
  };

  vm.runInNewContext(trendSrc, {
    window: trendWin,
    document: trendDoc,
    devicePixelRatio: 3,
    getComputedStyle: () => {
      styleReads += 1;
      return { getPropertyValue: k => (k === '--trend-blue' ? '#58a6ff' : k === '--trend-red' ? '#ed919b' : '#17191e') };
    },
    ResizeObserver: class { observe() {} },
    Intl,
    Math,
    Number,
    Array,
    Object,
    String,
    Boolean,
    console,
  });

  const samplePoints = Array.from({ length: 30 }, (_, i) => ({
    end: 1700000000000 + i * 60000,
    tps: 100 + (i % 7) * 20,
    concurrency: 1 + (i % 3),
  }));

  trendWin.hudLiveTrend.update(samplePoints);
  assert.equal(gpuDrawCalls, 1);
  assert.equal(cw, 320, 'canvas backing width must clamp DPR=3 to 2 (160*2=320)');
  assert.equal(widthWrites, 1);
  assert.equal(styleReads, 1);

  // Identical data update -> 0 redraws, 0 style reads, 0 canvas reallocations
  trendWin.hudLiveTrend.update([...samplePoints]);
  assert.equal(gpuDrawCalls, 1);
  assert.equal(styleReads, 1);
  assert.equal(widthWrites, 1);

  // Pointer moves multiple pixels within the SAME slot -> 1 draw on entry, 0 draws on subsequent jitter
  const onMove = plotListeners.get('pointermove');
  onMove({ clientX: 80 });
  const afterSlotEnter = gpuDrawCalls;
  assert.equal(afterSlotEnter, 2);
  onMove({ clientX: 81 });
  onMove({ clientX: 82 });
  assert.equal(gpuDrawCalls, afterSlotEnter, 'same-slot pointermove must short-circuit with zero redraws');
  assert.equal(styleReads, 1, 'theme colors must stay cached across pointer interactions');
  assert.equal(widthWrites, 1, 'canvas backing buffer must not reallocate on pointer interactions');
}

testFallbackAndMockDefense();
testSingleContextVboCacheAnd180HzLoop();
testContextLostAndRestored();
testLiveTrendSignatureCacheAndZeroRedundantDraws();
console.log('GPU renderer: single WebGL2 context, VBO cache, 180Hz loop, context-loss fallback, and trend caching passed.');
