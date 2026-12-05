#!/usr/bin/env node
'use strict';

/**
 * 校验仓库版本号、前端资源查询串、图标规则 schema 与许可证文件一致性。
 * 供本地验收与 GitHub Actions CI 门禁共用。
 */
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(__dirname, '..');
const errors = [];

function readText(rel) {
  const full = path.join(root, rel);
  if (!fs.existsSync(full)) {
    errors.push(`缺少文件: ${rel}`);
    return '';
  }
  return fs.readFileSync(full, 'utf8');
}

function readCargoVersion(rel) {
  const text = readText(rel);
  const match = text.match(/^\s*version\s*=\s*"([^"]+)"/m);
  if (!match) {
    errors.push(`${rel}: 未找到 package.version`);
    return null;
  }
  return match[1];
}

const tauriConfText = readText('src-tauri/tauri.conf.json');
let expected = null;
try {
  const conf = JSON.parse(tauriConfText);
  expected = conf.version;
  if (!expected || typeof expected !== 'string') {
    errors.push('src-tauri/tauri.conf.json: 缺少有效 version');
  }
  const winTitle = conf?.app?.windows?.[0]?.title || '';
  if (expected && !winTitle.includes(`V.${expected}`)) {
    errors.push(`src-tauri/tauri.conf.json: 主窗口标题 "${winTitle}" 未包含 V.${expected}`);
  }
} catch (error) {
  errors.push(`src-tauri/tauri.conf.json: JSON 解析失败: ${error.message}`);
}

for (const cargoFile of [
  'src-tauri/Cargo.toml',
  'crates/hud-core/Cargo.toml',
  'crates/hud-server/Cargo.toml',
]) {
  const version = readCargoVersion(cargoFile);
  if (expected && version && version !== expected) {
    errors.push(`${cargoFile}: version=${version}，与 tauri.conf.json (${expected}) 不一致`);
  }
}

for (const htmlFile of ['ui/index.html', 'ui/details.html']) {
  const html = readText(htmlFile);
  if (htmlFile === 'ui/index.html' && expected) {
    if (!html.includes(`<title>Magpie HUD V.${expected}</title>`)) {
      errors.push(`ui/index.html: <title> 未同步到 V.${expected}`);
    }
    if (!html.includes(`id="app-version">V.${expected}</span>`)) {
      errors.push(`ui/index.html: #app-version 未同步到 V.${expected}`);
    }
  }
  const assetPattern = /(?:href|src)="([^"?#]+)\?v=([^"]+)"/g;
  let match;
  let assetCount = 0;
  while ((match = assetPattern.exec(html)) !== null) {
    assetCount += 1;
    const [, assetRel, ver] = match;
    if (expected && ver !== expected) {
      errors.push(`${htmlFile}: 资源 ${assetRel}?v=${ver} 版本号与 ${expected} 不一致`);
    }
    const assetDisk = path.join(root, 'ui', assetRel);
    if (!fs.existsSync(assetDisk)) {
      errors.push(`${htmlFile}: 引用的前端资源不存在 ui/${assetRel}`);
    }
  }
  if (assetCount === 0) {
    errors.push(`${htmlFile}: 未找到带 ?v= 版本参数的资源引用`);
  }
}

const readme = readText('README.md');
if (expected) {
  if (!readme.includes(`当前程序版本是 \`${expected}\``)) {
    errors.push(`README.md: 未包含 "当前程序版本是 \`${expected}\`"`);
  }
  if (!readme.includes(`Magpie HUD V.${expected}`)) {
    errors.push(`README.md: 标题示例未同步到 Magpie HUD V.${expected}`);
  }
  const latestLogPattern = new RegExp(`^\\d{4}-\\d{2}-\\d{2}\\s*\\|\\s*${expected.replace(/\./g, '\\.')}\\s*\\|`, 'm');
  if (!latestLogPattern.test(readme)) {
    errors.push(`README.md: 变更记录中缺少版本 ${expected} 的条目`);
  }
}

// 校验 ui/source-icons.json 的结构与磁盘图标文件存在性
const iconsJsonText = readText('ui/source-icons.json');
try {
  const iconConfig = JSON.parse(iconsJsonText);
  if (iconConfig.version !== 1) {
    errors.push(`ui/source-icons.json: version 应为 1，实际为 ${iconConfig.version}`);
  }
  if (typeof iconConfig.fallback !== 'string' || !fs.existsSync(path.join(root, 'ui', iconConfig.fallback))) {
    errors.push(`ui/source-icons.json: fallback 图标缺失 (${iconConfig.fallback})`);
  }
  if (!Array.isArray(iconConfig.rules) || iconConfig.rules.length === 0) {
    errors.push('ui/source-icons.json: rules 必须为非空数组');
  } else {
    iconConfig.rules.forEach((rule, idx) => {
      if (!Array.isArray(rule.agents) || rule.agents.length === 0 || rule.agents.some(a => typeof a !== 'string' || !a.trim())) {
        errors.push(`ui/source-icons.json: rules[${idx}].agents 必须为非空字符串数组`);
      }
      if (typeof rule.icon !== 'string' || !fs.existsSync(path.join(root, 'ui', rule.icon))) {
        errors.push(`ui/source-icons.json: rules[${idx}].icon 指向的文件不存在 (${rule.icon})`);
      }
    });
  }
} catch (error) {
  errors.push(`ui/source-icons.json: JSON 解析失败: ${error.message}`);
}

if (!fs.existsSync(path.join(root, 'LICENSE'))) {
  errors.push('根目录缺少 LICENSE 文件');
}

if (errors.length > 0) {
  console.error(`版本与资源一致性检查失败（${errors.length} 项）：`);
  for (const err of errors) console.error(`  - ${err}`);
  process.exit(1);
}

console.log(`version-sync: OK (version=${expected})`);
