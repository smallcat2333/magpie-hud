'use strict';

(() => {
  const RELAY_PREFIX = /^(?:magpie[-_/])?(?:opencode-go|openrouter)[-_/](.+)$/i;
  const DATE_SUFFIX = /[-_]20\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])$/;
  const PLACEHOLDERS = new Set([
    '其他', '服务模型未提供', '正在选路', '正在选择账号', '正在选择模型',
    '模型待定', '子 Agent 请求中', '子 Agent 请求记录', '模型未记录', '—',
  ]);
  const BRAND_PREFIX = {
    openai: /^(?:openai\/)?gpt(?:[-_\s]+|$)/i,
    'claude-color': /^(?:anthropic\/)?claude(?:[-_\s]+|$)/i,
    claude: /^(?:anthropic\/)?claude(?:[-_\s]+|$)/i,
    'claudecode-color': /^claude[\s-]*code(?:[-_\s]+|$)/i,
    'gemini-color': /^(?:google\/)?gemini(?:[-_\s]+|$)/i,
    gemini: /^(?:google\/)?gemini(?:[-_\s]+|$)/i,
    'geminicli-color': /^(?:google\/)?gemini(?:[-_\s]+|$)/i,
    'gemma-color': /^(?:google\/)?gemma(?:[-_\s]+|$)/i,
    'deepseek-color': /^(?:deepseek\/)?deepseek(?:[-_\s]+|$)/i,
    deepseek: /^(?:deepseek\/)?deepseek(?:[-_\s]+|$)/i,
    'qwen-color': /^(?:qwen\/)?qwen(?:[-_\s]+|(?=\d)|$)/i,
    'kimi-color': /^(?:moonshot\/)?kimi(?:[-_\s]+|$)/i,
    grok: /^(?:xai\/)?grok(?:[-_\s]+|$)/i,
    'minimax-color': /^(?:minimax\/)?minimax(?:[-_\s]+|$)/i,
    'mistral-color': /^(?:mistral\/)?mistral(?:[-_\s]+|$)/i,
    'doubao-color': /^(?:bytedance\/)?doubao(?:[-_\s]+|$)/i,
    'hunyuan-color': /^hunyuan(?:[-_\s]+|$)/i,
    'meta-color': /^(?:meta-llama\/|meta\/)?llama(?:[-_\s]+|(?=\d)|$)/i,
    'muse-color': /^(?:meta\/)?muse(?:[-_\s]+|$)/i,
    zai: /^(?:zhipu\/|zai\/)?glm(?:[-_\s]+|(?=\d)|$)/i,
    'codex-color': /^(?:openai\/)?codex(?:[-_\s]+|$)/i,
    'stepfun-color': /^stepfun(?:[-_\s]+|$)/i,
    'internlm-color': /^internlm(?:[-_\s]+|(?=\d)|$)/i,
    'baichuan-color': /^baichuan(?:[-_\s]+|(?=\d)|$)/i,
    'nova-color': /^(?:amazon\/)?nova(?:[-_\s]+|$)/i,
    'bytedance-color': /^(?:bytedance-seed\/|bytedance\/)/i,
    'microsoft-color': /^microsoft\//i,
    'ling-color': /^inclusionai\//i,
    ibm: /^(?:ibm-granite\/|ibm\/)/i,
    'upstage-color': /^upstage\//i,
    reka: /^(?:rekaai\/)?reka(?:[-_\s]+|$)/i,
    ai21: /^ai21\//i,
  };
  const ELEMENT_ROWS = [
    ['hydrogen', 'H', 1, '氢', 'hydrogen'], ['helium', 'He', 2, '氦', 'noble'],
    ['lithium', 'Li', 3, '锂', 'alkali'], ['beryllium', 'Be', 4, '铍', 'alkali'],
    ['boron', 'B', 5, '硼', 'metalloid'], ['carbon', 'C', 6, '碳', 'nonmetal'],
    ['nitrogen', 'N', 7, '氮', 'nonmetal'], ['oxygen', 'O', 8, '氧', 'nonmetal'],
    ['fluorine', 'F', 9, '氟', 'halogen'], ['neon', 'Ne', 10, '氖', 'noble'],
    ['sodium', 'Na', 11, '钠', 'alkali'], ['magnesium', 'Mg', 12, '镁', 'alkali'],
    ['aluminum', 'Al', 13, '铝', 'metal'], ['silicon', 'Si', 14, '硅', 'metalloid'],
    ['phosphorus', 'P', 15, '磷', 'nonmetal'], ['sulfur', 'S', 16, '硫', 'nonmetal'],
    ['chlorine', 'Cl', 17, '氯', 'halogen'], ['argon', 'Ar', 18, '氩', 'noble'],
    ['potassium', 'K', 19, '钾', 'alkali'], ['calcium', 'Ca', 20, '钙', 'alkali'],
    ['scandium', 'Sc', 21, '钪', 'metal'], ['titanium', 'Ti', 22, '钛', 'metal'],
    ['vanadium', 'V', 23, '钒', 'metal'], ['chromium', 'Cr', 24, '铬', 'metal'],
    ['manganese', 'Mn', 25, '锰', 'metal'], ['iron', 'Fe', 26, '铁', 'metal'],
    ['cobalt', 'Co', 27, '钴', 'metal'], ['nickel', 'Ni', 28, '镍', 'metal'],
    ['copper', 'Cu', 29, '铜', 'metal'], ['zinc', 'Zn', 30, '锌', 'metal'],
    ['gallium', 'Ga', 31, '镓', 'metal'], ['germanium', 'Ge', 32, '锗', 'metalloid'],
    ['arsenic', 'As', 33, '砷', 'metalloid'], ['selenium', 'Se', 34, '硒', 'nonmetal'],
    ['bromine', 'Br', 35, '溴', 'halogen'], ['krypton', 'Kr', 36, '氪', 'noble'],
    ['rubidium', 'Rb', 37, '铷', 'alkali'], ['strontium', 'Sr', 38, '锶', 'alkali'],
    ['yttrium', 'Y', 39, '钇', 'metal'], ['zirconium', 'Zr', 40, '锆', 'metal'],
    ['niobium', 'Nb', 41, '铌', 'metal'], ['molybdenum', 'Mo', 42, '钼', 'metal'],
    ['technetium', 'Tc', 43, '锝', 'metal'], ['ruthenium', 'Ru', 44, '钌', 'metal'],
    ['rhodium', 'Rh', 45, '铑', 'metal'], ['palladium', 'Pd', 46, '钯', 'metal'],
    ['silver', 'Ag', 47, '银', 'metal'], ['cadmium', 'Cd', 48, '镉', 'metal'],
    ['indium', 'In', 49, '铟', 'metal'], ['tin', 'Sn', 50, '锡', 'metal'],
    ['antimony', 'Sb', 51, '锑', 'metalloid'], ['tellurium', 'Te', 52, '碲', 'metalloid'],
    ['iodine', 'I', 53, '碘', 'halogen'], ['xenon', 'Xe', 54, '氙', 'noble'],
    ['cesium', 'Cs', 55, '铯', 'alkali'], ['barium', 'Ba', 56, '钡', 'alkali'],
    ['lanthanum', 'La', 57, '镧', 'metal'], ['cerium', 'Ce', 58, '铈', 'metal'],
    ['praseodymium', 'Pr', 59, '镨', 'metal'], ['neodymium', 'Nd', 60, '钕', 'metal'],
    ['promethium', 'Pm', 61, '钷', 'metal'], ['samarium', 'Sm', 62, '钐', 'metal'],
    ['europium', 'Eu', 63, '铕', 'metal'], ['gadolinium', 'Gd', 64, '钆', 'metal'],
    ['terbium', 'Tb', 65, '铽', 'metal'], ['dysprosium', 'Dy', 66, '镝', 'metal'],
    ['holmium', 'Ho', 67, '钬', 'metal'], ['erbium', 'Er', 68, '铒', 'metal'],
    ['thulium', 'Tm', 69, '铥', 'metal'], ['ytterbium', 'Yb', 70, '镱', 'metal'],
    ['lutetium', 'Lu', 71, '镥', 'metal'], ['hafnium', 'Hf', 72, '铪', 'metal'],
    ['tantalum', 'Ta', 73, '钽', 'metal'], ['tungsten', 'W', 74, '钨', 'metal'],
    ['rhenium', 'Re', 75, '铼', 'metal'], ['osmium', 'Os', 76, '锇', 'metal'],
    ['iridium', 'Ir', 77, '铱', 'metal'], ['platinum', 'Pt', 78, '铂', 'metal'],
    ['gold', 'Au', 79, '金', 'metal'], ['mercury', 'Hg', 80, '汞', 'metal'],
    ['thallium', 'Tl', 81, '铊', 'metal'], ['lead', 'Pb', 82, '铅', 'metal'],
    ['bismuth', 'Bi', 83, '铋', 'metal'], ['polonium', 'Po', 84, '钋', 'metalloid'],
    ['astatine', 'At', 85, '砹', 'halogen'], ['radon', 'Rn', 86, '氡', 'noble'],
    ['francium', 'Fr', 87, '钫', 'alkali'], ['radium', 'Ra', 88, '镭', 'alkali'],
    ['actinium', 'Ac', 89, '锕', 'metal'], ['thorium', 'Th', 90, '钍', 'metal'],
    ['protactinium', 'Pa', 91, '镤', 'metal'], ['uranium', 'U', 92, '铀', 'metal'],
    ['neptunium', 'Np', 93, '镎', 'metal'], ['plutonium', 'Pu', 94, '钚', 'metal'],
    ['americium', 'Am', 95, '镅', 'metal'], ['curium', 'Cm', 96, '锔', 'metal'],
    ['berkelium', 'Bk', 97, '锫', 'metal'], ['californium', 'Cf', 98, '锎', 'metal'],
    ['einsteinium', 'Es', 99, '锿', 'metal'], ['fermium', 'Fm', 100, '镄', 'metal'],
    ['mendelevium', 'Md', 101, '钔', 'metal'], ['nobelium', 'No', 102, '锘', 'metal'],
    ['lawrencium', 'Lr', 103, '铹', 'metal'], ['rutherfordium', 'Rf', 104, '𬬻', 'metal'],
    ['dubnium', 'Db', 105, '𬭊', 'metal'], ['seaborgium', 'Sg', 106, '𬭳', 'metal'],
    ['bohrium', 'Bh', 107, '𬭛', 'metal'], ['hassium', 'Hs', 108, '𬭶', 'metal'],
    ['meitnerium', 'Mt', 109, '鿏', 'metal'], ['darmstadtium', 'Ds', 110, '𫟼', 'metal'],
    ['roentgenium', 'Rg', 111, '𬬭', 'metal'], ['copernicium', 'Cn', 112, '鿔', 'metal'],
    ['nihonium', 'Nh', 113, '鿭', 'metal'], ['flerovium', 'Fl', 114, '𫓧', 'metal'],
    ['moscovium', 'Mc', 115, '镆', 'metal'], ['livermorium', 'Lv', 116, '𫟷', 'metal'],
    ['tennessine', 'Ts', 117, '鿬', 'halogen'], ['oganesson', 'Og', 118, '鿫', 'noble'],
  ];
  const ELEMENTS = new Map(ELEMENT_ROWS.map(([name, symbol, number, zh, group]) => [name, { name, symbol, number, zh, group }]));
  ELEMENTS.set('aluminium', ELEMENTS.get('aluminum'));
  ELEMENTS.set('sulphur', ELEMENTS.get('sulfur'));
  ELEMENTS.set('caesium', ELEMENTS.get('cesium'));
  const GEMINI_ICONS = new Set(['gemini-color', 'gemini', 'geminicli-color']);

  function resolveIcon(model, icon) {
    if (icon) return icon;
    if (typeof window.hudModelIcon === 'function') return window.hudModelIcon(model);
    const lower = String(model ?? '').trim().toLowerCase();
    if (!lower) return null;
    if (lower.includes('gemini')) return 'gemini-color';
    if (lower.includes('claude') || lower.includes('sonnet') || lower.includes('opus') || lower.includes('haiku') || lower.includes('fable')) return 'claude-color';
    if (lower.includes('deepseek')) return 'deepseek-color';
    if (/(?:^|[\s/])gpt|chatgpt|(?:^|[\s/])o[1345](?:[-_\s.]|$)/.test(lower)) return 'openai';
    return null;
  }

  function elementFor(model, label = '', icon = null) {
    const rawModel = String(model ?? '').trim();
    const rawLabel = String(label ?? '').trim();
    if (!rawModel && !rawLabel) return null;
    if (PLACEHOLDERS.has(rawModel) && !rawLabel) return null;
    const resolvedIcon = resolveIcon(rawModel, icon) || (rawLabel ? resolveIcon(rawLabel, null) : null);
    const geminiLike = GEMINI_ICONS.has(resolvedIcon)
      || /(?:^|[^a-z])(?:gemini|orchestrator)(?:[^a-z]|$)/i.test(`${rawModel} ${rawLabel}`);
    if (!geminiLike) return null;
    for (const source of [rawModel, rawLabel]) {
      if (!source) continue;
      const tokens = source.toLowerCase().split(/[^a-z]+/).filter(Boolean);
      for (let i = tokens.length - 1; i >= 0; i -= 1) {
        const hit = ELEMENTS.get(tokens[i]);
        if (hit) return hit;
      }
    }
    return null;
  }

  function shortName(model, icon = null) {
    let text = String(model ?? '').trim();
    if (!text || PLACEHOLDERS.has(text)) return text;
    const resolvedIcon = resolveIcon(text, icon);
    const trimmedDate = text.replace(DATE_SUFFIX, '');
    if (trimmedDate) text = trimmedDate;
    if (resolvedIcon && resolvedIcon !== 'opencode' && resolvedIcon !== 'openrouter-color' && resolvedIcon !== 'magpie') {
      const relay = RELAY_PREFIX.exec(text);
      if (relay && relay[1] && relay[1].trim()) text = relay[1].trim();
    }
    const prefix = resolvedIcon && BRAND_PREFIX[resolvedIcon];
    if (prefix) text = text.replace(prefix, '').trim();
    if (GEMINI_ICONS.has(resolvedIcon)) {
      const m = /^\d+[-_\s]+([a-z]+)(?:[-_\s]+(.*))?$/i.exec(text);
      if (m && ELEMENTS.has(m[1].toLowerCase())) {
        text = m[2] ? `${m[1]}-${m[2]}` : m[1];
      }
    }
    return text;
  }

  function displayName(model, icon = null) {
    const raw = String(model ?? '').trim();
    if (!raw || PLACEHOLDERS.has(raw)) return raw;
    return shortName(raw, icon) || raw;
  }

  function createElementBadge(model, opts = {}) {
    const el = elementFor(model, opts.label || '', opts.icon || null);
    if (!el || !el.symbol || typeof document === 'undefined') return null;
    const badge = document.createElement('span');
    badge.className = opts.size === 'xs' ? 'hud-model-element is-xs' : 'hud-model-element';
    badge.dataset.element = el.symbol;
    badge.dataset.group = el.group || 'metal';
    badge.title = `化学元素：${el.zh} ${el.symbol}（原子序数 ${el.number}）`;
    badge.setAttribute('aria-hidden', 'true');
    const num = document.createElement('span');
    num.className = 'hud-model-element-num';
    num.textContent = String(el.number);
    const sym = document.createElement('span');
    sym.className = 'hud-model-element-sym';
    sym.textContent = el.symbol;
    badge.append(num, sym);
    return badge;
  }

  window.hudModelFormat = {
    shortName,
    displayName,
    elementFor,
    createElementBadge,
  };
})();
