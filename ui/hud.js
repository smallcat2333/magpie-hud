'use strict';

(() => {
  const byId = id => document.getElementById(id);
  const hud = byId('hud');
  const selector = byId('session-select');
  const agentSelector = byId('agent-select');
  const agentOptions = byId('agent-options');
  let selectedAgent = '*';
  let historicalSources = null;
  let agentOptionsKey = '';
  const routeList = byId('routes');
  const lineLayer = byId('route-lines');
  const reduced = window.matchMedia('(prefers-reduced-motion: reduce)');
  const forcedColors = window.matchMedia('(forced-colors: active)');
  const namespace = 'http://www.w3.org/2000/svg';
  const EMPTY_MODEL_PRICES = Object.freeze({});
  const FLOW_DASH_ACTIVE = [6, 8];
  const FLOW_DASH_REDUCED = [4, 4];
  const FLOW_DASH_SOLID = [];
  const flowPalette = { route: '#e064a2', running: '#38bdf8', waiting: '#e6cf89' };
  const supportsFlowCanvas = typeof Path2D === 'function';
  let flowFrame = 0;
  let lastFlowPaint = 0;
  const flowEpoch = performance.now();

  function refreshFlowPalette() {
    if (forcedColors.matches) {
      flowPalette.route = 'Highlight';
      flowPalette.running = 'Highlight';
      flowPalette.waiting = 'Highlight';
      return;
    }
    const styles = getComputedStyle(document.documentElement);
    flowPalette.route = styles.getPropertyValue('--route').trim() || '#e064a2';
    flowPalette.running = styles.getPropertyValue('--route-running').trim() || '#38bdf8';
    flowPalette.waiting = styles.getPropertyValue('--route-waiting').trim() || '#e6cf89';
  }

  class FlowCanvasLayer {
    constructor(canvas, cacheKey = '') {
      this.canvas = canvas || null;
      this.cacheKey = cacheKey;
      this.ctx = (supportsFlowCanvas || window.hudGpu?.supported) && this.canvas && typeof this.canvas.getContext === 'function'
        ? this.canvas.getContext('2d')
        : null;
      this.supported = Boolean(this.ctx && (supportsFlowCanvas || window.hudGpu?.supported));
      this.items = new Map();
      this.list = [];
      this.listDirty = false;
      this.ribbonBatch = window.hudGpu?.RibbonBatchCache ? new window.hudGpu.RibbonBatchCache() : null;
      this.cssW = 0;
      this.cssH = 0;
      this.dpr = 0;
      this.pixelW = 0;
      this.pixelH = 0;
      this.hasPaintedContent = false;
    }

    get size() {
      return this.items.size;
    }

    has(key) {
      return this.items.has(key);
    }

    get gpuActive() {
      return Boolean(this.ctx && this.ribbonBatch && window.hudGpu?.supported);
    }

    syncSize(cssW, cssH) {
      if (!this.supported) return;
      const dpr = window.hudGpu ? window.hudGpu.clampDpr(window.devicePixelRatio || 1) : Math.min(2, Math.max(1, window.devicePixelRatio || 1));
      const nextW = Math.max(0, Math.round(cssW * dpr));
      const nextH = Math.max(0, Math.round(cssH * dpr));
      if (nextW !== this.pixelW || nextH !== this.pixelH || dpr !== this.dpr || cssW !== this.cssW || cssH !== this.cssH) {
        this.cssW = cssW;
        this.cssH = cssH;
        this.dpr = dpr;
        this.pixelW = nextW;
        this.pixelH = nextH;
        if (this.canvas.width !== nextW) this.canvas.width = nextW;
        if (this.canvas.height !== nextH) this.canvas.height = nextH;
      }
    }

    upsert(key, spec) {
      if (!this.supported) return;
      const dash = spec.dash || FLOW_DASH_ACTIVE;
      const dashOn = Array.isArray(dash) && dash.length >= 2 ? dash[0] : 0;
      const dashPeriod = Array.isArray(dash) && dash.length >= 2 ? dash[0] + dash[1] : 0;
      let item = this.items.get(key);
      if (!item) {
        const bornAt = spec.isEntrance ? performance.now() : 0;
        const bornAtSec = bornAt > 0 && window.hudGpu ? window.hudGpu.elapsedSec(bornAt) : 0;
        item = {
          key,
          d: spec.d,
          path2d: supportsFlowCanvas ? new Path2D(spec.d) : null,
          baseColor: spec.baseColor || null,
          strokeColor: spec.strokeColor,
          baseOpacity: spec.baseOpacity || 0,
          dash,
          speedPxPerSec: spec.speedPxPerSec || 28,
          lineWidth: spec.lineWidth || 2,
          bornAt,
          bornAtSec,
        };
        this.items.set(key, item);
        this.listDirty = true;
        this.ribbonBatch?.upsert(key, {
          d: spec.d,
          strokeColor: spec.strokeColor,
          baseOpacity: spec.baseOpacity || 0,
          dashOn,
          dashPeriod,
          speedPxPerSec: spec.speedPxPerSec || 28,
          lineWidth: spec.lineWidth || 2,
          bornAtSec,
          forceBornAt: true,
        });
        return;
      }
      if (item.d !== spec.d) {
        item.d = spec.d;
        item.path2d = supportsFlowCanvas ? new Path2D(spec.d) : null;
      }
      item.baseColor = spec.baseColor || null;
      item.strokeColor = spec.strokeColor;
      item.baseOpacity = spec.baseOpacity || 0;
      item.dash = dash;
      item.speedPxPerSec = spec.speedPxPerSec || 28;
      item.lineWidth = spec.lineWidth || 2;
      this.ribbonBatch?.upsert(key, {
        d: spec.d,
        strokeColor: spec.strokeColor,
        baseOpacity: spec.baseOpacity || 0,
        dashOn,
        dashPeriod,
        speedPxPerSec: spec.speedPxPerSec || 28,
        lineWidth: spec.lineWidth || 2,
        bornAtSec: item.bornAtSec,
      });
    }

    prune(activeKeys) {
      if (!this.supported) return;
      for (const key of this.items.keys()) {
        if (!activeKeys.has(key)) {
          this.items.delete(key);
          this.listDirty = true;
        }
      }
      this.ribbonBatch?.prune(activeKeys);
      if (this.items.size === 0) this.clearCanvas();
    }

    clearCanvas() {
      if (!this.supported || !this.hasPaintedContent) return;
      this.ctx.setTransform(1, 0, 0, 1, 0, 0);
      this.ctx.clearRect(0, 0, this.pixelW, this.pixelH);
      this.hasPaintedContent = false;
    }

    clear() {
      this.items.clear();
      this.list.length = 0;
      this.listDirty = false;
      this.ribbonBatch?.clear();
      this.clearCanvas();
    }

    paint(now, isReduced) {
      if (!this.supported) return false;
      if (this.items.size === 0) {
        this.clearCanvas();
        return false;
      }
      if (this.pixelW <= 0 || this.pixelH <= 0) return false;
      // 优先走单共享离屏 WebGL2（GLSL 300 es）原生高刷直出，纯动画帧复用 GPU VBO 零上传
      if (this.gpuActive) {
        this.ribbonBatch.rebuildIfNeeded();
        if (this.ribbonBatch.vertexCount > 0) {
          const ok = window.hudGpu.renderRibbons(
            this.ctx,
            this.cssW,
            this.cssH,
            this.dpr,
            this.ribbonBatch.buffer,
            this.ribbonBatch.vertexCount,
            window.hudGpu.elapsedSec(now),
            isReduced,
            this.cacheKey,
            this.ribbonBatch.version
          );
          if (ok) {
            this.hasPaintedContent = true;
            return true;
          }
        }
      }
      if (!supportsFlowCanvas) return false;
      if (this.listDirty) {
        this.list.length = 0;
        for (const entry of this.items.values()) this.list.push(entry);
        this.listDirty = false;
      }
      const ctx = this.ctx;
      ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
      ctx.clearRect(0, 0, this.cssW, this.cssH);
      ctx.lineCap = 'round';
      ctx.lineJoin = 'round';
      const elapsedSec = (now - flowEpoch) / 1000;
      const list = this.list;
      for (let i = 0; i < list.length; i += 1) {
        const item = list[i];
        const baseWidth = item.lineWidth || 2;
        const pulseExtra = baseWidth * 0.5;
        let alpha = 1;
        let width = baseWidth;
        if (!isReduced && item.bornAt > 0) {
          const age = now - item.bornAt;
          if (age >= 320) {
            item.bornAt = 0;
          } else if (age >= 0) {
            const t = age / 320;
            if (t < 0.4) {
              const p = t / 0.4;
              alpha = 0.3 + 0.7 * p;
              width = baseWidth + pulseExtra * p;
            } else {
              const p = (t - 0.4) / 0.6;
              alpha = 1 - 0.14 * p;
              width = baseWidth + pulseExtra * (1 - p);
            }
          }
        }
        if (item.baseColor && item.baseOpacity > 0) {
          ctx.lineWidth = baseWidth;
          ctx.setLineDash(FLOW_DASH_SOLID);
          ctx.lineDashOffset = 0;
          ctx.globalAlpha = item.baseOpacity * alpha;
          ctx.strokeStyle = item.baseColor;
          ctx.stroke(item.path2d);
        }
        ctx.lineWidth = width;
        ctx.setLineDash(isReduced ? FLOW_DASH_REDUCED : item.dash);
        ctx.lineDashOffset = isReduced ? 0 : -((elapsedSec * item.speedPxPerSec) % 28);
        ctx.globalAlpha = alpha;
        ctx.strokeStyle = item.strokeColor;
        ctx.stroke(item.path2d);
      }
      ctx.globalAlpha = 1;
      ctx.setLineDash(FLOW_DASH_SOLID);
      ctx.lineDashOffset = 0;
      this.hasPaintedContent = true;
      return true;
    }
  }

  refreshFlowPalette();
  const routeFlowCanvas = new FlowCanvasLayer(byId('route-lines-canvas'), 'route-flow');
  const sourceFlowCanvas = new FlowCanvasLayer(byId('source-lines-canvas'), 'source-flow');

  function stopFlowLoop() {
    if (window.hudGpu) window.hudGpu.setAnimator('hud-flow-lines', null);
    if (flowFrame) {
      cancelAnimationFrame(flowFrame);
      flowFrame = 0;
    }
  }

  function hasActiveFlowItems() {
    return routeFlowCanvas.size > 0 || sourceFlowCanvas.size > 0;
  }

  function paintFlowLayers(now) {
    const isReduced = reduced.matches;
    routeFlowCanvas.paint(now, isReduced);
    sourceFlowCanvas.paint(now, isReduced);
    lastFlowPaint = now;
  }

  function tickFlowLoop(now) {
    flowFrame = 0;
    if (isSuspended() || !hasActiveFlowItems()) return;
    if (reduced.matches) {
      paintFlowLayers(now);
      return;
    }
    // WebGL2 路径直出原生高刷（120/180Hz）；仅在 2D 回退路径下限制 30fps 保护 CPU
    const usingGpu = routeFlowCanvas.gpuActive || sourceFlowCanvas.gpuActive;
    if (usingGpu || now - lastFlowPaint >= 33) {
      paintFlowLayers(now);
    }
    flowFrame = requestAnimationFrame(tickFlowLoop);
  }

  function syncFlowLoop(forcePaint = false) {
    if (!hasActiveFlowItems()) {
      stopFlowLoop();
      routeFlowCanvas.clearCanvas();
      sourceFlowCanvas.clearCanvas();
      return;
    }
    if (isSuspended()) {
      stopFlowLoop();
      return;
    }
    if (reduced.matches) {
      stopFlowLoop();
      paintFlowLayers(performance.now());
      return;
    }
    if (forcePaint) {
      paintFlowLayers(performance.now());
    }
    // 优先接入共享 GPU 主调度器（全页单 rAF，WebGL2 原生高刷无降频锁）
    if (window.hudGpu) {
      if (flowFrame) {
        cancelAnimationFrame(flowFrame);
        flowFrame = 0;
      }
      window.hudGpu.setAnimator('hud-flow-lines', (now, isReduced) => {
        if (isSuspended() || !hasActiveFlowItems()) return false;
        if (isReduced) {
          paintFlowLayers(now);
          return false;
        }
        const usingGpu = routeFlowCanvas.gpuActive || sourceFlowCanvas.gpuActive;
        if (usingGpu || now - lastFlowPaint >= 33) {
          paintFlowLayers(now);
        }
        return true;
      });
      return;
    }
    if (!flowFrame) {
      flowFrame = requestAnimationFrame(tickFlowLoop);
    }
  }

  window.hudGpu?.onContextChange(() => {
    if (!isSuspended() && hasActiveFlowItems()) {
      syncFlowLoop(true);
    }
  });
  let snapshot = null;
  let selectedCard = null;
  let expandedSession = null;
  let renderedIds = new Set();
  let frame = 0;
  const branchViews = new Map();
  const sourceViews = new Map();
  const sourceBranches = new Map();
  const quotaViews = new Map();
  const quotaTooltip = byId('quota-tooltip');
  let quotaTooltipView = null;
  let quotaTooltipShowTimer = 0;
  let quotaTooltipHideTimer = 0;
  let quotaTooltipKey = '';
  const subagentNumbers = new Map();
  const childPresence = new Map();
  const childSessions = new Map();
  let childPresenceDate = '';
  const childGraceMs = 60_000;
  let childGraceTimer = 0;
  const sessionOrder = new Map();
  const sessionGraceMs = 10 * 60_000;
  let sessionOrderDate = '';
  let sessionOrderTimer = 0;
  let sessionOrderRank = 0;
  let sessionFrontRank = 0;
  let quotaRenderKey = '';
  let quotaOrderTimer = 0;
  let clockTimer = 0;
  let renderDirty = false;
  let selectorOptionsKey = '';
  let lastQuotaLayoutKey = '';
  let lastRouteStructKey = '';
  let lastRedactLedgerRev = -1;
  let cachedModelRowsKey = '';
  let cachedModelRowsSource = null;
  let cachedModelRows = [];
  const isSuspended = () => Boolean(document.hidden || window.HudData?.suspended);

  function text(id, value) {
    const element = byId(id);
    element.textContent = value;
    element.title = value;
  }

  const compactFormat = new Intl.NumberFormat('en', {
    notation: 'compact', minimumSignificantDigits: 3, maximumSignificantDigits: 3, useGrouping: false,
  });

  function compact(value) {
    const number = Math.round(Number(value));
    return number < 1000 ? String(number) : compactFormat.format(number).replace('K', 'k');
  }

  function shortAccount(account) {
    const at = account.lastIndexOf('@');
    if (at < 0) return account.length > 27 ? `${account.slice(0, 17)}…${account.slice(-7)}` : account;
    const local = account.slice(0, at);
    return `${local.length > 10 ? `${local.slice(0, 5)}…${local.slice(-3)}` : local}${account.slice(at)}`;
  }

  function maskAccount(value) {
    return window.hudRedact.text(value);
  }

  function modelIcon(model) {
    const name = String(model || '').toLowerCase();
    if (!name) return null;
    const families = [
      ['typesafe', /(?:^|\/)jev(?:[-/]|$)|typesafe/],
      ['feishu', /feishu|lark|飞书/],
      ['kiro-color', /kiro/],
      ['cursor', /cursor/],
      ['windsurf', /windsurf|codeium/],
      ['trae', /\btrae\b/],
      ['qoder', /qoder/],
      ['codebuddy-color', /codebuddy/],
      ['roocode', /roo-?code|\broo\b/],
      ['goose', /goose/],
      ['xiaomimimo', /mimo|xiaomi/],
      ['devin-color', /(?:^|[\s/])swe[-_]?\d|devin/],
      ['siliconcloud-color', /silicon/],
      ['modelscope-color', /modelscope/],
      ['qwen-color', /qwen|qwq|qvq/],
      ['kimi-color', /kimi|moonshot/],
      ['minimax-color', /minimax|abab\d/],
      ['mistral-color', /mistral|mixtral|ministral|codestral|pixtral|devstral|voxtral|magistral|mathstral/],
      ['stepfun-color', /stepfun|(?:^|[\s/])step[-_\s]?\d|(?:^|\/)step-/],
      ['groq', /groq/],
      ['ollama', /ollama/],
      ['cerebras-color', /cerebras/],
      ['sambanova-color', /sambanova/],
      ['deepinfra-color', /deepinfra/],
      ['novita-color', /novita/],
      ['openrouter-color', /openrouter/],
      ['copilot-color', /copilot/],
      ['vertexai-color', /vertex/],
      ['bedrock-color', /bedrock/],
      ['azure-color', /azure/],
      ['baidu-color', /baidu|qianfan|文心|ernie/],
      ['hunyuan-color', /hunyuan|混元|(?:^|[\s/])hy(?:\d|[-_]?(?:mt|vision|turbo|lite|pro|flash))/],
      ['tencentcloud-color', /tencent|tcloud/],
      ['huaweicloud-color', /huawei|盘古/],
      ['volcengine-color', /volcengine|(?:^|\/)ark(?:[-/]|$)|火山/],
      ['doubao-color', /doubao|豆包/],
      ['bytedance-color', /bytedance|ui-tars|(?:^|[\s/])seed[-_\s]?(?:\d|coder|pro|lite|mini|flash|thinking|oss)/],
      ['ling-color', /inclusionai|bailing|百灵|(?:^|[\s/])ling(?:sante)?[-_\s]?\d|(?:^|[\s/])ring[-_\s]?(?:\d|mini|flash|lite|pro)/],
      ['kwaipilot-color', /kwaipilot|kwaikat|(?:^|[\s/])kat[-_\s]?(?:coder|dev|\d)/],
      ['sensenova-color', /sensenova|sensetime|sensechat|日日新/],
      ['zai', /\bz-?ai\b|glm|zhipu|智谱|codegeex/],
      ['together-color', /together/],
      ['fireworks-color', /fireworks/],
      ['nvidia-color', /nvidia|nemotron/],
      ['cline', /cline/],
      ['opencode', /opencode/],
      ['workersai-color', /workers/],
      ['cloudflare-color', /cloudflare/],
      ['nousresearch', /nous|hermes/],
      ['antigravity-color', /antigravity/],
      ['geminicli-color', /gemini-?cli/],
      ['xai', /\bx-?ai\b/],
      ['ai302-color', /\b302\b/],
      ['aihubmix-color', /aihubmix/],
      ['commandcode', /commandcode/],
      ['kilocode', /kilo/],
      ['cherrystudio-color', /cherry/],
      ['fishaudio', /fish|鱼/],
      ['bailian-color', /bailian|百炼/],
      ['yuanbao-color', /yuanbao|元宝/],
      ['wenxin-color', /wenxin/],
      ['spark-color', /iflytek|讯飞|sparkdesk/],
      ['internlm-color', /internlm|书生/],
      ['baichuan-color', /baichuan|百川/],
      ['yi', /(?:^|\/)yi-|01-?ai|零一/],
      ['longcat', /longcat|meituan/],
      ['huggingface-color', /huggingface|\bhf\b/],
      ['perplexity-color', /perplexity|sonar/],
      ['cohere-color', /cohere|command-[ra]|(?:^|[\s/])aya[-_\s]/],
      ['nova-color', /(?:^|[\s/])nova(?:[-_\s]|$)|(?:^|\/)amazon(?:\/|$)|(?:^|[\s/])ergo[-_\s]?\d/],
      ['microsoft-color', /microsoft|(?:^|[\s/])phi[-_\s]?\d|(?:^|[\s/])mai[-_]/],
      ['ibm', /(?:^|[\s/])ibm(?:[-_/]|$)|granite[-_\s]?\d/],
      ['upstage-color', /upstage|(?:^|[\s/])solar[-_\s]?(?:pro|mini|tiny|\d)/],
      ['liquid', /(?:^|[\s/])liquid(?:[-_/]|$)|(?:^|[\s/])lfm[-_\s]?\d/],
      ['reka', /reka/],
      ['arcee-color', /arcee|(?:^|[\s/])trinity[-_\s]?(?:mini|large|pro|\d)/],
      ['inception', /inception|(?:^|[\s/])mercury[-_\s]?(?:coder|small|mini|pro|\d)/],
      ['ai21', /ai21|jamba/],
      ['sakana-color', /sakana|(?:^|[\s/])fugu[-_\s]/],
      ['morph-color', /(?:^|[\s/])morph[-_\s]?(?:v\d|fast|large|small)/],
      ['v0', /(?:^|[\s/])v0[-_\s]?\d/],
      ['vercel', /vercel/],
      ['muse-color', /(?:^|[\s/])muse(?:[-_\s]|$)/],
      ['meta-color', /llama|\bmeta\b/],
      ['gemma-color', /gemma/],
      ['codex-color', /codex/],
      ['openai', /gpt|chatgpt|(?:^|[\s/])o[1345](?:[-_\s.]|$)/],
      ['claude-color', /claude|sonnet|opus|haiku|fable|anthropic/],
      ['grok', /grok|^gk-bot(?:[-/]|$)/],
      ['gemini-color', /gemini/],
      ['google-color', /(?:^|[\s/])(?:lyria|imagen|veo|learnlm|palm)(?:[-_\s\d]|$)|(?:^|\/)google(?:\/|$)/],
      ['deepseek-color', /deepseek/],
      ['magpie', /\bmagpie\b|^group\//],
    ];
    const slash = name.lastIndexOf('/');
    if (slash >= 0 && slash < name.length - 1) {
      const leaf = name.slice(slash + 1);
      const leafMatch = families.find(([, pattern]) => pattern.test(leaf));
      if (leafMatch) return leafMatch[0];
    }
    const relay = /^(?:magpie[-_/])?(?:opencode-go|openrouter)[-_/](.+)$/i.exec(name);
    if (relay && relay[1]) {
      const relayMatch = families.find(([, pattern]) => pattern.test(relay[1]));
      if (relayMatch) return relayMatch[0];
    }
    const match = families.find(([, pattern]) => pattern.test(name));
    return match ? match[0] : null;
  }
  window.hudModelIcon = modelIcon;

  function linkStale() { return window.HudData.stale; }
  function confirmedState(state) { return linkStale() && (state === 'running' || state === 'waiting') ? 'unknown' : state; }
  function isLiveState(state) { return !linkStale() && (state === 'running' || state === 'waiting'); }

  function statusInfo(card) {
    switch (confirmedState(card.state)) {
      case 'intermission': return ['', '间歇', 'intermission'];
      case 'delegating': return ['', '子任务', 'delegating'];
      case 'running': return ['', '运行', 'running'];
      case 'waiting': return ['', '运行', 'waiting'];
      case 'unknown': return ['', '未知', 'unknown'];
      case 'success':
      case 'recovered': return ['√', '完成', 'success'];
      case 'cancelled': return ['x', '取消', 'error'];
      case 'failed':
      default: return ['x', '错误', 'error'];
    }
  }

  const cardTimeFormat = new Intl.DateTimeFormat('zh-CN', { hour: '2-digit', minute: '2-digit', hour12: false });
  function updateCardTimes() {
    if (document.hidden) return;
    const now = Date.now();
    routeList.querySelectorAll('.card-time').forEach(element => {
      const updated = Date.parse(element.dataset.updatedAt);
      const valid = Number.isFinite(updated);
      const timeNode = element.querySelector('time');
      const nextTime = valid ? cardTimeFormat.format(updated) : '—';
      if (timeNode.textContent !== nextTime) timeNode.textContent = nextTime;
      const seconds = valid ? Math.max(0, Math.floor((now - updated) / 1000)) : 0;
      const active = element.closest('.route-card').matches('.running,.waiting');
      const ageNode = element.querySelector('.card-age');
      const nextAge = active ? '--' : !valid ? '—' : seconds >= 3600
        ? `${Math.floor(seconds / 3600)}h${Math.floor(seconds % 3600 / 60)}m`
        : `${Math.floor(seconds / 60)}m${String(seconds % 60).padStart(2, '0')}s`;
      if (ageNode.textContent !== nextAge) ageNode.textContent = nextAge;
    });
  }

  function speedBucket(value) {
    return value < 30 ? 'red' : value < 60 ? 'yellow' : value < 120 ? 'blue' : value < 200 ? 'green' : 'purple';
  }

  function attachCardHistory(button, scope) {
    window.hudHistory?.attach(button, scope);
  }
  function createCard(card, session) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = `route-card ${confirmedState(card.state)}${selectedCard === card.id ? ' selected' : ''}`;
    button.dataset.cardId = card.id;
    button.dataset.current = String(Boolean(card.current) && !linkStale());
    button.setAttribute('aria-pressed', String(selectedCard === card.id));
    const [symbol, state, status] = statusInfo(card);
    button.dataset.status = status;
    const tooltip = `${maskAccount(card.account)}\n${session.label}: ${session.id || '日志未提供会话 ID'}\n${card.model} · ${card.effort}\n${card.time} · ${card.detail}${card.error ? `\n${card.error}` : ''}`;
    button.title = tooltip;
    button.setAttribute('aria-label', tooltip.replaceAll('\n', '，'));
    const icon = document.createElement('span');
    icon.className = 'model-icon';
    const selecting = isLiveState(card.state) && card.account === '正在选择账号';
    const family = modelIcon(card.model)
      || (/feishu|lark|飞书/i.test(card.provider || '') ? 'feishu' : null)
      || (/magpie/i.test(`${card.provider || ''} ${card.account || ''}`) ? 'magpie' : null);
    if (family) {
      const image = document.createElement('img');
      image.src = `icons/${family}.svg`;
      image.alt = family.replace('-color', '');
      icon.append(image);
    } else if (selecting || isLiveState(card.state) && (!card.model || /^(正在选择账号|正在选择模型|正在选路|模型待定)$/.test(card.model))) {
      icon.title = '正在选路';
      const routing = document.createElementNS(namespace, 'svg');
      routing.setAttribute('class', 'routing-icon');
      routing.setAttribute('viewBox', '0 0 24 24');
      routing.setAttribute('aria-hidden', 'true');
      const path = document.createElementNS(namespace, 'path');
      path.setAttribute('d', 'M5 12h4c4 0 2-7 6-7h3M9 12h9M9 12c4 0 2 7 6 7h3');
      routing.append(path);
      for (const [cx, cy] of [[4, 12], [19, 5], [19, 12], [19, 19]]) {
        const node = document.createElementNS(namespace, 'circle');
        node.setAttribute('cx', cx);
        node.setAttribute('cy', cy);
        node.setAttribute('r', '1.5');
        routing.append(node);
      }
      icon.append(routing);
    } else {
      const fallback = document.createElement('span');
      fallback.className = 'fallback';
      fallback.textContent = '◇';
      fallback.setAttribute('aria-hidden', 'true');
      icon.append(fallback);
    }
    const copy = document.createElement('span');
    copy.className = 'card-copy';
    const top = document.createElement('span');
    top.className = 'card-top';
    const account = document.createElement('span');
    account.className = 'session-title';
    account.textContent = session.label;
    const tag = document.createElement('span');
    tag.className = 'state-tag';
    tag.dataset.status = status;
    tag.setAttribute('aria-label', state);
    tag.title = [state, card.detail].filter(Boolean).join('\n');
    if (['running', 'waiting'].includes(status)) {
      const spinner = document.createElementNS(namespace, 'svg');
      spinner.setAttribute('class', 'request-spinner');
      spinner.setAttribute('viewBox', '0 0 20 20');
      spinner.setAttribute('aria-hidden', 'true');
      const circle = document.createElementNS(namespace, 'circle');
      circle.setAttribute('cx', '10');
      circle.setAttribute('cy', '10');
      circle.setAttribute('r', '7');
      spinner.style.animationDelay = `${-(performance.now() % 1400)}ms`;
      spinner.append(circle);
      tag.append(spinner);
    } else {
      const mark = document.createElement('span');
      mark.className = 'state-symbol';
      mark.textContent = symbol;
      tag.append(mark);
    }
    const stateText = document.createElement('span');
    stateText.className = 'state-text';
    stateText.textContent = state;
    tag.append(stateText);
    top.append(account);
    const bottom = document.createElement('span');
    bottom.className = 'card-bottom';
    const label = document.createElement('span');
    label.className = 'card-account';
    label.textContent = /^(正在选择账号|账号未提供)$/.test(card.account) ? '待定' : shortAccount(maskAccount(card.account));
    label.title = maskAccount(card.account);
    const separator = document.createElement('span');
    separator.className = 'divider';
    separator.textContent = '·';
    const model = document.createElement('span');
    model.className = 'card-model';
    const groups = Array.isArray(card.routeGroups) ? card.routeGroups.filter(group => typeof group === 'string' && group) : [];
    const chain = document.createElement('span');
    chain.className = 'card-route-groups';
    const omitted = document.createElement('span');
    omitted.className = 'card-route-prefix';
    omitted.textContent = '… → ';
    omitted.hidden = true;
    chain.append(omitted);
    groups.forEach(group => {
      const step = document.createElement('span');
      step.className = 'card-route-group';
      const name = document.createElement('strong');
      name.textContent = group;
      step.append(name, document.createTextNode(' → '));
      chain.append(step);
    });
    if (groups.length) model.classList.add('has-route-groups');
    const isRoutingPlaceholder = /^(正在选择账号|正在选择模型|模型待定)$/.test(card.model);
    const displayModel = isRoutingPlaceholder
      ? '正在选路'
      : (window.hudModelFormat ? window.hudModelFormat.displayName(card.model, family) : card.model);
    const elementBadge = isRoutingPlaceholder
      ? null
      : window.hudModelFormat?.createElementBadge(card.model, { icon: family });
    const modelName = document.createElement('span');
    modelName.className = 'card-model-name';
    modelName.textContent = displayModel;
    if (elementBadge) model.append(chain, elementBadge, modelName);
    else model.append(chain, modelName);
    model.title = [...groups, card.model].join(' → ');
    if (groups.length) {
      button.title += `\n路由 ${model.title}`;
      button.setAttribute('aria-label', button.title.replaceAll('\n', '，'));
    }
    const effort = document.createElement('span');
    effort.className = 'effort';
    effort.textContent = /^(强度待确定|强度未提供|待定)$/.test(card.effort) ? '待定'
      : card.effort.replace(/^[a-z]/, letter => letter.toUpperCase());
    const intensity = card.effort.toLowerCase();
    if (['low', 'medium', 'high', 'xhigh', 'max', 'ultra'].includes(intensity)) effort.dataset.level = intensity;
    bottom.append(model, separator, label);
    copy.append(top, tag, bottom, effort);
    const metrics = document.createElement('span');
    metrics.className = 'card-metrics';
    const { value, live, text: speedText } = window.hudLiveSpeed.cardSpeed(card, isLiveState(card.state));
    if (value !== null) metrics.dataset.speed = speedBucket(value);
    const tokens = document.createElement('span');
    tokens.className = 'card-tokens';
    const previous = Boolean(card.metricsArePrevious);
    tokens.textContent = card.tokens == null ? '-- TOK' : `${compact(card.tokens)} TOK`;
    const speed = document.createElement('span');
    speed.className = 'card-tps';
    speed.textContent = speedText;
    metrics.title = [card.tokens == null ? '' : `${Number(card.tokens).toLocaleString('zh-CN')} Token`, previous
      ? '进行中请求尚无精确用量；这里显示该会话上一轮已完成请求。Token = 输入 + 输出 + 缓存读取；TPS = 输出 / (总耗时 − 首字耗时)。'
      : '本次请求 Token = 输入 + 输出 + 缓存读取；TPS = 输出 / (总耗时 − 首字耗时)。暂无上轮记录时，进行中等待最终用量。'].filter(Boolean).join('\n');
    if (live) {
      const fallback = window.hudLiveSpeed.cardSpeed(card, false);
      metrics.dataset.live = 'true';
      metrics.dataset.fallbackSpeed = fallback.value === null ? '' : speedBucket(fallback.value);
      metrics.dataset.fallbackText = fallback.text;
      metrics.dataset.fallbackTitle = metrics.title;
      const output = Number.isInteger(card.liveOutputTokens) && card.liveOutputTokens >= 0
        ? `；本轮已输出 ≈${card.liveOutputTokens.toLocaleString('zh-CN')} Token` : '';
      const tokenDetail = card.tokens == null ? '暂无上一轮 Token 记录。' : 'Token 为上一轮已完成请求。';
      metrics.title = `TPS 为本轮实时估算（网关按已输出 Token 推算）${output}。${tokenDetail}完成后更新为精确值。`;
    }
    metrics.append(tokens, speed);
    const clock = document.createElement('span');
    clock.className = 'card-time';
    clock.dataset.updatedAt = card.updatedAt || '';
    clock.setAttribute('aria-label', '更新时间与距今时长');
    const updated = document.createElement('time');
    updated.dateTime = card.updatedAt || '';
    const age = document.createElement('span');
    age.className = 'card-age';
    clock.append(updated, age);
    clock.title = card.updatedAt ? `最近请求活动 ${new Date(card.updatedAt).toLocaleString('zh-CN', { hour12: false })}` : '更新时间未提供';
    const headingAccount = label.cloneNode(true);
    headingAccount.classList.add('card-heading-account');
    headingAccount.textContent = /^(正在选择账号|账号未提供)$/.test(card.account) ? '待定' : maskAccount(card.account);
    const headingDivider = document.createElement('span');
    headingDivider.className = 'card-heading-divider';
    headingDivider.textContent = '|';
    headingDivider.setAttribute('aria-hidden', 'true');
    top.append(headingDivider, headingAccount);
    copy.append(clock);
    button.append(icon, copy, metrics);
    button._card = card;
    button._session = session;
    button.addEventListener('click', () => {
      const currentCard = button._card || card;
      const currentSession = button._session || session;
      selectedCard = currentCard.id;
      routeList.querySelectorAll('.route-card').forEach(element => {
        element.classList.toggle('selected', element === button);
        element.setAttribute('aria-pressed', String(element === button));
      });
      if (routeList.classList.contains('compact') && !button.classList.contains('subagent-row')) {
        expandedSession = expandedSession === currentSession.id ? null : currentSession.id;
        // aria-expanded 由会话履历弹窗维护，单行布局单独记录。
        routeList.querySelectorAll('.session-group > .route-card').forEach(element => {
          element.classList.toggle('compact-row', element !== button || expandedSession === null);
        });
        fitRouteGroups();
        if (expandedSession !== null) button.scrollIntoView({ block: 'nearest' });
        requestDraw();
      }
      renderNotes([currentCard.note], [currentSession]);
    });
    attachCardHistory(button, {
      session: card.historySession || session.id, subagent: card.subagentId || '',
      label: session.label, source: sourceLabel(session), route: groups.length ? model.title : '',
    });
    return button;
  }

  function fitRouteGroups() {
    routeList.querySelectorAll('.card-bottom > .has-route-groups').forEach(model => {
      const chain = model.querySelector('.card-route-groups');
      const prefix = chain.querySelector('.card-route-prefix');
      const steps = [...chain.querySelectorAll('.card-route-group')];
      prefix.hidden = true;
      steps.forEach(step => { step.hidden = false; });
      const available = model.clientWidth;
      if (!available) return;
      const badgeEl = model.querySelector('.hud-model-element');
      const badgeWidth = badgeEl ? badgeEl.getBoundingClientRect().width + 4 : 0;
      const modelWidth = badgeWidth + model.querySelector('.card-model-name').scrollWidth;
      const widths = steps.map(step => step.scrollWidth);
      let pathWidth = widths.reduce((sum, width) => sum + width, 0);
      if (pathWidth + modelWidth <= available + 1 || steps.length < 2) return;
      prefix.hidden = false;
      pathWidth += prefix.getBoundingClientRect().width;
      for (let index = 0; index < steps.length - 1; index += 1) {
        pathWidth -= widths[index];
        steps[index].hidden = true;
        if (pathWidth + modelWidth <= available + 1) break;
      }
    });
  }

  function activeSubagents(session) {
    return (session.subagents || []).filter(card => isLiveState(card.state));
  }

  function sessionIsActive(session) {
    return session.routes.some(card => isLiveState(card.state)) || activeSubagents(session).length > 0;
  }

  function sessionLastActivityMs(session) {
    let latest = Number.isFinite(session?.timestampMs) && session.timestampMs > 0 ? session.timestampMs : 0;
    for (const card of [...(session?.routes || []), ...(session?.subagents || []), ...(session?.completedSubagents || [])]) {
      if (!card?.updatedAt) continue;
      const ms = Date.parse(card.updatedAt);
      if (Number.isFinite(ms) && ms > latest) latest = ms;
    }
    return latest;
  }

  function updateSessionOrder(next) {
    const now = performance.now();
    const wallNow = Date.now();
    const initial = sessionOrderDate !== next.date;
    if (initial) {
      sessionOrder.clear();
      sessionOrderRank = 0;
      sessionFrontRank = 0;
      sessionOrderDate = next.date;
    }
    const freshNewcomers = initial ? [] : next.sessions.filter(session => {
      if (sessionOrder.has(session.id)) return false;
      if (sessionIsActive(session)) return true;
      const lastMs = sessionLastActivityMs(session);
      return !(lastMs > 0 && wallNow - lastMs >= sessionGraceMs);
    });
    sessionFrontRank -= freshNewcomers.length;
    const frontRanks = new Map(freshNewcomers.map((session, index) => [session.id, sessionFrontRank + index]));
    const ids = new Set(next.sessions.map(session => session.id));
    for (const id of sessionOrder.keys()) if (!ids.has(id)) sessionOrder.delete(id);
    for (const session of next.sessions) {
      const active = sessionIsActive(session);
      let entry = sessionOrder.get(session.id);
      if (!entry) {
        const lastMs = sessionLastActivityMs(session);
        const staleHistorical = !active && lastMs > 0 && wallNow - lastMs >= sessionGraceMs;
        const idleAt = active
          ? null
          : initial || staleHistorical
            ? -Infinity
            : lastMs > 0
              ? now - Math.max(0, wallNow - lastMs)
              : now;
        entry = { rank: frontRanks.has(session.id) ? frontRanks.get(session.id) : sessionOrderRank++, idleAt };
        sessionOrder.set(session.id, entry);
      } else if (active) {
        if (entry.idleAt !== null && now - entry.idleAt >= sessionGraceMs) entry.rank = sessionOrderRank++;
        entry.idleAt = null;
      } else if (entry.idleAt === null) entry.idleAt = now;
    }
  }

  function orderedSessions(sessions) {
    clearTimeout(sessionOrderTimer);
    const now = performance.now();
    let remaining = Infinity;
    const activeSessions = [];
    const protectedSessions = [];
    const recent = [];
    for (const session of sessions) {
      const active = sessionIsActive(session);
      const entry = sessionOrder.get(session.id);
      const delay = entry?.idleAt === null ? Infinity : (entry?.idleAt ?? -Infinity) + sessionGraceMs - now;
      if (active) activeSessions.push(session);
      if (active || delay > 0) {
        protectedSessions.push(session);
        if (Number.isFinite(delay)) remaining = Math.min(remaining, delay);
      } else recent.push(session);
    }
    const byRank = (a, b) => (sessionOrder.get(a.id)?.rank ?? Infinity) - (sessionOrder.get(b.id)?.rank ?? Infinity);
    activeSessions.sort(byRank);
    protectedSessions.sort(byRank);
    if (Number.isFinite(remaining)) sessionOrderTimer = setTimeout(() => render(false), remaining + 1);
    return { activeSessions, protectedSessions, recent };
  }

  function updateChildPresence(next) {
    if (childPresenceDate !== next.date) {
      childPresence.clear();
      childSessions.clear();
      childPresenceDate = next.date;
    }
    const sessions = new Set(next.sessions.map(session => session.id));
    const now = performance.now();
    for (const [id, entries] of childPresence) {
      if (!sessions.has(id)) {
        for (const entry of entries.values()) if (entry.goneAt === null) entry.goneAt = now;
      }
    }
    for (const session of next.sessions) {
      childSessions.set(session.id, session);
      const entries = childPresence.get(session.id) || new Map();
      const active = activeSubagents(session);
      const ids = new Set(active.map(card => card.subagentId || card.id));
      for (const [id, entry] of entries) {
        if (!ids.has(id) && entry.goneAt === null) entry.goneAt = now;
      }
      for (const card of active) entries.set(card.subagentId || card.id, { card, goneAt: null });
      if (entries.size) childPresence.set(session.id, entries);
    }
    expireChildPresence();
  }

  function expireChildPresence() {
    clearTimeout(childGraceTimer);
    const now = performance.now();
    let remaining = Infinity;
    for (const [session, entries] of childPresence) {
      for (const [id, entry] of entries) {
        if (entry.goneAt === null) continue;
        const delay = entry.goneAt + childGraceMs - now;
        if (delay <= 0) entries.delete(id);
        else remaining = Math.min(remaining, delay);
      }
      if (!entries.size) childPresence.delete(session);
    }
    for (const id of childSessions.keys()) {
      if (!childPresence.has(id)) childSessions.delete(id);
    }
    if (Number.isFinite(remaining)) {
      childGraceTimer = setTimeout(() => {
        expireChildPresence();
        updateSelector(sessionsForView());
        render(false);
      }, remaining + 1);
    }
  }

  function retainedSubagents(session) {
    return [...(childPresence.get(session.id)?.values() || [])].filter(entry => entry.goneAt !== null).map(entry => {
      const previous = entry.card;
      const done = (session.completedSubagents || []).find(card => card.subagentId === previous.subagentId
        && card.routeId != null && card.routeId === previous.routeId);
      if (done) return { ...done, id: previous.id, grace: true };
      const detail = '模型请求暂时结束，等待下一次请求或最终用量；空闲满 1 分钟后收起';
      return { ...previous, state: 'intermission', current: false, grace: true, error: null, detail,
        note: { ...previous.note, kind: '间歇', text: detail } };
    });
  }

  function subagentsForView(session, includeCompleted = false) {
    const active = activeSubagents(session);
    const activeIds = new Set(active.map(card => card.subagentId || card.id));
    const retained = retainedSubagents(session).filter(card => !activeIds.has(card.subagentId || card.id));
    if (!includeCompleted) {
      const ranks = new Map([...(childPresence.get(session.id)?.keys() || [])].map((id, index) => [id, index]));
      return [...active, ...retained].sort((a, b) => (ranks.get(a.subagentId || a.id) ?? Infinity) - (ranks.get(b.subagentId || b.id) ?? Infinity));
    }
    const retainedIds = new Set(retained.map(card => card.subagentId || card.id));
    const completed = (session.completedSubagents || []).filter(card => !activeIds.has(card.subagentId || card.id) && !retainedIds.has(card.subagentId || card.id));
    return [...active, ...retained, ...completed];
  }

  function primaryCard(session) {
    const active = session.routes.filter(card => isLiveState(card.state));
    if (active.length) return active.reduce((latest, card) =>
      (card.routeId || 0) > (latest.routeId || 0) ? card : latest);
    return session.routes.find(card => card.current) || session.routes[0] || parentAnchor(session);
  }

  function sessionsForView() {
    const sessions = [...snapshot.sessions];
    const ids = new Set(sessions.map(session => session.id));
    for (const [id, session] of childSessions) {
      if (!ids.has(id) && childPresence.has(id)) sessions.push({ ...session, routes: [], subagents: [] });
    }
    return sessions;
  }

  function hasSessionContent(session) {
    return session.routes.length || subagentsForView(session).length || (session.completedSubagents || []).length;
  }

  function subagentName(card, session) {
    const id = card.subagentId || card.id;
    if (!subagentNumbers.has(session.id)) subagentNumbers.set(session.id, new Map());
    const numbers = subagentNumbers.get(session.id);
    if (!numbers.has(id)) numbers.set(id, numbers.size + 1);
    const label = card.subagentLabel || '';
    return label && label !== `子 Agent ${id.slice(0, 8)}` ? label : `子 Agent ${numbers.get(id)}`;
  }

  function createSubagent(card, session) {
    const button = createCard(card, session);
    button.classList.add('subagent-row');
    button.dataset.subagentId = card.subagentId || card.id;
    button.dataset.grace = String(Boolean(card.grace));
    const label = subagentName(card, session);
    button.querySelector('.session-title').textContent = label;
    button.setAttribute('aria-label', `${label}，子 Agent ID: ${card.subagentId || card.id}，${button.getAttribute('aria-label')}`);
    const metrics = button.querySelector('.card-metrics');
    const copy = button.querySelector('.card-copy');
    const name = copy.querySelector('.session-title');
    name.title = label;
    const state = copy.querySelector('.state-tag');
    const model = copy.querySelector('.card-model');
    const effort = copy.querySelector('.effort');
    const created = document.createElement('time');
    created.className = 'subagent-created';
    const start = /^(\d{2}):(\d{2}):\d{2}$/.exec(card.time || '');
    created.textContent = start ? `${start[1]}:${start[2]}` : '—';
    if (start) created.dateTime = card.time;
    created.title = start ? `请求创建时间 ${card.time}` : '请求创建时间未提供';
    created.setAttribute('aria-label', created.title);
    button.replaceChildren(button.querySelector('.model-icon'), name, model, created, state, effort, metrics);
    button._card = card;
    button._session = session;
    attachCardHistory(button, {
      session: card.historySession || session.id, subagent: card.subagentId || card.id,
      label, source: sourceLabel(session),
    });
    return button;
  }

  function parentAnchor(session) {
    const note = session.notes[0];
    return {
      id: `parent-${session.id}`, sessionId: session.id, sessionLabel: session.label,
      account: '账号未提供', model: activeSubagents(session).length ? '子 Agent 请求中' : '子 Agent 请求记录', provider: '', effort: '待定',
      state: 'delegating', detail: '主会话暂无独立请求记录，下方为子 Agent 请求',
      error: null, time: note.time, current: true, tokens: null, tokensPerSecond: null,
      metricsArePrevious: false, note,
    };
  }

  const LOGS_STORAGE_KEY = 'hud-show-logs';
  const readLogsPref = () => { try { return localStorage.getItem(LOGS_STORAGE_KEY) !== '0'; } catch { return true; } };
  const writeLogsPref = visible => { try { localStorage.setItem(LOGS_STORAGE_KEY, visible ? '1' : '0'); } catch {} };
  let logsVisible = readLogsPref();
  let statusNotice = null;

  function formatNoticeTime(stamp = window.HudData?.now?.() ?? Date.now()) {
    const date = new Date(Number.isFinite(stamp) ? stamp : Date.now());
    const pad = value => String(value).padStart(2, '0');
    return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
  }

  function syncStatusNotice(state, label, detail = '') {
    const textValue = String(label || '').trim();
    const isAlert = Boolean(textValue) && (state === 'warning' || state === 'missing' || state === 'disconnected' || linkStale());
    if (!isAlert) {
      statusNotice = null;
      return;
    }
    const time = statusNotice && statusNotice.text === textValue ? statusNotice.time : formatNoticeTime();
    statusNotice = { time, kind: '提示', text: textValue, detail: String(detail || textValue), tone: 'warning' };
  }

  function applyLogsVisibility(visible, redraw = false) {
    logsVisible = Boolean(visible);
    if (hud?.dataset) hud.dataset.logs = logsVisible ? 'on' : 'off';
    const notesSection = byId('route-notes');
    if (notesSection) notesSection.hidden = !logsVisible;
    const toggle = byId('toggle-logs');
    if (toggle) toggle.setAttribute('aria-pressed', String(logsVisible));
    if (!redraw || !snapshot) return;
    lastRouteStructKey = '';
    if (logsVisible) render(false);
    else requestDraw();
  }

  function renderNotes(notes, sessions = []) {
    if (!logsVisible) return;
    const kinds = new Set(['进行中', '完成', '恢复', '取消', '失败', '状态', '提示']);
    const records = sessions.flatMap(session => [
      ...session.routes, ...(session.subagents || []), ...(session.completedSubagents || []),
    ]).sort((a, b) => (Date.parse(b.updatedAt) || 0) - (Date.parse(a.updatedAt) || 0));
    const seen = new Set();
    const sourceNotes = statusNotice ? [statusNotice, ...notes] : notes;
    const actual = [...sourceNotes, ...records.map(card => card.note)].filter(note => {
      if (!note?.text || !kinds.has(note.kind)) return false;
      const key = JSON.stringify([note.time, note.kind, note.text]);
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    }).slice(0, 2);
    for (let index = 0; index < 2; index++) {
      const note = actual[index];
      const textEl = byId(`line${index + 1}-text`);
      const row = textEl.closest('.note-row');
      row.hidden = !note;
      if (note?.tone) row.dataset.tone = note.tone;
      else delete row.dataset.tone;
      text(`line${index + 1}-time`, note?.time || '');
      text(`line${index + 1}-kind`, note?.kind || '');
      text(`line${index + 1}-text`, window.hudRedact.scrub(note?.text || ''));
      if (note?.detail) textEl.title = window.hudRedact.scrub(note.detail);
    }
  }

  function metric(id, valueId, value, detail) {
    window.hudMotion.roll(byId(valueId), value);
    const element = byId(id);
    element.removeAttribute('title');
    element.setAttribute('aria-label', detail);
    byId(valueId).removeAttribute('title');
  }

  function callCost(value) {
    if (!Number.isFinite(value)) return '—';
    if (value > 0 && value < .01) return '<$0.01';
    return `$${value.toFixed(value < 10 ? 2 : value < 100 ? 1 : 0)}`;
  }

  let activeSpeedScope;
  let activeTrendSession;
  let activeSpeedWindow;
  let activeTrendWindow;
  let activeTrendKey;
  let activeSpeedTimer;
  let previousActiveSpeed = null;
  let previousActiveTph = null;

  function showActiveTph(info) {
    const element = byId('active-tph');
    if (!element) return;
    const valueNode = byId('active-tph-value') || element;
    const tph = typeof info === 'number' ? info : info?.tph;
    const valid = Number.isFinite(tph) && tph >= 0;
    element.hidden = !valid;
    if (!valid) {
      valueNode.textContent = '';
      element.title = '';
      delete valueNode.dataset.motionValue;
      delete element.dataset.trend;
      element.style.removeProperty('--tph-color');
      element.style.removeProperty('--tph-angle');
      previousActiveTph = null;
      return;
    }
    const rounded = Math.round(tph);
    const label = `${compact(rounded)} TPH`;
    const direction = previousActiveTph !== null && rounded < previousActiveTph ? 'down' : 'up';
    window.hudMotion.roll(valueNode, label, direction);
    const rate = Number.isFinite(info?.rate) ? info.rate : 0;
    const score = Number.isFinite(info?.score) ? info.score : 0;
    const angle = Number.isFinite(info?.angle) ? info.angle : 0;
    const color = typeof info?.color === 'string' ? info.color : '';
    if (color) element.style.setProperty('--tph-color', color);
    else element.style.removeProperty('--tph-color');
    element.style.setProperty('--tph-angle', `${angle.toFixed(1)}deg`);
    element.dataset.trend = score > .05 ? 'up' : score < -.05 ? 'down' : 'steady';
    const pct = Math.round(rate * 100);
    const pctText = `${pct > 0 ? '+' : ''}${pct}%`;
    const trendWord = score >= .72 ? '高负荷加速' : score >= .25 ? '升温提速' : score <= -.5 ? '明显回落' : score <= -.15 ? '趋缓降温' : '平稳';
    const shortRounded = Number.isFinite(info?.shortTph) ? Math.round(info.shortTph) : rounded;
    const trendLine = rounded === 0
      ? '近 15 分钟暂无消耗'
      : `近 15 分钟折算 ${compact(shortRounded)}/h（${pctText} ${trendWord}）`;
    element.title = `近 1 小时 Token 速度（TPH）\n${rounded.toLocaleString('zh-CN')}/h · 滑动 60 分钟均值\n${trendLine}\n含输入 + 输出 + 缓存读取`;
    previousActiveTph = rounded;
  }

  function showActiveSpeed(average) {
    const element = byId('active-tps');
    element.hidden = average === null;
    if (average === null) {
      element.textContent = '';
      delete element.dataset.motionValue;
      delete element.dataset.trend;
      element.style.removeProperty('--tps-strength');
    } else {
      const change = window.hudLiveSpeed.relativeChange(previousActiveSpeed, average);
      element.dataset.trend = change > 0 ? 'up' : change < 0 ? 'down' : 'steady';
      element.style.setProperty('--tps-strength', `${Math.abs(change) * 100}%`);
      window.hudMotion.roll(element, `${Math.round(average)} TPS`, change < 0 ? 'down' : 'up');
    }
    previousActiveSpeed = average;
  }

  function resetActiveSpeed() {
    clearTimeout(activeSpeedTimer);
    activeSpeedScope = undefined;
    activeTrendSession = undefined;
    activeSpeedWindow = undefined;
    activeTrendWindow = undefined;
    activeTrendKey = undefined;
    showActiveTph(null);
    showActiveSpeed(null);
    window.hudLiveTrend.update([]);
  }

  function sampleActiveSpeed(now, clock, tps, count) {
    const speed = activeSpeedWindow.record(now, tps);
    if (speed !== undefined) showActiveSpeed(linkStale() ? null : speed);
    return activeTrendWindow.record(clock, tps, count);
  }

  function scheduleActiveSpeed(now, clock) {
    clearTimeout(activeSpeedTimer);
    activeSpeedTimer = 0;
    if (isSuspended() || !activeSpeedWindow || !activeTrendWindow) return;
    const delay = Math.min(activeSpeedWindow.deadline - now, activeTrendWindow.deadline - clock);
    activeSpeedTimer = setTimeout(publishActiveSpeed, Math.max(1, Math.ceil(delay)));
  }

  function publishActiveSpeed() {
    activeSpeedTimer = 0;
    if (!activeSpeedWindow || isSuspended()) return;
    const now = performance.now();
    const clock = window.HudData.now();
    if (sampleActiveSpeed(now, clock)) showActiveTrend(clock);
    scheduleActiveSpeed(now, clock);
  }

  function renderActiveSpeed(sessions, sessionId, activeCount) {
    const scope = JSON.stringify([selectedAgent, sessionId]);
    const now = performance.now();
    const clock = window.HudData.now();
    if (activeSpeedScope !== scope) {
      resetActiveSpeed();
      activeSpeedScope = scope;
      activeTrendSession = sessionId;
      activeSpeedWindow = window.hudLiveSpeed.createAverage(now);
      activeTrendWindow = window.hudLiveSpeed.createTrend(clock);
      scheduleActiveSpeed(now, clock);
    } else if (!activeSpeedTimer && !isSuspended()) {
      scheduleActiveSpeed(now, clock);
    }
    if (!linkStale()) {
      const cards = sessions.flatMap(session => [
        ...session.routes.filter(card => isLiveState(card.state)), ...activeSubagents(session),
      ]);
      const { tokensPerSecond, streams } = window.hudLiveSpeed.aggregate(cards);
      const rate = streams ? tokensPerSecond : activeCount ? null : 0;
      sampleActiveSpeed(now, clock, rate, activeCount);
    }
    showActiveTrend(clock);
  }

  function showActiveTrend(clock) {
    const hasLog = Array.isArray(snapshot.recentRequests) && snapshot.state !== 'missing' && !linkStale();
    const key = JSON.stringify([snapshot.revision, activeTrendWindow.deadline, hasLog]);
    if (key === activeTrendKey) return;
    activeTrendKey = key;
    const requests = (snapshot.recentRequests || []).filter(request =>
      (!activeTrendSession || request.session === activeTrendSession) &&
      matchesSource(request));
    showActiveTph(window.hudLiveSpeed.recentTphTrend(requests, clock, hasLog));
    window.hudLiveTrend.update(window.hudLiveSpeed.recentTrend(requests, activeTrendWindow.points, clock, hasLog));
    requestDraw();
  }
  function formatStatDuration(ms) {
    if (!Number.isFinite(ms) || ms < 0) return '—';
    if (ms < 1000) return `${Math.round(ms)}ms`;
    if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
    const totalSec = Math.round(ms / 1000);
    if (totalSec < 3600) {
      const min = Math.floor(totalSec / 60);
      const sec = totalSec % 60;
      return `${min}m${String(sec).padStart(2, '0')}s`;
    }
    const totalMin = Math.round(totalSec / 60);
    return `${Math.floor(totalMin / 60)}h${String(totalMin % 60).padStart(2, '0')}m`;
  }

  function iqrSummary(values, paired = null, allowZero = false) {
    const pairs = [];
    for (let i = 0; i < values.length; i++) {
      const v = Number(values[i]);
      if (!Number.isFinite(v) || (allowZero ? v < 0 : v <= 0)) continue;
      const rawPaired = paired && i < paired.length ? paired[i] : null;
      const p = rawPaired !== null && rawPaired !== undefined && Number.isFinite(Number(rawPaired))
        ? Math.max(0, Number(rawPaired))
        : null;
      pairs.push([v, p]);
    }
    if (!pairs.length) return null;
    pairs.sort((a, b) => a[0] - b[0]);
    const pickQuantile = p => {
      if (pairs.length === 1) return pairs[0][0];
      const pos = p * (pairs.length - 1);
      const lo = Math.floor(pos);
      const hi = Math.ceil(pos);
      return lo === hi ? pairs[lo][0] : pairs[lo][0] + (pairs[hi][0] - pairs[lo][0]) * (pos - lo);
    };
    const q1 = pickQuantile(0.25);
    const q3 = pickQuantile(0.75);
    let kept = pairs.filter(([v]) => v >= q1 && v <= q3);
    if (!kept.length) kept = pairs;
    const mean = kept.reduce((sum, [v]) => sum + v, 0) / kept.length;
    let pairedMean = null;
    if (paired) {
      const validPaired = kept.filter(([, p]) => p !== null);
      if (validPaired.length) {
        pairedMean = validPaired.reduce((sum, [, p]) => sum + p, 0) / validPaired.length;
      }
    }
    return { mean, pairedMean, count: pairs.length };
  }

  function renderStats(stats, scope, costError = snapshot.costError, historical = false, modelUsage = []) {
    const tokens = compact(stats.tokens);
    text('request-count', `${stats.requests} 次请求`);
    metric('tokens-metric', 'daily-tokens', tokens, `Token · ${scope}\n当日 ${stats.tokens.toLocaleString('zh-CN')} Token；输入 + 输出 + 缓存读取（不含 cache_write 重复叠加与内部分类调用，含重试中间计费 Token）。`);
    text('cost-status', costError ? (stats.cost == null ? '未读取' : '旧读数') : '');
    text('cost-unit', stats.cost == null ? '' : 'USD');
    text('cost-coverage', stats.cost == null ? (stats.unpricedRequests ? `${stats.unpricedRequests} 条未定价` : '等待 Magpie 费用') : `${stats.pricedRequests} 条已定价${stats.unpricedRequests ? ` · ${stats.unpricedRequests} 条未定价` : ''}${costError ? ' · 旧读数' : ''}`);
    metric('cost-metric', 'daily-cost', callCost(stats.cost),
      `费用估值 · ${scope}\n${stats.cost == null ? '未定价' : `$${stats.cost.toFixed(6)} USD`}\n${costError || 'Magpie 当日美元等价费用（含内部分类）与本机 Antigravity / Codex 官方 API 估算定价；订阅账号为用量估值。'}\n${stats.pricedRequests} 次已定价，${stats.unpricedRequests} 次未定价。`);
    metric('speed-metric', 'daily-speed', Number.isFinite(stats.tokensPerSecond) ? compactFormat.format(stats.tokensPerSecond).replace('K', 'k') : '—',
      `TPS · ${scope}\n${Number.isFinite(stats.tokensPerSecond) ? `${stats.tokensPerSecond.toFixed(3)} tok/s\n` : ''}${historical ? '所选日期全部有效请求' : sessionSpeedScope(scope)}加权输出速度 = Σ输出 Token / Σ(总耗时 − 首字耗时)；${stats.speedSamples} 条有效记录，不包含等待首字的时间。`);
    const cache = stats.cacheHitRate;
    metric('cache-metric', 'daily-cache', Number.isFinite(cache) ? `${(cache * 100).toFixed(1)}%` : '—',
      `缓存命中率 · ${scope}\n${Number.isFinite(cache) ? `${(cache * 100).toFixed(3)}%` : '暂无有效缓存输入'}\n缓存读取 Token / (输入 Token + 缓存读取 Token)，按完成请求加权；不含输出、cache_write 与内部分类调用。`);
    metric('calls-metric', 'daily-calls', String(stats.requests),
      `调用次数 · ${scope}\n当日 ${stats.requests} 次最终请求，含主会话和子 Agent，与模型图/履历一致，不含内部分类与 handed_on 中间重试。`);
    const average = stats.costPerCall;
    metric('average-metric', 'daily-average', callCost(average), `单次调用费用 · ${scope}\n${Number.isFinite(average)
      ? `$${average.toFixed(8)} USD / 次 = 当日费用 / ${stats.pricedRequests} 次已定价调用，不计未定价调用。${costError ? '\n费用为旧读数' : ''}`
      : '暂无可用的已定价调用，等待费用读数。'}`);
    const ttftSamples = [];
    const taskDurations = [];
    const taskModelDurations = [];
    let scopedTaskCount = 0;
    for (const row of Array.isArray(modelUsage) ? modelUsage : []) {
      scopedTaskCount += Math.max(0, Number(row.taskCount) || 0);
      if (Array.isArray(row.ttftMsSamples)) {
        for (const s of row.ttftMsSamples) ttftSamples.push(s);
      }
      if (Array.isArray(row.taskDurations) && row.taskDurations.length) {
        const hasModel = Array.isArray(row.taskModelDurations) && row.taskModelDurations.length === row.taskDurations.length;
        for (let i = 0; i < row.taskDurations.length; i++) {
          taskDurations.push(row.taskDurations[i]);
          taskModelDurations.push(hasModel ? row.taskModelDurations[i] : null);
        }
      }
    }
    const ttftIqr = iqrSummary(ttftSamples, null, true);
    const ttftMs = ttftIqr ? ttftIqr.mean : (Number.isFinite(stats.ttftMs) ? stats.ttftMs : null);
    const ttftCount = (Number(stats.ttftSamples) || 0) || (ttftIqr ? ttftIqr.count : 0);
    metric('ttft-metric', 'daily-ttft', formatStatDuration(ttftMs), `TTFT 首字延迟 · ${scope}\n${ttftMs !== null
      ? `${formatStatDuration(ttftMs)}（Q1–Q3 均值，${ttftCount} 条有效成功请求）\n越小表示模型启动响应越快。`
      : '暂无带首响时间戳的成功请求样本。'}`);
    const taskIqr = iqrSummary(taskDurations, taskModelDurations, false);
    const taskMs = taskIqr ? taskIqr.mean : (Number.isFinite(stats.taskDurationMs) ? stats.taskDurationMs : null);
    const taskModelMs = taskIqr ? taskIqr.pairedMean : (Number.isFinite(stats.taskModelMs) ? stats.taskModelMs : null);
    const taskCount = scopedTaskCount || (Number(stats.taskCount) || 0);
    metric('task-time-metric', 'daily-task-time', formatStatDuration(taskMs), `单任务耗时 · ${scope}\n${taskMs !== null
      ? `Q1–Q3 均耗时 ${formatStatDuration(taskMs)}（共 ${taskCount} 个任务）${taskModelMs !== null ? `\n纯模型净耗时 ${formatStatDuration(taskModelMs)} · 工具与等待 ${formatStatDuration(Math.max(0, taskMs - taskModelMs))}` : ''}`
      : '暂无已完成的单任务耗时样本。'}`);
    text('stats-scope', scope);
  }

  function sessionSpeedScope(scope) {
    return scope === '全部会话' ? '当日全部有效请求' : '当前会话';
  }

  function sourceName(agent) {
    return window.hudSourceIcons.name(agent);
  }

  function sourceIcon(agent, className = 'source-icon') {
    const icon = document.createElement('span');
    icon.className = className;
    icon.setAttribute('aria-hidden', 'true');
    if (agent === '*') { icon.textContent = '∗'; return icon; }
    const family = /claude[\s-]*code/i.test(agent) ? 'claudecode-color' : /claude/i.test(agent) ? 'claude-color' : modelIcon(agent);
    const fallback = window.hudSourceIcons.fallback();
    const image = document.createElement('img');
    image.src = window.hudSourceIcons.match(agent) || (family ? `icons/${family}.svg` : fallback);
    image.alt = '';
    image.addEventListener('error', () => { if (image.getAttribute('src') !== fallback) image.src = fallback; });
    icon.append(image);
    return icon;
  }

  function sourceKey(source) {
    return JSON.stringify([sourceName(source.agent), source.callerKeyId || source.callerKeyName || '']);
  }

  function callerName(source) {
    const name = (source.callerKeyId && snapshot?.callerKeyNames?.[source.callerKeyId]) || source.callerKeyName || '本机';
    return name === '本机' ? name : maskAccount(name);
  }

  function sourceLabel(source) {
    return [sourceName(source.agent), callerName(source)].join(' · ');
  }

  function matchesSource(source) {
    if (selectedAgent === '*') return true;
    return selectedAgent.startsWith('harness:')
      ? selectedAgent === 'harness:' + sourceName(source.agent)
      : selectedAgent === sourceKey(source);
  }

  function filterAgent(sessions) {
    return selectedAgent === '*' ? sessions : sessions.filter(matchesSource);
  }

  function scopedDaily(groups) {
    const result = { hourly: Array.from({ length: 24 }, () => ({ tokens: 0, cost: null, costPartial: false })) };
    const sums = ['requests', 'tokens', 'pricedRequests', 'unpricedRequests', 'outputTokens', 'generationMs', 'speedSamples', 'cacheReadTokens', 'cacheDenominatorTokens', 'ttftTotalMs', 'ttftSamples', 'taskCount', 'taskDurationTotalMs', 'taskDurationSamples'];
    sums.forEach(key => { result[key] = groups.reduce((sum, group) => sum + (group.daily[key] || 0), 0); });
    if (groups.length === 0) {
      result.inputTokens = 0;
    } else if (groups.some(group => group.daily.inputTokens != null)) {
      result.inputTokens = groups.reduce((sum, group) => sum + (group.daily.inputTokens != null
        ? group.daily.inputTokens
        : Math.max(0, (group.daily.tokens || 0) - (group.daily.outputTokens || 0) - (group.daily.cacheReadTokens || 0))), 0);
    }
    const priced = groups.filter(group => group.daily.requests > 0);
    result.cost = priced.length && priced.every(group => Number.isFinite(group.daily.cost))
      ? priced.reduce((sum, group) => sum + group.daily.cost, 0) : priced.length ? null : 0;
    result.costPerCall = result.cost !== null && result.pricedRequests > 0 ? result.cost / result.pricedRequests : null;
    result.tokensPerSecond = result.generationMs > 0 ? result.outputTokens * 1000 / result.generationMs : null;
    result.cacheHitRate = result.cacheDenominatorTokens > 0 ? result.cacheReadTokens / result.cacheDenominatorTokens : null;
    result.ttftMs = result.ttftSamples > 0 ? result.ttftTotalMs / result.ttftSamples : null;
    result.taskDurationMs = result.taskDurationSamples > 0 ? result.taskDurationTotalMs / result.taskDurationSamples : null;
    result.hourly.forEach((hour, index) => {
      hour.tokens = groups.reduce((sum, group) => sum + (group.daily.hourly?.[index]?.tokens || 0), 0);
      const values = priced.map(group => group.daily.hourly?.[index]);
      hour.cost = !values.length ? 0 : values.every(value => Number.isFinite(value?.cost)) ? values.reduce((sum, value) => sum + value.cost, 0) : null;
      hour.costPartial = values.some(value => value?.costPartial);
    });
    return result;
  }

  function statsForSource(view) {
    return selectedAgent === '*' ? view.daily : scopedDaily(filterAgent(view.agentStats || []));
  }

  function statsScope() {
    if (selectedAgent === '*') return '全部会话';
    if (selectedAgent.startsWith('harness:')) return selectedAgent.slice(8);
    const source = sessionsForView().find(matchesSource) || (snapshot.agentStats || []).find(matchesSource)
      || historicalSources?.find(matchesSource);
    return source ? sourceLabel(source) : '未知客户端';
  }

  function updateAgentSelector(sessions) {
    const sources = new Map();
    [...(historicalSources || []), ...sessions, ...(snapshot.agentStats || [])].forEach(source => sources.set(sourceKey(source), source));
    const groups = new Map();
    for (const [key, source] of sources) {
      const name = sourceName(source.agent);
      if (!groups.has(name)) groups.set(name, []);
      groups.get(name).push(key);
    }
    const agents = [];
    for (const name of [...groups.keys()].sort((a, b) => a.localeCompare(b))) {
      const keys = groups.get(name);
      const all = 'harness:' + name;
      const only = sources.get(keys[0]);
      const split = Boolean(keys.length > 1 || only.callerKeyId || only.callerKeyName);
      sources.set(all, { agent: name, allCallers: true, split });
      agents.push(all);
      if (split) {
        agents.push(...keys.sort((a, b) => callerName(sources.get(a)).localeCompare(callerName(sources.get(b)))));
      }
    }
    if (!agents.includes(selectedAgent)) selectedAgent = '*';
    const key = JSON.stringify([selectedAgent, agents.map(key => [key, callerName(sources.get(key))]), window.hudRedact.enabled]);
    if (key === agentOptionsKey) return;
    const focusedAgent = agentOptions.contains(document.activeElement) ? document.activeElement.dataset.agent : null;
    agentOptionsKey = key;
    const values = ['*', ...agents];
    agentOptions.replaceChildren(...values.map((agent, index) => {
      const option = document.createElement('button');
      option.type = 'button';
      option.id = `agent-option-${index}`;
      option.className = 'agent-option';
      option.dataset.agent = agent;
      option.setAttribute('role', 'option');
      option.setAttribute('aria-selected', String(agent === selectedAgent));
      option.tabIndex = agent === selectedAgent ? 0 : -1;
      const label = document.createElement('span');
      label.className = 'agent-option-name';
      const source = sources.get(agent);
      const name = agent === '*' ? '全部' : sourceName(source.agent);
      const caller = source?.allCallers ? '全部来源' : source ? callerName(source) : '';
      label.textContent = name;
      option.title = agent === '*' ? '全部 Harness 的统计、实时路由与额度' : `${name} · ${caller}`;
      const check = document.createElement('span');
      check.className = 'agent-check';
      check.setAttribute('aria-hidden', 'true');
      check.textContent = agent === selectedAgent ? '✓' : '';
      option.append(sourceIcon(agent === '*' ? '*' : name, 'agent-icon'), label);
      if (source && (!source.allCallers || source.split)) {
        if (!source.allCallers) option.classList.add('agent-caller');
        const address = document.createElement('small');
        address.className = 'agent-option-address';
        address.textContent = caller;
        option.append(address);
      }
      option.append(check);
      return option;
    }));
    const selected = sources.get(selectedAgent);
    agentSelector.querySelector('.agent-icon').replaceWith(sourceIcon(selected ? sourceName(selected.agent) : '*', 'agent-icon'));
    const selectedLabel = selected?.allCallers ? selected.agent : selected ? sourceLabel(selected) : '全部';
    agentSelector.querySelector('.agent-value').textContent = selectedLabel;
    agentSelector.title = 'Harness：' + selectedLabel;
    if (focusedAgent !== null && !agentOptions.hidden) {
      const option = [...agentOptions.children].find(element => element.dataset.agent === focusedAgent)
        || agentOptions.querySelector('[aria-selected="true"]');
      option.focus();
    }
  }

  function positionAgentOptions() {
    const bounds = agentSelector.getBoundingClientRect();
    agentOptions.style.width = `${Math.min(Math.max(264, bounds.width), innerWidth - 16)}px`;
    agentOptions.style.left = `${Math.max(8, Math.min(bounds.left, innerWidth - agentOptions.offsetWidth - 8))}px`;
    agentOptions.style.top = `${bounds.bottom + 5}px`;
    agentOptions.style.maxHeight = `${Math.max(40, innerHeight - bounds.bottom - 13)}px`;
  }

  function setActiveAgentOption(option) {
    if (!option) return;
    [...agentOptions.children].forEach(item => { item.tabIndex = item === option ? 0 : -1; });
    if (option.id) agentSelector.setAttribute('aria-activedescendant', option.id);
    option.focus();
  }

  function closeAgentOptions(restoreFocus = false) {
    agentOptions.hidden = true;
    agentSelector.setAttribute('aria-expanded', 'false');
    agentSelector.removeAttribute('aria-activedescendant');
    if (restoreFocus) agentSelector.focus();
  }

  function openAgentOptions() {
    if (!snapshot) return;
    agentOptions.hidden = false;
    agentSelector.setAttribute('aria-expanded', 'true');
    positionAgentOptions();
    const selected = agentOptions.querySelector('[aria-selected="true"]') || agentOptions.firstElementChild;
    setActiveAgentOption(selected);
  }

  function chooseAgent(agent) {
    selectedAgent = agent;
    selector.value = '*';
    selectedCard = null;
    renderedIds.clear();
    lastRouteStructKey = '';
    selectorOptionsKey = '';
    quotaOrderTimer = clearTimeout(quotaOrderTimer);
    updateSelector(sessionsForView());
    closeAgentOptions(true);
    render(false);
  }

  function isDirectSession(session) {
    if (typeof session?.localDirect === 'boolean') return session.localDirect;
    const key = String(session?.agent || '').toLowerCase().replace(/[\s_-]/g, '');
    if (key === 'antigravitydesktop' || key === 'antigravitycli' || key === 'agycli' || key === 'antigravity') return true;
    if ((key === 'codexdesktop' || key === 'codexcli') && !session?.callerKeyId && !session?.via) return true;
    return false;
  }

  function renderSources(sessions) {
    const agents = new Map();
    for (const session of sessions) {
      const key = sourceKey(session);
      const prev = agents.get(key);
      const direct = isDirectSession(session);
      agents.set(key, {
        source: session,
        active: Boolean(prev?.active) || sessionIsActive(session),
        direct: prev ? (prev.direct && direct) : direct,
      });
    }
    const list = byId('source-list');
    for (const [agent, entry] of sourceViews) {
      if (!agents.has(agent)) { entry.remove(); sourceViews.delete(agent); }
    }
    let hasGatewaySource = false;
    let hasDirectSource = false;
    for (const [key, { source, active, direct }] of agents) {
      if (direct) hasDirectSource = true;
      else hasGatewaySource = true;
      const agent = sourceName(source.agent);
      const caller = direct ? '本机直连' : callerName(source);
      const callerTitle = direct ? '本机直连 · 不经过 Magpie 网关' : `网关密钥：${caller}`;
      let entry = sourceViews.get(key);
      if (entry) {
        entry.dataset.active = String(active);
        entry.dataset.direct = String(direct);
        entry.querySelector('.source-address').textContent = caller;
        entry.querySelector('.source-address').title = callerTitle;
        continue;
      }
      entry = document.createElement('div');
      entry.className = 'source-entry';
      entry.dataset.source = key;
      entry.dataset.active = String(active);
      entry.dataset.direct = String(direct);
      const heading = document.createElement('div');
      heading.className = 'source-heading';
      const icon = sourceIcon(agent);
      const name = document.createElement('strong');
      name.textContent = agent;
      name.title = agent;
      const copy = document.createElement('span');
      copy.className = 'source-copy';
      const address = document.createElement('small');
      address.className = 'source-address';
      address.textContent = caller;
      address.title = callerTitle;
      copy.append(name, address);
      heading.append(icon, copy);
      entry.append(heading);
      if (!sourceViews.size) list.replaceChildren();
      sourceViews.set(key, entry);
      list.append(entry);
    }
    if (!agents.size) list.textContent = '等待请求';
    list.dataset.count = String(agents.size);
    hud.dataset.sources = agents.size <= 2 ? 'compact' : 'multiple';
    const routerNode = document.querySelector('.router-node');
    if (routerNode) {
      const routerIdle = !hasGatewaySource && hasDirectSource;
      routerNode.dataset.idle = String(routerIdle);
      const liveLabel = routerNode.querySelector('.stats-live-label');
      if (liveLabel) liveLabel.textContent = routerIdle ? '网关待命' : '实时路由';
      routerNode.title = routerIdle ? '当前展示的会话均为本机直连，未经过 Magpie 网关' : 'Magpie 路由器';
    }
  }

  function renderQuotas(sessions, forceOrder) {
    const list = byId('quota-list');
    const scroll = list.scrollTop;
    const accounts = new Map();
    sessions.flatMap(session => [...(session.quotaRoutes || []), ...session.routes, ...(session.subagents || [])]).forEach(card => {
      const account = quotaRouteAccount(card);
      const pinKey = String(card.pin || '').trim().toLowerCase();
      const key = JSON.stringify([card.provider.toLowerCase(), account, pinKey]);
      if (!accounts.has(key)) accounts.set(key, { card: account === card.account ? card : { ...card, account }, models: new Set() });
      accounts.get(key).models.add(card.model);
    });
    const entries = [];
    const readings = [];
    const shown = new Set();
    const usedKeys = new Set();
    const uniqueKey = base => {
      if (!usedKeys.has(base)) { usedKeys.add(base); return base; }
      let index = 2;
      while (usedKeys.has(`${base}#${index}`)) index += 1;
      const nextKey = `${base}#${index}`;
      usedKeys.add(nextKey);
      return nextKey;
    };
    const pushQuota = (key, card, models, quota) => {
      if (shown.has(quota)) return;
      const readableWindows = Array.isArray(quota?.windows) ? quota.windows.filter(isReadableQuotaWindow) : [];
      const hasBalance = hasReadableQuotaBalance(quota);
      if (!readableWindows.length && !hasBalance) return;
      shown.add(quota);
      const read = quota.readAt || quota.asOf;
      if (read && !Number.isNaN(Date.parse(read))) readings.push(new Date(read));
      const windows = readableWindows.length
        ? (isLocalQuota(quota) ? [...readableWindows] : [...readableWindows].sort((a, b) => windowRank(a) - windowRank(b)))
        : [null];
      entries.push({ key: uniqueKey(key), card, models, quota, windows });
    };
    for (const [key, { card, models }] of accounts) {
      const providerLower = card.provider.toLowerCase();
      const cardPin = String(card.pin || '').trim().toLowerCase();
      const candidates = (snapshot.quotas || []).filter(quota => {
        if (quota.provider.toLowerCase() !== providerLower) return false;
        const quotaPin = String(quota.pin || '').trim().toLowerCase();
        if (cardPin) return Boolean(quotaPin) && quotaPin === cardPin;
        return quota.user ? quota.user === card.account
          : quota.kind === 'balance' && quota.name === card.account
            || quota.kind === 'plan' && quota.provider === 'opencode-go' && card.account === 'opencode.ai';
      });
      if (candidates.length === 1) {
        pushQuota(key, card, models, candidates[0]);
        continue;
      }
      if (!candidates.length && providerLower) {
        const prefix = `${providerLower}/`;
        for (const quota of snapshot.quotas || []) {
          if (!quota.provider.toLowerCase().startsWith(prefix)) continue;
          const account = quota.user || quota.name || quota.provider;
          const subKey = JSON.stringify([quota.provider.toLowerCase(), account, quota.name]);
          pushQuota(subKey, { provider: quota.provider, account }, new Set(), quota);
        }
      }
    }
    if (byId('quota-scope').value === 'all') {
      for (const quota of snapshot.quotas || []) {
        const account = quota.user || quota.name || quota.provider;
        const key = JSON.stringify([quota.provider.toLowerCase(), account, quota.name]);
        pushQuota(key, { provider: quota.provider, account }, new Set(), quota);
      }
    }
    const orderKey = entries.map(entry => entry.key).join('\n');
    if (!forceOrder && quotaRenderKey && orderKey !== quotaRenderKey) {
      const ranks = new Map(quotaRenderKey.split('\n').map((key, index) => [key, index]));
      entries.sort((a, b) => (ranks.get(a.key) ?? Infinity) - (ranks.get(b.key) ?? Infinity));
    } else quotaRenderKey = orderKey;
    const layoutKey = entries.map(entry => entry.key).join('\n');
    const orderChanged = layoutKey !== lastQuotaLayoutKey;
    const before = orderChanged ? window.hudMotion.capture([...quotaViews.values()].map(view => view.item), node => node.dataset.quotaKey) : null;
    lastQuotaLayoutKey = layoutKey;
    const next = new Map(entries.map(entry => [entry.key, entry]));
    for (const [key, view] of quotaViews) {
      if (!next.has(key)) {
        if (quotaTooltipView === view) hideQuotaTooltip();
        view.item.remove();
        quotaViews.delete(key);
      }
    }
    let previous = null;
    for (const entry of entries) {
      const itemKey = entry.key;
      const view = quotaViews.get(itemKey) || createQuotaItem();
      quotaViews.set(itemKey, view);
      view.item.dataset.quotaKey = itemKey;
      view.entry = entry;
      view.carouselStart ??= performance.now();
      updateQuotaWindow(view);
      if (view.item.parentElement !== list || view.item.previousElementSibling !== previous) {
        list.insertBefore(view.item, previous ? previous.nextSibling : list.firstChild);
      }
      previous = view.item;
    }
    let empty = list.querySelector('.quota-empty');
    if (!entries.length && !empty) {
      empty = document.createElement('p');
      empty.className = 'quota-empty';
      empty.textContent = '暂无额度';
      list.append(empty);
    } else if (entries.length && empty) empty.remove();

    const hasGatewayEntry = entries.some(entry => !isLocalQuota(entry.quota));
    const quotaFailed = Boolean(snapshot.quotaError) && (hasGatewayEntry || !entries.length);
    const listError = quotaFailed ? snapshot.quotaError : '';
    const staleRows = [...quotaViews.values()].filter(view => view.item.dataset.stale === 'true').length;
    const quotaStatusText = [quotaFailed ? '旧读数' : staleRows ? `${staleRows} 个账号读数失败` : '',
      listError || (readings.length ? `最近读数 ${new Date(Math.min(...readings)).toLocaleString('zh-CN')}` : '暂无额度读数')].filter(Boolean).join('\n');
    list.removeAttribute('title');
    list.setAttribute('aria-label', quotaStatusText.replaceAll('\n', '，'));
    const freshness = byId('quota-freshness');
    freshness.hidden = !quotaFailed;
    freshness.title = quotaStatusText;
    list.scrollTop = scroll;
    updateQuotaClocks();
    if (orderChanged && before) {
      window.hudMotion.layout(before, [...quotaViews.values()].map(view => view.item), node => node.dataset.quotaKey);
    }
  }

  byId('quota-scope').addEventListener('change', () => { quotaRenderKey = ''; render(false); });

  function windowRank(span) {
    const name = (span?.name || '').trim().toLowerCase();
    if (/^(weekly|week|周|每周)$/.test(name)) return 7 * 1440;
    if (/^(daily|day|日|每天)$/.test(name)) return 1440;
    if (/^(monthly|month|月|每月)$/.test(name)) return 30 * 1440;
    const match = name.match(/(\d+(?:\.\d+)?)\s*(months?|weeks?|minutes?|mins?|hours?|hrs?|days?|[mhdw])\b/i)
      || name.match(/(\d+(?:\.\d+)?)\s*(分钟|小时|天|周|月)/);
    if (!match) return Infinity;
    const unit = match[2];
    const scale = /^(months?|月)$/.test(unit) ? 43200 : /^(weeks?|w|周)$/.test(unit) ? 10080
      : /^(days?|d|天)$/.test(unit) ? 1440 : /^(hours?|hrs?|h|小时)$/.test(unit) ? 60 : 1;
    return Number(match[1]) * scale;
  }

  function updateQuotaWindow(view, now = performance.now()) {
    const { windows } = view.entry;
    const phase = (now - view.carouselStart) % (20_000 + (windows.length - 1) * 5_000);
    const index = phase < 20_000 ? 0 : 1 + Math.floor((phase - 20_000) / 5_000);
    const span = windows[index];
    const name = span?.name || '额度';
    const zcodeWindow = /(?:^|\/)zcode$/i.test(view.entry.quota.provider)
      ? name.match(/^ZCode\s+(.+?)\s*[·•]\s*(.+)$/i) : null;
    const windowName = zcodeWindow ? `${zcodeWindow[1].replace(/\s+Dev Day$/i, '').replace(/\s+Plan$/i, '')} · ${zcodeWindow[2].replace(/^GLM-/i, '').replace(/-Flash$/i, 'F')}`
      : /^5\s*(hours?|h)$/i.test(name) ? '5h'
      : /^(weekly|week|7 days|周|每周)$/i.test(name) ? '周'
        : /^(monthly|month|月|每月)$/i.test(name) ? '月' : name;
    view.windowIndex = index;
    updateQuotaItem(view, { ...view.entry, span, windowName });
  }

  function quotaCarousel() {
    const now = performance.now();
    for (const view of quotaViews.values()) updateQuotaWindow(view, now);
  }

  function quotaPeriod(span) {
    const resetTime = span?.resetsAt && !Number.isNaN(Date.parse(span.resetsAt)) ? new Date(span.resetsAt) : null;
    const credits = /credits?|积分/i.test(`${span?.name || ''} ${span?.unit || ''}`);
    const period = windowRank(span);
    const calendarMonth = /^(months?|monthly|月|每月|1\s*(months?|月))$/i.test((span?.name || '').trim());
    let monthPeriod = NaN;
    if (calendarMonth && resetTime) {
      const start = new Date(resetTime);
      const day = start.getUTCDate();
      start.setUTCDate(1);
      start.setUTCMonth(start.getUTCMonth() - 1);
      const lastDay = new Date(Date.UTC(start.getUTCFullYear(), start.getUTCMonth() + 1, 0)).getUTCDate();
      start.setUTCDate(Math.min(day, lastDay));
      monthPeriod = resetTime.getTime() - start.getTime();
    }
    const periodMs = !credits && !span?.unlimited
      ? calendarMonth ? monthPeriod : !/months?|月/i.test(span?.name || '') && Number.isFinite(period) ? period * 60_000 : NaN : NaN;
    return { resetTime, credits, periodMs, calendarMonth };
  }

  function updateQuotaClocks() {
    if (document.hidden) return;
    const now = window.HudData.now();
    for (const view of quotaViews.values()) {
      const { periodMs, resetAt } = view;
      const hidden = !Number.isFinite(periodMs) || periodMs <= 0 || !Number.isFinite(resetAt);
      if (view.marker.hidden !== hidden) view.marker.hidden = hidden;
      if (hidden) continue;
      const elapsed = Math.min(100, Math.max(0, (1 - (resetAt - now) / periodMs) * 100));
      const used = view.track.dataset.unknown === 'false' ? Number(view.fill.dataset.percent) : NaN;
      const difference = used - elapsed;
      const pace = !Number.isFinite(used) ? 'unknown' : difference > 5 ? 'ahead' : difference < -5 ? 'within' : 'balanced';
      const clockKey = `${elapsed.toFixed(1)}|${pace}`;
      if (view.clockKey === clockKey) continue;
      view.clockKey = clockKey;
      slideQuota(view.marker, 'left', elapsed);
      view.marker.dataset.pace = pace;
      const comparison = pace === 'ahead' ? '用量高于时间进度超过 5 个百分点' : pace === 'within' ? '用量低于时间进度超过 5 个百分点' : pace === 'balanced' ? '用量与时间进度相差不超过 5 个百分点' : '用量未知';
      const hint = `细竖线表示周期已过 ${elapsed.toFixed(1)}%${view.monthEstimated ? '（按一个月估算）' : ''}，色条表示已用额度，${comparison}`;
      view.track.setAttribute('aria-description', hint);
    }
    if (quotaTooltipView) {
      for (const marker of quotaTooltip.querySelectorAll('.quota-time-marker')) {
        const elapsed = Math.min(100, Math.max(0, (1 - (Number(marker.dataset.resetAt) - now) / Number(marker.dataset.periodMs)) * 100));
        const used = Number(marker.dataset.used);
        const pace = !Number.isFinite(used) ? 'unknown' : used - elapsed > 5 ? 'ahead' : used - elapsed < -5 ? 'within' : 'balanced';
        const key = `${elapsed.toFixed(1)}|${pace}`;
        if (marker.dataset.clockKey === key) continue;
        marker.dataset.clockKey = key;
        marker.style.left = `${elapsed}%`;
        marker.dataset.pace = pace;
        marker.parentElement.setAttribute('aria-description', `当前时间，周期已过 ${elapsed.toFixed(1)}%${marker.dataset.monthEstimated === 'true' ? '（月周期估算）' : ''}`);
      }
    }
  }

  const LOCAL_CODEX_ACCOUNTS = new Set(['ChatGPT', 'Codex Desktop', 'Codex CLI', 'Codex VS Code', 'Codex']);

  function isLocalCodexAccount(account) {
    return LOCAL_CODEX_ACCOUNTS.has(String(account || '').trim());
  }

  function quotaRouteAccount(card) {
    const providerLower = String(card?.provider || '').toLowerCase();
    const account = card?.account || '';
    if (providerLower === 'codex' && isLocalCodexAccount(account)) return 'ChatGPT';
    return account;
  }

  function isChatGPTQuota(quota) {
    return quota?.provider === 'codex' && quota.user === 'ChatGPT';
  }

  function isLocalQuota(quota) {
    return isChatGPTQuota(quota) || /^antigravity(?:\/|$)/i.test(String(quota?.provider || ''));
  }

  function isReadableQuotaWindow(span) {
    return Boolean(span && (span.unlimited || Number.isFinite(span.used) || Number.isFinite(span.remaining)));
  }

  function hasReadableQuotaBalance(quota) {
    return typeof quota?.balance === 'string' && Boolean(quota.balance.trim());
  }

  function quotaIcon(provider) {
    const raw = String(provider || '').trim();
    if (/^antigravity(?:\/|$)/i.test(raw)) return 'antigravity-color';
    const leaf = raw.includes('/') ? raw.slice(raw.lastIndexOf('/') + 1) : raw;
    const resolve = value => {
      const name = value.toLowerCase().replace(/[-_\s]/g, '');
      if (['codex', 'chatgpt', 'chatgptapi', 'openai'].includes(name)) return 'openai';
      if (name.startsWith('workbuddy')) return 'workbuddy-color';
      if (name === 'grok') return 'xai';
      if (name === 'gemini') return 'geminicli-color';
      if (name === 'agycli') return 'antigravity-color';
      if (name === 'copilot') return 'githubcopilot';
      if (name === 'zcode') return 'zcode';
      return null;
    };
    const direct = resolve(leaf) || (leaf !== raw ? modelIcon(leaf) : null);
    if (direct) return direct;
    if (raw.toLowerCase().includes('magpie')) return 'magpie';
    return resolve(raw) || modelIcon(raw);
  }

  function quotaWindowDetails(span) {
    const used = span.unlimited ? null : Number.isFinite(span.used) ? span.used
      : Number.isFinite(span.remaining) ? 100 - span.remaining : null;
    const percent = used === null ? null : Math.min(100, Math.max(0, used));
    const format = value => value.toLocaleString('zh-CN', { maximumFractionDigits: 2 });
    const status = span.unlimited ? '不限量' : used === null ? '用量未提供' : used >= 100 ? `已用 ${format(used)}% · 已用尽` : `已用 ${format(used)}%`;
    const severity = used === null ? 'unknown' : used > 95 ? 'critical' : used > 80 ? 'warning' : 'normal';
    const amount = Number.isFinite(span.amount) ? span.amount
      : Number.isFinite(span.limit) && used !== null ? span.limit * used / 100 : null;
    const credits = /credits?|积分/i.test(`${span.name || ''} ${span.unit || ''}`);
    const unit = credits ? ' 积分' : span.unit ? ` ${span.unit}` : '';
    const quantity = amount !== null && Number.isFinite(span.limit)
      ? `已用 ${format(amount)} / ${format(span.limit)}${unit}` : span.display || '';
    const remaining = amount !== null && Number.isFinite(span.limit)
      ? `剩余 ${format(Math.max(0, span.limit - amount))}${unit}`
      : used !== null ? `剩余 ${format(Math.max(0, 100 - used))}%` : '';
    const reset = span.resetsAt && !Number.isNaN(Date.parse(span.resetsAt))
      ? `${new Date(span.resetsAt).toLocaleString('zh-CN', { hour12: false })} 重置` : '重置时间未提供';
    const name = [span.family || span.pool, span.name || '额度'].filter(Boolean).join(' · ');
    return { used, percent, status, severity, quantity, remaining, reset, name };
  }

  function renderQuotaTooltip(view) {
    const { card, models, quota, windows } = view.entry;
    const key = JSON.stringify([quota, card.account, [...models], snapshot.quotaError, window.hudRedact.enabled]);
    if (key === quotaTooltipKey) return;
    quotaTooltipKey = key;
    const node = (tag, className, text) => {
      const element = document.createElement(tag);
      element.className = className;
      if (text) element.textContent = text;
      return element;
    };
    const header = node('div', 'quota-tooltip-heading');
    const identity = node('div', 'quota-tooltip-identity');
    const icon = view.icon.cloneNode(true);
    icon.className = 'quota-tooltip-icon';
    icon.setAttribute('aria-hidden', 'true');
    const titleText = window.hudRedact.scrub(quota.name || quota.provider);
    const accountText = isChatGPTQuota(quota) ? '本机 Codex 额度'
      : isLocalQuota(quota) && !quota.user ? 'Antigravity 当前账号' : maskAccount(card.account);
    identity.append(icon, node('strong', '', titleText));
    if (accountText && accountText !== titleText) {
      identity.append(node('span', 'quota-tooltip-account', accountText));
    }
    const readableWindows = windows.filter(Boolean);
    const count = readableWindows.length;
    header.append(identity, node('span', 'quota-tooltip-count', `${count} 个窗口`));
    const content = [header];
    const context = [quota.plan, [...models].join(' · ')].filter(Boolean).join(' · ');
    if (context) content.push(node('p', 'quota-tooltip-context', context));
    const list = node('div', 'quota-tooltip-windows');
    for (const span of readableWindows) {
      const details = quotaWindowDetails(span);
      const row = node('div', 'quota-tooltip-window');
      row.dataset.severity = details.severity;
      const heading = node('div', 'quota-tooltip-window-heading');
      heading.append(node('strong', '', details.name), node('span', 'quota-tooltip-value', details.status));
      const track = node('div', 'quota-tooltip-track');
      track.dataset.unknown = String(details.percent === null);
      if (details.percent !== null) {
        track.setAttribute('role', 'progressbar');
        track.setAttribute('aria-label', details.name);
        track.setAttribute('aria-valuemin', '0');
        track.setAttribute('aria-valuemax', '100');
        track.setAttribute('aria-valuenow', String(details.percent));
        track.setAttribute('aria-valuetext', [details.status, details.quantity, details.remaining].filter(Boolean).join('，'));
        const fill = node('span', 'quota-tooltip-fill');
        fill.style.width = `${details.percent}%`;
        track.append(fill);
      }
      const period = quotaPeriod(span);
      if (details.percent !== null && Number.isFinite(period.periodMs) && period.periodMs > 0 && period.resetTime) {
        const marker = node('span', 'quota-time-marker');
        marker.setAttribute('aria-hidden', 'true');
        marker.dataset.periodMs = String(period.periodMs);
        marker.dataset.resetAt = String(period.resetTime.getTime());
        marker.dataset.used = String(details.used);
        marker.dataset.monthEstimated = String(period.calendarMonth);
        track.append(marker);
      }
      row.append(heading, track);
      if (details.quantity) row.append(node('div', 'quota-tooltip-quantity', details.quantity));
      const meta = node('div', 'quota-tooltip-meta');
      if (details.remaining) meta.append(node('span', '', details.remaining));
      meta.append(node('time', '', details.reset));
      row.append(meta);
      list.append(row);
    }
    if (count) content.push(list);
    else if (!quota.balance) content.push(node('p', 'quota-tooltip-context', '未提供额度窗口'));
    if (quota.balance) content.push(node('p', 'quota-tooltip-balance', `余额 ${quota.balance}`));
    const error = isLocalQuota(quota) ? quota.error : (snapshot.quotaError || quota.error);
    if (error) content.push(node('p', 'quota-tooltip-error', `旧读数 · ${error}`));
    const read = quota.readAt || quota.asOf;
    if (read) {
      const time = !Number.isNaN(Date.parse(read)) ? new Date(read).toLocaleString('zh-CN', { hour12: false }) : read;
      content.push(node('div', 'quota-tooltip-footer', `最近读数 ${time}`));
    }
    const scroll = quotaTooltip.scrollTop;
    quotaTooltip.replaceChildren(...content);
    updateQuotaClocks();
    quotaTooltip.scrollTop = scroll;
  }

  function positionQuotaTooltip() {
    if (!quotaTooltipView || quotaTooltip.hidden) return;
    const anchor = quotaTooltipView.item.getBoundingClientRect();
    const width = quotaTooltip.offsetWidth;
    const height = quotaTooltip.offsetHeight;
    let left = anchor.right + 12;
    if (left + width > innerWidth - 8) left = anchor.left - width - 12;
    if (left < 8) {
      left = Math.min(anchor.left, innerWidth - width - 8);
      const top = anchor.bottom + 8;
      quotaTooltip.style.top = `${Math.max(8, Math.min(top + height <= innerHeight - 8 ? top : anchor.top - height - 8, innerHeight - height - 8))}px`;
    } else quotaTooltip.style.top = `${Math.max(8, Math.min(anchor.top - 8, innerHeight - height - 8))}px`;
    quotaTooltip.style.left = `${Math.max(8, left)}px`;
  }

  function hideQuotaTooltip() {
    clearTimeout(quotaTooltipShowTimer);
    clearTimeout(quotaTooltipHideTimer);
    quotaTooltipView?.item.removeAttribute('aria-describedby');
    quotaTooltipView = null;
    quotaTooltip.hidden = true;
  }

  function showQuotaTooltip(view, immediate = false) {
    clearTimeout(quotaTooltipShowTimer);
    clearTimeout(quotaTooltipHideTimer);
    const show = () => {
      if (!view.item.isConnected) return;
      if (quotaTooltipView !== view) {
        quotaTooltipView?.item.removeAttribute('aria-describedby');
        quotaTooltip.scrollTop = 0;
      }
      quotaTooltipView = view;
      window.hudMetricTooltip?.hide();
      renderQuotaTooltip(view);
      quotaTooltip.hidden = false;
      view.item.setAttribute('aria-describedby', 'quota-tooltip');
      positionQuotaTooltip();
    };
    if (immediate || !quotaTooltip.hidden) show();
    else quotaTooltipShowTimer = setTimeout(show, 180);
  }

  function scheduleQuotaTooltipHide() {
    clearTimeout(quotaTooltipShowTimer);
    clearTimeout(quotaTooltipHideTimer);
    quotaTooltipHideTimer = setTimeout(() => {
      if (!quotaTooltip.matches(':hover') && !quotaTooltipView?.item.matches(':hover, :focus')) hideQuotaTooltip();
    }, 160);
  }

  function createQuotaItem() {
    const item = document.createElement('div');
    item.className = 'quota-item';
    item.tabIndex = 0;
    const icon = document.createElement('span');
    icon.className = 'quota-icon';
    const image = document.createElement('img');
    image.alt = '';
    image.hidden = true;
    const fallback = document.createElement('span');
    fallback.textContent = '◇';
    fallback.setAttribute('aria-hidden', 'true');
    icon.append(image, fallback);
    const header = document.createElement('div');
    header.className = 'quota-meta';
    const account = document.createElement('span');
    account.className = 'quota-account';
    const reset = document.createElement('time');
    reset.className = 'quota-reset';
    header.append(account, reset);
    const row = document.createElement('div');
    row.className = 'quota-window';
    const label = document.createElement('span');
    label.className = 'quota-period';
    const track = document.createElement('div');
    track.className = 'quota-track';
    track.setAttribute('role', 'progressbar');
    const fill = document.createElement('span');
    fill.className = 'quota-fill';
    const marker = document.createElement('span');
    marker.className = 'quota-time-marker';
    marker.hidden = true;
    marker.setAttribute('aria-hidden', 'true');
    track.append(fill, marker);
    const value = document.createElement('strong');
    row.append(label, track, value);
    item.append(icon, header, row);
    const view = { item, icon, image, fallback, account, reset, label, track, fill, marker, value };
    item.addEventListener('pointerenter', () => showQuotaTooltip(view));
    item.addEventListener('pointerleave', scheduleQuotaTooltipHide);
    item.addEventListener('focus', () => showQuotaTooltip(view, true));
    item.addEventListener('blur', scheduleQuotaTooltipHide);
    return view;
  }

  function resetRemaining(resetTime, now = window.HudData.now()) {
    if (!resetTime) return '—';
    const remaining = resetTime.getTime() - now;
    if (remaining <= 0) return '已到期';
    const minutes = Math.floor(remaining / 60_000);
    if (minutes >= 1440) return `${Math.floor(minutes / 1440)}d${Math.floor(minutes % 1440 / 60)}h`;
    if (minutes >= 60) return `${Math.floor(minutes / 60)}h${minutes % 60}m`;
    return minutes ? `${minutes}m` : '<1m';
  }

  function slideQuota(node, property, percent) {
    const shown = property === 'width' ? percent.toFixed(1) : percent.toFixed(2);
    const target = property === 'width' ? `${shown}%` : `clamp(0px, ${shown}%, calc(100% - 1px))`;
    if (node.dataset.shown === shown) return;
    const first = node.dataset.shown === undefined;
    node.dataset.shown = shown;
    if (!window.hudMotion.enabled() || first) { node.style[property] = target; return; }
    const previous = getComputedStyle(node)[property];
    node.getAnimations().forEach(animation => animation.cancel());
    node.style[property] = target;
    window.hudMotion.animate(node, [{ [property]: previous }, { [property]: target }], 480);
  }

  function updateQuotaItem(view, { card, models, quota, span, windowName }) {
    view.item.dataset.stale = String(Boolean(quota.error));
    let stale = view.item.querySelector('.quota-stale');
    if (quota.error && !stale) {
      stale = document.createElement('span');
      stale.className = 'quota-stale';
      stale.textContent = '旧读数';
      view.account.after(stale);
    } else if (!quota.error && stale) stale.remove();
    if (stale) stale.removeAttribute('title');
    const family = quotaIcon(quota.provider);
    view.item.dataset.namedWindow = String(/(?:^|\/)zcode$/i.test(quota.provider));
    const iconPath = family ? `icons/${family}.${family === 'zcode' ? 'png' : 'svg'}` : '';
    if (family && view.image.getAttribute('src') !== iconPath) view.image.src = iconPath;
    view.image.hidden = !family;
    view.fallback.hidden = Boolean(family);
    view.image.alt = window.hudRedact.scrub(quota.name || quota.provider);
    const localPool = isLocalQuota(quota) && span && (span.family || span.pool) ? `${span.family || span.pool}` : '';
    const displayAccount = localPool
      ? `${window.hudRedact.scrub(quota.name) || 'Antigravity'} · ${localPool}`
      : !quota.user && quota.kind === 'plan'
        ? window.hudRedact.scrub(quota.name) || maskAccount(card.account)
        : shortAccount(maskAccount(card.account));
    view.account.textContent = localPool || displayAccount;
    view.account.title = displayAccount;
    const { resetTime, credits, periodMs, calendarMonth } = quotaPeriod(span);
    view.monthEstimated = calendarMonth;
    view.periodMs = periodMs;
    view.resetAt = resetTime ? resetTime.getTime() : NaN;
    if (!Number.isFinite(view.periodMs) || !Number.isFinite(view.resetAt)) view.track.removeAttribute('aria-description');
    let remainingCredits = null;
    if (credits && Number.isFinite(span.limit)) {
      if (Number.isFinite(span.amount)) remainingCredits = Math.max(0, span.limit - span.amount);
      else if (Number.isFinite(span.remaining)) remainingCredits = Math.max(0, span.limit * span.remaining / 100);
      else if (Number.isFinite(span.used)) remainingCredits = Math.max(0, span.limit * (1 - span.used / 100));
    }
    view.reset.textContent = credits ? remainingCredits === null ? '余量未知' : `余 ${Number(remainingCredits.toFixed(2)).toLocaleString('zh-CN')}` : resetRemaining(resetTime);
    view.reset.dateTime = !credits && resetTime ? span.resetsAt : '';
    view.reset.title = resetTime ? `${resetTime.toLocaleString('zh-CN', { hour12: false })} 重置` : '重置时间未提供';
    const balanceOnly = !span && typeof quota.balance === 'string' && Boolean(quota.balance.trim());
    view.item.dataset.balanceOnly = String(balanceOnly);
    view.track.hidden = balanceOnly;
    view.reset.hidden = balanceOnly;
    view.label.textContent = balanceOnly ? '余额' : credits ? '积分' : windowName;
    const used = span && !span.unlimited ? (Number.isFinite(span.used) ? span.used : Number.isFinite(span.remaining) ? 100 - span.remaining : null) : null;
    const percent = used === null ? null : Math.min(100, Math.max(0, used));
    const summary = percent !== null ? `已用 ${Number.isInteger(percent) ? percent : percent.toFixed(1)}%` : span?.unlimited ? '不限量' : quota.balance || '未提供';
    view.value.textContent = balanceOnly ? window.hudRedact.scrub(quota.balance) : percent !== null ? `${Number.isInteger(percent) ? percent : percent.toFixed(1)}%` : span?.unlimited ? '∞' : '—';
    view.track.setAttribute('aria-label', `${maskAccount(card.account)} ${windowName} 已用额度`);
    view.track.setAttribute('aria-valuetext', summary);
    view.track.dataset.unknown = String(percent === null);
    if (percent !== null) {
      view.track.setAttribute('aria-valuemin', '0');
      view.track.setAttribute('aria-valuemax', '100');
      view.track.setAttribute('aria-valuenow', String(percent));
      view.fill.dataset.percent = String(percent);
      slideQuota(view.fill, 'width', percent);
    } else {
      slideQuota(view.fill, 'width', 0);
      view.fill.dataset.percent = '0';
      view.track.removeAttribute('aria-valuenow');
    }
    const severity = percent === null ? 'unknown' : used > 95 ? 'critical' : used > 80 ? 'warning' : 'normal';
    view.track.parentElement.dataset.severity = severity;
    view.track.parentElement.dataset.low = String(severity === 'warning');
    const read = quota.readAt || quota.asOf;
    const windows = (view.entry?.windows || quota.windows || []).filter(Boolean).map(span => {
      const details = quotaWindowDetails(span);
      return [details.name, details.status, details.quantity, details.remaining, details.reset].filter(Boolean).join('，');
    });
    const readTime = read && !Number.isNaN(Date.parse(read)) ? new Date(read).toLocaleString('zh-CN', { hour12: false }) : read;
    const quotaError = isLocalQuota(quota) ? quota.error : (snapshot.quotaError || quota.error);
    const description = [window.hudRedact.scrub(quota.name || quota.provider), maskAccount(card.account), [...models].join(' · '), ...windows,
      quota.balance ? `余额 ${quota.balance}` : '', readTime ? `读数 ${readTime}` : '', quotaError || ''].filter(Boolean).join('，');

    [view.item, view.icon, view.account, view.reset, view.track, view.marker, view.value, view.label].forEach(element => element.removeAttribute('title'));
    view.item.title = '';
    view.item.setAttribute('aria-label', description);
    if (quotaTooltipView === view) { renderQuotaTooltip(view); positionQuotaTooltip(); }
  }

  function cardStructSignature(card, session, isChild) {
    const groups = Array.isArray(card.routeGroups) ? card.routeGroups.filter(Boolean).join('\u001f') : '';
    return [
      card.id, confirmedState(card.state), Boolean(card.current) && !linkStale(),
      isChild ? (card.subagentId || card.id) : session.label,
      isChild ? (card.subagentLabel || '') : '',
      isChild ? Boolean(card.grace) : '',
      card.account, card.model, card.provider || '', card.effort, groups,
      selectedCard === card.id,
    ].join('\u001e');
  }

  function updateCardInPlace(button, card, session) {
    button._card = card;
    button._session = session;
    const tooltip = `${maskAccount(card.account)}\n${session.label}: ${session.id || '日志未提供会话 ID'}\n${card.model} · ${card.effort}\n${card.time} · ${card.detail}${card.error ? `\n${card.error}` : ''}`;
    const groups = Array.isArray(card.routeGroups) ? card.routeGroups.filter(group => typeof group === 'string' && group) : [];
    const fullTooltip = groups.length ? `${tooltip}\n路由 ${[...groups, card.model].join(' → ')}` : tooltip;
    const ariaLabel = button.classList.contains('subagent-row')
      ? `${subagentName(card, session)}，子 Agent ID: ${card.subagentId || card.id}，${fullTooltip.replaceAll('\n', '，')}`
      : fullTooltip.replaceAll('\n', '，');
    if (button.getAttribute('aria-label') !== ariaLabel) button.setAttribute('aria-label', ariaLabel);
    if (button.hasAttribute('title')) button.removeAttribute('title');
    const metrics = button.querySelector('.card-metrics');
    if (metrics) {
      const { value, live, text: speedText } = window.hudLiveSpeed.cardSpeed(card, isLiveState(card.state));
      if (value !== null) metrics.dataset.speed = speedBucket(value);
      else delete metrics.dataset.speed;
      const tokensEl = metrics.querySelector('.card-tokens');
      const nextTokens = card.tokens == null ? '-- TOK' : `${compact(card.tokens)} TOK`;
      if (tokensEl && tokensEl.textContent !== nextTokens) tokensEl.textContent = nextTokens;
      const tpsEl = metrics.querySelector('.card-tps');
      if (tpsEl && tpsEl.textContent !== speedText) tpsEl.textContent = speedText;
      if (live) {
        const fallback = window.hudLiveSpeed.cardSpeed(card, false);
        metrics.dataset.live = 'true';
        metrics.dataset.fallbackSpeed = fallback.value === null ? '' : speedBucket(fallback.value);
        metrics.dataset.fallbackText = fallback.text;
      } else {
        delete metrics.dataset.live;
      }
      if (metrics.hasAttribute('title')) metrics.removeAttribute('title');
    }
    const clock = button.querySelector('.card-time');
    if (clock && clock.dataset.updatedAt !== (card.updatedAt || '')) {
      clock.dataset.updatedAt = card.updatedAt || '';
      const timeEl = clock.querySelector('time');
      if (timeEl) timeEl.dateTime = card.updatedAt || '';
      if (clock.hasAttribute('title')) clock.removeAttribute('title');
    }
  }

  function render(animate) {
    if (isSuspended()) {
      renderDirty = true;
      return;
    }
    renderDirty = false;
    window.hudHistory?.beforeRender();
    const forceQuotaOrder = !quotaOrderTimer;
    if (!quotaOrderTimer) quotaOrderTimer = setTimeout(() => { quotaOrderTimer = 0; render(false); }, 60_000);
    hud.dataset.layout = innerWidth < 520 ? 'tall' : 'wide';
    if (!snapshot) return;
    const allSessions = filterAgent(sessionsForView().filter(hasSessionContent));
    const visibleSessions = allSessions.filter(item => item.routes.length || subagentsForView(item).length);
    const session = allSessions.find(item => item.id === selector.value);
    const activeCount = (session ? [session] : allSessions).filter(sessionIsActive).length;
    const activeScope = session ? session.label : statsScope();
    const activeHint = `${activeScope}：${activeCount} 个会话正在同时请求（含正在请求的子 Agent，同一会话只计一次）`;
    window.hudMotion.roll(byId('active-session-count'), String(activeCount));
    renderActiveSpeed(session ? [session] : allSessions, session?.id, activeCount);
    byId('active-sessions').title = activeHint;
    byId('active-sessions').setAttribute('aria-label', activeHint);
    hud.dataset.scope = session ? 'session' : 'all';
    window.hudDecision?.update(snapshot.decisions || [], session ? [session] : allSessions, !session && selectedAgent === '*');
    const { activeSessions, protectedSessions, recent } = orderedSessions(visibleSessions);
    let available;
    let effectiveProtected = protectedSessions;
    const chooseSessions = () => {
      available = routeHeight();
      const capacity = Math.max(3, Math.floor((available + 9) / (hud.dataset.layout === 'tall' ? 105 : 77)));
      if (session) {
        effectiveProtected = [session];
        return [session];
      }
      // 展示得开时保留 10 分钟稳定留存；展示不开时取消 10 分钟强制留存，仅强制置顶当前运行中会话，其余按最新时间补齐正常容量。
      const overflowed = protectedSessions.length > capacity || Boolean(compactLayout(protectedSessions, available));
      if (!overflowed) {
        effectiveProtected = protectedSessions;
        return [...protectedSessions, ...recent.slice(0, Math.max(0, capacity - protectedSessions.length))];
      }
      effectiveProtected = activeSessions;
      const activeIds = new Set(activeSessions.map(item => item.id));
      const latestCompleted = visibleSessions.filter(item => !activeIds.has(item.id));
      return [...activeSessions, ...latestCompleted.slice(0, Math.max(0, capacity - activeSessions.length))];
    };
    let sessions = chooseSessions();
    const watchState = linkStale() ? 'disconnected' : snapshot.state;
    const watchLabel = watchText(snapshot);
    const watchDetail = snapshot.error || window.HudData.connectionError() || watchLabel;
    hud.dataset.state = watchState;
    text('watch-label', watchLabel);
    byId('watch-label').title = watchDetail;
    syncStatusNotice(watchState, watchLabel, watchDetail);
    text('router-host', snapshot.magpieHost);
    renderSources(sessions);
    renderQuotas(session ? [session] : filterAgent(snapshot.sessions), forceQuotaOrder);
    // 模型统计来自完整当日账本（切历史日期时由 hud-stats-view 替换为所选日明细），不取截断后的会话卡片。
    const rawModelUsage = Array.isArray(snapshot.modelUsage) ? snapshot.modelUsage : [];
    const ledgerRev = Number(snapshot.ledgerRevision) || 0;
    const baseSeq = snapshot.ledgerBaseSeq ?? '';
    const nextModelRowsKey = `${ledgerRev}|${baseSeq}|${snapshot.date || ''}|${selectedAgent}|${session ? session.id : ''}|${rawModelUsage.length}`;
    let modelRows;
    if (nextModelRowsKey === cachedModelRowsKey && (ledgerRev > 0 || rawModelUsage === cachedModelRowsSource)) {
      modelRows = cachedModelRows;
    } else {
      modelRows = rawModelUsage.filter(row =>
        (!session || row.session === session.id) && matchesSource(row));
      cachedModelRowsKey = nextModelRowsKey;
      cachedModelRowsSource = rawModelUsage;
      cachedModelRows = modelRows;
    }
    window.dispatchEvent(new CustomEvent('hud-live-stats', { detail: {
      daily: session ? session.daily : statsForSource(snapshot),
      date: snapshot.date, latestDate: snapshot.latestDate || snapshot.date, earliestDate: snapshot.earliestDate, host: snapshot.magpieHost,
      scope: session ? session.label : statsScope(), costError: snapshot.costError,
      agentScope: selectedAgent, agentScopeLabel: statsScope(),
      modelUsage: modelRows,
      modelPrices: snapshot.modelPrices || EMPTY_MODEL_PRICES,
      session: session ? session.id : null,
      sourceKey: selectedAgent === '*' ? null : selectedAgent,
      revision: snapshot.ledgerRevision || 0,
      ledgerBaseSeq: snapshot.ledgerBaseSeq ?? 0,
      projectMonth: view => {
        if (selectedAgent === '*') return view;
        const values = new Map();
        filterAgent(view.agentDays || []).forEach(group => group.days.forEach(day => {
          const sum = values.get(day.date) || { tokens: 0, requests: 0 };
          sum.tokens += day.tokens;
          sum.requests += day.requests;
          values.set(day.date, sum);
        }));
        return { ...view, days: view.days.map(day => ({ date: day.date, tokens: 0, requests: 0, ...values.get(day.date) })) };
      },
      projectHistory: view => ({
        ...view,
        daily: statsForSource(view),
        modelUsage: filterAgent(view.modelUsage || []),
        scope: statsScope(),
        session: null,
        sourceKey: selectedAgent === '*' ? null : selectedAgent,
        revision: 0,
      }),
    } }));
    byId('empty-route').querySelector('strong').textContent = selectedAgent === '*' ? '尚无今日会话' : `${statsScope()} 暂无会话`;
    if (!agentOptions.hidden) positionAgentOptions();
    if (hud.dataset.layout === 'tall') {
      sessions = chooseSessions();
      renderSources(sessions);
    }

    const density = session ? null : compactLayout(effectiveProtected, available);
    const single = density?.single === true;
    if (!single || !sessions.some(item => item.id === expandedSession)) expandedSession = null;
    // 预检可见卡片结构是否与当前 DOM 完全一致：一致则原地更新读数，避免重建 DOM 导致线条卡顿和闪烁。
    const displayedGroups = [...routeList.children];
    const displayedIds = displayedGroups.map(el => el.dataset.sessionId);
    const displayedSessionList = displayedIds.length
      ? displayedIds.map(id => sessions.find(item => item.id === id)).filter(Boolean)
      : [];
    const buildStructKey = list => [
      hud.dataset.layout, hud.dataset.sources, Boolean(session), density?.height, density?.gap,
      ...list.map(item => {
        const card = primaryCard(item);
        const children = subagentsForView(item, Boolean(session));
        return `${item.id}|${sourceKey(item)}|${isDirectSession(item)}|${cardStructSignature(card, item, false)}|${children.map(c => cardStructSignature(c, item, true)).join(',')}`;
      }),
    ].join('\n');

    // 当候选会话数等于已显示数（或只多出在宽窗会被裁掉的尾部非活跃项）且前部结构一致时，走原地快路径。
    let canPatchInPlace = false;
    if (lastRouteStructKey && displayedSessionList.length === displayedGroups.length && displayedSessionList.length > 0) {
      let candidateVisible = sessions;
      if (!session && hud.dataset.layout === 'wide' && sessions.length > displayedSessionList.length) {
        const trimmed = [...sessions];
        while (trimmed.length > displayedSessionList.length) {
          let idx = -1;
          for (let i = trimmed.length - 1; i >= 0; i--) {
            if (!sessionIsActive(trimmed[i])) {
              idx = i;
              break;
            }
          }
          if (idx < 0) break;
          trimmed.splice(idx, 1);
        }
        candidateVisible = trimmed;
      }
      if (candidateVisible.length === displayedSessionList.length && buildStructKey(candidateVisible) === lastRouteStructKey) {
        sessions = candidateVisible;
        canPatchInPlace = true;
      }
    }

    if (canPatchInPlace) {
      sessions.forEach((item, idx) => {
        const group = displayedGroups[idx];
        group.dataset.sourceKey = sourceKey(item);
        group.dataset.direct = String(isDirectSession(item));
        const card = primaryCard(item);
        const primaryEl = group.querySelector(':scope > .route-card');
        if (primaryEl) updateCardInPlace(primaryEl, card, item);
        const children = subagentsForView(item, Boolean(session));
        const subEls = group.querySelectorAll('.subagent-row');
        children.forEach((childCard, cIdx) => {
          if (subEls[cIdx]) updateCardInPlace(subEls[cIdx], childCard, item);
        });
      });
      renderSources(sessions);
      const totalCount = selectedAgent === '*' && Number.isInteger(snapshot.totalSessions) && snapshot.totalSessions > visibleSessions.length
        ? snapshot.totalSessions : visibleSessions.length;
      text('session-count', session ? session.label : `${totalCount}会话, 显示${sessions.length}个`);
      byId('source-node').title = [...new Set(sessions.map(sourceLabel))].join('\n');
      const inbound = byId('inbound-active');
      const hasRequests = sessions.some(item => item.routes.some(card => isLiveState(card.state)) || activeSubagents(item).length);
      inbound.classList.toggle('flowing', hasRequests);
      inbound.style.opacity = sessions.length ? '1' : '0';
      const picked = sessions.flatMap(item => [primaryCard(item), ...subagentsForView(item, Boolean(session))]).find(card => card.id === selectedCard);
      if (picked) renderNotes([picked.note], sessions.filter(item => item.id === picked.sessionId));
      else { selectedCard = null; renderNotes(session ? session.notes : selectedAgent !== '*' && sessions.length ? sessions[0].notes : snapshot.notes, sessions); }
      updateCardTimes();
      window.hudHistory?.reconcile();
      return;
    }

    const before = window.hudMotion.capture(routeList.querySelectorAll('.route-card'), node => node.dataset.motionKey);
    const oldScroll = routeList.scrollTop;
    routeList.classList.toggle('compact', single);
    routeList.classList.toggle('snug', Boolean(density) && !single);
    if (density) {
      routeList.style.setProperty('--compact-height', density.height + 'px');
      routeList.style.setProperty('--compact-gap', density.gap + 'px');
    }
    const fragment = document.createDocumentFragment();
    const newIds = [];
    const currentIds = new Set();
    const rememberCard = card => {
      currentIds.add(card.id);
      if (!renderedIds.has(card.id)) newIds.push(card.id);
    };
    const labelCounts = new Map();
    if (density) {
      for (const item of sessions) labelCounts.set(item.label, (labelCounts.get(item.label) || 0) + 1);
    }
    const ordinals = new Map();
    sessions.forEach(item => {
      const group = document.createElement('div');
      group.className = 'session-group';
      group.setAttribute('role', 'listitem');
      group.dataset.sessionId = item.id;
      group.dataset.sourceKey = sourceKey(item);
      group.dataset.direct = String(isDirectSession(item));
      const children = subagentsForView(item, Boolean(session));
      const card = primaryCard(item);
      const node = createCard(card, item);
      if (single && item.id !== expandedSession) node.classList.add('compact-row');
      if (labelCounts.get(item.label) > 1) {
        const ordinal = (ordinals.get(item.label) || 0) + 1;
        ordinals.set(item.label, ordinal);
        node.querySelector('.session-title').dataset.ordinal = '#' + String(ordinal).padStart(2, '0');
      }
      node.dataset.motionKey = JSON.stringify([item.id, 'parent', 'current']);
      group.append(node);
      rememberCard(card);
      if (children.length) {
        group.classList.add('has-subagents');
        const list = document.createElement('div');
        list.className = 'subagent-list';
        list.setAttribute('role', 'group');
        list.setAttribute('aria-label', `${item.label}的${session ? '子 Agent 请求' : '活跃子 Agent'}`);
        children.forEach(card => {
          const node = createSubagent(card, item);
          node.dataset.motionKey = JSON.stringify([item.id, 'child', card.subagentId || card.id]);
          list.append(node);
          rememberCard(card);
        });
        group.append(list);
      }
      fragment.append(group);
    });
    routeList.replaceChildren(fragment);
    routeList.hidden = sessions.length === 0;
    if (!session && hud.dataset.layout === 'wide') {
      const available = byId('route-area').clientHeight;
      while (sessions.length > 1 && routeList.scrollHeight > available) {
        let index = -1;
        for (let i = sessions.length - 1; i >= 0; i -= 1) {
          if (!sessionIsActive(sessions[i])) { index = i; break; }
        }
        if (index < 0) break;
        const [removed] = sessions.splice(index, 1);
        const group = [...routeList.children].find(element => element.dataset.sessionId === removed.id);
        group.querySelectorAll('.route-card').forEach(element => currentIds.delete(element.dataset.cardId));
        group.remove();
      }
    }
    renderSources(sessions);
    lastRouteStructKey = sessions.length ? buildStructKey(sessions) : '';
    const totalCount = selectedAgent === '*' && Number.isInteger(snapshot.totalSessions) && snapshot.totalSessions > visibleSessions.length
      ? snapshot.totalSessions : visibleSessions.length;
    text('session-count', session ? session.label : `${totalCount}会话, 显示${sessions.length}个`);
    byId('source-node').title = [...new Set(sessions.map(sourceLabel))].join('\n');
    routeList.scrollTop = oldScroll;
    byId('empty-route').hidden = sessions.length > 0;
    const inbound = byId('inbound-active');
    const hasRequests = sessions.some(item => item.routes.some(card => isLiveState(card.state)) || activeSubagents(item).length);
    inbound.classList.toggle('flowing', hasRequests);
    inbound.style.opacity = sessions.length ? '1' : '0';
    const picked = sessions.flatMap(item => [primaryCard(item), ...subagentsForView(item, Boolean(session))]).find(card => card.id === selectedCard);
    if (picked) renderNotes([picked.note], sessions.filter(item => item.id === picked.sessionId));
    else { selectedCard = null; renderNotes(session ? session.notes : selectedAgent !== '*' && sessions.length ? sessions[0].notes : snapshot.notes, sessions); }
    renderedIds = currentIds;
    updateCardTimes();
    fitRouteGroups();
    const moving = window.hudMotion.layout(before, routeList.querySelectorAll('.route-card'), node => node.dataset.motionKey);
    drawLines(animate ? newIds : []);
    if (moving) followCardMotion();
    window.hudHistory?.reconcile();
  }

  function routeHeight() {
    if (hud.dataset.layout === 'wide') return byId('route-area').clientHeight - 2;
    const content = document.querySelector('.content');
    const style = getComputedStyle(content);
    return content.clientHeight - parseFloat(style.paddingTop) - parseFloat(style.paddingBottom)
      - document.querySelector('.sidebar').offsetHeight - parseFloat(style.rowGap)
      - document.querySelector('.transit').offsetHeight - parseFloat(getComputedStyle(document.querySelector('.routing')).rowGap) - 2;
  }

  // 只根据需要保留的会话判断密度，补位的历史卡片不会触发压缩。
  function compactLayout(sessions, available) {
    const count = sessions.length;
    if (count < 2) return null;
    const normal = hud.dataset.layout === 'tall' ? 96 : 68;
    let children = 0, groups = 0;
    for (const session of sessions) {
      const n = subagentsForView(session).length;
      children += n;
      if (n) groups++;
    }
    // 子任务行高 30px，间隔 4px。父卡与子列表之间使用会话间隔。
    const space = available - children * 30 - (children - groups) * 4;
    const gaps = count - 1 + groups;
    if (space >= count * normal + gaps * 9) return null;
    // 先逐步减小间距和卡片留白，至少留出两行文字和边框，最后才收成小条。
    const gap = Math.max(2, Math.min(9, Math.floor(space / (count * 9)), Math.floor((space - count * 26) / gaps)));
    const height = Math.max(26, Math.min(normal, Math.floor((space - gaps * gap) / count)));
    return { height, gap, single: height < 46 };
  }

  function drawSourceLines() {
    const layer = byId('source-lines');
    const bounds = document.querySelector('.transit').getBoundingClientRect();
    const router = document.querySelector('.router-emblem').getBoundingClientRect();
    const measured = [];
    for (const [agent, entry] of sourceViews) {
      // 本机直连来源（如 Antigravity / 直连 Codex）不经过 Magpie 网关，直接连向右侧会话卡片。
      if (entry.dataset.direct === 'true') continue;
      measured.push({
        agent,
        entry,
        entryTop: entry.getBoundingClientRect().top,
        icon: entry.querySelector('.source-icon').getBoundingClientRect(),
      });
    }
    measured.sort((a, b) => a.entryTop - b.entryTop);
    const viewBox = `0 0 ${bounds.width} ${bounds.height}`;
    if (layer.dataset.viewBox !== viewBox) {
      layer.setAttribute('viewBox', viewBox);
      layer.dataset.viewBox = viewBox;
    }
    const useCanvas = sourceFlowCanvas.supported;
    if (useCanvas) sourceFlowCanvas.syncSize(bounds.width, bounds.height);
    const presentSvg = new Set();
    const activeCanvasKeys = new Set();
    let index = 0;
    for (const { agent, entry, icon } of measured) {
      if (!icon.width || icon.bottom <= bounds.top || icon.top >= bounds.bottom) continue;
      const stacked = router.top >= icon.bottom;
      index += 1;
      const port = index / (measured.length + 1);
      const x = (stacked ? icon.left : icon.right) - bounds.left;
      const y = icon.top + icon.height / 2 - bounds.top;
      const endX = router.left - bounds.left;
      const endY = router.top + router.height * port - bounds.top;
      const lane = Math.max(1, Math.min(x, endX) - 14) + (index - 1) * Math.min(6, 14 / Math.max(1, measured.length - 1));
      const d = stacked
        ? `M${x} ${y}C${lane} ${y} ${lane} ${endY} ${endX} ${endY}`
        : `M${x} ${y}C${x + (endX - x) * .5} ${y} ${endX - 12} ${endY} ${endX} ${endY}`;
      const flowing = entry.dataset.active === 'true';
      if (useCanvas && flowing) {
        activeCanvasKeys.add(agent);
        sourceFlowCanvas.upsert(agent, {
          d,
          baseColor: null,
          strokeColor: flowPalette.route,
          baseOpacity: 0,
          dash: FLOW_DASH_ACTIVE,
          speedPxPerSec: 28,
          isEntrance: false,
        });
        const existingSvg = sourceBranches.get(agent);
        if (existingSvg) {
          existingSvg.remove();
          sourceBranches.delete(agent);
        }
        continue;
      }
      presentSvg.add(agent);
      let path = sourceBranches.get(agent);
      if (!path) {
        path = document.createElementNS(namespace, 'path');
        path.dataset.source = agent;
        sourceBranches.set(agent, path);
        layer.append(path);
      }
      if (path.dataset.d !== d) {
        path.setAttribute('d', d);
        path.dataset.d = d;
      }
      if (path.dataset.active !== String(flowing)) {
        path.setAttribute('class', `route-active${flowing ? ' flowing' : ''}`);
        path.dataset.active = String(flowing);
      }
    }
    for (const [agent, path] of sourceBranches) {
      if (!presentSvg.has(agent)) { path.remove(); sourceBranches.delete(agent); }
    }
    if (useCanvas) sourceFlowCanvas.prune(activeCanvasKeys);
  }

  function drawLines(newIds = []) {
    if (isSuspended()) return;
    drawSourceLines();
    const layer = lineLayer.getBoundingClientRect();
    const sourceNodeRect = byId('source-node').getBoundingClientRect();
    const router = document.querySelector('.router-emblem').getBoundingClientRect();
    const node = document.querySelector('.router-node').getBoundingClientRect();
    const area = byId('route-area').getBoundingClientRect();
    const tall = hud.dataset.layout === 'tall';
    const startX = (tall ? node.left + node.width / 2 : router.right) - layer.left;
    const origin = (tall ? node.bottom : router.top + router.height / 2) - layer.top;
    const sourceIconRects = new Map();
    for (const [key, entry] of sourceViews) {
      const iconEl = entry.querySelector('.source-icon') || entry;
      sourceIconRects.set(key, iconEl.getBoundingClientRect());
    }
    const cards = [...routeList.querySelectorAll('.route-card')];
    const groupParentRect = new Map();
    const cardMeasures = [];
    const parentRects = [];
    let hasGatewayCard = false;
    let hasDirectCard = false;
    for (const card of cards) {
      const rectangle = card.getBoundingClientRect();
      const isChild = card.classList.contains('subagent-row');
      const group = card.closest('.session-group');
      const isDirect = group?.dataset.direct === 'true';
      if (!isChild) {
        parentRects.push({ rectangle, isDirect, sourceKey: group?.dataset.sourceKey || '' });
        if (group) groupParentRect.set(group, rectangle);
        if (isDirect) hasDirectCard = true;
        else hasGatewayCard = true;
      }
      cardMeasures.push({ card, rectangle, isChild, group, isDirect });
    }
    const columns = new Map();
    if (tall) parentRects.forEach(({ rectangle }) => {
      const x = Math.round(rectangle.left - layer.left) - 14;
      columns.set(x, Math.max(columns.get(x) ?? 0, rectangle.top + rectangle.height / 2 - layer.top));
    });
    const trunkStartX = hasGatewayCard
      ? startX
      : (sourceNodeRect.left + sourceNodeRect.width / 2) - layer.left;
    const trunkOrigin = hasGatewayCard
      ? origin
      : sourceNodeRect.bottom - layer.top;
    const busY = Math.max(trunkOrigin + 12, area.top - layer.top + 12);
    const viewBox = `0 0 ${layer.width} ${layer.height}`;
    if (lineLayer.dataset.viewBox !== viewBox) {
      lineLayer.setAttribute('viewBox', viewBox);
      lineLayer.dataset.viewBox = viewBox;
    }
    const useCanvas = routeFlowCanvas.supported;
    if (useCanvas) routeFlowCanvas.syncSize(layer.width, layer.height);
    const visibleSvgIds = new Set();
    const activeCanvasKeys = new Set();
    let trunk = lineLayer.querySelector('.branch-trunk');
    if (tall && parentRects.length) {
      if (!trunk) {
        trunk = document.createElementNS(namespace, 'path');
        trunk.setAttribute('class', 'branch-trunk');
      }
      const trunkD = [...columns].map(([x, end]) =>
        `M${trunkStartX} ${trunkOrigin}C${trunkStartX} ${busY} ${x} ${trunkOrigin} ${x} ${busY + 12}L${x} ${Math.max(end, busY + 12)}`).join(' ');
      if (trunk.dataset.d !== trunkD) {
        trunk.setAttribute('d', trunkD);
        trunk.dataset.d = trunkD;
      }
      if (lineLayer.firstChild !== trunk) lineLayer.insertBefore(trunk, lineLayer.firstChild);
    } else { trunk?.remove(); trunk = null; }
    let previousNode = trunk;
    const place = node => {
      const next = previousNode ? previousNode.nextSibling : lineLayer.firstChild;
      if (next !== node) lineLayer.insertBefore(node, next);
      previousNode = node;
    };
    const states = ['running', 'waiting', 'success', 'recovered', 'failed', 'cancelled', 'unknown', 'delegating', 'intermission'];
    for (const { card, rectangle, isChild, group, isDirect } of cardMeasures) {
      const x = rectangle.left - layer.left;
      const y = rectangle.top + rectangle.height / 2 - layer.top;
      const id = isChild
        ? JSON.stringify([group.dataset.sessionId, card.dataset.subagentId]) : card.dataset.cardId;
      const state = states.find(name => card.classList.contains(name)) || 'unknown';
      const isThin = card.classList.contains('compact-row');
      const isFlowing = state === 'running' || state === 'waiting';
      const isNew = !branchViews.has(id) && !routeFlowCanvas.has(id);
      let d;
      if (isChild) {
        const parent = groupParentRect.get(group) || group.querySelector(':scope > .route-card').getBoundingClientRect();
        const stemX = x - 10;
        d = `M${stemX} ${parent.bottom - layer.top}L${stemX} ${y - 7}C${stemX} ${y - 2} ${x - 5} ${y} ${x} ${y}`;
      } else if (tall) {
        const spine = Math.round(x) - 14;
        d = `M${spine} ${y - 12}C${spine} ${y - 4} ${x - 8} ${y} ${x} ${y}`;
      } else if (isDirect) {
        const iconRect = sourceIconRects.get(group?.dataset.sourceKey || '');
        let sx = startX;
        let sy = sourceNodeRect.top + sourceNodeRect.height / 2 - layer.top;
        if (iconRect && iconRect.width > 0 && iconRect.height > 0) {
          sx = iconRect.right - layer.left + 4;
          const clampedCenterY = Math.max(sourceNodeRect.top + 8, Math.min(sourceNodeRect.bottom - 8, iconRect.top + iconRect.height / 2));
          sy = clampedCenterY - layer.top;
        }
        const dx = Math.max(18, x - sx);
        d = `M${sx} ${sy}C${sx + Math.max(24, dx * .5)} ${sy} ${sx + Math.max(18, dx * .3)} ${y} ${x} ${y}`;
      } else {
        d = `M${startX} ${origin}C${startX + Math.max(18, (x - startX) * .45)} ${origin} ${startX + Math.max(18, (x - startX) * .25)} ${y} ${x} ${y}`;
      }
      if (useCanvas && isFlowing) {
        activeCanvasKeys.add(id);
        const color = state === 'waiting' ? flowPalette.waiting : flowPalette.running;
        routeFlowCanvas.upsert(id, {
          d,
          baseColor: color,
          strokeColor: color,
          baseOpacity: 0.35,
          dash: FLOW_DASH_ACTIVE,
          speedPxPerSec: 28,
          lineWidth: isThin ? 1.35 : 2,
          isEntrance: isNew && newIds.includes(id) && !reduced.matches && !isSuspended(),
        });
        const existingSvg = branchViews.get(id);
        if (existingSvg) {
          existingSvg.base?.remove();
          existingSvg.path.remove();
          branchViews.delete(id);
        }
        continue;
      }
      visibleSvgIds.add(id);
      let view = branchViews.get(id);
      if (!view) {
        const path = document.createElementNS(namespace, 'path');
        path.dataset.cardId = id;
        view = { path, base: null, state: null, d: '', baseClass: '' };
        branchViews.set(id, view);
      }
      const { path } = view;
      if (view.d !== d) {
        path.setAttribute('d', d);
        view.d = d;
      }
      if (isFlowing) {
        if (!view.base) {
          view.base = document.createElementNS(namespace, 'path');
          view.baseClass = '';
        }
        const nextBaseClass = `branch-base ${state}${isThin ? ' thin' : ''}`;
        if (view.baseClass !== nextBaseClass) {
          view.base.setAttribute('class', nextBaseClass);
          view.baseClass = nextBaseClass;
        }
        if (view.base.dataset.d !== d) {
          view.base.setAttribute('d', d);
          view.base.dataset.d = d;
        }
        place(view.base);
      } else if (view.base) {
        view.base.remove();
        view.base = null;
        view.baseClass = '';
      }
      const stateKey = `${state}${isThin ? '|thin' : ''}`;
      if (view.state !== stateKey) {
        path.setAttribute('class', `branch ${state}${isThin ? ' thin' : ''}`);
        view.state = stateKey;
      }
      place(path);
      if (isNew && newIds.includes(id) && !reduced.matches && !isSuspended()) {
        const baseW = isThin ? 1.25 : 2;
        const peakW = isThin ? 2 : 3;
        path.animate([{ opacity: .3, strokeWidth: baseW }, { opacity: 1, strokeWidth: peakW, offset: .4 }, { opacity: isThin ? .8 : .86, strokeWidth: baseW }], { duration: 320 });
      }
    }
    for (const [id, view] of branchViews) {
      if (visibleSvgIds.has(id)) continue;
      view.base?.remove();
      view.path.remove();
      branchViews.delete(id);
    }
    if (useCanvas) routeFlowCanvas.prune(activeCanvasKeys);
    syncFlowLoop(true);
  }

  let motionFrame = 0;
  function followCardMotion() {
    cancelAnimationFrame(motionFrame);
    const until = performance.now() + 340;
    const tick = now => {
      drawLines();
      if (now < until && window.hudMotion.enabled()) motionFrame = requestAnimationFrame(tick);
    };
    motionFrame = requestAnimationFrame(tick);
  }

  function requestDraw(ids = []) {
    if (isSuspended()) {
      renderDirty = true;
      return;
    }
    cancelAnimationFrame(frame);
    frame = requestAnimationFrame(() => { frame = 0; if (!isSuspended()) { fitRouteGroups(); drawLines(ids); } });
  }

  function updateSelector(sessions) {
    sessions = sessions.filter(hasSessionContent);
    updateAgentSelector(sessions);
    sessions = filterAgent(sessions);
    const previous = selector.value;
    const rows = sessions.map(session => [
      session.id,
      `${session.label} · ${shortAccount(maskAccount((session.routes.length ? primaryCard(session).account : '') || activeSubagents(session)[0]?.account || session.completedSubagents?.[0]?.account || '账号未提供'))}`,
    ]);
    const nextKey = rows.map(([id, text]) => `${id}\u001f${text}`).join('\n');
    if (nextKey !== selectorOptionsKey) {
      selectorOptionsKey = nextKey;
      const options = [new Option('最近会话', '*')];
      rows.forEach(([id, text]) => options.push(new Option(text, id)));
      selector.replaceChildren(...options);
    }
    selector.value = sessions.some(session => session.id === previous) ? previous : '*';
  }

  let pendingRenderRaf = 0;
  let pendingRenderAnimate = false;

  function scheduleAcceptRender(animate) {
    if (animate) pendingRenderAnimate = true;
    if (pendingRenderRaf) return;
    if (typeof requestAnimationFrame !== 'function') {
      const doAnim = pendingRenderAnimate;
      pendingRenderAnimate = false;
      render(doAnim);
      return;
    }
    pendingRenderRaf = requestAnimationFrame(() => {
      pendingRenderRaf = 0;
      const doAnim = pendingRenderAnimate;
      pendingRenderAnimate = false;
      if (!isSuspended()) render(doAnim);
      else renderDirty = true;
    });
  }

  function acceptSnapshot(next, animate) {
    if (snapshot && next.revision < snapshot.revision) return;
    if (snapshot && next.revision === snapshot.revision && snapshot.state === next.state) return;
    snapshot = next;
    window.HudData.noteToday(next.latestDate || next.date);
    const ledgerRev = `${next.ledgerRevision ?? -1}|${next.ledgerBaseSeq ?? ''}`;
    if (ledgerRev !== lastRedactLedgerRev) {
      lastRedactLedgerRev = ledgerRev;
      for (const session of next.sessions || []) {
        window.hudRedact.remember(session.callerKeyName);
        for (const card of [...(session.routes || []), ...(session.subagents || []), ...(session.completedSubagents || []), ...(session.quotaRoutes || [])]) window.hudRedact.remember(card.account);
      }
      for (const quota of next.quotas || []) window.hudRedact.remember(quota.user || quota.name);
      Object.values(next.callerKeyNames || {}).forEach(window.hudRedact.remember);
    } else {
      for (const session of next.sessions || []) {
        for (const card of session.routes || []) if (isLiveState(card.state)) window.hudRedact.remember(card.account);
        for (const card of session.subagents || []) window.hudRedact.remember(card.account);
      }
    }
    if (isSuspended()) {
      renderDirty = true;
      return;
    }
    updateChildPresence(next);
    updateSessionOrder(next);
    updateSelector(sessionsForView());
    scheduleAcceptRender(animate);
  }

  function startClockTimer() {
    if (clockTimer || isSuspended()) return;
    clockTimer = setInterval(() => {
      if (isSuspended()) { stopClockTimer(); return; }
      updateCardTimes();
      quotaCarousel();
      updateQuotaClocks();
    }, 1000);
  }

  function stopClockTimer() {
    if (!clockTimer) return;
    clearInterval(clockTimer);
    clockTimer = 0;
  }

  function pauseRenderWork() {
    stopClockTimer();
    stopFlowLoop();
    if (pendingRenderRaf) {
      cancelAnimationFrame(pendingRenderRaf);
      pendingRenderRaf = 0;
    }
    pendingRenderAnimate = false;
    cancelAnimationFrame(frame);
    frame = 0;
    cancelAnimationFrame(motionFrame);
    motionFrame = 0;
    clearTimeout(activeSpeedTimer);
    activeSpeedTimer = 0;
    clearTimeout(quotaOrderTimer);
    quotaOrderTimer = 0;
    clearTimeout(childGraceTimer);
    childGraceTimer = 0;
    clearTimeout(sessionOrderTimer);
    sessionOrderTimer = 0;
    hideQuotaTooltip();
  }

  function resumeRenderWork() {
    startClockTimer();
    if (!snapshot) return;
    updateChildPresence(snapshot);
    updateSessionOrder(snapshot);
    updateSelector(sessionsForView());
    render(false);
    syncFlowLoop(true);
    quotaCarousel();
    updateQuotaClocks();
  }
  function reportError(error) {
    const message = String(error?.message || error);
    hud.dataset.state = 'warning';
    text('watch-label', message);
    byId('watch-label').title = message;
    syncStatusNotice('warning', message, message);
    renderNotes(snapshot?.notes || [], snapshot?.sessions || []);
  }

  function watchText(next) {
    if (!next) return '';
    if (linkStale() && next.state !== 'disconnected') return `${next.watchLabel} · 连接中断，显示最近数据`;
    return next.watchLabel;
  }

  function softenLiveRoutes() {
    lastRouteStructKey = '';
    if (linkStale()) hud.dataset.state = 'disconnected';
    if (!snapshot) resetActiveSpeed();
    else if (activeSpeedWindow) {
      sampleActiveSpeed(performance.now(), window.HudData.now(), null, null);
      showActiveTph(null);
      showActiveSpeed(null);
    }
    // 连同退场动画内的卡片一起恢复上一轮读数。
    hud.querySelectorAll('.card-metrics[data-live]').forEach(metrics => {
      const { fallbackSpeed, fallbackText } = metrics.dataset;
      if (fallbackSpeed) metrics.dataset.speed = fallbackSpeed;
      else delete metrics.dataset.speed;
      metrics.querySelector('.card-tps').textContent = fallbackText;
      metrics.removeAttribute('title');
      delete metrics.dataset.live;
    });
    routeList.querySelectorAll('.route-card.running, .route-card.waiting').forEach(card => {
      card.classList.remove('running', 'waiting');
      card.classList.add('unknown');
      card.dataset.current = 'false';
      card.querySelector('.request-spinner')?.remove();
      const tag = card.querySelector('.state-tag');
      if (tag) { tag.dataset.status = 'unknown'; const label = tag.querySelector('.state-text'); if (label) label.textContent = '未知'; }
    });
    byId('inbound-active')?.classList.remove('flowing');
    requestDraw();
  }

  function resetForSourceChange() {
    snapshot = null;
    historicalSources = null;
    childPresence.clear();
    childSessions.clear();
    subagentNumbers.clear();
    childPresenceDate = '';
    clearTimeout(childGraceTimer);
    sessionOrder.clear();
    clearTimeout(sessionOrderTimer);
    selectedAgent = '*';
    selectedCard = null;
    renderedIds.clear();
    agentOptionsKey = '';
    selectorOptionsKey = '';
    lastQuotaLayoutKey = '';
    lastRouteStructKey = '';
    lastRedactLedgerRev = -1;
    cachedModelRowsKey = '';
    cachedModelRowsSource = null;
    cachedModelRows = [];
    routeFlowCanvas.clear();
    sourceFlowCanvas.clear();
    stopFlowLoop();
    softenLiveRoutes();
  }

  function applyStreamState() {
    hud.dataset.stream = window.HudData.stale ? 'stale' : 'live';
    if (window.HudData.stale) softenLiveRoutes();
    if (!snapshot) {
      if (window.HudData.stale) {
        const message = window.HudData.connectionError() || '远端已断开 · 最后数据';
        text('watch-label', message);
        byId('watch-label').title = message;
        syncStatusNotice('disconnected', message, message);
        renderNotes([], []);
      } else {
        syncStatusNotice('ready', '');
        renderNotes([], []);
      }
      return;
    }
    const label = watchText(snapshot);
    const detail = snapshot.error || window.HudData.connectionError() || label;
    text('watch-label', label);
    byId('watch-label').title = detail;
    syncStatusNotice(linkStale() ? 'disconnected' : snapshot.state, label, detail);

    render(false);
  }

  function bindShellChrome() {
    document.addEventListener('contextmenu', event => {
      if (!event.target.closest('input,textarea,select')) event.preventDefault();
    });
    if (!window.HudData.shell) return;
    const invoke = (command, args) => window.__TAURI__.core.invoke(command, args);
    document.querySelectorAll('[data-resize]').forEach(handle => {
      handle.addEventListener('pointerdown', event => {
        if (event.button !== 0) return;
        event.preventDefault();
        window.__TAURI__.webviewWindow.getCurrentWebviewWindow()
          .startResizeDragging(handle.dataset.resize).catch(reportError);
      });
    });
    byId('hide-window').addEventListener('click', () => invoke('hide_window').catch(reportError));
    byId('close-window').addEventListener('click', () => invoke('close_window').catch(reportError));
    byId('drag-region').addEventListener('pointerdown', event => {
      if (event.button === 0 && !event.target.closest('button,select,label,input,textarea')) {
        window.__TAURI__.webviewWindow.getCurrentWebviewWindow().startDragging().catch(reportError);
      }
    });
  }

  function bindDesktopToggle(id, read, write) {
    const button = byId(id);
    const message = byId(id + '-error');
    let pending = false;
    const refresh = async requested => {
      if (pending) return;
      pending = true;
      const focused = document.activeElement === button;
      button.disabled = true;
      message.textContent = '';
      try {
        const actual = requested === undefined ? await read() : await write(requested);
        button.setAttribute('aria-pressed', String(actual));
        if (requested !== undefined && actual !== requested) message.textContent = '设置未生效，请检查系统设置。';
        button.disabled = false;
      } catch (error) {
        message.textContent = (requested === undefined ? '读取失败：' : '修改失败：') + (error?.message || String(error));
        button.disabled = requested === undefined;
      } finally {
        pending = false;
        if (focused && document.activeElement === document.body) button.focus();
      }
    };
    button.addEventListener('click', () => refresh(button.getAttribute('aria-pressed') !== 'true'));
    return refresh;
  }

  function bindSettings() {
    const dialog = byId('settings-dialog');
    const opener = byId('settings');
    const tabs = [byId('general-tab'), byId('connection-tab')];
    const refreshGeneral = [];
    if (window.HudData.shell) {
      const invoke = (command, args) => window.__TAURI__.core.invoke(command, args);
      refreshGeneral.push(
        bindDesktopToggle('autostart', () => invoke('autostart'), enabled => invoke('autostart', { enabled })),
        bindDesktopToggle('pin', () => window.__TAURI__.webviewWindow.getCurrentWebviewWindow().isAlwaysOnTop(),
          pinned => invoke('set_pinned', { pinned })),
      );
    }
    byId('redact').addEventListener('click', () => window.hudRedact.toggle());
    applyLogsVisibility(logsVisible);
    byId('toggle-logs')?.addEventListener('click', () => {
      const next = !logsVisible;
      writeLogsPref(next);
      applyLogsVisibility(next, true);
    });
    window.addEventListener('storage', event => {
      if (event.key !== LOGS_STORAGE_KEY) return;
      applyLogsVisibility(event.newValue !== '0', true);
    });
    const form = byId('connection-form');
    const url = byId('connection-url');
    const key = byId('connection-key');
    const hint = byId('connection-key-hint');
    const status = byId('connection-status');
    const test = byId('connection-test');
    const forget = byId('connection-forget');
    const logout = byId('connection-logout');
    const instance = byId('connection-instance');
    let hasCredential = false;
    let busy = false;
    const capsText = caps => {
      if (!caps || typeof caps !== 'object') return '可以连接';
      const lines = [];
      if (caps.instanceId) lines.push(`实例 ${caps.instanceId}`);
      if (caps.timezone) lines.push(`时区 ${caps.timezone}`);
      if (Array.isArray(caps.checks)) {
        for (const check of caps.checks) {
          const name = check?.label || check?.name || '检查';
          const detail = check?.detail ? `：${check.detail}` : '';
          lines.push(`${check?.ok ? '通过' : '失败'} ${name}${detail}`);
        }
      }
      return lines.length ? lines.join('\n') : '可以连接';
    };
    const setBusy = value => {
      busy = value;
      for (const control of [test, byId('connection-save'), forget, logout, ...form.elements]) control.disabled = value;
    };
    const syncMode = () => {
      const remote = form.elements.mode.value === 'remote';
      url.disabled = !remote || busy;
      key.disabled = !remote || busy;
      test.disabled = !remote || busy;
      hint.hidden = !remote;
      hint.textContent = hasCredential ? '已保存密钥。留空则保留，填写则替换。' : '远端需要访问密钥。';
    };
    const applySettings = settings => {
      form.elements.mode.value = settings?.mode === 'remote' ? 'remote' : 'local';
      url.value = settings?.remoteUrl || '';
      key.value = '';
      hasCredential = Boolean(settings?.hasCredential);
      syncMode();
    };
    const renderInstance = () => {
      if (window.HudData.preview) {
        instance.textContent = '预览模式只接收演示数据，不会登录或保存密钥。';
        logout.hidden = true;
        return;
      }
      logout.hidden = false;
      const env = window.HudData.envelope;
      const caps = window.HudData.capabilities;
      const lines = [
        `实例 ${env?.instanceId || caps?.instanceId || '—'}`,
        `启动 ${env?.bootId || caps?.bootId || '—'}`,
        `序号 ${env?.revision ?? '—'}`,
      ];
      if (caps?.timezone) lines.push(`时区 ${caps.timezone}`);
      if (caps?.protocolVersion != null) lines.push(`协议 ${caps.protocolVersion}`);
      if (env?.collectedAt) lines.push(`采集 ${env.collectedAt}`);
      const collectors = caps?.collectors;
      if (collectors && typeof collectors === 'object') {
        const names = ['logs', 'trace', 'quotas', 'usage'].filter(name => collectors[name]);
        if (names.length) lines.push(`采集 ${names.join('、')}`);
        if (collectors.concurrency && collectors.concurrency.available === false) {
          lines.push(`并发不可用${collectors.concurrency.error ? `：${collectors.concurrency.error}` : ''}`);
        }
      }
      if (window.HudData.stale) lines.push('实时连接中断，画面仍是最近数据');
      instance.textContent = lines.join('\n');
    };
    const closeDialog = () => {
      dialog.hidden = true;
      opener.setAttribute('aria-expanded', 'false');
      key.value = '';
      opener.focus();
    };
    let connectionLoaded = false;
    const loadConnection = async () => {
      if (connectionLoaded || busy) return;
      connectionLoaded = true;
      status.textContent = '';
      if (!window.HudData.shell) {
        byId('connection-desktop').hidden = true;
        byId('connection-browser').hidden = false;
        renderInstance();
        return;
      }
      byId('connection-desktop').hidden = false;
      byId('connection-browser').hidden = true;
      status.textContent = '正在读取连接…';
      setBusy(true);
      try {
        const current = await window.HudData.connectionSettings();
        applySettings(current);
        status.textContent = current?.credentialError || '';
      } catch (error) {
        status.textContent = error?.message || String(error);
        connectionLoaded = false;
      } finally { setBusy(false); syncMode(); }
    };
    const selectTab = selected => {
      for (const tab of tabs) {
        const active = tab === selected;
        tab.setAttribute('aria-selected', String(active));
        tab.tabIndex = active ? 0 : -1;
        byId(tab.getAttribute('aria-controls')).hidden = !active;
      }
      selected.focus();
      if (selected === tabs[1]) loadConnection();
    };
    tabs.forEach(tab => {
      tab.addEventListener('click', () => selectTab(tab));
      tab.addEventListener('keydown', event => {
        if (!['ArrowRight', 'ArrowLeft', 'Home', 'End'].includes(event.key)) return;
        event.preventDefault();
        if (event.key === 'Home') selectTab(tabs[0]);
        else if (event.key === 'End') selectTab(tabs[1]);
        else selectTab(tab === tabs[0] ? tabs[1] : tabs[0]);
      });
    });
    opener.addEventListener('click', () => {
      dialog.hidden = false;
      opener.setAttribute('aria-expanded', 'true');
      connectionLoaded = false;
      selectTab(tabs[0]);
      refreshGeneral.forEach(refresh => refresh());
    });
    byId('settings-close').addEventListener('click', closeDialog);
    dialog.addEventListener('pointerdown', event => { if (event.target === dialog) closeDialog(); });
    document.addEventListener('keydown', event => {
      if (dialog.hidden) return;
      if (event.key === 'Escape') { event.preventDefault(); closeDialog(); }
      if (event.key !== 'Tab') return;
      const controls = [...dialog.querySelectorAll('button:enabled,input:enabled')]
        .filter(control => control.tabIndex >= 0 && control.getClientRects().length);
      const first = controls[0], last = controls[controls.length - 1];
      if (!dialog.contains(document.activeElement) || document.activeElement === (event.shiftKey ? first : last)) {
        event.preventDefault();
        (event.shiftKey ? last : first).focus();
      }
    });
    form.elements.mode.forEach(input => input.addEventListener('change', syncMode));
    test.addEventListener('click', async () => {
      if (busy) return;
      setBusy(true);
      status.textContent = '正在测试…';
      try { status.textContent = capsText(await window.HudData.testConnection({ remoteUrl: url.value.trim(), key: key.value })); }
      catch (error) { status.textContent = error?.message || String(error); }
      finally { setBusy(false); syncMode(); }
    });
    form.addEventListener('submit', async event => {
      event.preventDefault();
      if (busy) return;
      const mode = form.elements.mode.value === 'remote' ? 'remote' : 'local';
      const remoteUrl = url.value.trim();
      if (mode === 'remote' && !/^https?:\/\//i.test(remoteUrl)) {
        status.textContent = '远端地址需要以 http:// 或 https:// 开头';
        return;
      }
      const typed = key.value;
      setBusy(true);
      status.textContent = '正在保存…';
      try {
        const saved = await window.HudData.saveConnection({ mode, remoteUrl, key: mode === 'remote' ? typed : '' });
        applySettings(saved && saved.mode ? saved : await window.HudData.connectionSettings());
        status.textContent = saved?.credentialError || (mode === 'remote' ? '已改为远端连接' : '已改为本地连接');
      } catch (error) {
        status.textContent = error?.message || String(error);
      } finally { setBusy(false); syncMode(); }
    });
    forget.addEventListener('click', async () => {
      if (busy) return;
      setBusy(true);
      status.textContent = '正在清除…';
      try {
        const saved = await window.HudData.forgetConnection();
        applySettings(saved && typeof saved === 'object' ? saved : { mode: 'local', remoteUrl: '' });
        status.textContent = saved?.credentialError || '已清除保存的远端连接';
      } catch (error) {
        status.textContent = error?.message || String(error);
      } finally { setBusy(false); syncMode(); }
    });
    logout.addEventListener('click', async () => {
      if (busy) return;
      setBusy(true);
      status.textContent = '正在退出…';
      try {
        closeDialog();
        await window.HudData.logout();
      } catch (error) {
        dialog.hidden = false;
        opener.setAttribute('aria-expanded', 'true');
        tabs[1].focus();
        status.textContent = error?.message || String(error);
      } finally { setBusy(false); }
    });
    if (!window.HudData.shell) {
      window.HudData.listen('route-update', () => { if (!dialog.hidden) renderInstance(); });
      window.HudData.listen('stale', () => { if (!dialog.hidden) renderInstance(); });
    }
  }

  async function start() {
    await window.hudSourceIcons.ready;

    const syncFocus = focused => { hud.dataset.focus = String(focused); };
    window.addEventListener('focus', () => syncFocus(true));
    window.addEventListener('blur', () => { syncFocus(false); hideQuotaTooltip(); });
    syncFocus(document.hasFocus());
    quotaTooltip.addEventListener('pointerenter', () => clearTimeout(quotaTooltipHideTimer));
    quotaTooltip.addEventListener('pointerleave', scheduleQuotaTooltipHide);
    window.addEventListener('hud-close-tooltips', event => { if (event.detail?.except !== 'quota') hideQuotaTooltip(); });
    document.addEventListener('keydown', event => { if (event.key === 'Escape') hideQuotaTooltip(); });
    document.addEventListener('pointerdown', event => {
      if (!quotaTooltip.contains(event.target) && !event.target.closest('.quota-item')) hideQuotaTooltip();
    });
    document.addEventListener('scroll', event => {
      if (!quotaTooltip.contains(event.target)) hideQuotaTooltip();
    }, true);
    window.addEventListener('resize', positionQuotaTooltip);
    agentSelector.addEventListener('click', () => agentOptions.hidden ? openAgentOptions() : closeAgentOptions(true));
    agentSelector.addEventListener('keydown', event => {
      if (['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) {
        event.preventDefault();
        openAgentOptions();
        if (event.key === 'Home') setActiveAgentOption(agentOptions.firstElementChild);
        if (event.key === 'End') setActiveAgentOption(agentOptions.lastElementChild);
      }
    });
    agentOptions.addEventListener('click', event => {
      const option = event.target.closest('[data-agent]');
      if (option) chooseAgent(option.dataset.agent);
    });
    agentOptions.addEventListener('keydown', event => {
      const options = [...agentOptions.children];
      const index = options.indexOf(document.activeElement);
      if (event.key === 'Escape') { event.preventDefault(); closeAgentOptions(true); }
      else if (event.key === 'Enter' || event.key === ' ') {
        const option = options[index];
        if (option) { event.preventDefault(); chooseAgent(option.dataset.agent); }
      }
      else if (['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) {
        event.preventDefault();
        const next = event.key === 'Home' ? 0 : event.key === 'End' ? options.length - 1
          : Math.max(0, Math.min(options.length - 1, index + (event.key === 'ArrowDown' ? 1 : -1)));
        setActiveAgentOption(options[next]);
      }
    });
    document.addEventListener('pointerdown', event => {
      if (!agentSelector.contains(event.target) && !agentOptions.contains(event.target)) closeAgentOptions();
    });
    document.addEventListener('focusin', event => {
      if (!agentSelector.contains(event.target) && !agentOptions.contains(event.target)) closeAgentOptions();
    });
    selector.addEventListener('change', () => { selectedCard = null; renderedIds.clear(); lastRouteStructKey = ''; quotaOrderTimer = clearTimeout(quotaOrderTimer); render(false); });
    const bindWheel = (control, optionsFor, indexFor, selectIndex) => {
      let deltaSum = 0;
      let wheelTime = 0;
      let wheelSwitch = -Infinity;
      control.addEventListener('wheel', event => {
        const options = optionsFor();
        if (event.ctrlKey || event.metaKey || event.altKey || event.shiftKey
            || !event.deltaY || Math.abs(event.deltaX) > Math.abs(event.deltaY)
            || control.disabled || options.length < 2) return;
        event.preventDefault();
        const now = performance.now();
        const delta = event.deltaY * (event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? control.clientHeight : 1);
        if (now - wheelTime > 180 || Math.sign(delta) !== Math.sign(deltaSum)) deltaSum = 0;
        wheelTime = now;
        if (now - wheelSwitch < 140) return;
        deltaSum += delta;
        if (Math.abs(deltaSum) < 32) return;
        const current = indexFor(options);
        const index = Math.max(0, Math.min(options.length - 1, current + Math.sign(deltaSum)));
        deltaSum = 0;
        if (index === current) return;
        wheelSwitch = now;
        selectIndex(index, options);
      }, { passive: false });
      control.addEventListener('mouseleave', () => { deltaSum = 0; wheelTime = 0; });
    };
    selector.title = '滚轮上下切换会话';
    bindWheel(selector, () => [...selector.options], () => selector.selectedIndex, index => {
      selector.selectedIndex = index;
      selector.dispatchEvent(new Event('change', { bubbles: true }));
    });
    bindWheel(agentSelector, () => [...agentOptions.children], options => options.findIndex(option => option.dataset.agent === selectedAgent),
      (index, options) => chooseAgent(options[index].dataset.agent));
    routeList.addEventListener('scroll', () => requestDraw(), { passive: true });
    byId('source-node').addEventListener('scroll', () => requestDraw(), { passive: true });
    let wasSuspended = isSuspended();
    const syncVisibility = () => {
      const next = isSuspended();
      if (next === wasSuspended) return;
      wasSuspended = next;
      if (next) pauseRenderWork();
      else resumeRenderWork();
    };
    if (!wasSuspended) startClockTimer();
    new ResizeObserver(() => { lastRouteStructKey = ''; if (!isSuspended()) render(false); else renderDirty = true; }).observe(hud);
    new ResizeObserver(() => { lastRouteStructKey = ''; if (!isSuspended()) requestDraw(); else renderDirty = true; }).observe(document.querySelector('.routing'));
    document.querySelector('.content').addEventListener('scroll', () => requestDraw(), { passive: true });
    reduced.addEventListener('change', () => { syncFlowLoop(true); requestDraw(); });
    forcedColors.addEventListener?.('change', () => { refreshFlowPalette(); requestDraw(); });
    document.addEventListener('visibilitychange', syncVisibility);
    window.addEventListener('hud-visibility-change', syncVisibility);
    window.addEventListener('hud-redact-change', () => {
      agentOptionsKey = '';
      selectorOptionsKey = '';
      lastRouteStructKey = '';
      quotaTooltipKey = '';
      if (!snapshot) return;
      updateSelector(sessionsForView());
      render(false);
      window.hudHistory?.redraw();
    });
    if (window.HudData.preview) {
      text('watch-label', '界面预览 · 等待演示数据');
      window.addEventListener('hud-preview-snapshot', event => acceptSnapshot(event.detail, true));
      return;
    }
    await window.HudData.listen('source-change', resetForSourceChange);
    await window.HudData.listen('route-update', payload => acceptSnapshot(payload, true));
    await window.HudData.listen('config-error', payload => reportError(payload));
    await window.HudData.listen('stale', applyStreamState);
    const initial = await window.HudData.startup();
    if (initial?.snapshot) acceptSnapshot(initial.snapshot, false);
  }

  let detailsPreview = null;
  async function openDetails(metric) {
    const historical = hud.dataset.statsHistory === 'true';
    const context = {
      metric, date: byId('stats-date').dateTime || snapshot?.date || '',
      source: selectedAgent,
      session: historical || selector.value === '*' ? '' : selector.value,
      today: snapshot?.latestDate || snapshot?.date || window.HudData.today() || '',
    };
    try {
      if (window.HudData.shell) await window.__TAURI__.core.invoke('open_usage_details', { context });
      else if (window.HudData.embed) window.HudData.openDetails(context);
      else {
        const params = new URLSearchParams();
        for (const [key, value] of Object.entries(context)) if (value) params.set(key, value);
        if (window.HudData.preview) params.set('preview', '1');
        const url = `details.html?${params}`;
        if (window.HudData.preview && detailsPreview && !detailsPreview.closed) {
          detailsPreview.dispatchEvent(new CustomEvent('hud-details-preview-context', { detail: context }));
          detailsPreview.focus();
        } else detailsPreview = window.open(url, 'hud-usage-details');
      }
    } catch (error) { reportError(error); }
  }
  [
    ['tokens', 'tokens'], ['speed', 'speed'], ['cost', 'cost'], ['cache', 'cache'],
    ['calls', 'calls'], ['average', 'average'], ['ttft', 'speed'], ['task-time', 'tokens'],
  ].forEach(([id, detailMetric]) => {
    const element = byId(`${id}-metric`);
    element.addEventListener('dblclick', () => openDetails(detailMetric));
    element.addEventListener('keydown', event => {
      if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); openDetails(detailMetric); }
    });
    element.setAttribute('aria-description', '双击或按 Enter/空格 打开用量详情');
  });

  window.addEventListener('hud-stats-view', event => {
    const { daily, scope, date, costError, historical, modelUsage, modelPrices, session, sourceKey: viewSourceKey, revision } = event.detail;
    const sources = historical ? event.detail.agentStats || null : null;
    if (snapshot && historicalSources !== sources) {
      historicalSources = sources;
      const previous = selectedAgent;
      updateSelector(sessionsForView());
      if (previous !== selectedAgent) {
        // The selected client only existed on the previous date. Recompute the new scope.
        queueMicrotask(() => render(false));
        return;
      }
    }
    renderStats(daily, scope, costError, historical, modelUsage);
    window.dispatchEvent(new CustomEvent('hud-hourly-update', { detail: {
      hourly: daily.hourly, date, scope, error: costError,
      sourceKey: selectedAgent === '*' ? null : selectedAgent,
    } }));
    // 底部模型分布跟随顶部日期与 Agent/会话范围同步切换；历史日期按所选日期查询逐模型费用。
    window.hudModelUsage?.update(modelUsage || [], scope, {
      date: date || '',
      session: historical ? null : (session || null),
      sourceKey: viewSourceKey ?? (selectedAgent === '*' ? null : selectedAgent),
      revision: historical ? 0 : (revision || 0),
      historical: Boolean(historical),
      modelPrices: modelPrices || EMPTY_MODEL_PRICES,
    });
    window.hudMetricTooltip?.update({
      daily,
      scope,
      date: date || snapshot?.date || '',
      latestDate: snapshot?.latestDate || snapshot?.date || window.HudData?.today?.() || '',
      costError,
      historical: Boolean(historical),
      modelUsage: modelUsage || [],
      modelPrices: modelPrices || EMPTY_MODEL_PRICES,
      session: historical ? null : (session || null),
      sourceKey: viewSourceKey ?? (selectedAgent === '*' ? null : selectedAgent),
      agentScope: selectedAgent,
      agentScopeLabel: statsScope(),
      revision: historical ? 0 : (revision || 0),
      filterAgent,
    });
  });

  bindShellChrome();
  bindSettings();
  start().catch(reportError);
})();
