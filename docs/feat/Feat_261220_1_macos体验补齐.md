# Feat_261220_1 macos体验补齐

> 状态：测试中
> 推进方式：自适应
> 应用：magpie-hud
> 分支：refs/heads/feat/3005e46bba25/Feat_261220_1
> 合并目标：refs/heads/main
> 创建：2026-12-20　　关闭：-

## 1. 需求

### 1.1 背景
Magpie-HUD 在 Windows 上已完成托盘常驻、二次启动唤醒已有主窗、菜单栏显隐/菜单分离以及窗口遮挡省电联动等完整桌面体验，但 macOS 端仍存在 4 项专属体验缺口：
1. 启动后仍出现在 Dock 与应用切换器（Cmd+Tab）中，不符合纯菜单栏工具形态。
2. `single.rs` 在 Unix 平台仅用文件锁阻止多开，二次启动直接退出而不唤醒已运行实例主窗。
3. Tauri `TrayIconBuilder` 默认 `show_menu_on_left_click = true`，导致 macOS 左键点击状态栏图标时同时弹出菜单并触发显隐回调。
4. `occlusion.rs` 在非 Windows 平台仅检查 `is_visible`/`is_minimized`，缺少原生遮挡检测与省电联动；且 macOS 编译存在 `occlusion.rs` 与 `winmon.rs` 共 6 条 `dead_code` 告警。

来源：模块协作请求 `#3156`（`88a57f99-b28e-480b-b0df-46384d405454`，2026-12-20）。

### 1.2 目标
面向 macOS Apple Silicon 用户，在不改变 Windows 现有正常行为、不修改接口数据结构的前提下补齐纯菜单栏形态、二次启动唤醒、左右键交互分离与无权限弹窗遮挡省电联动，并完成版本递增与 macmini ARM64 真机验证。

首版包含范围：
- 纯菜单栏形态隐藏 Dock 图标（`LSUIElement = true` + `ActivationPolicy::Accessory`）。
- 保留配置目录 `magpie-hud.lock` 文件锁并增加本机 Unix Domain Socket 唤醒监听，二次启动通知主实例恢复并置前主窗后退出。
- macOS 菜单栏托盘左右键分离：左键切换主窗显示/隐藏（`show_menu_on_left_click(false)`），右键弹出菜单。
- macOS 原生窗口遮挡检测（主线程读取 `NSWindow.occlusionState` 并联动 `is_visible`/`is_minimized`，不触发录屏或辅助功能弹窗）接入现有 `VisibilityCoordinator` / `desktop_data::set_window_visibility` 后台省电链路，并清理 6 条 `dead_code` 告警。
- 递增 Patch 版本号至 `1.0.55`，同步更新 `Cargo.toml`、`tauri.conf.json`、`ui/*.html`、`Cargo.lock` 与 `README.md` 变更记录及 macOS 章节。
- 通过局域网 SSH 同步 Feat 工作树到 macmini 独立测试目录 `~/magpie-hud-macos-test`，完成 ARM64 单元测试、零告警 `cargo tauri build` 与真机行为验证，清理测试进程后保留 `.app` 供用户复测。

明确不做项：
- 不修改 Windows 现有正常行为与数据结构接口。
- 不触发录屏（Screen Recording）或辅助功能（Accessibility）系统权限弹窗。
- 不触碰主分支工作区及未提交文件，不推送远端，不自行合入 `main`。

### 1.3 验收标准
- [ ] macOS 上按纯菜单栏形态运行（`Info.plist` 含 `LSUIElement = true` 且运行时设为 `ActivationPolicy::Accessory`），不占 Dock 与应用切换器。
- [ ] 保留单实例文件锁并增加本机 Unix Domain Socket 唤醒机制；二次启动通知已有实例恢复并置前主窗后退出，退出时清理监听与 socket 文件，并发与 stale socket 场景单测通过。
- [ ] macOS 菜单栏左右键交互分离：左键切换主窗显示/隐藏且不弹出菜单，右键弹出菜单；Windows 托盘行为保持不变。
- [ ] macOS 接入原生 `NSWindow.occlusionState` 与最小化/隐藏联动的遮挡检测并触发后台省电（不申请录屏/辅助功能权限）；macOS 编译消除 `occlusion` 与 `winmon` 的全部 6 条 `dead_code` 告警。
- [ ] 按仓库规范同步递增 Patch 版本号至 `1.0.55` 并通过 `scripts/check_version_sync.mjs`；更新 `README.md` 变更记录、macOS 章节及 Feat 表格。
- [ ] Windows 端与 macmini ARM64 端全量单元测试通过；macmini `cargo tauri build` 零 `dead_code` 告警并完成真机启动、Dock 形态、二次唤醒、托盘配置与遮挡省电验证，清理测试进程后保留 `.app`。

### 1.4 初步路线
- **纯菜单栏形态**：新增 `src-tauri/Info.plist` 声明 `LSUIElement = true`（Tauri 打包自动合并至 `.app/Contents/Info.plist`），并在 `src-tauri/src/lib.rs` `setup` 中 `#[cfg(target_os = "macos")] app.set_activation_policy(tauri::ActivationPolicy::Accessory);`，兼顾 `.app` 双击与二进制直跑场景。
- **单实例 + Unix Socket 唤醒**：在 `src-tauri/src/single.rs` 保留 `magpie-hud.lock` 互斥锁，新增 `#[cfg(unix)]` 的 `unix_impl`（参考 `windows_impl` 结构）：以配置目录下 `magpie-hud.sock` 作为唤醒通道（路径字节数接近或超过 macOS `sun_path` 上限时回退 `/tmp` 下按 UID+路径哈希生成的短路径）；绑定前清理 stale socket 并设 `0o600` 权限；主线程执行 `on_wake` 恢复置前；退出时置位停止标志并自连唤醒 `accept()` 清理 socket。
- **托盘左右键分离**：在 `src-tauri/src/lib.rs` `setup_tray` 中 `#[cfg(target_os = "macos")]` 调用 `.show_menu_on_left_click(false)`，左键 `Up` 改为 `toggle_main_window`（可见且未最小化则隐藏，否则恢复置前）；`show_main_window` 在 macOS 额外调用 `NSApplication.sharedApplication.activateIgnoringOtherApps(true)` 确保 `Accessory` 模式下可置前聚焦。Windows 分支保持原逻辑不变。
- **原生遮挡检测与告警清理**：在 `src-tauri/src/occlusion.rs` 新增 `#[cfg(target_os = "macos")]` 的 `ns_window_is_occluded`（通过零新增依赖的 ObjC runtime 读取 `[ns_window occlusionState]` 是否含 `NSWindowOcclusionStateVisible = 1 << 1`），在 `VisibilityCoordinator::sample_and_apply` 中通过 `run_on_main_thread` + 带 150ms 超时的 `sync_channel` 安全采样，与 `is_visible`/`is_minimized` 组合返回 `Hidden`/`Occluded`/`Visible`，复用现有 `VisibilityTracker` 防抖与 `desktop_data::set_window_visibility` 省电逻辑。对仅 Windows 使用的 `ScreenRect` 及几何函数标注 `#[cfg(any(windows, test))]`，对 `winmon::monitor_rects` 及对应导入标注 `#[cfg(windows)]`。
- **影响面与风险**：所有行为改动均限定在 `#[cfg(target_os = "macos")]` / `#[cfg(unix)]` 路径及版本文档，不影响 Windows 与接口数据结构。风险点：`Accessory` 模式下 `window.set_focus()` 是否可靠置前、无边框窗口在 macOS 26 下的 `occlusionState` 返回值，以及 `Info.plist` 合并是否生效，均需在 macmini 真机实测确认。

**影响的流程图**：无

## 2. UI & 原型

不涉及 UI 与原型调整（无网页界面、样式或原型源文件改动；仅涉及 macOS 原生菜单栏/Dock 形态、托盘点击交互与窗口遮挡/唤醒行为）。

## 3. 开发任务

### 3.1 任务路线图

| 编号 | 任务 | 依赖 | 可并行 | 状态 |
| --- | --- | --- | --- | --- |
| T1 | 实现 macOS 纯菜单栏形态（`Info.plist` `LSUIElement` + `ActivationPolicy::Accessory`）与 `Accessory` 置前激活 | - | T2, T4 | 完成 |
| T2 | 实现 Unix 单实例文件锁 + Unix Domain Socket 唤醒监听及单元测试 | - | T1, T4 | 完成 |
| T3 | 实现 macOS 托盘左右键交互分离（左键切换显隐、右键弹菜单） | T1 | - | 完成 |
| T4 | 实现 macOS `NSWindow.occlusionState` 遮挡省电联动并清理 6 条 `dead_code` 告警 | - | T1, T2 | 完成 |
| T5 | 递增 Patch 版本号至 `1.0.55`，更新 `README.md` 与 `Cargo.lock` 并通过 `check_version_sync.mjs` | T1, T2, T3, T4 | - | 完成 |
| T6 | 运行 Windows 全量单测，同步 macmini 完成 ARM64 单测、零告警 `cargo tauri build` 与真机行为验证 | T5 | - | 完成 |

### 3.2 开发记录

### 2026-12-20 [T1–T6] 实现 4 项 macOS 专属体验补齐、版本递增与真机验证
- 方案：复用现有 `single.rs`、`occlusion.rs`、`winmon.rs`、`lib.rs` 及 `VisibilityCoordinator` / `desktop_data::set_window_visibility` 链路；新增 `src-tauri/Info.plist`（`LSUIElement = true`）；统一在 `occlusion.rs` 声明 `objc_getClass` / `sel_registerName` / `objc_msgSend`（`#[link(name = "objc")]`），零新增第三方 Cargo 依赖。流程图：无。
- 结果：
  - **T1 纯菜单栏形态**：新增 `src-tauri/Info.plist` 声明 `LSUIElement = true`；`lib.rs` `setup` 中 `#[cfg(target_os = "macos")] app.set_activation_policy(tauri::ActivationPolicy::Accessory);`；`show_main_window` 调用 `occlusion::activate_macos_app()`（`NSApplication.sharedApplication.activateIgnoringOtherApps(true)`）保障 `Accessory` 形态下可置前聚焦。
  - **T2 单实例 + Unix Socket 唤醒**：`single.rs` 新增 `unix_impl`，保留配置目录 `magpie-hud.lock` 互斥锁，绑定 `magpie-hud.sock`（权限 `0o600`，超 100 字节回退短路径 `/tmp/magpie-hud-<uid>-<hash>.sock`，绑定前清理 stale socket）；二次启动发送 `WAKE\n` 并重试 25×10ms；主线程回调 `show_main_window`；退出停止监听并清理 socket 文件；新增 2 项 Unix 单测。
  - **T3 托盘左右键交互分离**：`lib.rs` `setup_tray` 在 macOS 下设置 `.show_menu_on_left_click(false)`（已核对 `tray-icon 0.25.1` macOS 实现：左键不弹菜单、右键继续弹菜单）；左键 `Up` 改为 `toggle_main_window`（可见且未最小化则隐藏，否则恢复置前）；Windows 保持原行为不变。
  - **T4 原生遮挡检测与告警清理**：`occlusion.rs` 新增 `classify_macos_window`、`is_ns_window_occluded`（读 `[ns_window occlusionState]` 的 `NSWindowOcclusionStateVisible = 1 << 1`，无录屏/辅助功能弹窗）与 `probe_macos_window_on_main`；`VisibilityCoordinator::sample_and_apply` 通过 `run_on_main_thread` + 150ms 超时 `sync_channel` 安全采样并联动 `desktop_data::set_window_visibility` 后台省电；对仅 Windows/测试使用的 `ScreenRect` 及几何函数标 `#[cfg(any(windows, test))]`，对 `winmon::monitor_rects` 及对应导入标 `#[cfg(windows)]`；消除基线全部 6 条 `dead_code` 告警；新增 1 项 macOS 分类单测。
  - **T5 版本与文档**：同步递增 `src-tauri/Cargo.toml`、`crates/hud-core/Cargo.toml`、`crates/hud-server/Cargo.toml`、`src-tauri/tauri.conf.json`、`ui/index.html`、`ui/details.html`、`Cargo.lock` 与 `README.md` 至 `1.0.55`；`node scripts/check_version_sync.mjs` 输出 `version-sync: OK (version=1.0.55)`；`README.md` 同步更新 macOS 章节与 Feat 表。
  - **T6 开发自验与 macmini 真机验证**：
    - Windows 端：`node scripts/check_version_sync.mjs` 通过；`node tests/data-client-visibility.cjs` 通过；`cargo test --manifest-path src-tauri/Cargo.toml --lib` 22 passed / 0 failed；`cargo test -p magpie-hud-core` 198 passed / 0 failed / 1 ignored；`cargo test -p magpie-hud-server` 7 passed / 0 failed；零告警。
    - macmini 端（Apple Silicon `arm64`, macOS `26.5.2 (25F84)`, `~/magpie-hud-macos-test`）：`node scripts/check_version_sync.mjs` 通过；`cargo check --manifest-path src-tauri/Cargo.toml` 0 warnings（0 `dead_code`）；`cargo test --manifest-path src-tauri/Cargo.toml --lib` 25 passed / 0 failed（含新增 3 项 macOS/Unix 单测）；`cargo test -p magpie-hud-core` 199 passed / 0 failed / 1 ignored；`cargo test -p magpie-hud-server` 7 passed / 0 failed；`cargo tauri build --bundles app` 0 warnings，生成 `/Users/liukaizhong/magpie-hud-macos-test/target/release/bundle/macos/Magpie HUD.app`（6.38 MiB）。
    - 真机核验：`Info.plist` 含 `LSUIElement => true`、`CFBundleShortVersionString => 1.0.55`、`LSMinimumSystemVersion => 11.0`；`lipo -verify_arch arm64` 通过；`nm -u` 无 `CGWindowListCopyWindowInfo`/`AXUIElement`/`CGRequestScreenCaptureAccess`/`SCShareableContent` 隐私弹窗符号；`strings` 确认含 `occlusionState`、`activateIgnoringOtherApps:`、`magpie-hud.sock`、`magpie-hud.lock`；直跑及 `open -a` 启动均报告 `ApplicationType = "UIElement"` 且不在 `lsappinfo visibleProcessList`；`magpie-hud.sock` 权限为 `srw-------`（`0600`）；二次启动退出码 `0`、`RUNNING_COUNT=1`、直接 `WAKE\n` 探测成功；空闲采样 `1.6% CPU` / `105536 KB RSS`；测试进程已全部清理（`NO_MAGPIE_HUD_RUNNING`），`.app` 已保留供用户复测。
  - **遗留待人工复测**：实际鼠标左/右键点击菜单栏图标视觉与交互、二次唤醒窗口置前观感、全屏窗口遮挡后台降频实机体感（独立测试后通过 `§4.2` 确认）。

## 4. 测试记录

## 5. 发布说明
