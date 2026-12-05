# 用量日志轮转与归档建议

`magpie-hud` 以只读方式消费 Magpie 写入的 `usage.jsonl`（默认位于 `~/.config/magpie/usage.jsonl`），不会修改、截断或删除上游日志文件。

## 大日志下的内置保护

1. **按日增量字节索引**：启动冷读（文件 > 1 MiB）以及单日、月份热力和详情查询均复用内存按日字节索引。索引只增量扫描新增字节，查询目标日期范围时直接定位对应字节区间，不再反复从文件头全量解析。
2. **履历末尾窗口预算**：会话请求履历默认读取日志末尾 `4 MiB` 并明确展示实际覆盖日期。可在配置 `config.json` 中设置 `historyScanMb`（范围 `1`–`64`，默认 `4`）放宽或收紧扫描预算。
3. **详情范围保护**：单次详情查询超过 20 万条请求时会返回可操作提示，要求缩小日期范围；分页视图与聚合均在后台完成，不向 WebView 传输全量明细。

## 建议的日常轮转/归档方式

当 `usage.jsonl` 增长至数百 MiB 或需要按月归档时，可在低峰期按月切分备份（Magpie HUD 的增量游标与按日索引会在检测到文件替换或截断时自动重置并重新对齐，无需手工清理缓存）：

### Windows (PowerShell)
```powershell
$log = "$env:USERPROFILE\.config\magpie\usage.jsonl"
$archiveDir = "$env:USERPROFILE\.config\magpie\archive"
New-Item -ItemType Directory -Path $archiveDir -Force | Out-Null
$stamp = Get-Date -Format "yyyy-MM"
Copy-Item $log "$archiveDir\usage-$stamp.jsonl"
Clear-Content $log
```

### macOS / Linux (logrotate 或 shell)
```bash
LOG="$HOME/.config/magpie/usage.jsonl"
ARCHIVE="$HOME/.config/magpie/archive/usage-$(date +%Y-%m).jsonl"
mkdir -p "$(dirname "$ARCHIVE")"
cp "$LOG" "$ARCHIVE" && : > "$LOG"
```

> 提示：轮转后若仍需查阅归档月份的历史统计，可在 `config.json` 中临时将 `usageJsonlPath` 指向对应归档文件。
