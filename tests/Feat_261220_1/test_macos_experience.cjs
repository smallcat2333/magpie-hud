'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.resolve(__dirname, '..', '..');

function readRel(rel) {
  const full = path.join(ROOT, rel);
  assert.ok(fs.existsSync(full), `缺少文件: ${rel}`);
  return fs.readFileSync(full, 'utf8');
}

function sliceBetween(source, startPattern, endPattern) {
  const startMatch = source.match(startPattern);
  assert.ok(startMatch, `未找到起始标记: ${startPattern}`);
  const startIdx = startMatch.index;
  if (!endPattern) return source.slice(startIdx);
  const rest = source.slice(startIdx + startMatch[0].length);
  const endMatch = rest.match(endPattern);
  if (!endMatch) return source.slice(startIdx);
  return source.slice(startIdx, startIdx + startMatch[0].length + endMatch.index);
}

test('AC1: Info.plist 声明 LSUIElement=true 且 macOS setup 设为 ActivationPolicy::Accessory', () => {
  const plist = readRel('src-tauri/Info.plist');
  assert.match(plist, /<plist\s+version="1\.0">/);
  assert.match(plist, /<key>LSUIElement<\/key>\s*<true\s*\/>/);

  const libRs = readRel('src-tauri/src/lib.rs');
  const setupBlock = sliceBetween(libRs, /\.setup\(\|app\|\s*\{/, /\.invoke_handler\(/);
  assert.match(
    setupBlock,
    /#\[cfg\(target_os\s*=\s*"macos"\)\]\s*app\.set_activation_policy\(tauri::ActivationPolicy::Accessory\);/
  );

  const tauriConf = JSON.parse(readRel('src-tauri/tauri.conf.json'));
  assert.equal(tauriConf.app.macOSPrivateApi, true);
  assert.ok(
    Array.isArray(tauriConf.app.windows[0].windowEffects.effects) &&
      tauriConf.app.windows[0].windowEffects.effects.includes('hudWindow')
  );
});

test('AC2a: Unix 单实例保留 magpie-hud.lock、Unix Domain Socket 唤醒与 0o600 权限及 stale 清理', () => {
  const singleRs = readRel('src-tauri/src/single.rs');
  const unixMod = sliceBetween(singleRs, /#\[cfg\(unix\)\]\s*mod\s+unix_impl\s*\{/, /#\[cfg\(windows\)\]\s*mod\s+windows_impl/);

  assert.match(unixMod, /magpie-hud\.lock/);
  assert.match(unixMod, /magpie-hud\.sock/);
  assert.match(unixMod, /\.try_lock\(\)/);
  assert.match(unixMod, /UnixListener::bind/);
  assert.match(unixMod, /UnixStream::connect/);
  assert.match(unixMod, /from_mode\(0o600\)/);
  assert.match(unixMod, /fs::remove_file\(sock_path\)/);
});

test('AC2b: single.rs unix_impl 单元测试应覆盖并发启动/唤醒竞争场景', () => {
  const singleRs = readRel('src-tauri/src/single.rs');
  const unixMod = sliceBetween(singleRs, /#\[cfg\(unix\)\]\s*mod\s+unix_impl\s*\{/, /#\[cfg\(windows\)\]\s*mod\s+windows_impl/);
  const unixTests = sliceBetween(unixMod, /#\[cfg\(test\)\]\s*mod\s+tests\s*\{/);

  assert.match(unixTests, /stale/i, '应包含 stale socket 单测');
  assert.match(
    unixTests,
    /(?:std::thread::spawn|thread::spawn|Barrier)/,
    'AC2 明确要求“并发与 stale socket 场景单测通过”，当前 unix_impl::tests 缺少多线程并发竞争单测'
  );
  assert.match(
    unixTests,
    /assert_eq!\s*\(\s*primaries\.load[\s\S]*1/,
    '并发竞争单测应断言仅唯一主实例胜出'
  );
  assert.match(
    unixTests,
    /assert!\s*\(\s*!sock_path\.exists\(\)/,
    '单测应断言停止监听后 socket 文件已删除'
  );
});

test('AC2c: 应用退出清理应覆盖 RunEvent::Exit，避免 Cmd+Q / Cmd+W / 系统退出残留 socket', () => {
  const libRs = readRel('src-tauri/src/lib.rs');
  const exitBlock = sliceBetween(libRs, /RunEvent::Exit/, /\}\s*\);/);
  assert.match(
    exitBlock,
    /single::stop_wake_listener\(\)/,
    'lib.rs 未在 tauri::RunEvent::Exit 中调用 single::stop_wake_listener()，非托盘/非自定义按钮退出（Cmd+Q/Cmd+W/AppleEvent）会残留 magpie-hud.sock'
  );
  assert.match(
    exitBlock,
    /VisibilityCoordinator[\s\S]*\.stop\(\)/,
    'RunEvent::Exit 应同步停止 VisibilityCoordinator 后台监控线程'
  );

  const singleRs = readRel('src-tauri/src/single.rs');
  const unixMod = sliceBetween(singleRs, /#\[cfg\(unix\)\]\s*mod\s+unix_impl\s*\{/, /#\[cfg\(windows\)\]\s*mod\s+windows_impl/);
  const stopAndJoin = sliceBetween(unixMod, /fn\s+stop_and_join\s*\(/, /enum\s+AcquireOutcome/);
  assert.match(stopAndJoin, /UnixStream::connect\(&self\.sock_path\)/, 'stop_and_join 应自连唤醒阻塞中的 accept()');
  assert.match(stopAndJoin, /thread\.join\(\)/, 'stop_and_join 应等待监听线程退出');
  assert.match(stopAndJoin, /fs::remove_file\(&self\.sock_path\)/, 'stop_and_join 应删除 socket 文件');
});

test('AC2d: 长路径回退 socket 路径应在冷启动与不同 TMPDIR 环境下保持主从一致', () => {
  const singleRs = readRel('src-tauri/src/single.rs');
  const unixMod = sliceBetween(singleRs, /#\[cfg\(unix\)\]\s*mod\s+unix_impl\s*\{/, /#\[cfg\(windows\)\]\s*mod\s+windows_impl/);
  const defaultPathsFn = sliceBetween(unixMod, /fn\s+default_paths\s*\(/, /fn\s+current_dir_uid|fn\s+fnv1a_64|fn\s+select_socket_path/);
  const selectFn = sliceBetween(unixMod, /fn\s+select_socket_path\s*\(/, /fn\s+send_wake_signal/);

  const usesProcessUid = /\bgetuid\b|\bgeteuid\b/.test(unixMod);
  const ensuresDirBeforeUid = /create_dir_all/.test(defaultPathsFn);
  assert.ok(
    usesProcessUid || ensuresDirBeforeUid,
    'default_paths() 在目录尚未创建前读取 current_dir_uid(&dir)，冷启动且无 TMPDIR 时主实例回退 /tmp(uid=0) 而二次启动读取新目录(真实 uid)，导致主从 socket 路径分裂唤醒失败'
  );

  assert.doesNotMatch(
    selectFn,
    /std::env::temp_dir\(\)/,
    'select_socket_path() 优先依赖易随启动来源变化的 std::env::temp_dir()（Finder 的 /var/folders/... 与 CLI/SSH 的 /tmp 不一致），应直接回退固定的 /tmp 短路径'
  );
  assert.match(
    selectFn,
    /PathBuf::from\("\/tmp"\)/,
    'select_socket_path() 超长回退路径应固定位于 /tmp 下'
  );
  const maxBytesMatch = unixMod.match(/const\s+MAX_SOCKET_PATH_BYTES:\s*usize\s*=\s*(\d+)/);
  assert.ok(maxBytesMatch && Number(maxBytesMatch[1]) <= 103, 'MAX_SOCKET_PATH_BYTES 必须小于 macOS sun_path 104 字节上限');

  const tryAcquireFn = sliceBetween(unixMod, /fn\s+try_acquire\s*\(/, /pub\(super\)\s+fn\s+acquire_or_wake/);
  assert.match(
    tryAcquireFn,
    /fallback\.lock[\s\S]*file\.try_lock\(\)/,
    'fallback lock 文件回退分支必须同样进入 file.try_lock() 互斥检查'
  );
});

test('AC3: macOS 托盘左右键交互分离且 Windows 保持原逻辑不变', () => {
  const libRs = readRel('src-tauri/src/lib.rs');
  const trayFn = sliceBetween(libRs, /fn\s+setup_tray\s*\(/, /#\[tauri::command\]/);

  assert.match(
    trayFn,
    /#\[cfg\(target_os\s*=\s*"macos"\)\]\s*let\s+tray_builder\s*=\s*tray_builder\.show_menu_on_left_click\(false\);/
  );
  assert.match(
    trayFn,
    /#\[cfg\(target_os\s*=\s*"macos"\)\]\s*toggle_main_window\(tray\.app_handle\(\)\);/
  );
  assert.match(
    trayFn,
    /#\[cfg\(not\(target_os\s*=\s*"macos"\)\)\]\s*show_main_window\(tray\.app_handle\(\)\);/
  );

  const showFn = sliceBetween(libRs, /fn\s+show_main_window\s*\(/, /fn\s+hide_main_window\s*\(/);
  assert.match(
    showFn,
    /#\[cfg\(target_os\s*=\s*"macos"\)\]\s*occlusion::activate_macos_app\(\);/
  );
});

test('AC4: macOS 原生 NSWindow.occlusionState 遮挡检测无权限弹窗 API 且消除 dead_code 告警条件', () => {
  const occlusionRs = readRel('src-tauri/src/occlusion.rs');
  const winmonRs = readRel('src-tauri/src/winmon.rs');
  const libRs = readRel('src-tauri/src/lib.rs');

  assert.match(occlusionRs, /c"occlusionState"/);
  assert.match(occlusionRs, /NS_WINDOW_OCCLUSION_STATE_VISIBLE:\s*usize\s*=\s*1\s*<<\s*1/);
  assert.match(occlusionRs, /#\[cfg\(any\(windows,\s*test\)\)\]\s*#\[derive[^\]]*\]\s*pub\s+struct\s+ScreenRect/);
  assert.match(occlusionRs, /#\[cfg\(any\(windows,\s*test\)\)\]\s*pub\s+fn\s+is_rect_covered/);
  assert.match(occlusionRs, /#\[cfg\(any\(windows,\s*test\)\)\]\s*pub\s+fn\s+is_target_covered_on_monitors/);
  assert.match(occlusionRs, /fn\s+macos_classification_prioritizes_hidden_over_occluded/);
  assert.match(occlusionRs, /is_ns_window_occluded\(std::ptr::null_mut\(\)\)/);

  assert.match(winmonRs, /#\[cfg\(windows\)\]\s*use\s+crate::occlusion::ScreenRect;/);
  assert.match(winmonRs, /#\[cfg\(windows\)\]\s*pub\s+fn\s+monitor_rects/);

  const sampleFn = sliceBetween(libRs, /fn\s+sample_and_apply\s*\(/, /fn\s+start_visibility_monitor\s*\(/);
  assert.match(sampleFn, /#\[cfg\(target_os\s*=\s*"macos"\)\]/);
  assert.match(sampleFn, /run_on_main_thread/);
  assert.match(sampleFn, /probe_macos_window_on_main/);
  assert.match(sampleFn, /recv_timeout\(Duration::from_millis\(150\)\)/);
  assert.match(sampleFn, /desktop_data::set_window_visibility/);

  const srcDir = path.join(ROOT, 'src-tauri', 'src');
  for (const name of fs.readdirSync(srcDir)) {
    if (!name.endsWith('.rs')) continue;
    const content = fs.readFileSync(path.join(srcDir, name), 'utf8');
    assert.doesNotMatch(
      content,
      /CGWindowListCopyWindowInfo|CGRequestScreenCaptureAccess|AXIsProcessTrusted|CGDisplayStream/,
      `${name} 不得调用会触发录屏或辅助功能权限弹窗的 macOS API`
    );
  }
});

test('AC5: 版本号与 Cargo.toml / tauri.conf.json / Cargo.lock / ui/*.html / README.md 完全一致', () => {
  const conf = JSON.parse(readRel('src-tauri/tauri.conf.json'));
  const expected = conf.version;
  assert.match(expected, /^\d+\.\d+\.\d+$/, `tauri.conf.json version 格式异常: ${expected}`);
  const [maj, min, pat] = expected.split('.').map(Number);
  assert.ok(maj > 1 || (maj === 1 && (min > 0 || pat >= 55)), `版本号应不低于 1.0.55，实际为 ${expected}`);
  assert.ok(conf.app.windows[0].title.includes(`V.${expected}`));

  for (const cargoRel of [
    'src-tauri/Cargo.toml',
    'crates/hud-core/Cargo.toml',
    'crates/hud-server/Cargo.toml',
    'crates/hud-embed/Cargo.toml',
  ]) {
    const text = readRel(cargoRel);
    const m = text.match(/^\s*version\s*=\s*"([^"]+)"/m);
    assert.ok(m, `${cargoRel} 缺少 version`);
    assert.equal(m[1], expected, `${cargoRel} 版本号应为 ${expected}`);
  }

  const lockText = readRel('Cargo.lock');
  for (const pkg of ['magpie-hud', 'magpie-hud-core', 'magpie-hud-embed', 'magpie-hud-server']) {
    const re = new RegExp(`name = "${pkg}"\\r?\\nversion = "${expected.replace(/\./g, '\\.')}"`);
    assert.match(lockText, re, `Cargo.lock 中 ${pkg} 版本应为 ${expected}`);
  }

  const indexHtml = readRel('ui/index.html');
  assert.ok(indexHtml.includes(`<title>Magpie HUD V.${expected}</title>`));
  assert.ok(indexHtml.includes(`id="app-version">V.${expected}</span>`));

  for (const htmlRel of ['ui/index.html', 'ui/details.html']) {
    const html = readRel(htmlRel);
    const assetPattern = /(?:href|src)="([^"?#]+)\?v=([^"]+)"/g;
    let match;
    let count = 0;
    while ((match = assetPattern.exec(html)) !== null) {
      count += 1;
      assert.equal(match[2], expected, `${htmlRel} 资源 ${match[1]} 版本应为 ${expected}`);
      assert.ok(fs.existsSync(path.join(ROOT, 'ui', match[1])), `缺少前端资源 ui/${match[1]}`);
    }
    assert.ok(count > 0, `${htmlRel} 缺少带 ?v= 的资源引用`);
  }

  const readme = readRel('README.md');
  assert.ok(readme.includes(`当前程序版本是 \`${expected}\``));
  assert.ok(readme.includes(`Magpie HUD V.${expected}`));
  assert.match(readme, /^2026-12-20\s*\|\s*1\.0\.55\s*\|/m);
  assert.match(readme, /LSUIElement.*Accessory/);
  assert.match(readme, /Unix Domain Socket/);
  assert.match(readme, /NSWindow\.occlusionState/);
  assert.match(readme, /\|\s*\[Feat_261220_1\]\(docs\/feat\/Feat_261220_1_macos体验补齐\.md\)\s*\|/);
  assert.ok(fs.existsSync(path.join(ROOT, 'LICENSE')));

  const syncOut = execFileSync(process.execPath, [path.join(ROOT, 'scripts', 'check_version_sync.mjs')], {
    cwd: ROOT,
    encoding: 'utf8',
  });
  const syncRe = new RegExp(`version-sync:\\s*OK\\s*\\(version=${expected.replace(/\./g, '\\.')}\\)`);
  assert.match(syncOut, syncRe, `check_version_sync.mjs 输出异常: ${syncOut}`);
});
