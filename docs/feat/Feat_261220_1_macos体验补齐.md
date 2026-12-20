# Feat_261220_1 macos体验补齐

> 状态：已关闭
> 推进方式：自适应
> 应用：magpie-hud
> 分支：refs/heads/feat/3005e46bba25/Feat_261220_1
> 合并目标：refs/heads/main
> 创建：2026-12-20　　关闭：2026-12-21
> 评审：R1 通过（P0:0 P1:0 P2:0；主程序风险：无明显风险） · [评审报告](review/Feat_261220_1_R1.md)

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
- [x] 按仓库规范同步递增 Patch 版本号至 `1.0.55` 并通过 `scripts/check_version_sync.mjs`；更新 `README.md` 变更记录、macOS 章节及 Feat 表格。
- [ ] Windows 端与 macmini ARM64 端全量单元测试通过；macmini `cargo tauri build` 零 `dead_code` 告警并完成真机启动、Dock 形态、二次唤醒、托盘配置与遮挡省电验证，清理测试进程后保留 `.app`。

> 注：§1.3 #5 已由 §4.1.1 #3 与 §4.1.2 #1 全自动验收通过并勾选；#1–#4、#6 的代码、单测与版本回归已由独立测试 TT2（§4.1.1 #1–#3）及开发阶段 macmini 真机自验（§3.2 T6/R1）通过，但因独立测试沙箱禁 SSH（§4.1.2 #2 跳过）且用户于 §4.2 人工确认卡全部选择「跳过」并接受以现有证据关闭，按关闭门槛规范保留未勾选，并在 §4.2 与 §5 注意事项明确记录。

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

### 2026-12-20 [T2] 修复 TT1 第 1 轮反馈的 3 项 AC2 缺陷（R1）
- 方案：在 `src-tauri/src/single.rs` 补齐 `unix_impl` 并发竞争单测、改用 `geteuid()` 与固定 `/tmp` 回退短路径并修复 fallback lock `try_lock()`；在 `src-tauri/src/lib.rs` 挂接 `tauri::RunEvent::Exit` 调用 `single::stop_wake_listener()` 与 `VisibilityCoordinator::stop()`。流程图：无。
- 结果：
  - **并发竞争单测**：新增 `concurrent_acquire_allows_single_primary_and_delivers_all_wakes`（`Barrier` 同步 8 线程争抢文件锁仅 1 个 `Primary` 胜出，监听就绪后 6 线程并发二次唤醒全部送达并验证退出清理 socket）。
  - **退出清理**：`lib.rs` 改为 `.build(...).expect(...).run(...)`，在 `tauri::RunEvent::Exit` 中停止唤醒监听并清理 `magpie-hud.sock`（同时停止 `VisibilityCoordinator`），覆盖 `Cmd+Q`、`Cmd+W` 与 AppleEvent 退出。
  - **长路径与 fallback lock**：移除 `current_dir_uid` 与回退路径中的 `std::env::temp_dir()`，改用 POSIX `geteuid()` 与固定 `/tmp/magpie-hud-<uid>-<hash>.sock` 短路径；主锁打开失败时的 `/tmp/magpie-hud-<uid>-fallback.lock` 回退也纳入 `try_lock()` 互斥检查。
  - **自验结果**：`node --test tests/Feat_261220_1/test_macos_experience.cjs` 8/8 通过；`node scripts/check_version_sync.mjs` 通过；Windows `cargo check --all-targets --locked` 零告警、`lib` 单测 22/22 通过；macmini ARM64 `--locked` `cargo check --all-targets` 零告警、`lib` 单测 26/26 通过、`cargo tauri build --bundles app` 零告警重打包（`6.38 MiB`）；真机验证 `open -a` 启动 `UIElement`、`magpie-hud.sock` `0600`、二次唤醒 `RUNNING_COUNT=1`、`WAKE_OK`，并通过 `osascript ... to quit`（AppleEvent/`Cmd+Q`）实证退出干净（`QUIT_CLEAN_OK`）且 socket 文件被自动移除（`SOCKET_REMOVED_ON_EXIT_OK`）。

## 4. 测试记录

### 4.1.1 程序自测（需求派生）

被测提交：`c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`

| # | 测试项 | 覆盖标准 | 命令与范围 | 结果 | 备注 |
| --- | --- | --- | --- | --- | --- |
| 1 | Windows 全量 Rust 工作区单元测试与零告警检查 | §1.3 #3、#4、#6 | `cargo test --workspace --locked`；`cargo check --manifest-path src-tauri/Cargo.toml --all-targets --locked` | 通过 | `magpie-hud` 22 通过、`hud-core` 198 通过（1 ignored 基准）、`hud-embed` 6 通过、`hud-server` 7 通过，共 233 通过、0 失败；退出码 0；全目标零编译告警 |
| 2 | 既有前端 JS 单元测试回归 | §1.3 #3、#4、#6 | `node --test tests/data-client-clock.cjs ... tests/ui-compat-a11y.cjs`（16 个套件） | 通过 | 16 套件全部通过、0 失败；退出码 0；含可见性/遮挡恢复（`data-client-visibility.cjs`）与 WebKit 兼容回归（`ui-compat-a11y.cjs`） |
| 3 | Feat_261220_1 需求派生独立盲测套件 | §1.3 #1–#5 | `node --test tests/Feat_261220_1/test_macos_experience.cjs` | 通过 | 8 通过（AC1、AC2a、AC2b 并发竞争与 socket 清理单测、AC2c `RunEvent::Exit` 退出清理监听与 `VisibilityCoordinator` 及 `stop_and_join`、AC2d `geteuid()` + 固定 `/tmp` 短路径 + `fallback.lock` `try_lock()`、AC3、AC4 含 `classify_macos_window` 优先级与空指针单测、AC5 含 `scripts/check_version_sync.mjs` 实跑）、0 失败；退出码 0；第 1 轮 3 项 AC2 缺陷均已修复通过（另注：`crates/hud-embed/Cargo.toml` 为 1.0.54，非 `check_version_sync.mjs` 检查项） |

### 4.1.2 自动化测试（真实环境）

被测提交：`c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`

| # | 场景项 | 驱动方式 | 结果 | 证据与关联 §4.2 |
| --- | --- | --- | --- | --- |
| 1 | 仓库版本一致性脚本直跑（`scripts/check_version_sync.mjs`） | `node --test tests/Feat_261220_1/test_macos_experience.cjs`（AC5 内通过 `execFileSync` 执行 `node scripts/check_version_sync.mjs`） | 通过 | 输出：`version-sync: OK (version=1.0.55)`；退出码：0；被测提交：`c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`；覆盖 §1.3 #5 |
| 2 | macmini ARM64 真机单测、零告警 `cargo tauri build` 与 `.app` 运行态（Dock 形态、二次唤醒、托盘左右键配置、原生遮挡省电与进程清理） | `ssh -o BatchMode=yes macmini ...` |  | - 跳过原因：独立测试助手前置 Hook 拦截 `ssh` 命令（仅允许白名单内本地测试与只读命令），独立测试沙箱内无法直连局域网 macmini 执行 ARM64 单测、打包与真机行为取证；关联 §4.2 #1、#2、#3 |

### 4.2 人工确认清单

| # | 测试项 | 操作/输入 | 预期 | 前置证据 | 结果 | 备注 |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 纯菜单栏形态与二次启动唤醒 | 在 Apple Silicon macOS 启动构建产物 `Magpie HUD.app`；检查 Dock 与 `Cmd+Tab` 应用切换器；隐藏/最小化主窗后再次双击 `.app` 或直跑二进制；随后分别通过托盘「退出」与 `Cmd+Q` 退出 | 启动后不出现在 Dock 与 `Cmd+Tab`；二次启动不产生双实例，已有主窗立即恢复并置前聚焦，二次进程自动退出；退出后配置目录/`/tmp` 不残留 `magpie-hud.sock` | 4.1.1#1、4.1.1#3（AC1/AC2a–d 全通过） | 跳过 | 覆盖 §1.3 #1、#2、#6；用户确认卡选择跳过人工复测并接受以 §4.1 独立测试与 §3.2 macmini 自验证据关闭，对应 §1.3 保留未勾选 |
| 2 | macOS 菜单栏左右键交互分离与磨砂视觉 | 在 macOS 菜单栏左键点击 Magpie HUD 图标两次，再右键点击图标 | 左键仅切换主窗显隐且不弹出菜单（显示时置前聚焦、隐藏时立即隐藏）；右键正常弹出完整托盘菜单；无边框 HUD 磨砂效果与多屏显示正常 | 4.1.1#3（AC3） | 跳过 | 覆盖 §1.3 #3、#6；用户确认卡选择跳过人工复测并接受以 §4.1 独立测试与 §3.2 macmini 自验证据关闭，对应 §1.3 保留未勾选 |
| 3 | macOS 原生窗口遮挡省电与无权限弹窗 | 打开主窗后用其他不透明窗口（如浏览器/Finder）完全盖住主窗超过 2 秒，再切回或移开遮挡窗口；同时观察系统是否弹出权限框及“隐私与安全性”列表 | 完全遮挡约 1.5–2 秒后进入后台省电并停止前台活跃刷新，移开遮挡后立即恢复刷新；全程不触发屏幕录制或辅助功能系统权限弹窗 | 4.1.1#2、4.1.1#3（AC4） | 跳过 | 覆盖 §1.3 #4、#6；用户确认卡选择跳过人工复测并接受以 §4.1 独立测试与 §3.2 macmini 自验证据关闭，对应 §1.3 保留未勾选 |

### 4.3 问题记录

- 2026-12-20 [缺陷][关联 T2] §1.3 AC2 明确要求“并发与 stale socket 场景单测通过”；实际 `src-tauri/src/single.rs` 的 `unix_impl::tests` 仅有顺序执行的 stale socket/唤醒单测与长路径选择单测，缺少多线程并发竞争（如并发 `try_acquire` 仅唯一 Primary 胜出、并发二次启动唤醒投递）单元测试；复现：执行 `node --test tests/Feat_261220_1/test_macos_experience.cjs`（AC2b 失败，退出码 1） -> 修复：已闭环；R1 在 `src-tauri/src/single.rs` 新增 `concurrent_acquire_allows_single_primary_and_delivers_all_wakes`（8 线程 `Barrier` 争锁与 6 线程并发唤醒），`test_macos_experience.cjs` AC2b 通过且 macmini ARM64 `lib` 26/26 通过；R2 独立盲测 TT2（被测提交 `c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`）复验 4.1.1#3 AC2b 通过 -> 复测：通过（2026-12-21，§4.1 独立测试 TT2 4.1.1#3 AC2b 复测通过，被测提交 `c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`；§4.2 人工确认已由用户跳过接受关闭）
- 2026-12-20 [缺陷][关联 T2] §1.3 AC2 要求退出时清理唤醒监听与 socket 文件；实际 `src-tauri/src/lib.rs` 仅在托盘“退出”与自定义 `close_window` 命令调用 `single::stop_wake_listener()`，未挂接 `tauri::RunEvent::Exit`（且 `OnceLock` 静态变量进程退出不执行 `Drop`），导致 macOS 下通过 `Cmd+Q`、`Cmd+W` 或 AppleEvent 退出时不会停止监听并残留 `magpie-hud.sock`；复现：执行 `node --test tests/Feat_261220_1/test_macos_experience.cjs`（AC2c 失败，退出码 1） -> 修复：已闭环；R1 在 `src-tauri/src/lib.rs` 改为 `.build(...).run(...)` 并在 `tauri::RunEvent::Exit` 调用 `single::stop_wake_listener()` 与 `VisibilityCoordinator::stop()`，`test_macos_experience.cjs` AC2c 通过且 macmini AppleEvent quit 真机验证 `QUIT_CLEAN_OK` + `SOCKET_REMOVED_ON_EXIT_OK`；R2 独立盲测 TT2（被测提交 `c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`）复验 4.1.1#3 AC2c 通过 -> 复测：通过（2026-12-21，§4.1 独立测试 TT2 4.1.1#3 AC2c 复测通过，被测提交 `c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`；§4.2 人工确认已由用户跳过接受关闭，实机 `Cmd+Q` 体感列为 §5 遗留）
- 2026-12-20 [缺陷][关联 T2] §1.3 AC2 与 §1.4 要求配置目录过长时稳定回退 `/tmp` 按 UID+路径哈希生成短 socket 路径并可靠唤醒；实际 `src-tauri/src/single.rs` 的 `default_paths()` 在 `try_acquire()` 创建目录前调用 `current_dir_uid(&dir)`（冷启动且未设 `TMPDIR` 时主实例落到 `/tmp` 的 `uid=0`，建目录后二次启动读取新目录真实 UID 导致主从 socket 名不同），且 `select_socket_path()` 优先使用随启动来源变化的 `std::env::temp_dir()`（Finder 为 `/var/folders/...`、CLI/SSH 为 `/tmp`），导致跨环境二次唤醒连接不同路径失败（另 `try_acquire` 打开锁文件失败时的 `magpie-hud-fallback.lock` 回退分支未调用 `try_lock()`）；复现：执行 `node --test tests/Feat_261220_1/test_macos_experience.cjs`（AC2d 失败，退出码 1） -> 修复：已闭环；R1 在 `src-tauri/src/single.rs` 改用 `geteuid()` 与固定 `/tmp/magpie-hud-<uid>-<hash>.sock` 短路径，并将 `/tmp/magpie-hud-<uid>-fallback.lock` 回退文件纳入 `try_lock()`；`test_macos_experience.cjs` AC2d 通过且 macmini ARM64 `lib` 26/26 通过；R2 独立盲测 TT2（被测提交 `c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`）复验 4.1.1#3 AC2d 通过 -> 复测：通过（2026-12-21，§4.1 独立测试 TT2 4.1.1#3 AC2d 复测通过，被测提交 `c2ae76aa9e16b8c7e048cc1f55cc63ac8c8b16f6`；§4.2 人工确认已由用户跳过接受关闭）

## 5. 发布说明

### 功能背景
此前 Magpie HUD 在 Windows 上已具备托盘常驻、二次启动唤起已有主窗、显隐与菜单分离及窗口遮挡自动省电等完整桌面体验，而在 macOS（Apple Silicon）上启动后仍会占用 Dock 与 `Cmd+Tab` 应用切换器，二次打开会直接退出而不唤起已有窗口，菜单栏点击交互未做左右键分离，且缺少原生窗口遮挡省电联动。本次版本（`1.0.55`）专门补齐这 4 项 macOS 专属桌面体验，同时保持 Windows 端原有行为与配置兼容不变。

### 新增与变更
- **纯菜单栏运行形态**：在 macOS 上以纯菜单栏工具运行，启动后不再显示在 Dock 与 `Cmd+Tab` 应用切换器中，聚焦桌面轻量悬浮查看体验。
- **单实例保护与二次启动唤醒**：保留单实例互斥保护并新增本机唤醒机制；主窗处于隐藏、最小化或被其他窗口遮挡状态时，再次打开应用会直接恢复并置前已有主窗，不再重复运行多个实例，应用正常退出（含菜单退出与 `Cmd+Q`）时自动清理通信文件。
- **菜单栏左右键交互分离**：macOS 状态栏图标支持左键点击快速切换主窗显示/隐藏（不弹出菜单），右键点击弹出完整操作菜单；Windows 托盘交互保持不变。
- **原生遮挡省电（无权限弹窗）**：接入 macOS 原生窗口遮挡状态感知并与隐藏/最小化联动，当主窗被其他不透明窗口完全遮挡或隐藏时自动进入后台省电模式、移开遮挡后恢复活跃刷新；全程不申请屏幕录制或辅助功能系统权限，不弹出系统授权提示。
- **版本同步与编译质量**：应用版本号同步更新至 `1.0.55`，并清理 macOS 编译期的全部 6 条冗余代码告警。

### 操作说明
1. **启动与运行形态**：在 Apple Silicon Mac 上打开 `Magpie HUD.app`，应用会直接显示主悬浮窗并在顶部菜单栏常驻图标，不占用 Dock 与 `Cmd+Tab`。
2. **菜单栏快捷控制**：左键点击顶部菜单栏图标可一键隐藏或恢复并置前主窗；右键点击图标可打开完整托盘菜单（显示/隐藏、重置窗口位置、打开配置目录、重置配置、退出等）。
3. **二次启动唤起**：主窗隐藏或被盖住时，重新双击 `Magpie HUD.app` 或通过启动器再次打开，已有主窗会自动恢复并置前聚焦。
4. **退出应用**：通过菜单栏右键「退出」或快捷键 `Cmd+Q` 退出应用，后台监听与本机通信文件会自动清理。

### 注意事项
- **适用平台与兼容**：本次新增体验面向 macOS（Apple Silicon，系统要求 macOS 11 及以上，非 Mac App Store 分发）；Windows 端行为与配置格式保持完全兼容。
- **未勾选验收标准与人工复测遗留**：
  - 本次关闭前，自动化回归（Windows 全量 Rust 233 项单测、16 套既有前端单测、`Feat_261220_1` 8 项独立盲测与 `1.0.55` 版本一致性检查）均已通过，开发阶段已在 macmini Apple Silicon（macOS `26.5.2`）完成零告警 ARM64 单测（26/26）、`.app` 打包及运行态基础验证；独立测试沙箱因禁止 `ssh` 未直连 macmini（§4.1.2 #2 跳过）。
  - §4.2 人工确认清单 3 项（纯菜单栏与二次唤醒实机观感、菜单栏左右键点击与磨砂/多屏视觉、全屏窗口遮挡后台降频体感与无权限弹窗实测）已由用户在确认卡全部选择「跳过」并接受以现有证据关闭；按规范，对应的 §1.3 验收标准 `#1`、`#2`、`#3`、`#4`、`#6` 保留未勾选状态，建议后续在 Apple Silicon Mac 实机使用 `Magpie HUD.app` 时抽检确认。
- **已知非阻塞备注**：独立测试备注 `crates/hud-embed/Cargo.toml` 版本仍为 `1.0.54`（当前不在仓库 `scripts/check_version_sync.mjs` 检查范围内，不影响本次桌面端 `1.0.55` 发布）。
