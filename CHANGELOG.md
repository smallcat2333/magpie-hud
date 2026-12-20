# Changelog

本文件记录项目通过 Feat 关闭收口沉淀的面向用户变更摘要，由 `fc-feat-5-close` 维护。

## [2026-12-21] Feat_261220_1 macos体验补齐
- macOS 支持纯菜单栏运行形态（`LSUIElement` / `Accessory`），启动后不再占用 Dock 与 `Cmd+Tab` 应用切换器。
- macOS/Unix 保留单实例文件锁并新增本机 Unix Domain Socket 唤醒，二次启动直接恢复并置前已有主窗，正常退出（含 `Cmd+Q`）自动清理通信文件。
- macOS 菜单栏图标支持左键切换主窗显隐、右键弹出菜单，Windows 托盘交互保持不变。
- 接入无系统权限弹窗的 macOS 原生 `NSWindow.occlusionState` 窗口遮挡省电联动，并消除 macOS 编译期 6 条 `dead_code` 告警。
- 同步递增版本号至 `1.0.55` 并更新 `README.md` macOS 说明与变更记录。
