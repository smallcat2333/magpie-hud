//! 当日日志的会话聚合、真实请求状态与统计快照；不读取凭据或推测账号冷却时间。

use chrono::{DateTime, Local, NaiveDate, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

/// 固定日志槽；没有真实时间时显示明确占位。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Note {
    pub time: String,
    pub kind: String,
    pub text: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// 实时推送给前端的快照中保留的最近非活跃会话上限（全部活跃会话另行完整保留）。
pub const SNAPSHOT_RECENT_SESSION_CAP: usize = 30;

/// 本地当日的一个小时段，金额未知与真实零值分别表达。
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HourlyStats {
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// 该小时只记录了部分观测区间，不能当作完整小时账单。
    #[serde(default, skip_serializing_if = "is_false")]
    pub cost_partial: bool,
}

/// 当日统计。费用来自 Magpie 按模型价格算出的美元金额，不是日志里的 Credits；速度按有效生成时间加权。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DailyStats {
    pub requests: u64,
    pub tokens: u64,
    /// Magpie `/v1/magpie/usage?period=today` 的美元费用；未取到时为 None，不拿 Credits 代替。
    pub cost: Option<f64>,
    /// 已计入费用的请求数；与 unpriced 一起说明覆盖范围。
    pub priced_requests: u64,
    /// Magpie 明确未定价、因此没有计入 cost 的请求数。
    pub unpriced_requests: u64,
    pub credits: Option<f64>,
    pub credited_requests: u64,
    pub output_tokens: u64,
    pub generation_ms: f64,
    pub speed_samples: u64,
    pub tokens_per_second: Option<f64>,
    /// 已完成请求的缓存命中率，cache_read / (in + cache_read)，0 到 1。分母为 0 时未知。
    pub cache_hit_rate: Option<f64>,
    /// 缓存命中加权分子与分母。前端按所选身份重新相加，不能对比率取平均。
    pub cache_read_tokens: u64,
    pub cache_denominator_tokens: u64,
    /// 已定价请求的平均费用。全部未定价、费用未知或没有已定价请求时为 None。
    pub cost_per_call: Option<f64>,
    /// 按本地请求开始时间分为 24 段，与当日 Token 采用同一口径。
    pub hourly: [HourlyStats; 24],
}

impl DailyStats {
    /// 将一个完成请求计入统计；路由分类器调用在入口处排除，不重复累计。
    /// `handed_on` 中间尝试的 Token 仍按实际计费累计，但不再重复计入最终调用次数，
    /// 与模型分布图和请求履历保持一致的请求数口径；`cache_write` 不额外叠加到总 Token。
    fn add(&mut self, record: &Record) {
        if !record.handed_on {
            self.requests += 1;
        }
        self.tokens += record.tokens;
        self.hourly[record.hour].tokens = self.hourly[record.hour]
            .tokens
            .saturating_add(record.tokens);
        let denominator = record.input.saturating_add(record.cache_read);
        if !record.cache_unknown && denominator > 0 {
            self.cache_read_tokens = self.cache_read_tokens.saturating_add(record.cache_read);
            self.cache_denominator_tokens =
                self.cache_denominator_tokens.saturating_add(denominator);
            self.cache_hit_rate =
                Some(self.cache_read_tokens as f64 / self.cache_denominator_tokens as f64);
        }
        if let Some(credits) = record.credits {
            self.credits = Some(self.credits.unwrap_or(0.0) + credits);
            self.credited_requests += 1;
        }
        if let Some(duration) = record.speed_duration() {
            self.output_tokens += record.output;
            self.generation_ms += duration;
            self.speed_samples += 1;
            self.tokens_per_second = Some(self.output_tokens as f64 * 1000.0 / self.generation_ms);
        }
    }
}

/// 单条速度样本可信的上限。生成窗口不足 1 秒还超过它，是首字时间被戳到请求末尾的假样本。
pub(crate) const MAX_TRUSTED_TPS: f64 = 2000.0;
/// 生成窗口达到这个长度时按实测保留，不再用速度上限筛选。
const MIN_TRUSTED_WINDOW_MS: f64 = 1000.0;

/// 生成窗口能否用于速度统计。窗口被记成接近零时，输出 / 窗口会算出每秒数千到数十万 token，
/// 这种样本不进入任何速度合计的分子和分母。
pub(crate) fn trustworthy_speed(output: u64, generation_ms: f64) -> bool {
    generation_ms.is_finite()
        && generation_ms > 0.0
        && (generation_ms >= MIN_TRUSTED_WINDOW_MS
            || output as f64 * 1000.0 / generation_ms <= MAX_TRUSTED_TPS)
}

/// 一次已完成的外部记录，仅保留展示和聚合所需字段。
#[derive(Clone, Debug)]
struct Record {
    identity: String,
    route_id: Option<i64>,
    /// 子 Agent 身份。根会话请求为空；不读取正文，只用于归属与上轮指标。
    subagent: String,
    timestamp_ms: i64,
    day: NaiveDate,
    hour: usize,
    sequence: u64,
    time: String,
    session: String,
    agent: String,
    /// 网关调用方密钥身份。只来自日志 callerKeyId / callerKeyName，不是供应商账号。
    caller_key_id: String,
    caller_key_name: String,
    request: String,
    account: String,
    /// 日志 model（发送模型）。响应报告模型见 served，不在这里互相覆盖。
    model: String,
    served: Option<String>,
    /// 管理员或设备来源标签。有 callerKeyId 时不替代密钥分组。
    via: String,
    provider: String,
    handed_on: bool,
    effort: String,
    status: Option<u16>,
    error: Option<String>,
    tries: u64,
    tokens: u64,
    /// in/out 字段均有效时 Token 合计可知，真实 0 不视为缺失。
    tokens_known: bool,
    /// 输出字段有效时可以参与 TPS 加权分子。
    output_known: bool,
    input: u64,
    cache_read: u64,
    /// 上游标记缓存用量未知时，不将输入计入缓存命中率的分母。
    cache_unknown: bool,
    output: u64,
    duration_ms: Option<f64>,
    ttft_ms: Option<f64>,
    cache_hit_percent: Option<f64>,
    generation_ms: Option<f64>,
    credits: Option<f64>,
    /// 本地直采（不经过 Magpie 网关）的记录标记，如 Antigravity Desktop / CLI。
    local_source: bool,
    /// 响应停止原因（如 tool_calls / tool_use / end_turn / stop / completed），用于无显式轮次时的任务切分。
    stop: String,
    /// 显式用户输入轮次序号（Antigravity transcript.jsonl 的 USER_INPUT 序号）。
    turn: Option<i64>,
    /// 该轮用户输入开始时间戳（毫秒），用于计算墙钟单任务耗时。
    turn_start_ms: Option<i64>,
}

impl Record {
    /// 明确的 2xx 才算成功；取消和缺失状态不冒充成功。
    fn success(&self) -> bool {
        self.status
            .is_some_and(|status| (200..300).contains(&status))
    }

    /// 可用于速度合计的生成时长。不可信的样本返回 None，分子分母都不计入。
    fn speed_duration(&self) -> Option<f64> {
        let duration = self.generation_ms?;
        (self.success() && trustworthy_speed(self.output, duration)).then_some(duration)
    }

    /// 区分调用方取消和服务失败，防止把 499 变成账号冷却。
    /// 已完成卡片优先显示响应报告模型；没有 served 时仍显示发送模型。
    fn shown_model(&self) -> &str {
        self.served
            .as_deref()
            .filter(|served| !served.is_empty())
            .unwrap_or(self.model.as_str())
    }

    fn outcome(&self) -> &'static str {
        if self.success() {
            "success"
        } else if self.status == Some(499) {
            "cancelled"
        } else if self.status.is_some() {
            "failed"
        } else {
            "unknown"
        }
    }

    /// 日志的 t 是请求开始时间，ms 是本请求耗时；完成时刻为二者之和。
    /// 不随轮询变化，刷新不会给已结束的卡续期。
    fn updated_at(&self) -> Option<String> {
        // 只用有限的非负耗时；超大值饱和转换，不截断成 24 小时。
        let duration = self
            .duration_ms
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .map(|ms| {
                if ms >= i64::MAX as f64 {
                    i64::MAX
                } else {
                    ms as i64
                }
            })
            .unwrap_or(0);
        let finished = self.timestamp_ms.saturating_add(duration);
        DateTime::from_timestamp_millis(finished)
            .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    }

    /// 输出带原始状态码的简短中文说明，不虚构重试间隔。
    fn detail(&self, recovered: bool) -> String {
        match self.outcome() {
            "success" if self.tries > 1 => format!("重试 {} 次后完成", self.tries - 1),
            "success" if recovered => "后续请求成功 · 已恢复".into(),
            "success" => "请求已完成".into(),
            "cancelled" => "请求已取消 · 不是账号冷却".into(),
            "failed" => format!("失败 HTTP {} · 恢复时间未记录", self.status.unwrap()),
            _ => "日志未提供请求状态".into(),
        }
    }

    /// 第一行展示请求本身，包含失败原因；第二行在会话快照中补充恢复依据。
    fn note(&self, recovered: bool) -> Note {
        let kind = match self.outcome() {
            "success" => {
                if recovered || self.tries > 1 {
                    "恢复"
                } else {
                    "完成"
                }
            }
            "cancelled" => "取消",
            "failed" => "失败",
            _ => "状态",
        };
        let mut text = format!(
            "{} ({}) · {} · {}",
            self.account,
            self.shown_model(),
            self.effort,
            self.detail(recovered)
        );
        if let Some(duration) = self.duration_ms {
            text.push_str(&format!(" · {:.1}s", duration / 1000.0));
        }
        if self.tokens > 0 {
            text.push_str(&format!(" · {:.1}k token", self.tokens as f64 / 1000.0));
        }
        if let Some(ttft) = self.ttft_ms {
            text.push_str(&format!(" · {:.1}s 后首响", ttft / 1000.0));
        }
        if let Some(hit) = self.cache_hit_percent {
            text.push_str(&format!(" · 缓存命中率 {:.1}%（估算）", hit));
        }
        if let Some(error) = &self.error {
            text.push_str(&format!(" · {error}"));
        }
        Note {
            time: self.time.clone(),
            kind: kind.into(),
            text,
        }
    }
}

/// 每个真实账号的两行路由块；恢复只根据已记录失败后的成功或 tries 判定。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RouteCard {
    pub id: String,
    pub session_id: String,
    pub session_label: String,
    /// 履历查询用的原始会话 ID。完成卡与展示 ID 相同（省略）；实时卡在
    /// trace 原始会话与展示会话不同时给出，避免别名归并后丢掉请求归属。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_session: Option<String>,
    pub account: String,
    pub model: String,
    /// 响应报告模型。完成卡的 model 在有 served 时与它对齐，发送模型仍留在统计分组。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served: Option<String>,
    pub provider: String,
    pub effort: String,
    pub state: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub time: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub current: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_second: Option<f64>,
    /// 进行中请求的实时输出速度（网关估算 Token ÷ 正文时长）；完成或无数据时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_tokens_per_second: Option<f64>,
    /// 进行中请求已输出的估算 Token（网关 estTok）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub metrics_are_previous: bool,
    /// 子 Agent 请求身份。根会话请求为 None；前端用它挂到父会话下方。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    /// 不含正文的通用标签。缺省时前端用「子 Agent」加短 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_label: Option<String>,
    /// 实际命中的组链，从父组到子组，不含最终模型。只有实时 trace 的选中尝试
    /// 能确定；日志与无法唯一判定时为空，不用候选全集拼链。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_groups: Vec<String>,
    /// 最近真实请求活动时刻（RFC3339 UTC）。活跃卡随进度推进；完成卡固定为
    /// 真实完成时刻，刷新不会续期。旧快照与无法确定时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub note: Note,
}

/// 会话的路由块、最新两行说明和当日统计，前端可无需再次读文件直接切换。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SessionView {
    pub id: String,
    pub label: String,
    pub timestamp_ms: i64,
    pub latest_sequence: u64,
    pub agent: String,
    pub request: String,
    pub routes: Vec<RouteCard>,
    /// 当前正在跑的子 Agent 请求。已完成的子请求不在这里，也不进 routes。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<RouteCard>,
    /// 每个子 Agent 最近一次已完成请求行。前端只在当前选中会话里与进行中行按子 ID 合并。
    #[serde(
        default,
        rename = "completedSubagents",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub completed_subagents: Vec<RouteCard>,
    /// 每个子 Agent 最近一次已完成记录，供进行中行引用上轮指标；不发给前端。
    #[serde(skip)]
    pub subagent_history: HashMap<String, RouteCard>,
    /// 根请求与子请求按账号各留最新一条，供额度匹配。统计仍只来自 daily。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota_routes: Vec<RouteCard>,
    pub notes: [Note; 2],
    pub daily: DailyStats,
    /// 网关调用方密钥 ID。只在该会话已完成记录真实带有 callerKeyId 时填写。
    #[serde(default)]
    pub caller_key_id: String,
    /// 网关调用方密钥名称。缺失保持空字符串，不用供应商账号或默认名代替。
    #[serde(default)]
    pub caller_key_name: String,
    /// 无密钥时的设备/管理员来源。有 callerKeyId 时只作标签，不改变 sourceKey。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub via: String,
}

/// 一个来源身份的当日完成统计。Agent 只做 claude-desktop 显示名转换，其余保持日志原值。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AgentStats {
    pub agent: String,
    /// 网关 callerKeyId。空字符串表示日志没有提供，不能当成某个具体密钥。
    pub caller_key_id: String,
    /// 有 callerKeyId 时取该 ID 最后一条非空名称。没有 ID 时，名称本身就是分组键。
    pub caller_key_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub via: String,
    pub daily: DailyStats,
    /// 该分组实际出现过的会话 ID，只用于核对网关费用覆盖，不发给前端。
    #[serde(skip)]
    pub cost_sessions: Vec<String>,
}

/// 图、会话列表、全局统计使用同一次原子快照，revision 控制前端去重。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RouteSnapshot {
    pub revision: u64,
    /// 仅随当日账本变化递增，避免实时路由刷新反复触发逐请求费用查询。
    pub ledger_revision: u64,
    pub date: String,
    /// 日志中最早有效记录的本地日期，供前端限制历史左翻边界。
    pub earliest_date: String,
    pub state: String,
    pub watch_label: String,
    pub magpie_host: String,
    pub sessions: Vec<SessionView>,
    /// 当日裁剪前的实际总会话数；前端在全部来源视图展示总会话计数。
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub total_sessions: usize,
    /// 活跃请求和已结束 trace 的判定摘要，前端按请求身份保持最近一条。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<crate::live::DecisionView>,
    pub daily: DailyStats,
    /// 全部已完成记录按原始 Agent 与 callerKeyId 分组。进行中请求没有调用方密钥，不在这里。
    #[serde(default)]
    pub agent_stats: Vec<AgentStats>,
    /// 今日已结束外部请求按会话、来源、模型和强度展开，供前端按当前筛选合计。
    #[serde(default)]
    pub model_usage: Vec<ModelUsage>,
    /// 当日模型中已知的每百万 Token 定价（USD / 1M），来自 settings.json / 自定义价格 / 内置表。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_prices: BTreeMap<String, crate::agy::ModelPrice>,
    /// 最近结束的已完成请求区间，前端按分钟回填 TPS 与并发趋势，打开时不必从零累计。
    #[serde(default)]
    pub recent_requests: Vec<RecentRequest>,
    /// 所有日期日志中同一密钥 ID 最新的名称，仅用于展示。
    pub caller_key_names: HashMap<String, String>,
    pub quotas: Vec<crate::telemetry::Quota>,
    pub quota_error: Option<String>,
    pub cost_error: Option<String>,
    pub notes: [Note; 2],
    pub error: Option<String>,
}

/// 内存中的当日完成请求；启动流式读取历史，之后只追加新完整行。
pub struct UsageLedger {
    day: NaiveDate,
    /// 闭区间结束日。单日账本与 `day` 相同；月份扫描才放宽到整月。
    end_day: NaiveDate,
    earliest_day: Option<NaiveDate>,
    caller_key_names: HashMap<String, (i64, String)>,
    records: Vec<Record>,
    prior_requests: Vec<RecentRequest>,
    seen: HashSet<String>,
    pub revision: u64,
    malformed: u64,
    include_unassociated: bool,
}

impl UsageLedger {
    /// 创建指定本地日期账本，支持测试跨日重置。
    pub fn new(day: NaiveDate) -> Self {
        Self::spanning(day, day)
    }

    /// 创建闭区间账本。实时主账本仍用单日；月份热力查询用它一次收下整月。
    pub fn spanning(start: NaiveDate, end: NaiveDate) -> Self {
        Self {
            day: start,
            end_day: end,
            earliest_day: None,
            caller_key_names: HashMap::new(),
            records: Vec::new(),
            prior_requests: Vec::new(),
            seen: HashSet::new(),
            revision: 0,
            malformed: 0,
            include_unassociated: false,
        }
    }

    /// 服务端纳入无会话的有效调用。不造会话行，统计与扫描函数共用这一开关。
    pub fn set_include_unassociated(&mut self, include: bool) {
        self.include_unassociated = include;
    }

    pub(crate) fn include_unassociated(&self) -> bool {
        self.include_unassociated
    }

    /// 供按日索引扫描注入文件级元数据（最早日期与最新 callerKey 名称），确保范围扫描与全扫一致。
    pub(crate) fn seed_index_metadata(
        &mut self,
        earliest_day: Option<NaiveDate>,
        caller_key_names: &HashMap<String, (i64, String)>,
    ) {
        if let Some(earliest) = earliest_day {
            self.earliest_day = Some(
                self.earliest_day
                    .map_or(earliest, |current| current.min(earliest)),
            );
        }
        for (id, (time, name)) in caller_key_names {
            let should_update = self
                .caller_key_names
                .get(id)
                .is_none_or(|(previous, _)| *time >= *previous);
            if should_update {
                self.caller_key_names
                    .insert(id.clone(), (*time, name.clone()));
            }
        }
    }

    /// 本地日期变更时清空当日数据；返回是否发生变更。
    pub fn change_day(&mut self, day: NaiveDate) -> bool {
        if self.day == day {
            return false;
        }
        let earliest = self.earliest_day;
        let caller_key_names = std::mem::take(&mut self.caller_key_names);
        let include = self.include_unassociated;
        let revision = self.revision + 1;
        *self = Self::new(day);
        self.caller_key_names = caller_key_names;
        self.earliest_day = earliest;
        self.include_unassociated = include;
        self.revision = revision;
        true
    }

    /// 文件轮转后从头重建，避免旧文件累计值与新文件重复。
    pub fn reset(&mut self) {
        let include = self.include_unassociated;
        let revision = self.revision + 1;
        *self = Self::new(self.day);
        self.include_unassociated = include;
        self.revision = revision;
    }

    /// 处理一行完整 JSON；外部坏行保留已有结果，分类器调用不算完成请求。
    pub fn ingest(&mut self, line: &[u8]) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            self.malformed += 1;
            self.revision += 1;
            return;
        };
        if !value.is_object() {
            self.malformed += 1;
            self.revision += 1;
            return;
        }
        if value.get("kind").and_then(Value::as_str) == Some("routing") {
            return;
        }
        // 无会话身份的记录无法归属会话。桌面直接忽略；服务端计入统计，但不造会话。
        if string(&value, "session").unwrap_or("").is_empty() && !self.include_unassociated {
            return;
        }
        let timestamp =
            string(&value, "t").and_then(|text| DateTime::parse_from_rfc3339(text).ok());
        // 无效日期不能正确归入当日，绝不将其计入今日金额或 token。
        let Some(timestamp) = timestamp else {
            self.malformed += 1;
            self.revision += 1;
            return;
        };
        let local = timestamp.with_timezone(&Local);
        let record_day = local.date_naive();
        self.earliest_day = Some(
            self.earliest_day
                .map_or(record_day, |earliest| earliest.min(record_day)),
        );
        if let (Some(id), Some(name)) = (
            string(&value, "callerKeyId"),
            string(&value, "callerKeyName"),
        ) {
            let time = timestamp.timestamp_millis();
            let update = self
                .caller_key_names
                .get(id)
                .is_none_or(|(previous, _)| time >= *previous);
            if update
                && self
                    .caller_key_names
                    .get(id)
                    .map(|(_, previous)| previous.as_str())
                    != Some(name)
            {
                self.caller_key_names.insert(id.into(), (time, name.into()));
                self.revision += 1;
            } else if update {
                self.caller_key_names.insert(id.into(), (time, name.into()));
            }
        }
        let duration = finite_number(&value, "ms");
        let prior_day = record_day < self.day;
        if record_day > self.end_day
            || (prior_day
                && !duration
                    .and_then(|ms| request_end(timestamp.timestamp_millis(), ms))
                    .and_then(DateTime::from_timestamp_millis)
                    .is_some_and(|end| {
                        let midnight = self.day.and_hms_opt(0, 0, 0).unwrap();
                        end.with_timezone(&Local).naive_local()
                            >= midnight - chrono::Duration::milliseconds(RECENT_REQUEST_SPAN_MS)
                    }))
        {
            return;
        }
        let identity = record_identity(&value, timestamp.timestamp_millis());
        if !self.seen.insert(identity.clone()) {
            return;
        }
        let number = |key| value.get(key).and_then(Value::as_u64).unwrap_or(0);
        let generation = duration
            .zip(finite_number(&value, "ttft_ms"))
            .map(|(ms, ttft)| ms - ttft)
            .filter(|ms| *ms > 0.0);
        let agent = string(&value, "agent").unwrap_or("Agent 未提供");
        let record = Record {
            identity,
            route_id: value.get("route_id").and_then(Value::as_i64),
            subagent: string(&value, "subagent").unwrap_or("").into(),
            timestamp_ms: timestamp.timestamp_millis(),
            day: record_day,
            hour: local.hour() as usize,
            sequence: self.records.len() as u64,
            time: local.format("%H:%M:%S").to_string(),
            session: string(&value, "session")
                .filter(|s| !s.is_empty())
                .unwrap_or("")
                .into(),
            agent: if agent == "claude-desktop" {
                "Claude Desktop".into()
            } else {
                agent.into()
            },
            caller_key_id: string(&value, "callerKeyId").unwrap_or("").into(),
            caller_key_name: string(&value, "callerKeyName").unwrap_or("").into(),
            request: string(&value, "req").unwrap_or("请求模型未提供").into(),
            account: string(&value, "providerAccount")
                .filter(|s| !s.is_empty())
                .or_else(|| string(&value, "host"))
                .unwrap_or("账号未提供")
                .into(),
            served: string(&value, "served").map(str::to_owned),
            via: string(&value, "via").unwrap_or("").into(),
            model: string(&value, "model")
                .or_else(|| string(&value, "served"))
                .unwrap_or("服务模型未提供")
                .into(),
            handed_on: value
                .get("handed_on")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            provider: string(&value, "provider").unwrap_or("").into(),
            effort: string(&value, "effort").unwrap_or("强度未提供").into(),
            status: value
                .get("status")
                .and_then(Value::as_u64)
                .and_then(|s| u16::try_from(s).ok()),
            error: string(&value, "err").map(str::to_owned),
            tries: number("tries").max(1),
            tokens: number("in")
                .saturating_add(number("out"))
                .saturating_add(number("cache_read")),
            tokens_known: value.get("in").and_then(Value::as_u64).is_some()
                && value.get("out").and_then(Value::as_u64).is_some(),
            output_known: value.get("out").and_then(Value::as_u64).is_some(),
            input: number("in"),
            cache_read: number("cache_read"),
            cache_unknown: value
                .get("cache_unknown")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            output: number("out"),
            duration_ms: duration,
            ttft_ms: finite_number(&value, "ttft_ms"),
            cache_hit_percent: if value
                .get("cache_unknown")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                None
            } else {
                finite_number(&value, "in")
                    .zip(finite_number(&value, "cache_read"))
                    .and_then(|(input, cache)| {
                        (input + cache > 0.0).then(|| cache / (input + cache) * 100.0)
                    })
            },
            generation_ms: generation,
            credits: finite_number(&value, "credits"),
            local_source: value
                .get("agy_local")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || string(&value, "rid").is_some_and(|rid| rid.starts_with(crate::agy::RID_PREFIX)),
            stop: string(&value, "stop").unwrap_or("").into(),
            turn: value.get("turn").and_then(Value::as_i64),
            turn_start_ms: value.get("turn_start_ms").and_then(Value::as_i64),
        };
        if prior_day {
            if let Some(request) = record.recent_request(i64::MIN, i64::MAX) {
                self.prior_requests.push(request);
                self.revision += 1;
            }
            return;
        }
        self.records.push(record);
        self.malformed = 0;
        self.revision += 1;
    }

    /// 快照缓存还要观察历史最早日期：历史行不计当日请求，但可能扩展日历范围。
    pub(crate) fn snapshot_key(&self) -> (u64, Option<NaiveDate>) {
        (self.revision, self.earliest_day)
    }

    /// 生成排序稳定的当日会话视图；仅展示会话最新请求和仍有失败依据的账号。
    pub fn snapshot(&self, host: &str, file_state: &str, error: Option<String>) -> RouteSnapshot {
        let mut grouped: BTreeMap<&str, Vec<&Record>> = BTreeMap::new();
        let mut daily = DailyStats::default();
        for record in &self.records {
            daily.add(record);
            if !record.session.is_empty() {
                grouped.entry(&record.session).or_default().push(record);
            }
        }
        let agent_stats = agent_groups(&self.records);
        let mut sessions = Vec::new();
        for (session, records) in grouped {
            // t 是请求开始时间；完成顺序以完整日志行的追加顺序为准。
            let latest = *records.iter().max_by_key(|record| record.sequence).unwrap();
            let root_records: Vec<_> = records
                .iter()
                .copied()
                .filter(|record| record.subagent.is_empty())
                .collect();
            let latest_root = root_records
                .iter()
                .copied()
                .max_by_key(|record| record.sequence);
            let label: String = if session.is_empty() {
                "未标记会话".into()
            } else {
                "未命名会话".into()
            };
            let mut account_history: HashMap<(String, &str), Vec<&Record>> = HashMap::new();
            let mut child_history: HashMap<&str, Vec<&Record>> = HashMap::new();
            let mut stats = DailyStats::default();
            for record in &records {
                stats.add(record);
                let key = (
                    record.provider.to_ascii_lowercase(),
                    record.account.as_str(),
                );
                account_history.entry(key).or_default().push(record);
                if !record.subagent.is_empty() {
                    child_history
                        .entry(&record.subagent)
                        .or_default()
                        .push(record);
                }
            }
            let card_for = |record: &Record, current: bool, history: &[&Record]| {
                let recovered = record.success()
                    && history
                        .iter()
                        .rev()
                        .skip(1)
                        .find(|other| other.status != Some(499))
                        .is_some_and(|previous| previous.outcome() == "failed");
                let state = if record.success() && (recovered || record.tries > 1) {
                    "recovered"
                } else {
                    record.outcome()
                };
                RouteCard {
                    id: record.identity.clone(),
                    session_id: session.into(),
                    session_label: label.clone(),
                    history_session: None,
                    account: record.account.clone(),
                    model: record.shown_model().to_owned(),
                    served: record.served.clone().filter(|served| !served.is_empty()),
                    provider: record.provider.clone(),
                    effort: record.effort.clone(),
                    state: state.into(),
                    detail: record.detail(recovered),
                    error: record.error.clone(),
                    time: record.time.clone(),
                    current,
                    route_id: record.route_id,
                    tokens: Some(record.tokens),
                    tokens_per_second: record
                        .speed_duration()
                        .map(|ms| record.output as f64 * 1000.0 / ms),
                    live_tokens_per_second: None,
                    live_output_tokens: None,
                    metrics_are_previous: false,
                    subagent_id: (!record.subagent.is_empty()).then(|| record.subagent.clone()),
                    subagent_label: (!record.subagent.is_empty())
                        .then(|| crate::live::fallback_child_label(&record.subagent)),
                    route_groups: Vec::new(),
                    updated_at: record.updated_at(),
                    note: record.note(recovered),
                }
            };
            let mut routes = Vec::new();
            if let Some(latest_root) = latest_root {
                // 较新以文件追加顺序为准。current 永远保留；非 current 只保留比最新成功根更晚的
                // 失败/取消/未知根卡片，跨账号与供应商。子请求不参与；失败后成功会清掉更早留档。
                let latest_success = root_records
                    .iter()
                    .filter(|record| record.success())
                    .map(|record| record.sequence)
                    .max();
                for history in account_history.values() {
                    let Some(record) = history
                        .iter()
                        .rev()
                        .find(|record| record.subagent.is_empty())
                    else {
                        continue;
                    };
                    let current = record.identity == latest_root.identity;
                    let retained = current
                        || (record.outcome() != "success"
                            && latest_success.is_none_or(|sequence| record.sequence > sequence));
                    if !retained {
                        continue;
                    }
                    let history_refs: Vec<_> = history
                        .iter()
                        .copied()
                        .filter(|item| item.subagent.is_empty())
                        .collect();
                    routes.push((record.sequence, card_for(record, current, &history_refs)));
                }
            }
            routes.sort_by_key(|a| std::cmp::Reverse(a.0));
            let routes: Vec<_> = routes.into_iter().map(|(_, route)| route).collect();
            let mut subagent_history = HashMap::new();
            let mut completed_subagents = Vec::new();
            for (child, history) in &child_history {
                let record = *history.last().unwrap();
                let history_refs: Vec<_> = history.to_vec();
                let card = card_for(record, false, &history_refs);
                completed_subagents.push((record.sequence, card.clone()));
                subagent_history.insert((*child).to_owned(), card);
            }
            completed_subagents.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
            let completed_subagents: Vec<_> = completed_subagents
                .into_iter()
                .map(|(_, card)| card)
                .collect();
            let mut quota_by_account: HashMap<(String, String), (u64, RouteCard)> = HashMap::new();
            for record in &records {
                let key = (record.provider.to_ascii_lowercase(), record.account.clone());
                if quota_by_account
                    .get(&key)
                    .is_some_and(|(sequence, _)| *sequence >= record.sequence)
                {
                    continue;
                }
                let history = account_history.get(&(
                    record.provider.to_ascii_lowercase(),
                    record.account.as_str(),
                ));
                let history_refs: Vec<_> = history
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|item| item.subagent.is_empty() == record.subagent.is_empty())
                    .collect();
                quota_by_account.insert(
                    key,
                    (record.sequence, card_for(record, false, &history_refs)),
                );
            }
            let mut quota_routes: Vec<_> = quota_by_account.into_values().collect();
            quota_routes.sort_by_key(|a| std::cmp::Reverse(a.0));
            let quota_routes: Vec<_> = quota_routes.into_iter().map(|(_, route)| route).collect();
            let (caller_key_id, caller_key_name, via) = caller_identity(&records);
            let (anchor, anchor_card) = if let Some(latest_root) = latest_root {
                let card = routes
                    .iter()
                    .find(|route| route.current)
                    .expect("根请求当前卡片");
                (latest_root, card.note.clone())
            } else {
                (
                    latest,
                    Note {
                        time: latest.time.clone(),
                        kind: "子 Agent".into(),
                        text: "子 Agent 请求中".into(),
                    },
                )
            };
            let second = if let Some(failed) = routes
                .iter()
                .find(|route| !route.current && route.state == "failed")
            {
                failed.note.clone()
            } else if latest_root.is_some() {
                Note {
                    time: anchor.time.clone(),
                    kind: "会话".into(),
                    text: format!(
                        "{label} · {} · {} · {}",
                        anchor.model,
                        anchor.effort,
                        if anchor.tries > 1 {
                            format!("尝试 {} 次；此前失败账号和冷却时长未记录", anchor.tries)
                        } else {
                            "日志不包含其它账号的排除原因或恢复倒计时".into()
                        }
                    ),
                }
            } else {
                Note {
                    time: anchor.time.clone(),
                    kind: "来源".into(),
                    text: "该会话只有子 Agent 记录，父会话尚无已完成请求".into(),
                }
            };
            sessions.push(SessionView {
                id: session.into(),
                label,
                timestamp_ms: latest.timestamp_ms,
                latest_sequence: latest.sequence,
                agent: anchor.agent.clone(),
                request: if latest_root.is_some() {
                    anchor.request.clone()
                } else {
                    String::new()
                },
                notes: [anchor_card, second],
                routes,
                subagents: Vec::new(),
                completed_subagents,
                subagent_history,
                quota_routes,
                daily: stats,
                caller_key_id,
                caller_key_name,
                via,
            });
        }
        sessions.sort_by(|a, b| {
            b.latest_sequence
                .cmp(&a.latest_sequence)
                .then(a.id.cmp(&b.id))
        });
        // 全局 TPS 与其余按日指标共用全部完成请求；历史与今天保持相同口径。
        let mut notes = sessions
            .first()
            .map(|s| s.notes.clone())
            .unwrap_or_else(|| {
                [
                    Note {
                        time: "--:--:--".into(),
                        kind: "等待".into(),
                        text: "等待 Magpie 路由写入…".into(),
                    },
                    Note {
                        time: "--:--:--".into(),
                        kind: "来源".into(),
                        text: "只读 usage.jsonl".into(),
                    },
                ]
            });
        if file_state == "missing" {
            notes[0].kind = "文件".into();
            notes[0].text = "未检测到 Magpie usage.jsonl，请确认 Magpie 已运行过".into();
        }
        let warning = error.is_some() || (self.malformed > 0 && !self.records.is_empty());
        let state = if warning {
            "warning"
        } else if file_state == "missing" {
            "missing"
        } else if sessions.is_empty() {
            "waiting"
        } else {
            "ready"
        };
        RouteSnapshot {
            revision: self.revision,
            ledger_revision: self.revision,
            date: self.day.to_string(),
            earliest_date: self
                .earliest_day
                .unwrap_or(self.day)
                .min(self.day)
                .to_string(),
            state: state.into(),
            watch_label: match state {
                "warning" => "读取异常 · 保留有效数据",
                "missing" => "文件未检测到",
                "waiting" => "等待今日记录",
                _ => "当日记录 · 只读监视",
            }
            .into(),
            magpie_host: host.into(),
            total_sessions: sessions.len(),
            sessions,
            decisions: Vec::new(),
            daily,
            agent_stats,
            model_usage: model_usage(&self.records),
            model_prices: BTreeMap::new(),
            recent_requests: self.recent_requests(Local::now().timestamp_millis()),
            caller_key_names: self
                .caller_key_names
                .iter()
                .map(|(id, (_, name))| (id.clone(), name.clone()))
                .collect(),
            quotas: Vec::new(),
            quota_error: None,
            cost_error: None,
            notes,
            error: error.or_else(|| {
                (self.malformed > 0 && !self.records.is_empty())
                    .then(|| "日志中有无效行，已保留有效记录".into())
            }),
        }
    }

    fn recent_requests(&self, now: i64) -> Vec<RecentRequest> {
        let cutoff = now.saturating_sub(RECENT_REQUEST_SPAN_MS);
        // 容许少量时钟偏差，前端只显示已结束的记录。
        let latest = now.saturating_add(60_000);
        self.prior_requests
            .iter()
            .filter(|request| (cutoff..=latest).contains(&request.end))
            .cloned()
            .chain(
                self.records
                    .iter()
                    .filter_map(|record| record.recent_request(cutoff, latest)),
            )
            .collect()
    }

    /// 费用按需查询只复制当前范围的窄身份字段，不重新扫描日志。
    pub fn model_cost_rows(
        &self,
        session: Option<&str>,
        source_key: Option<&str>,
        aliases: &HashMap<String, String>,
    ) -> Vec<UsageDetailRow> {
        self.records
            .iter()
            .filter(|r| {
                if r.handed_on {
                    return false;
                }
                let canonical = aliases
                    .get(&r.session)
                    .map(String::as_str)
                    .unwrap_or(&r.session);
                if session.is_some_and(|s| s != canonical) {
                    return false;
                }
                let agent = canonical_agent(&r.agent);
                let (id, name, _) = source_of(&r.caller_key_id, &r.caller_key_name, &r.via);
                let key = composed_source_key(&agent, &id, &name);
                !source_key.is_some_and(|wanted| wanted != key)
            })
            .map(|r| {
                let agent = canonical_agent(&r.agent);
                let (id, name, via) = source_of(&r.caller_key_id, &r.caller_key_name, &r.via);
                UsageDetailRow {
                    id: r.identity.clone(),
                    timestamp: r.timestamp_ms,
                    date: r.day.to_string(),
                    hour: r.hour,
                    // 保留原始会话：费用接口按日志会话精确匹配，规范别名只用于上面的筛选。
                    session: r.session.clone(),
                    source_key: composed_source_key(&agent, &id, &name),
                    agent,
                    caller_key_id: id,
                    caller_key_name: name,
                    via,
                    provider: r.provider.clone(),
                    account: r.account.clone(),
                    model: r.shown_model().to_owned(),
                    effort: r.effort.clone(),
                    outcome: r.outcome().into(),
                    input: r.input,
                    output: r.output,
                    cache_read: r.cache_read,
                    tokens: r.tokens,
                    generation_ms: r.speed_duration(),
                    cost_matchable: r.tokens_known,
                    local_source: r.local_source,
                }
            })
            .collect()
    }

    /// 统计账本中全部本地直采（AGY）记录的官方定价费用汇总。
    pub fn local_cost_summary(
        &self,
        pricing: &crate::agy::AgyPricing,
    ) -> crate::agy::LocalCostSummary {
        let mut summary = crate::agy::LocalCostSummary::default();
        for r in self.records.iter().filter(|r| r.local_source) {
            let cost = r
                .tokens_known
                .then(|| pricing.price(&r.model, r.input, r.output, r.cache_read))
                .flatten();
            summary.record(&r.session, &canonical_agent(&r.agent), r.hour, cost);
        }
        summary
    }

    pub fn has_gateway_records(&self) -> bool {
        self.records.iter().any(|r| !r.local_source)
    }

    /// 汇总该账本日期内全部有效记录（历史按日查看不截断到最近 10 个会话）。
    pub fn day_stats(&self) -> (DailyStats, Vec<AgentStats>, Option<NaiveDate>) {
        let mut daily = DailyStats::default();
        for record in &self.records {
            daily.add(record);
        }
        (daily, agent_groups(&self.records), self.earliest_day)
    }

    pub fn scoped_days_in_range(&self) -> Vec<(String, String, String, Vec<DayUsage>)> {
        let mut groups: BTreeMap<(String, String, String), BTreeMap<NaiveDate, DayUsage>> =
            BTreeMap::new();
        for record in &self.records {
            let (id, name, _) =
                source_of(&record.caller_key_id, &record.caller_key_name, &record.via);
            let name_key = if id.is_empty() { name } else { String::new() };
            let key = (canonical_agent(&record.agent), id, name_key);
            let day = groups
                .entry(key)
                .or_default()
                .entry(record.day)
                .or_insert(DayUsage {
                    date: record.day,
                    tokens: 0,
                    requests: 0,
                });
            day.tokens = day.tokens.saturating_add(record.tokens);
            if !record.handed_on {
                day.requests = day.requests.saturating_add(1);
            }
        }
        groups
            .into_iter()
            .map(|((agent, id, name), days)| (agent, id, name, days.into_values().collect()))
            .collect()
    }

    /// 按本地日期汇总闭区间内每一天。Token 与调用数和单日 `day_stats` 同一口径。
    pub fn days_in_range(&self) -> (Vec<DayUsage>, Option<NaiveDate>) {
        let mut by_day: BTreeMap<NaiveDate, DayUsage> = BTreeMap::new();
        let mut day = self.day;
        loop {
            by_day.insert(
                day,
                DayUsage {
                    date: day,
                    tokens: 0,
                    requests: 0,
                },
            );
            if day >= self.end_day {
                break;
            }
            day = day.succ_opt().expect("日期溢出");
        }
        for record in &self.records {
            if let Some(usage) = by_day.get_mut(&record.day) {
                usage.tokens = usage.tokens.saturating_add(record.tokens);
                if !record.handed_on {
                    usage.requests = usage.requests.saturating_add(1);
                }
            }
        }
        (by_day.into_values().collect(), self.earliest_day)
    }
}

fn is_live_card_state(state: &str) -> bool {
    matches!(state, "running" | "waiting" | "active" | "pending")
}

fn session_is_active(session: &SessionView) -> bool {
    session.routes.iter().any(|c| is_live_card_state(&c.state))
        || session
            .subagents
            .iter()
            .any(|c| is_live_card_state(&c.state))
}

fn session_accounts(session: &SessionView) -> Vec<(String, String)> {
    session
        .quota_routes
        .iter()
        .chain(session.routes.iter())
        .chain(session.subagents.iter())
        .filter(|card| !card.provider.is_empty() && !card.account.is_empty())
        .map(|card| (card.provider.to_lowercase(), card.account.clone()))
        .collect()
}

fn session_source_tuple(session: &SessionView) -> (String, String, String) {
    let (id, name, _) = source_of(
        &session.caller_key_id,
        &session.caller_key_name,
        &session.via,
    );
    (canonical_agent(&session.agent), id, name)
}

impl RouteSnapshot {
    /// 裁剪下发给前端的会话列表为「全部活跃 + 最近 max_recent 个非活跃」，
    /// 并兜底保留每个额度账号与来源的最新一条会话，同时把被裁会话的 `model_usage` 折叠到全局/来源汇总，
    /// 保证统计、额度条和来源列表零丢失，同时大幅降低 IPC 序列化体积。
    pub fn trim_sessions(&mut self, max_recent: usize) {
        self.total_sessions = self.sessions.len();
        if self.sessions.len() <= max_recent {
            return;
        }
        let mut keep = vec![false; self.sessions.len()];
        let mut recent_kept = 0usize;
        for (idx, session) in self.sessions.iter().enumerate() {
            if session_is_active(session) {
                keep[idx] = true;
            } else if recent_kept < max_recent {
                keep[idx] = true;
                recent_kept += 1;
            }
        }
        let mut covered_accounts = HashSet::<(String, String)>::new();
        let mut covered_sources = HashSet::<(String, String, String)>::new();
        for (idx, session) in self.sessions.iter().enumerate() {
            if !keep[idx] {
                continue;
            }
            covered_sources.insert(session_source_tuple(session));
            for acc in session_accounts(session) {
                covered_accounts.insert(acc);
            }
        }
        for (idx, session) in self.sessions.iter().enumerate() {
            if keep[idx] {
                continue;
            }
            let src = session_source_tuple(session);
            let accounts = session_accounts(session);
            let adds_source = !covered_sources.contains(&src);
            let adds_account = accounts.iter().any(|acc| !covered_accounts.contains(acc));
            if adds_source || adds_account {
                keep[idx] = true;
                covered_sources.insert(src);
                for acc in accounts {
                    covered_accounts.insert(acc);
                }
            }
        }
        let mut kept_sessions = Vec::with_capacity(self.sessions.len().min(max_recent + 24));
        let mut kept_ids = HashSet::new();
        for (session, is_kept) in self.sessions.drain(..).zip(keep) {
            if is_kept {
                kept_ids.insert(session.id.clone());
                kept_sessions.push(session);
            }
        }
        self.sessions = kept_sessions;

        if self.model_usage.is_empty() {
            return;
        }
        let mut folded: Vec<ModelUsage> = Vec::with_capacity(self.model_usage.len());
        let mut index =
            HashMap::<(String, String, String, String, String, String, String), usize>::new();
        for mut row in self.model_usage.drain(..) {
            if !row.session.is_empty() && !kept_ids.contains(&row.session) {
                row.session.clear();
            }
            let key = (
                row.session.clone(),
                row.agent.clone(),
                row.caller_key_id.clone(),
                row.caller_key_name.clone(),
                row.model.clone(),
                row.effort.clone(),
                row.outcome.clone(),
            );
            if let Some(&pos) = index.get(&key) {
                let target = &mut folded[pos];
                target.requests = target.requests.saturating_add(row.requests);
                target.tokens = target.tokens.saturating_add(row.tokens);
                target.unknown_token_requests = target
                    .unknown_token_requests
                    .saturating_add(row.unknown_token_requests);
                target.output_tokens = target.output_tokens.saturating_add(row.output_tokens);
                target.generation_ms += row.generation_ms;
                target.speed_samples = target.speed_samples.saturating_add(row.speed_samples);
                target.cache_read_tokens = target
                    .cache_read_tokens
                    .saturating_add(row.cache_read_tokens);
                target.cache_denominator_tokens = target
                    .cache_denominator_tokens
                    .saturating_add(row.cache_denominator_tokens);
                target.task_count = target.task_count.saturating_add(row.task_count);
                target.task_duration_ms += row.task_duration_ms;
                target.task_duration_samples = target
                    .task_duration_samples
                    .saturating_add(row.task_duration_samples);
                target.task_model_ms += row.task_model_ms;
                target.speed_tps_x10.extend_from_slice(&row.speed_tps_x10);
                target.task_durations.extend_from_slice(&row.task_durations);
                target
                    .task_model_durations
                    .extend_from_slice(&row.task_model_durations);
            } else {
                index.insert(key, folded.len());
                folded.push(row);
            }
        }
        self.model_usage = folded;
    }
}

/// 热力日历的一天。未来日期也可以是 0，由前端禁用，不在这里省略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DayUsage {
    pub date: NaiveDate,
    pub tokens: u64,
    pub requests: u64,
}

/// 流式扫描只读日志中指定本地日期的六项统计与最早有效记录日期，不改动实时主账本。
pub fn scan_day_stats(
    path: &std::path::Path,
    day: NaiveDate,
) -> Result<(DailyStats, Vec<AgentStats>, Option<NaiveDate>), String> {
    scan_day_stats_with(path, day, false)
}

pub fn scan_day_stats_with(
    path: &std::path::Path,
    day: NaiveDate,
    include_unassociated: bool,
) -> Result<(DailyStats, Vec<AgentStats>, Option<NaiveDate>), String> {
    let mut ledger = UsageLedger::new(day);
    ledger.set_include_unassociated(include_unassociated);
    let missing = crate::tail::scan_range_into(path, &mut ledger, day, day)?;
    if missing {
        return Err("历史日志文件未找到，无法确认所选日期统计".into());
    }
    Ok(ledger.day_stats())
}

/// 单日历史统计联合扫描结果（含主日志与可选本地派生账本）。
pub struct DayStatsScan {
    pub daily: DailyStats,
    pub agent_stats: Vec<AgentStats>,
    pub model_usage: Vec<ModelUsage>,
    pub earliest: Option<NaiveDate>,
    pub local_costs: crate::agy::LocalCostSummary,
    pub has_gateway: bool,
}

/// 联合扫描主日志与可选本地派生账本（如 AGY）的指定单日统计与本地定价汇总。
pub fn scan_day_stats_many(
    paths: &[&std::path::Path],
    day: NaiveDate,
    include_unassociated: bool,
    pricing: &crate::agy::AgyPricing,
) -> Result<DayStatsScan, String> {
    let mut ledger = UsageLedger::new(day);
    ledger.set_include_unassociated(include_unassociated);
    let mut any_present = false;
    for path in paths {
        let mut cursor = crate::tail::LogCursor::default();
        cursor.update_for_day(path, &mut ledger, day)?;
        if !cursor.missing {
            any_present = true;
        }
    }
    if !any_present {
        return Err("历史日志文件未找到，无法确认所选日期统计".into());
    }
    let (daily, agent_stats, earliest) = ledger.day_stats();
    let model_usage = model_usage_grouped(&ledger.records, true);
    let local_costs = ledger.local_cost_summary(pricing);
    let has_gateway = ledger.has_gateway_records();
    Ok(DayStatsScan {
        daily,
        agent_stats,
        model_usage,
        earliest,
        local_costs,
        has_gateway,
    })
}

/// 详情查询仅输出统计字段；正文、凭据和原始错误文本不会进入详情窗口。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageDetailRow {
    pub id: String,
    pub timestamp: i64,
    pub date: String,
    pub hour: usize,
    pub session: String,
    pub agent: String,
    pub caller_key_id: String,
    pub caller_key_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub via: String,
    pub source_key: String,
    pub provider: String,
    pub account: String,
    pub model: String,
    pub effort: String,
    pub outcome: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub tokens: u64,
    pub generation_ms: Option<f64>,
    /// 用量不完整时不允许零填充后误配网关定价；仅后端内部使用。
    #[serde(skip)]
    pub cost_matchable: bool,
    /// 本地直采（AGY）记录标记；仅后端内部用于走官方定价而不是查询 Magpie 逐请求接口。
    #[serde(skip)]
    pub local_source: bool,
}

pub fn scan_detail_rows(
    path: &std::path::Path,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<UsageDetailRow>, String> {
    scan_detail_rows_with(path, start, end, false)
}

pub fn scan_detail_rows_with(
    path: &std::path::Path,
    start: NaiveDate,
    end: NaiveDate,
    include_unassociated: bool,
) -> Result<Vec<UsageDetailRow>, String> {
    scan_detail_rows_many(&[path], start, end, include_unassociated)
}

pub fn scan_detail_rows_many(
    paths: &[&std::path::Path],
    start: NaiveDate,
    end: NaiveDate,
    include_unassociated: bool,
) -> Result<Vec<UsageDetailRow>, String> {
    let mut ledger = UsageLedger::spanning(start, end);
    ledger.set_include_unassociated(include_unassociated);
    let mut any_present = false;
    for path in paths {
        let missing = crate::tail::scan_range_into(path, &mut ledger, start, end)?;
        if !missing {
            any_present = true;
        }
    }
    if !any_present {
        return Err("用量日志文件未找到".into());
    }
    let mut rows: Vec<_> = ledger
        .records
        .iter()
        .map(|r| {
            let agent = canonical_agent(&r.agent);
            let (id, mut name, via) = source_of(&r.caller_key_id, &r.caller_key_name, &r.via);
            if !id.is_empty() {
                if let Some((_, latest)) = ledger.caller_key_names.get(&id) {
                    name = latest.clone();
                }
            }
            UsageDetailRow {
                id: r.identity.clone(),
                timestamp: r.timestamp_ms,
                date: r.day.to_string(),
                hour: r.hour,
                session: r.session.clone(),
                source_key: composed_source_key(&agent, &id, &name),
                agent,
                caller_key_id: id,
                caller_key_name: name,
                via,
                provider: r.provider.clone(),
                account: r.account.clone(),
                model: r.shown_model().to_owned(),
                effort: r.effort.clone(),
                outcome: r.outcome().into(),
                input: r.input,
                output: r.output,
                cache_read: r.cache_read,
                tokens: r.tokens,
                generation_ms: r.speed_duration(),
                cost_matchable: r.tokens_known,
                local_source: r.local_source,
            }
        })
        .collect();
    rows.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| a.id.cmp(&b.id)));
    Ok(rows)
}

/// 一个会话来源下的模型/强度用量。空模型或强度保持账本的未知标记，不推测。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelUsage {
    pub session: String,
    pub agent: String,
    pub caller_key_id: String,
    pub caller_key_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub via: String,
    /// success | failed | cancelled | unknown
    pub outcome: String,
    pub model: String,
    pub effort: String,
    pub requests: u64,
    /// 已知 in/out 的请求 Token 合计；未完整记录的次数单独标识。
    pub tokens: u64,
    pub unknown_token_requests: u64,
    /// 仅成功且输出与生成时长均有效的请求，按输出/时长加权 TPS。
    pub output_tokens: u64,
    pub generation_ms: f64,
    pub speed_samples: u64,
    /// 缓存命中率加权分子与分母（与 DailyStats 同口径，未知缓存不计入）。
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_denominator_tokens: u64,
    /// 归属到该模型的单轮任务数与墙钟/纯模型耗时之和（用于计算单任务平均耗时、单任务均 Token/费用）。
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub task_count: u64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub task_duration_ms: f64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub task_duration_samples: u64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub task_model_ms: f64,
    /// 单条有效请求的输出速度样本（0.1 token/s 整数），供前端做箱线图 Q1–Q3 去极值均值。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speed_tps_x10: Vec<u32>,
    /// 单轮任务的墙钟耗时样本（毫秒），供前端做箱线图 Q1–Q3 去极值均值。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_durations: Vec<u32>,
    /// 单轮任务的纯模型耗时样本（毫秒，与 task_durations 位置对齐）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_model_durations: Vec<u32>,
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

/// 明确表示本轮尚未结束、下条请求属于同一任务的停止原因。
pub(crate) fn is_continuation_stop(stop: &str) -> bool {
    matches!(
        stop.trim().to_ascii_lowercase().as_str(),
        "tool_calls" | "tool_use" | "function_call" | "max_tokens" | "length"
    )
}

/// 明确表示本轮已经结束的停止原因（不含 OpenAI Responses API 的 `completed`，因其工具步也返回 completed）。
pub(crate) fn is_terminal_stop(stop: &str) -> bool {
    matches!(
        stop.trim().to_ascii_lowercase().as_str(),
        "end_turn" | "stop" | "stop_sequence"
    )
}

/// 显式工具续行的最大相邻间隔（3 分钟，覆盖编译/测试命令执行）。
pub(crate) const TASK_TOOL_GAP_MS: i64 = 180_000;
/// 无显式轮次且无工具标记时的默认连续执行间隔（45 秒）。
pub(crate) const TASK_IDLE_GAP_MS: i64 = 45_000;
/// 单任务耗时合理上限（2 小时），过滤异常跨天时钟跳变。
pub(crate) const MAX_TASK_DURATION_MS: f64 = 7_200_000.0;

/// 趋势回填覆盖的时长。比 30 分钟图多留余量，快照缓存期间也够前端裁剪。
const RECENT_REQUEST_SPAN_MS: i64 = 40 * 60_000;

/// 一次已完成请求占用的时间区间（毫秒时间戳），不含正文与账号。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RecentRequest {
    pub session: String,
    pub agent: String,
    pub caller_key_id: String,
    pub caller_key_name: String,
    pub start: i64,
    pub end: i64,
    /// 可信的首字时刻；输出按 [首字, 结束] 均摊。缺失时按整段请求均摊。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token: Option<i64>,
    pub output: u64,
}

fn request_end(start: i64, duration: f64) -> Option<i64> {
    (duration.is_finite() && duration >= 1.0).then(|| start.saturating_add(duration as i64))
}

impl Record {
    fn recent_request(&self, cutoff: i64, latest: i64) -> Option<RecentRequest> {
        if self.handed_on || self.session.is_empty() {
            return None;
        }
        let start = self.timestamp_ms;
        let end = request_end(start, self.duration_ms?)?;
        if !(cutoff..=latest).contains(&end) {
            return None;
        }
        let (id, name, _) = source_of(&self.caller_key_id, &self.caller_key_name, &self.via);
        Some(RecentRequest {
            session: self.session.clone(),
            agent: self.agent.clone(),
            caller_key_id: id,
            caller_key_name: name,
            start,
            end,
            first_token: self
                .ttft_ms
                .filter(|ms| *ms >= 0.0 && *ms < (end - start) as f64)
                .map(|ms| start.saturating_add(ms as i64)),
            output: self.output,
        })
    }
}

/// 有密钥时身份是 callerKeyId，显示名仍是密钥名称，via 只作标签。
/// 没有密钥时用 via 分组并显示；via 也没有才退回 callerKeyName。空身份仍是「本机」。
fn source_of(id: &str, name: &str, via: &str) -> (String, String, String) {
    if !id.is_empty() {
        (id.to_owned(), name.to_owned(), via.to_owned())
    } else if !via.is_empty() {
        (String::new(), via.to_owned(), via.to_owned())
    } else {
        (String::new(), name.to_owned(), String::new())
    }
}

fn composed_source_key(agent: &str, id: &str, name: &str) -> String {
    let identity = if id.is_empty() { name } else { id };
    serde_json::to_string(&[agent, identity]).unwrap_or_default()
}

type ModelUsageKey = (String, String, String, String, String, String, String);

/// 按现有会话与 Agent/caller 分组口径展开模型用量，保留首次出现顺序。
fn model_usage(records: &[Record]) -> Vec<ModelUsage> {
    model_usage_grouped(records, false)
}

fn model_usage_grouped(records: &[Record], fold_sessions: bool) -> Vec<ModelUsage> {
    let mut order = Vec::new();
    let mut groups: HashMap<ModelUsageKey, ModelUsage> = HashMap::new();
    for record in records.iter().filter(|record| !record.handed_on) {
        let session = if fold_sessions {
            String::new()
        } else {
            record.session.clone()
        };
        let (id, name, via) =
            source_of(&record.caller_key_id, &record.caller_key_name, &record.via);
        let name_key = if id.is_empty() {
            name.clone()
        } else {
            String::new()
        };
        let model = record.shown_model().to_owned();
        let key = (
            session.clone(),
            record.agent.clone(),
            id.clone(),
            name_key,
            model.clone(),
            record.effort.clone(),
            record.outcome().into(),
        );
        if !groups.contains_key(&key) {
            order.push(key.clone());
            groups.insert(
                key.clone(),
                ModelUsage {
                    session,
                    agent: record.agent.clone(),
                    caller_key_id: id.clone(),
                    caller_key_name: if id.is_empty() { name } else { String::new() },
                    via,
                    outcome: record.outcome().into(),
                    model,
                    effort: record.effort.clone(),
                    requests: 0,
                    tokens: 0,
                    unknown_token_requests: 0,
                    output_tokens: 0,
                    generation_ms: 0.0,
                    speed_samples: 0,
                    cache_read_tokens: 0,
                    cache_denominator_tokens: 0,
                    task_count: 0,
                    task_duration_ms: 0.0,
                    task_duration_samples: 0,
                    task_model_ms: 0.0,
                    speed_tps_x10: Vec::new(),
                    task_durations: Vec::new(),
                    task_model_durations: Vec::new(),
                },
            );
        }
        let group = groups.get_mut(&key).expect("刚插入的模型用量");
        if !record.caller_key_id.is_empty() && !record.caller_key_name.is_empty() {
            group.caller_key_name.clone_from(&record.caller_key_name);
        }
        if group.via.is_empty() && !record.via.is_empty() {
            group.via.clone_from(&record.via);
        }
        group.requests += 1;
        if record.tokens_known {
            group.tokens = group.tokens.saturating_add(record.tokens);
        } else {
            group.unknown_token_requests += 1;
        }
        if record.output_known {
            if let Some(duration) = record.speed_duration() {
                group.output_tokens = group.output_tokens.saturating_add(record.output);
                group.generation_ms += duration;
                group.speed_samples += 1;
                if record.output > 0 {
                    let tps_x10 = ((record.output as f64 * 10_000.0) / duration).round();
                    if tps_x10.is_finite() && tps_x10 > 0.0 {
                        group
                            .speed_tps_x10
                            .push((tps_x10.min(u32::MAX as f64) as u32).max(1));
                    }
                }
            }
        }
        let denominator = record.input.saturating_add(record.cache_read);
        if !record.cache_unknown && denominator > 0 {
            group.cache_read_tokens = group.cache_read_tokens.saturating_add(record.cache_read);
            group.cache_denominator_tokens =
                group.cache_denominator_tokens.saturating_add(denominator);
        }
    }
    // 按 (session, subagent) 切分单轮任务，把任务数与墙钟/纯模型耗时归属到该任务主导的模型桶。
    let mut timelines: HashMap<(&str, &str), Vec<&Record>> = HashMap::new();
    for record in records.iter().filter(|record| !record.handed_on) {
        timelines
            .entry((record.session.as_str(), record.subagent.as_str()))
            .or_default()
            .push(record);
    }
    for ((session_id, _subagent), mut timeline) in timelines {
        timeline.sort_by(|a, b| {
            a.timestamp_ms
                .cmp(&b.timestamp_ms)
                .then_with(|| a.sequence.cmp(&b.sequence))
        });
        let mut tasks: Vec<Vec<&Record>> = Vec::new();
        let mut prev_end_ms: i64 = 0;
        let mut prev_turn: Option<i64> = None;
        let mut prev_stop: &str = "";
        for record in timeline {
            let start_new = if session_id.is_empty() || tasks.is_empty() {
                true
            } else if let Some(turn) = record.turn {
                prev_turn != Some(turn)
            } else if prev_turn.is_some() {
                true
            } else {
                let gap = record.timestamp_ms.saturating_sub(prev_end_ms);
                if is_terminal_stop(prev_stop) {
                    true
                } else if is_continuation_stop(prev_stop) {
                    gap > TASK_TOOL_GAP_MS
                } else {
                    gap > TASK_IDLE_GAP_MS
                }
            };
            if start_new {
                tasks.push(vec![record]);
            } else if let Some(last) = tasks.last_mut() {
                last.push(record);
            }
            let end_ms = record
                .duration_ms
                .filter(|ms| ms.is_finite() && *ms > 0.0)
                .map(|ms| record.timestamp_ms.saturating_add(ms as i64))
                .unwrap_or(record.timestamp_ms);
            prev_end_ms = prev_end_ms.max(end_ms);
            prev_turn = record.turn;
            prev_stop = record.stop.as_str();
        }
        for task in tasks {
            let Some(first) = task.first() else { continue };
            let first_ts = first.timestamp_ms;
            let start_ms = task
                .iter()
                .filter_map(|r| r.turn_start_ms)
                .filter(|ts| {
                    let delta = first_ts.saturating_sub(*ts);
                    (0..=600_000).contains(&delta)
                })
                .min()
                .unwrap_or(first_ts);
            let mut end_ms = first_ts;
            let mut model_ms = 0.0;
            let mut bucket_scores: HashMap<ModelUsageKey, (u64, u64)> = HashMap::new();
            for r in &task {
                let dur = r
                    .duration_ms
                    .filter(|ms| ms.is_finite() && *ms > 0.0)
                    .unwrap_or(0.0);
                model_ms += dur;
                end_ms = end_ms.max(r.timestamp_ms.saturating_add(dur as i64));
                let session = if fold_sessions {
                    String::new()
                } else {
                    r.session.clone()
                };
                let (id, name, _) = source_of(&r.caller_key_id, &r.caller_key_name, &r.via);
                let name_key = if id.is_empty() { name } else { String::new() };
                let key = (
                    session,
                    r.agent.clone(),
                    id,
                    name_key,
                    r.shown_model().to_owned(),
                    r.effort.clone(),
                    r.outcome().into(),
                );
                let entry = bucket_scores.entry(key).or_insert((0, 0));
                entry.0 = entry
                    .0
                    .saturating_add(if r.tokens_known { r.tokens } else { 0 });
                entry.1 += 1;
            }
            let Some((dominant_key, _)) = bucket_scores.into_iter().max_by(|(ka, sa), (kb, sb)| {
                sa.0.cmp(&sb.0)
                    .then_with(|| sa.1.cmp(&sb.1))
                    .then_with(|| kb.cmp(ka))
            }) else {
                continue;
            };
            let Some(group) = groups.get_mut(&dominant_key) else {
                continue;
            };
            group.task_count += 1;
            let raw_wall = (end_ms - start_ms) as f64;
            let wall_ms = if (100.0..=MAX_TASK_DURATION_MS).contains(&raw_wall) {
                Some(raw_wall.max(model_ms.min(MAX_TASK_DURATION_MS)))
            } else if (100.0..=MAX_TASK_DURATION_MS).contains(&model_ms) {
                Some(model_ms)
            } else {
                None
            };
            if let Some(wall) = wall_ms {
                let clamped_model = model_ms.min(wall);
                group.task_duration_ms += wall;
                group.task_duration_samples += 1;
                group.task_model_ms += clamped_model;
                group
                    .task_durations
                    .push(wall.round().clamp(1.0, u32::MAX as f64) as u32);
                group
                    .task_model_durations
                    .push(clamped_model.round().clamp(0.0, u32::MAX as f64) as u32);
            }
        }
    }
    order
        .into_iter()
        .filter_map(|key| groups.remove(&key))
        .collect()
}

/// 按原始 Agent 与调用方身份汇总全部完成记录。费用不在这里填写。
/// 有 callerKeyId 时按 ID 分组；没有 ID 时按 callerKeyName 分开，两边都空才共用一组。
fn agent_groups(records: &[Record]) -> Vec<AgentStats> {
    let mut order: Vec<(String, String, String)> = Vec::new();
    let mut groups: HashMap<(String, String, String), AgentStats> = HashMap::new();
    for record in records {
        let (id, name, via) =
            source_of(&record.caller_key_id, &record.caller_key_name, &record.via);
        let name_key = if id.is_empty() {
            name.clone()
        } else {
            String::new()
        };
        let key = (record.agent.clone(), id.clone(), name_key);
        if !groups.contains_key(&key) {
            order.push(key.clone());
            groups.insert(
                key.clone(),
                AgentStats {
                    agent: record.agent.clone(),
                    caller_key_id: id.clone(),
                    caller_key_name: if id.is_empty() {
                        name.clone()
                    } else {
                        String::new()
                    },
                    via: via.clone(),
                    daily: DailyStats::default(),
                    cost_sessions: Vec::new(),
                },
            );
        }
        let group = groups.get_mut(&key).expect("刚插入的来源分组");
        if !id.is_empty() && !name.is_empty() {
            group.caller_key_name = name;
        }
        if group.via.is_empty() && !via.is_empty() {
            group.via = via;
        }
        if !record.session.is_empty() && !group.cost_sessions.iter().any(|id| id == &record.session)
        {
            group.cost_sessions.push(record.session.clone());
        }
        group.daily.add(record);
    }
    let mut stats: Vec<_> = order
        .into_iter()
        .filter_map(|key| groups.remove(&key))
        .collect();
    stats.sort_by(|left, right| {
        right
            .daily
            .requests
            .cmp(&left.daily.requests)
            .then_with(|| left.agent.cmp(&right.agent))
            .then_with(|| left.caller_key_id.cmp(&right.caller_key_id))
            .then_with(|| left.caller_key_name.cmp(&right.caller_key_name))
    });
    stats
}

/// 会话展示用最后一条真实带有调用方字段的完成记录，不拿供应商账号填补。
fn caller_identity(records: &[&Record]) -> (String, String, String) {
    let mut id = String::new();
    let mut name = String::new();
    let mut via = String::new();
    for record in records {
        if !record.caller_key_id.is_empty() {
            id.clone_from(&record.caller_key_id);
        }
        if !record.caller_key_name.is_empty() {
            name.clone_from(&record.caller_key_name);
        }
        if !record.via.is_empty() {
            via.clone_from(&record.via);
        }
    }
    source_of(&id, &name, &via)
}

/// 一次只读扫描所选本地月的每日 Token 与调用数，并返回日志中最早的有效日期。
pub fn scan_month_usage(
    path: &std::path::Path,
    month_start: NaiveDate,
    month_end: NaiveDate,
) -> Result<(Vec<DayUsage>, Option<NaiveDate>), String> {
    scan_month_usage_with(path, month_start, month_end, false)
}

pub fn scan_month_usage_with(
    path: &std::path::Path,
    month_start: NaiveDate,
    month_end: NaiveDate,
    include_unassociated: bool,
) -> Result<(Vec<DayUsage>, Option<NaiveDate>), String> {
    let mut ledger = UsageLedger::spanning(month_start, month_end);
    ledger.set_include_unassociated(include_unassociated);
    let missing = crate::tail::scan_range_into(path, &mut ledger, month_start, month_end)?;
    if missing {
        return Err("历史日志文件未找到，无法确认所选月份用量".into());
    }
    Ok(ledger.days_in_range())
}

pub type ScopedDayUsage = (String, String, String, Vec<DayUsage>);
pub type MonthScopedUsage = (Vec<DayUsage>, Vec<ScopedDayUsage>, Option<NaiveDate>);

pub fn scan_month_scoped_usage(
    path: &std::path::Path,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<MonthScopedUsage, String> {
    scan_month_scoped_usage_with(path, start, end, false)
}

pub fn scan_month_scoped_usage_with(
    path: &std::path::Path,
    start: NaiveDate,
    end: NaiveDate,
    include_unassociated: bool,
) -> Result<MonthScopedUsage, String> {
    scan_month_scoped_usage_many(&[path], start, end, include_unassociated)
}

pub fn scan_month_scoped_usage_many(
    paths: &[&std::path::Path],
    start: NaiveDate,
    end: NaiveDate,
    include_unassociated: bool,
) -> Result<MonthScopedUsage, String> {
    let mut ledger = UsageLedger::spanning(start, end);
    ledger.set_include_unassociated(include_unassociated);
    let mut any_present = false;
    for path in paths {
        let missing = crate::tail::scan_range_into(path, &mut ledger, start, end)?;
        if !missing {
            any_present = true;
        }
    }
    if !any_present {
        return Err("历史日志文件未找到，无法确认月份用量".into());
    }
    let (days, earliest) = ledger.days_in_range();
    Ok((days, ledger.scoped_days_in_range(), earliest))
}

fn canonical_agent(agent: &str) -> String {
    let key = agent.to_lowercase().replace([' ', '_', '-'], "");
    match key.as_str() {
        "claudedesktop" => "Claude Desktop".into(),
        "claude" | "claudecode" => "Claude Code".into(),
        "codex" => "Codex".into(),
        "antigravitydesktop" => crate::agy::AGENT_DESKTOP.into(),
        "antigravitycli" | "agycli" => crate::agy::AGENT_CLI.into(),
        _ => agent.into(),
    }
}

/// 读取非空字符串字段；缺失和空值都保持未知。
fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}
/// 金额和耗时必须是非负有限数字，缺失值保持未知。
fn finite_number(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
}

/// 日志和定价接口共用的请求范围；原始会话/子身份不合并为展示别名。
pub(crate) struct RequestScope<'a> {
    pub session: &'a str,
    pub subagent: &'a str,
    pub provider: &'a str,
}

/// 带版本的 JSON 元组自动转义字段，账号或 rid 中的分隔符不会造成碰撞。
pub(crate) fn request_identity(
    route_id: &str,
    timestamp_ms: i64,
    account: &str,
    status: &str,
    rid: &str,
    scope: RequestScope<'_>,
) -> String {
    serde_json::to_string(&(
        "request-v2",
        route_id,
        timestamp_ms,
        account,
        status,
        rid,
        scope.session,
        scope.subagent,
        scope.provider,
    ))
    .expect("请求身份仅含可序列化的字符串和整数")
}

/// 定价接口可能不回报子身份；仅在去掉子身份后仍唯一时允许配对。
pub(crate) fn identity_without_subagent(identity: &str) -> Option<String> {
    type Fields = (
        String,
        String,
        i64,
        String,
        String,
        String,
        String,
        String,
        String,
    );
    let (version, route, time, account, status, rid, session, _, provider): Fields =
        serde_json::from_str(identity).ok()?;
    if version != "request-v2" {
        return None;
    }
    Some(request_identity(
        &route,
        time,
        &account,
        &status,
        &rid,
        RequestScope {
            session: &session,
            subagent: "",
            provider: &provider,
        },
    ))
}

/// 当日账本、详情与履历共用同一去重口径；账号为空时与展示口径一致回退 host。
fn record_identity(value: &Value, timestamp_ms: i64) -> String {
    request_identity(
        &value
            .get("route_id")
            .map(Value::to_string)
            .unwrap_or_default(),
        timestamp_ms,
        string(value, "providerAccount")
            .or_else(|| string(value, "host"))
            .unwrap_or(""),
        &value
            .get("status")
            .map(Value::to_string)
            .unwrap_or_default(),
        string(value, "rid").unwrap_or(""),
        RequestScope {
            session: string(value, "session").unwrap_or(""),
            subagent: string(value, "subagent").unwrap_or(""),
            provider: string(value, "provider").unwrap_or(""),
        },
    )
}

/// 履历查询的单行解析结果。与账本记录不同，计数保留“未记录”与真实 0 的区别，
/// 并单独保留响应报告模型与 handed_on 中间尝试标记。
#[derive(Clone, Debug)]
pub(crate) struct RawHistoryRecord {
    pub identity: String,
    pub route_id: Option<i64>,
    pub session: String,
    pub subagent: String,
    pub timestamp_ms: i64,
    /// 请求开始时间的本地日期，用于自然日窗口过滤。
    pub day: NaiveDate,
    /// 日志 model 字段（发送模型）；响应报告模型单独见 served。
    pub model: String,
    pub served: Option<String>,
    pub provider: String,
    pub account: String,
    pub effort: String,
    pub status: Option<u16>,
    pub tries: u64,
    /// 失败后转交下一尝试的计费行；不是请求的最终结果，不作为独立请求展示。
    pub handed_on: bool,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub duration_ms: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub stop: String,
    pub turn: Option<i64>,
    pub turn_start_ms: Option<i64>,
    pub local_source: bool,
}

/// 履历单行解析结果：坏行计入提示，分类器调用与无会话身份按账本口径忽略。
#[derive(Clone, Debug)]
pub(crate) enum ParsedHistoryLine {
    Malformed,
    Ignored,
    Record(Box<RawHistoryRecord>),
}

/// 与账本同一 JSON 契约的窄解析；仅供按需履历查询复用，不改变当日聚合口径。
pub(crate) fn parse_history_line(line: &[u8]) -> ParsedHistoryLine {
    if line.iter().all(u8::is_ascii_whitespace) {
        return ParsedHistoryLine::Ignored;
    }
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return ParsedHistoryLine::Malformed;
    };
    if !value.is_object() {
        return ParsedHistoryLine::Malformed;
    }
    if value.get("kind").and_then(Value::as_str) == Some("routing") {
        return ParsedHistoryLine::Ignored;
    }
    // 无会话身份的记录无法准确归属会话，与账本一致直接忽略。
    let session = string(&value, "session").unwrap_or("");
    if session.is_empty() {
        return ParsedHistoryLine::Ignored;
    }
    let Some(timestamp) =
        string(&value, "t").and_then(|text| DateTime::parse_from_rfc3339(text).ok())
    else {
        return ParsedHistoryLine::Malformed;
    };
    let count = |key: &str| value.get(key).and_then(Value::as_u64);
    ParsedHistoryLine::Record(Box::new(RawHistoryRecord {
        identity: record_identity(&value, timestamp.timestamp_millis()),
        route_id: value.get("route_id").and_then(Value::as_i64),
        session: session.into(),
        subagent: string(&value, "subagent").unwrap_or("").into(),
        timestamp_ms: timestamp.timestamp_millis(),
        day: timestamp.with_timezone(&Local).date_naive(),
        model: string(&value, "model").unwrap_or("").into(),
        served: string(&value, "served").map(str::to_owned),
        provider: string(&value, "provider").unwrap_or("").into(),
        account: string(&value, "providerAccount")
            .filter(|s| !s.is_empty())
            .or_else(|| string(&value, "host"))
            .unwrap_or("账号未提供")
            .into(),
        effort: string(&value, "effort").unwrap_or("").into(),
        status: value
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|status| u16::try_from(status).ok()),
        tries: count("tries").unwrap_or(1).max(1),
        handed_on: value
            .get("handed_on")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        input: count("in"),
        output: count("out"),
        cache_read: count("cache_read"),
        duration_ms: finite_number(&value, "ms"),
        ttft_ms: finite_number(&value, "ttft_ms"),
        stop: string(&value, "stop").unwrap_or("").into(),
        turn: value.get("turn").and_then(Value::as_i64),
        turn_start_ms: value.get("turn_start_ms").and_then(Value::as_i64),
        local_source: value
            .get("agy_local")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || string(&value, "rid").is_some_and(|rid| rid.starts_with(crate::agy::RID_PREFIX)),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    /// 构造固定日期样本，避免测试依赖机器时区和当前日期。
    fn fixture(id: u64, session: &str, status: u16) -> Value {
        json!({"route_id":id,"t":format!("2026-10-20T00:00:{:02}+00:00",id),"session":session,"providerAccount":"one@example.com","agent":"claude-desktop","model":"gpt-test","effort":"high","status":status,"in":100,"out":100,"cache_read":800,"ms":3000,"ttft_ms":1000})
    }
    /// 将样本加入与其本地时间相同日期的账本。
    fn ledger() -> UsageLedger {
        UsageLedger::new(
            DateTime::parse_from_rfc3339("2026-10-20T00:00:00Z")
                .unwrap()
                .with_timezone(&Local)
                .date_naive(),
        )
    }

    /// 当天没有任何有效记录时，历史坏行不显示“保留有效数据”。
    #[test]
    fn empty_day_hides_malformed_warning_until_valid_records_exist() {
        let mut ledger = ledger();
        ledger.ingest(b"not json");
        let view = ledger.snapshot("h", "ready", None);
        assert!(view.sessions.is_empty());
        assert_eq!(view.state, "waiting");
        assert_eq!(view.watch_label, "等待今日记录");
        assert!(view.error.is_none());
        ledger.ingest(fixture(1, "alpha", 200).to_string().as_bytes());
        ledger.ingest(b"still bad");
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.daily.requests, 1);
        assert_eq!(view.state, "warning");
        assert_eq!(view.watch_label, "读取异常 · 保留有效数据");
    }

    /// 首字时间被戳到请求末尾时，生成窗口只剩几十毫秒，折算速度失真，不计入速度统计。
    #[test]
    fn implausible_speed_samples_are_excluded() {
        let mut ledger = ledger();
        let mut bogus = fixture(1, "one", 200);
        bogus["out"] = json!(7241);
        bogus["ms"] = json!(74407);
        bogus["ttft_ms"] = json!(74386);
        ledger.ingest(bogus.to_string().as_bytes());
        let mut capped = fixture(2, "one", 200);
        capped["out"] = json!(3000);
        capped["ms"] = json!(2500);
        capped["ttft_ms"] = json!(1000);
        ledger.ingest(capped.to_string().as_bytes());
        let mut long = fixture(3, "one", 200);
        long["out"] = json!(4000);
        long["ms"] = json!(2000);
        long["ttft_ms"] = json!(1000);
        ledger.ingest(long.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.daily.speed_samples, 2);
        assert!((view.daily.tokens_per_second.unwrap() - 2800.0).abs() < 1e-6);
        let group = view
            .model_usage
            .iter()
            .find(|item| item.model == "gpt-test")
            .unwrap();
        assert_eq!(group.speed_samples, 2);
        assert!((group.output_tokens as f64 * 1000.0 / group.generation_ms - 2800.0).abs() < 1e-6);
        let session = view.sessions.iter().find(|item| item.id == "one").unwrap();
        let shown: Vec<f64> = session
            .routes
            .iter()
            .filter_map(|card| card.tokens_per_second)
            .collect();
        assert!(shown.iter().any(|speed| (*speed - 4000.0).abs() < 1e-6));
        assert!(shown.iter().all(|speed| *speed <= 4000.0 + 1e-6));
    }

    /// 小时桶与日总量一致；同一条完成记录去重，子请求计入所属会话。
    #[test]
    fn hourly_tokens_follow_local_time_and_session_scope() {
        let mut ledger = ledger();
        let mut first = fixture(1, "one", 200);
        let stamp = DateTime::parse_from_rfc3339(first["t"].as_str().unwrap())
            .unwrap()
            .with_timezone(&Local);
        let hour = stamp.hour() as usize;
        first["cache_read"] = json!(100);
        ledger.ingest(first.to_string().as_bytes());
        ledger.ingest(first.to_string().as_bytes());
        let mut child = fixture(2, "one", 200);
        child["subagent"] = json!("child-one");
        ledger.ingest(child.to_string().as_bytes());
        ledger.ingest(fixture(3, "two", 200).to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.daily.hourly[hour].tokens, 2300);
        assert_eq!(
            view.daily
                .hourly
                .iter()
                .map(|bucket| bucket.tokens)
                .sum::<u64>(),
            view.daily.tokens
        );
        let one = view
            .sessions
            .iter()
            .find(|session| session.id == "one")
            .unwrap();
        assert_eq!(one.daily.hourly[hour].tokens, 1300);
        assert_eq!(
            view.daily
                .hourly
                .iter()
                .filter(|bucket| bucket.tokens > 0)
                .count(),
            1
        );
        assert!(view.daily.hourly.iter().all(|bucket| bucket.cost.is_none()));
        ledger.change_day(ledger.day + chrono::Duration::days(1));
        assert!(ledger
            .snapshot("h", "ready", None)
            .daily
            .hourly
            .iter()
            .all(|bucket| bucket.tokens == 0));
    }

    /// 全局速度统计当天全部有效请求，和按日历史查询采用同一加权口径。
    #[test]
    fn global_speed_uses_all_day_sessions() {
        let mut ledger = ledger();
        for id in 1..=11 {
            let mut value = fixture(id, &format!("session-{id:02}"), 200);
            value["out"] = json!(if id == 1 { 1000 } else { 100 });
            ledger.ingest(value.to_string().as_bytes());
        }
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.sessions.len(), 11);
        assert_eq!(view.daily.speed_samples, 11);
        assert_eq!(view.daily.tokens_per_second, Some(2000.0 / 22.0));
        assert_eq!(view.sessions[10].daily.tokens_per_second, Some(500.0));
    }

    /// 检查当日分组、重复跳过、路由分类器排除和加权速度。
    #[test]
    fn aggregates_sessions_without_double_counting() {
        let mut ledger = ledger();
        let first = fixture(1, "alpha", 200);
        ledger.ingest(first.to_string().as_bytes());
        ledger.ingest(first.to_string().as_bytes());
        let mut second = fixture(2, "beta", 200);
        second["credits"] = json!(1.25);
        ledger.ingest(second.to_string().as_bytes());
        second["kind"] = json!("routing");
        ledger.ingest(second.to_string().as_bytes());
        let view = ledger.snapshot("localhost", "ready", None);
        assert_eq!(view.daily.requests, 2);
        assert_eq!(view.daily.tokens, 2000);
        assert_eq!(view.daily.credits, Some(1.25));
        assert_eq!(view.daily.credited_requests, 1);
        assert_eq!(view.daily.tokens_per_second, Some(50.0));
        assert_eq!(view.sessions.len(), 2);
    }
    /// 失败之后成功才显示恢复，取消不表示账号冷却，重试次数仅陈述日志事实。
    #[test]
    fn distinguishes_failure_cancel_and_recovery() {
        let mut ledger = ledger();
        ledger.ingest(fixture(1, "alpha", 503).to_string().as_bytes());
        assert_eq!(
            ledger.snapshot("h", "ready", None).sessions[0].routes[0].state,
            "failed"
        );
        ledger.ingest(fixture(2, "alpha", 200).to_string().as_bytes());
        let recovered = ledger.snapshot("h", "ready", None);
        assert_eq!(recovered.sessions[0].routes.len(), 1);
        assert_eq!(recovered.sessions[0].routes[0].state, "recovered");
        ledger.ingest(fixture(3, "beta", 499).to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.sessions[0].routes[0].state, "cancelled");
        assert!(!view.sessions[0].notes[0].text.contains("完成"));
    }
    /// 缺费用和生成时间保持未知；无 session 的记录彻底排除，保留已标记的短记录。
    #[test]
    fn missing_fields_and_out_of_order_records_remain_truthful() {
        let mut ledger = ledger();
        let mut anonymous = fixture(1, "", 200);
        anonymous.as_object_mut().unwrap().remove("ttft_ms");
        anonymous["out"] = json!(531);
        ledger.ingest(anonymous.to_string().as_bytes());
        assert!(ledger.snapshot("h", "ready", None).sessions.is_empty());

        let mut identified = fixture(2, "alpha", 200);
        identified.as_object_mut().unwrap().remove("ttft_ms");
        ledger.ingest(fixture(3, "alpha", 503).to_string().as_bytes());
        ledger.ingest(identified.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.sessions[0].label, "未命名会话");
        assert_eq!(view.sessions[0].routes[0].state, "recovered");
        assert_eq!(view.daily.credits, None);
        assert_eq!(view.daily.tokens_per_second, None);
        assert_eq!(view.daily.requests, 2);
    }

    /// 无密钥时 via 进入来源名和 sourceKey；有密钥时 via 只是标签，不改 sourceKey。
    #[test]
    fn via_groups_only_when_caller_key_is_absent() {
        let mut ledger = ledger();
        let mut keyed = fixture(1, "alpha", 200);
        keyed["callerKeyId"] = json!("key-1");
        keyed["callerKeyName"] = json!("密钥甲");
        keyed["via"] = json!("admin-device");
        ledger.ingest(keyed.to_string().as_bytes());
        let mut bare = fixture(2, "beta", 200);
        bare["via"] = json!("admin-device");
        ledger.ingest(bare.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.sessions.len(), 2);
        let keyed_session = view
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap();
        assert_eq!(keyed_session.caller_key_id, "key-1");
        assert_eq!(keyed_session.caller_key_name, "密钥甲");
        assert_eq!(keyed_session.via, "admin-device");
        let bare_session = view
            .sessions
            .iter()
            .find(|session| session.id == "beta")
            .unwrap();
        assert!(bare_session.caller_key_id.is_empty());
        assert_eq!(bare_session.caller_key_name, "admin-device");
        assert_eq!(bare_session.via, "admin-device");
        let keyed_group = view
            .agent_stats
            .iter()
            .find(|group| group.caller_key_id == "key-1")
            .unwrap();
        assert_eq!(keyed_group.via, "admin-device");
        assert_eq!(
            composed_source_key(
                &keyed_group.agent,
                &keyed_group.caller_key_id,
                &keyed_group.caller_key_name
            ),
            serde_json::to_string(&[&keyed_group.agent, "key-1"]).unwrap()
        );
        let via_group = view
            .agent_stats
            .iter()
            .find(|group| group.caller_key_id.is_empty())
            .unwrap();
        assert_eq!(via_group.caller_key_name, "admin-device");
        assert_eq!(view.daily.requests, 2);
    }

    /// 所有无会话身份的记录都过滤，不受输出量影响；有身份短记录照常统计。
    #[test]
    fn drops_all_sessionless_records_and_keeps_identified_short_output() {
        let mut ledger = ledger();
        ledger.ingest(fixture(1, "", 200).to_string().as_bytes());
        let mut long = fixture(2, "", 200);
        long["out"] = json!(531);
        ledger.ingest(long.to_string().as_bytes());
        let mut identified = fixture(3, "alpha", 200);
        identified["out"] = json!(18);
        ledger.ingest(identified.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.sessions.len(), 1);
        assert_eq!(view.sessions[0].id, "alpha");
        assert_eq!(view.daily.requests, 1);
    }

    /// 子 Agent 只计入会话与全局统计一次，不占据父会话的完成卡片。
    #[test]
    fn completed_children_stay_out_of_root_routes_and_count_once() {
        let mut ledger = ledger();
        ledger.ingest(fixture(1, "alpha", 200).to_string().as_bytes());
        let mut child = fixture(2, "alpha", 200);
        child["subagent"] = json!("agent-child-1");
        child["providerAccount"] = json!("child@example.com");
        child["out"] = json!(200);
        ledger.ingest(child.to_string().as_bytes());
        let mut only_child = fixture(3, "beta", 503);
        only_child["subagent"] = json!("agent-only");
        ledger.ingest(only_child.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.daily.requests, 3);
        let alpha = view
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap();
        assert_eq!(alpha.routes.len(), 1);
        assert!(alpha.routes[0].subagent_id.is_none());
        assert!(alpha.routes[0].current);
        assert!(alpha.subagents.is_empty());
        assert_eq!(alpha.subagent_history["agent-child-1"].tokens, Some(1_100));
        assert_eq!(alpha.daily.requests, 2);
        let accounts: Vec<_> = alpha
            .quota_routes
            .iter()
            .map(|card| card.account.as_str())
            .collect();
        assert!(accounts.contains(&"one@example.com") && accounts.contains(&"child@example.com"));
        assert_eq!(alpha.completed_subagents.len(), 1);
        assert_eq!(
            alpha.completed_subagents[0].subagent_id.as_deref(),
            Some("agent-child-1")
        );
        assert!(!alpha.completed_subagents[0].current);
        assert_eq!(
            alpha.completed_subagents[0].subagent_label.as_deref(),
            Some("子 Agent agent-ch")
        );
        let mut same_name = fixture(4, "alpha", 200);
        same_name["subagent"] = json!("agent-child-2");
        same_name["provider"] = json!("other");
        same_name["providerAccount"] = json!("one@example.com");
        ledger.ingest(same_name.to_string().as_bytes());
        let split = ledger.snapshot("h", "ready", None);
        let alpha = split
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap();
        assert_eq!(
            alpha
                .quota_routes
                .iter()
                .filter(|card| card.account == "one@example.com")
                .count(),
            2
        );
        let mut other_root = fixture(5, "alpha", 200);
        other_root["provider"] = json!("ProviderB");
        other_root["providerAccount"] = json!("shared@example.com");
        ledger.ingest(other_root.to_string().as_bytes());
        let mut first_root = fixture(6, "alpha", 200);
        first_root["provider"] = json!("providerA");
        first_root["providerAccount"] = json!("shared@example.com");
        ledger.ingest(first_root.to_string().as_bytes());
        let roots = ledger.snapshot("h", "ready", None);
        let shared: Vec<_> = roots
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap()
            .quota_routes
            .iter()
            .filter(|card| card.account == "shared@example.com")
            .map(|card| card.provider.to_ascii_lowercase())
            .collect();
        assert!(shared.contains(&"providera".into()) && shared.contains(&"providerb".into()));
        let beta = view
            .sessions
            .iter()
            .find(|session| session.id == "beta")
            .unwrap();
        assert!(beta.routes.is_empty());
        assert_eq!(beta.notes[0].text, "子 Agent 请求中");
        assert_eq!(beta.quota_routes.len(), 1);
        assert_eq!(beta.daily.requests, 1);
    }

    /// 每个子 Agent 只暴露最新完成行；缓存命中率按全部完成记录加权，分母为零保持未知。
    #[test]
    fn completed_children_are_unique_and_cache_rate_is_weighted() {
        let mut ledger = ledger();
        let mut first = fixture(1, "11111111-1111-1111-1111-111111111111", 200);
        first["subagent"] = json!("child-one");
        first["in"] = json!(100);
        first["cache_read"] = json!(300);
        ledger.ingest(first.to_string().as_bytes());
        let mut newer = fixture(2, "11111111-1111-1111-1111-111111111111", 503);
        newer["subagent"] = json!("child-one");
        newer["in"] = json!(0);
        newer["out"] = json!(0);
        newer["cache_read"] = json!(0);
        ledger.ingest(newer.to_string().as_bytes());
        let mut other = fixture(3, "11111111-1111-1111-1111-111111111111", 200);
        other["subagent"] = json!("child-two");
        other["in"] = json!(100);
        other["cache_read"] = json!(100);
        ledger.ingest(other.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        let session = &view.sessions[0];
        assert_eq!(session.completed_subagents.len(), 2);
        assert_eq!(session.subagent_history.len(), 2);
        let latest = session
            .completed_subagents
            .iter()
            .find(|card| card.subagent_id.as_deref() == Some("child-one"))
            .unwrap();
        assert_eq!(latest.state, "failed");
        assert_eq!(latest.tokens, Some(0));
        assert_eq!(session.daily.requests, 3);
        assert_eq!(session.daily.cache_hit_rate, Some(400.0 / 600.0));
        assert_eq!(view.daily.cache_hit_rate, Some(400.0 / 600.0));
        let empty = DailyStats::default();
        assert_eq!(empty.cache_hit_rate, None);
    }

    /// 从未成功的会话仍保留各账号最新失败、取消和未知根卡片。
    #[test]
    fn never_successful_session_keeps_failed_cancelled_and_unknown_roots() {
        let mut ledger = ledger();
        ledger.ingest(fixture(1, "alpha", 503).to_string().as_bytes());
        let mut cancelled = fixture(2, "alpha", 499);
        cancelled["providerAccount"] = json!("cancel@example.com");
        ledger.ingest(cancelled.to_string().as_bytes());
        let mut unknown = fixture(3, "alpha", 200);
        unknown["provider"] = json!("other");
        unknown["providerAccount"] = json!("unknown@example.com");
        unknown.as_object_mut().unwrap().remove("status");
        ledger.ingest(unknown.to_string().as_bytes());
        let mut child = fixture(4, "alpha", 200);
        child["subagent"] = json!("child-only-success");
        child["providerAccount"] = json!("child@example.com");
        ledger.ingest(child.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        let routes = &view.sessions[0].routes;
        assert_eq!(routes.len(), 3);
        assert!(routes
            .iter()
            .any(|card| card.state == "unknown" && card.current));
        assert!(routes
            .iter()
            .any(|card| card.state == "failed" && !card.current));
        assert!(routes
            .iter()
            .any(|card| card.state == "cancelled" && !card.current));
        assert!(routes.iter().all(|card| card.subagent_id.is_none()));
        assert_eq!(view.sessions[0].completed_subagents.len(), 1);
    }

    /// 较新成功根请求清掉同会话更早的失败根卡片，不跨会话；子请求成功不能清。
    #[test]
    fn newer_successful_root_clears_earlier_failed_roots_only_in_session() {
        let mut ledger = ledger();
        let mut earlier = fixture(1, "alpha", 200);
        earlier["providerAccount"] = json!("early@example.com");
        earlier["t"] = json!("2026-10-20T00:00:30+00:00");
        ledger.ingest(earlier.to_string().as_bytes());
        ledger.ingest(fixture(2, "alpha", 503).to_string().as_bytes());
        let mut cancelled = fixture(3, "alpha", 499);
        cancelled["providerAccount"] = json!("cancel@example.com");
        ledger.ingest(cancelled.to_string().as_bytes());
        let mut unknown = fixture(4, "alpha", 200);
        unknown["provider"] = json!("other");
        unknown["providerAccount"] = json!("unknown@example.com");
        unknown.as_object_mut().unwrap().remove("status");
        ledger.ingest(unknown.to_string().as_bytes());
        let mut other_session = fixture(5, "beta", 503);
        other_session["providerAccount"] = json!("stay@example.com");
        ledger.ingest(other_session.to_string().as_bytes());
        let held = ledger.snapshot("h", "ready", None);
        let alpha = held
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap();
        assert_eq!(alpha.routes.len(), 3);
        assert!(alpha
            .routes
            .iter()
            .any(|card| card.state == "unknown" && card.current));
        assert!(alpha.routes.iter().any(|card| card.state == "failed"));
        assert!(alpha.routes.iter().any(|card| card.state == "cancelled"));
        assert!(!alpha
            .routes
            .iter()
            .any(|card| card.state == "success" || card.state == "recovered"));

        let mut child = fixture(6, "alpha", 200);
        child["subagent"] = json!("child-success");
        child["providerAccount"] = json!("child@example.com");
        ledger.ingest(child.to_string().as_bytes());
        let after_child = ledger.snapshot("h", "ready", None);
        let alpha = after_child
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap();
        assert_eq!(alpha.routes.len(), 3);
        assert_eq!(alpha.completed_subagents.len(), 1);

        let mut success = fixture(7, "alpha", 200);
        success["providerAccount"] = json!("recovered@example.com");
        // 开始时间早于失败行，完成顺序仍以文件追加为准。
        success["t"] = json!("2026-10-20T00:00:00+00:00");
        ledger.ingest(success.to_string().as_bytes());
        let cleared = ledger.snapshot("h", "ready", None);
        let alpha = cleared
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap();
        assert_eq!(alpha.routes.len(), 1);
        assert_eq!(alpha.routes[0].account, "recovered@example.com");
        assert!(alpha.routes[0].current);
        assert!(matches!(
            alpha.routes[0].state.as_str(),
            "success" | "recovered"
        ));
        let beta = cleared
            .sessions
            .iter()
            .find(|session| session.id == "beta")
            .unwrap();
        assert_eq!(beta.routes.len(), 1);
        assert_eq!(beta.routes[0].state, "failed");

        let mut later = fixture(8, "alpha", 503);
        later["provider"] = json!("later");
        later["providerAccount"] = json!("again@example.com");
        ledger.ingest(later.to_string().as_bytes());
        let after_later = ledger.snapshot("h", "ready", None);
        let alpha = after_later
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap();
        assert_eq!(alpha.routes.len(), 1);
        assert_eq!(alpha.routes[0].state, "failed");
        assert!(alpha.routes[0].current);
        assert_eq!(alpha.daily.requests, 7);
    }

    /// 较新成功根请求清掉更早失败对照；成功之后的失败仍留下，且不编造冷却秒数。
    #[test]
    fn keeps_failed_account_when_another_account_succeeds() {
        let mut ledger = ledger();
        ledger.ingest(fixture(1, "alpha", 503).to_string().as_bytes());
        let mut other = fixture(2, "alpha", 200);
        other["providerAccount"] = json!("another@example.com");
        other["tries"] = json!(2);
        ledger.ingest(other.to_string().as_bytes());
        let cleared = ledger.snapshot("h", "ready", None);
        assert_eq!(cleared.sessions[0].routes.len(), 1);
        assert_eq!(cleared.sessions[0].routes[0].state, "recovered");
        let mut later = fixture(3, "alpha", 503);
        later["providerAccount"] = json!("later@example.com");
        ledger.ingest(later.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        let routes = &view.sessions[0].routes;
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].state, "failed");
        assert!(routes[0].current);
        assert!(routes[0].detail.contains("恢复时间未记录"));
        assert_eq!(view.sessions[0].notes[1].kind, "会话");
    }

    /// 请求开始时间可逆序，最新与恢复必须按文件完成顺序判断。
    #[test]
    fn completion_order_wins_over_start_timestamp() {
        let mut ledger = ledger();
        ledger.ingest(fixture(10, "alpha", 503).to_string().as_bytes());
        ledger.ingest(fixture(2, "alpha", 200).to_string().as_bytes());
        ledger.ingest(fixture(1, "beta", 200).to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.sessions[0].id, "beta");
        assert_eq!(view.sessions[1].routes[0].state, "recovered");
    }

    /// 完成卡的 updatedAt 是 t + ms 的真实完成时刻，刷新不随轮询续期。
    #[test]
    fn completed_card_updated_at_uses_finish_time_and_stays_fixed() {
        let mut ledger = ledger();
        ledger.ingest(fixture(1, "alpha", 200).to_string().as_bytes());
        let first = ledger.snapshot("h", "ready", None);
        let card = &first.sessions[0].routes[0];
        assert_eq!(card.updated_at.as_deref(), Some("2026-10-20T00:00:04.000Z"));
        // 现有 time 槽仍是日志里的开始时间 HH:mm:ss（本地时区）。
        let expected_time = DateTime::parse_from_rfc3339("2026-10-20T00:00:01Z")
            .unwrap()
            .with_timezone(&Local)
            .format("%H:%M:%S")
            .to_string();
        assert_eq!(card.time, expected_time);
        assert!(card.route_groups.is_empty(), "日志没有完整组链，不能猜");
        // 重复快照与毫秒缺失都不改变已结束卡的时间。
        let second = ledger.snapshot("h", "ready", None);
        assert_eq!(second.sessions[0].routes[0].updated_at, card.updated_at);
        let mut no_duration = fixture(2, "beta", 200);
        no_duration.as_object_mut().unwrap().remove("ms");
        ledger.ingest(no_duration.to_string().as_bytes());
        let view = ledger.snapshot("h", "ready", None);
        let beta = view
            .sessions
            .iter()
            .find(|session| session.id == "beta")
            .unwrap();
        assert_eq!(
            beta.routes[0].updated_at.as_deref(),
            Some("2026-10-20T00:00:02.000Z")
        );
    }

    /// 跨日清空且坏行不清掉有效画面。
    #[test]
    fn resets_at_midnight_and_keeps_valid_on_bad_line() {
        let mut ledger = ledger();
        ledger.ingest(fixture(1, "alpha", 200).to_string().as_bytes());
        ledger.ingest(b"{");
        assert_eq!(ledger.snapshot("h", "ready", None).state, "warning");
        assert_eq!(ledger.snapshot("h", "ready", None).sessions.len(), 1);
        assert!(ledger.change_day(ledger.day.succ_opt().unwrap()));
        assert_eq!(ledger.snapshot("h", "ready", None).daily.requests, 0);
    }

    /// 文案公式只使用真实字段；缺字段、无效分母和非有限耗时不冒充 0。
    #[test]
    fn formats_time_tokens_and_cache_without_inventing_values() {
        let mut ledger = ledger();
        let mut value = fixture(8, "alpha", 200);
        value["req"] = json!("group/smart-split");
        value["cache_write"] = json!(50);
        ledger.ingest(value.to_string().as_bytes());
        let note = &ledger.snapshot("h", "ready", None).sessions[0].notes[0];
        assert_eq!(note.time.len(), 8);
        assert!(note.text.contains("1.0k token"));
        assert!(note.text.contains("缓存命中率 88.9%（估算）"));
        assert!(note.text.contains("3.0s"));
        assert!(note.text.contains("1.0s 后首响"));
        assert!(!note.text.contains("cache_write") && !note.text.contains("50"));

        let mut missing = fixture(9, "beta", 200);
        missing.as_object_mut().unwrap().remove("ms");
        missing["ttft_ms"] = json!(f64::NAN);
        missing["in"] = json!(0);
        missing["out"] = json!(0);
        missing["cache_read"] = json!(0);
        ledger.ingest(missing.to_string().as_bytes());
        let incomplete = &ledger.snapshot("h", "ready", None).sessions[0].notes[0];
        assert!(!incomplete.text.contains("token"));
        assert!(!incomplete.text.contains("缓存命中率"));
        assert!(!incomplete.text.contains("NaN"));
        assert_eq!(
            ledger.snapshot("h", "ready", None).daily.tokens_per_second,
            Some(50.0)
        );
    }

    /// 回归 #14：无论上游 `in` 字段本身是否已含缓存写入，HUD 统一按 `in + out + cache_read` 计算总 Token，
    /// 且缓存命中率分母仅取 `in + cache_read`，不把 `cache_write` 重复叠加。
    #[test]
    fn cache_write_is_not_double_counted_across_input_semantics() {
        let mut included = ledger();
        let mut r1 = fixture(21, "alpha", 200);
        r1["in"] = json!(500);
        r1["out"] = json!(100);
        r1["cache_read"] = json!(500);
        r1["cache_write"] = json!(300);
        included.ingest(r1.to_string().as_bytes());
        let s1 = included.snapshot("h", "ready", None);
        assert_eq!(s1.daily.tokens, 1100);
        assert!((s1.daily.cache_hit_rate.unwrap() - 0.5).abs() < 1e-6);

        let mut excluded = ledger();
        let mut r2 = fixture(22, "alpha", 200);
        r2["in"] = json!(200);
        r2["out"] = json!(100);
        r2["cache_read"] = json!(800);
        r2["cache_write"] = json!(300);
        excluded.ingest(r2.to_string().as_bytes());
        let s2 = excluded.snapshot("h", "ready", None);
        assert_eq!(s2.daily.tokens, 1100);
        assert!((s2.daily.cache_hit_rate.unwrap() - 0.8).abs() < 1e-6);
    }

    #[test]
    fn month_scopes_separate_keys_and_merge_agent_aliases() {
        let day = ledger().day;
        let mut ledger = UsageLedger::spanning(day, day.succ_opt().unwrap());
        for (id, agent, key, output) in [
            (1, "claude-code", "a", 100),
            (2, "claude", "a", 200),
            (3, "claude-code", "b", 500),
        ] {
            let mut item = fixture(id, &format!("session-{id}"), 200);
            item["agent"] = json!(agent);
            item["callerKeyId"] = json!(key);
            item["out"] = json!(output);
            ledger.ingest(item.to_string().as_bytes());
        }
        let groups = ledger.scoped_days_in_range();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "Claude Code");
        assert_eq!(groups[0].1, "a");
        assert_eq!(groups[0].3[0].requests, 2);
        assert_eq!(
            groups[0].3[0].tokens + groups[1].3[0].tokens,
            ledger.day_stats().0.tokens
        );
        assert_eq!(groups[1].3[0].requests, 1);
    }

    #[test]
    fn caller_names_use_latest_timestamp_across_days_without_changing_stats() {
        let mut ledger = ledger();
        let mut old = fixture(1, "old-session", 200);
        old["callerKeyId"] = json!("stable-key");
        old["callerKeyName"] = json!("旧名称");
        ledger.ingest(old.to_string().as_bytes());
        let before = ledger.snapshot("h", "ready", None);
        let mut newer = fixture(2, "new-day-session", 200);
        newer["t"] = json!("2026-10-21T02:00:00Z");
        newer["callerKeyId"] = json!("stable-key");
        newer["callerKeyName"] = json!("最新名称");
        ledger.ingest(newer.to_string().as_bytes());
        ledger.ingest(old.to_string().as_bytes());
        let after = ledger.snapshot("h", "ready", None);
        assert_eq!(
            after.caller_key_names.get("stable-key").map(String::as_str),
            Some("最新名称")
        );
        assert_eq!(after.daily, before.daily);
        assert_eq!(after.sessions.len(), before.sessions.len());
        assert!(after.revision > before.revision);
        ledger.change_day(ledger.day.succ_opt().unwrap());
        assert_eq!(
            ledger.snapshot("h", "ready", None).caller_key_names["stable-key"],
            "最新名称"
        );
    }

    #[test]
    fn unknown_cache_is_excluded_without_dropping_usage() {
        let mut ledger = ledger();
        let mut unknown = fixture(1, "unknown-cache", 200);
        unknown["in"] = json!(200_000);
        unknown["cache_read"] = json!(0);
        unknown["cache_unknown"] = json!(true);
        ledger.ingest(unknown.to_string().as_bytes());
        let only_unknown = ledger.snapshot("h", "ready", None);
        assert_eq!(only_unknown.daily.cache_hit_rate, None);
        assert_eq!(only_unknown.daily.cache_denominator_tokens, 0);
        assert_eq!(only_unknown.daily.tokens, 200_100);
        assert!(!only_unknown.notes[0].text.contains("缓存命中率"));

        let mut hit = fixture(2, "known-cache", 200);
        hit["cache_unknown"] = json!(false);
        ledger.ingest(hit.to_string().as_bytes());
        let mut miss = fixture(3, "known-cache", 200);
        miss["cache_read"] = json!(0);
        ledger.ingest(miss.to_string().as_bytes());
        let mixed = ledger.snapshot("h", "ready", None);
        assert_eq!(mixed.daily.cache_hit_rate, Some(0.8));
        assert_eq!(mixed.daily.cache_read_tokens, 800);
        assert_eq!(mixed.daily.cache_denominator_tokens, 1000);
        assert_eq!(mixed.daily.requests, 3);
        assert_eq!(mixed.agent_stats[0].daily.cache_hit_rate, Some(0.8));
        assert_eq!(
            mixed
                .sessions
                .iter()
                .find(|s| s.id == "unknown-cache")
                .unwrap()
                .daily
                .cache_hit_rate,
            None
        );
        assert_eq!(
            mixed
                .sessions
                .iter()
                .find(|s| s.id == "known-cache")
                .unwrap()
                .daily
                .cache_hit_rate,
            Some(0.8)
        );
    }

    #[test]
    fn caller_groups_keep_all_records_and_weighted_metrics() {
        let mut ledger = ledger();
        for (id, key, name, input, cache, output) in [
            (1, "a", "W728", 100, 300, 200),
            (2, "a", "W728 新名", 300, 100, 400),
            (3, "b", "杨润杰", 50, 50, 100),
            (4, "", "只有名称", 20, 0, 100),
            (5, "", "另一个名称", 10, 30, 100),
        ] {
            let mut item = fixture(id, &format!("source-{id}"), 200);
            item["agent"] = json!("codex");
            item["callerKeyId"] = json!(key);
            item["callerKeyName"] = json!(name);
            item["in"] = json!(input);
            item["cache_read"] = json!(cache);
            item["out"] = json!(output);
            ledger.ingest(item.to_string().as_bytes());
        }
        let snapshot = ledger.snapshot("h", "ready", None);
        assert_eq!(snapshot.agent_stats.len(), 4);
        let group = snapshot
            .agent_stats
            .iter()
            .find(|group| group.caller_key_id == "a")
            .unwrap();
        assert_eq!(group.caller_key_name, "W728 新名");
        assert_eq!(group.daily.requests, 2);
        assert_eq!(group.daily.tokens, 1400);
        assert_eq!(group.daily.cache_hit_rate, Some(0.5));
        assert_eq!(group.daily.tokens_per_second, Some(150.0));
        assert_eq!(group.daily.cost, None);
        assert_eq!(
            snapshot
                .sessions
                .iter()
                .find(|session| session.id == "source-3")
                .unwrap()
                .caller_key_name,
            "杨润杰"
        );
    }

    /// 非对象、空文件和未换行记录都不形成路由，也不伪造时间。
    #[test]
    fn ignores_empty_non_object_and_incomplete_records() {
        let mut ledger = ledger();
        ledger.ingest(b"");
        ledger.ingest(b"[]");
        ledger.ingest(br#"{"route_id":1,"status":200}"#);
        let view = ledger.snapshot("h", "ready", None);
        assert!(view.sessions.is_empty());
        assert_eq!(view.notes[0].time, "--:--:--");
        assert_eq!(view.daily.requests, 0);
        assert_eq!(view.state, "waiting");
    }

    /// 跨日日志能记住最早有效记录日期，且按日独立扫描不会污染实时账本，同时完整统计当天全部会话。
    #[test]
    fn scans_historical_day_and_tracks_earliest_date() {
        let directory =
            std::env::temp_dir().join(format!("magpie-hud-day-scan-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.jsonl");
        let day1 = DateTime::parse_from_rfc3339("2026-10-18T02:00:00Z")
            .unwrap()
            .with_timezone(&Local)
            .date_naive();
        let day2 = DateTime::parse_from_rfc3339("2026-10-20T00:00:00Z")
            .unwrap()
            .with_timezone(&Local)
            .date_naive();
        let mut lines = Vec::new();
        for id in 1..=11 {
            let mut item = fixture(id, &format!("hist-{id:02}"), 200);
            item["t"] = json!(format!("2026-10-18T02:00:{id:02}Z"));
            item["out"] = json!(if id == 1 { 1000 } else { 100 });
            lines.push(item.to_string());
        }
        lines.push(fixture(20, "today-session", 200).to_string());
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let mut live_ledger = UsageLedger::new(day2);
        let mut cursor = crate::tail::LogCursor::default();
        cursor
            .update_for_day(&path, &mut live_ledger, day2)
            .unwrap();
        let live_view = live_ledger.snapshot("h", "ready", None);
        assert_eq!(live_view.date, day2.to_string());
        assert_eq!(live_view.earliest_date, day1.to_string());
        assert_eq!(live_view.daily.requests, 1);

        let (hist_daily, hist_agents, earliest) = scan_day_stats(&path, day1).unwrap();
        assert_eq!(earliest, Some(day1));
        assert_eq!(hist_daily.requests, 11);
        assert_eq!(hist_daily.speed_samples, 11);
        // 历史单日汇总包含全部 11 个会话（总输出 2000 / 22s），不截断为 10 个。
        assert!((hist_daily.tokens_per_second.unwrap() - 2000.0 / 22.0).abs() < 1e-6);
        assert!(hist_agents
            .iter()
            .all(|group| group.caller_key_id.is_empty()));
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 写一份只存在于临时目录的日志，测试结束后删除，不接触真实 Magpie 日志。
    fn temp_log(name: &str, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "magpie-hud-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.jsonl");
        std::fs::write(&path, body).unwrap();
        (directory, path)
    }

    /// 一条可计入的完成记录。Token 固定为 in + out + cache_read。
    fn month_line(stamp: &str, route: u64, session: &str, kind: Option<&str>) -> String {
        let mut value = json!({
            "route_id": route,
            "t": stamp,
            "session": session,
            "providerAccount": "one@example.com",
            "status": 200,
            "in": 100,
            "out": 20,
            "cache_read": 5,
            "ms": 2000,
            "ttft_ms": 1000
        });
        if let Some(kind) = kind {
            value["kind"] = json!(kind);
        }
        value.to_string()
    }

    #[test]
    fn model_usage_groups_sessions_sources_models_and_efforts() {
        let now = Local::now();
        let line = |route,
                    session,
                    agent,
                    key,
                    name,
                    model,
                    effort,
                    status,
                    input,
                    output,
                    cache| {
            json!({
            "route_id": route, "t": now.to_rfc3339(), "session": session, "agent": agent,
            "callerKeyId": key, "callerKeyName": name, "model": model, "effort": effort,
            "providerAccount": "a@example.com", "status": status, "in": input, "out": output, "cache_read": cache,
        }).to_string()
        };
        let mut ledger = UsageLedger::new(now.date_naive());
        for row in [
            line(
                1,
                "s1",
                "claude-desktop",
                "k1",
                "旧名",
                "gpt",
                "high",
                200,
                10,
                20,
                5,
            ),
            line(
                2,
                "s1",
                "claude-desktop",
                "k1",
                "新名",
                "gpt",
                "high",
                500,
                1,
                1,
                1,
            ),
            line(
                3,
                "s1",
                "claude-desktop",
                "k1",
                "新名",
                "gpt",
                "none",
                499,
                2,
                0,
                0,
            ),
            line(
                4,
                "s1",
                "claude-desktop",
                "k1",
                "新名",
                "gpt",
                "",
                200,
                3,
                0,
                0,
            ),
            line(
                5, "s1", "codex", "k2", "Codex", "glm", "medium", 200, 100, 0, 0,
            ),
            line(
                6,
                "s2",
                "claude-desktop",
                "k1",
                "新名",
                "gpt",
                "high",
                200,
                7,
                0,
                0,
            ),
            line(7, "s2", "other", "", "", "", "low", 0, 4, 0, 0),
        ] {
            ledger.ingest(row.as_bytes());
        }
        let mut handed: serde_json::Value = serde_json::from_str(&line(
            8,
            "s1",
            "claude-desktop",
            "k1",
            "新名",
            "gpt",
            "high",
            500,
            99,
            0,
            0,
        ))
        .unwrap();
        handed["handed_on"] = json!(true);
        ledger.ingest(handed.to_string().as_bytes());
        // 同一真实完成行重复读入仍只计一次；handed_on 中间尝试的 Token 仍按实际计费累计，
        // 但不增加最终请求调用次数，使 daily、日历与 model_usage 的调用次数口径一致。
        let duplicate = line(
            1,
            "s1",
            "claude-desktop",
            "k1",
            "旧名",
            "gpt",
            "high",
            200,
            10,
            20,
            5,
        );
        ledger.ingest(duplicate.as_bytes());
        let snapshot = ledger.snapshot("", "ready", None);
        assert_eq!(snapshot.daily.requests, 7);
        let usage = snapshot.model_usage;
        assert_eq!(usage.len(), 7);
        assert_eq!(usage.iter().map(|row| row.requests).sum::<u64>(), 7);
        assert_eq!(
            snapshot.daily.tokens,
            usage.iter().map(|row| row.tokens).sum::<u64>() + 99
        );
        let (days, _) = ledger.days_in_range();
        assert_eq!(days[0].requests, 7);
        assert_eq!(days[0].tokens, snapshot.daily.tokens);
        let scoped = ledger.scoped_days_in_range();
        assert_eq!(
            scoped
                .iter()
                .flat_map(|(_, _, _, items)| items)
                .map(|d| d.requests)
                .sum::<u64>(),
            7
        );
        let gpt_high = usage
            .iter()
            .find(|row| row.session == "s1" && row.effort == "high" && row.outcome == "success")
            .unwrap();
        assert_eq!(
            (
                gpt_high.agent.as_str(),
                gpt_high.model.as_str(),
                gpt_high.requests,
                gpt_high.tokens,
                gpt_high.caller_key_name.as_str()
            ),
            ("Claude Desktop", "gpt", 1, 35, "旧名")
        );
        assert!(usage
            .iter()
            .any(|row| row.outcome == "failed" && row.tokens == 3));
        assert!(usage
            .iter()
            .any(|row| row.effort == "none" && row.outcome == "cancelled"));
        assert!(usage
            .iter()
            .any(|row| row.effort == "强度未提供" && row.model == "gpt"));
        let unknown = usage
            .iter()
            .find(|row| row.session == "s2" && row.agent == "other")
            .unwrap();
        assert_eq!(
            (
                unknown.model.as_str(),
                unknown.outcome.as_str(),
                unknown.tokens
            ),
            ("服务模型未提供", "failed", 4)
        );
        assert_eq!(
            usage
                .iter()
                .filter(|row| row.session == "s2" && row.model == "gpt")
                .map(|row| row.requests)
                .sum::<u64>(),
            1
        );
    }

    #[test]
    fn model_usage_preserves_unknown_tokens_and_weights_speed() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        for (id, input, output, status, ms, ttft) in [
            (1, Some(10), Some(100), 200, 3000, 1000),
            (2, Some(0), Some(0), 200, 2000, 1000),
            (3, None, Some(50), 200, 2000, 1000),
            (4, Some(10), None, 200, 2000, 1000),
            (5, Some(10), Some(100), 500, 2000, 1000),
        ] {
            let row = json!({"route_id":id,"t":now.to_rfc3339(),"session":"s","model":"m","effort":"high",
                "status":status,"in":input,"out":output,"ms":ms,"ttft_ms":ttft});
            ledger.ingest(row.to_string().as_bytes());
        }
        let usage = ledger.snapshot("", "ready", None).model_usage;
        let success = usage.iter().find(|row| row.outcome == "success").unwrap();
        assert_eq!(
            (
                success.requests,
                success.tokens,
                success.unknown_token_requests
            ),
            (4, 110, 2)
        );
        assert_eq!(
            (
                success.output_tokens,
                success.generation_ms,
                success.speed_samples
            ),
            (150, 4000.0, 3)
        );
        let failed = usage.iter().find(|row| row.outcome == "failed").unwrap();
        assert_eq!(
            (
                failed.output_tokens,
                failed.generation_ms,
                failed.speed_samples
            ),
            (0, 0.0, 0)
        );
    }

    #[test]
    fn model_usage_aggregates_cache_tokens_and_skips_cache_unknown() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        for row in [
            json!({"route_id":1,"t":now.to_rfc3339(),"session":"s","model":"m","effort":"high","status":200,"in":200,"out":50,"cache_read":800}),
            json!({"route_id":2,"t":now.to_rfc3339(),"session":"s","model":"m","effort":"high","status":200,"in":100,"out":50,"cache_read":0,"cache_unknown":true}),
            json!({"route_id":3,"t":now.to_rfc3339(),"session":"s","model":"m","effort":"high","status":200,"in":100,"out":50,"cache_read":900}),
        ] {
            ledger.ingest(row.to_string().as_bytes());
        }
        let usage = ledger.snapshot("", "ready", None).model_usage;
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].cache_read_tokens, 1700);
        assert_eq!(usage[0].cache_denominator_tokens, 2000);
    }

    #[test]
    fn recent_requests_keep_forty_minutes_of_spans_for_trend_backfill() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let old = now - chrono::Duration::minutes(50);
        for (id, time, status, out, ms, ttft, extra) in [
            (1, old, 200, 10, 2000, 500, json!({})),
            (
                2,
                now,
                200,
                300,
                4000,
                1000,
                json!({"callerKeyId":"k1","callerKeyName":"Key"}),
            ),
            (3, now, 499, 20, 1500, 100, json!({"via":"dev"})),
            (4, now, 200, 99, 1000, 900, json!({"handed_on":true})),
        ] {
            let mut row = json!({"route_id":id,"t":time.to_rfc3339(),"session":"s","agent":"codex","model":"m",
                "status":status,"in":1,"out":out,"ms":ms,"ttft_ms":ttft});
            row.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            ledger.ingest(row.to_string().as_bytes());
        }
        let recent = ledger.snapshot("", "ready", None).recent_requests;
        let start = now.timestamp_millis();
        assert_eq!(recent.len(), 2, "超出 40 分钟与已转交的请求不回填");
        assert_eq!(
            recent[0],
            RecentRequest {
                session: "s".into(),
                agent: "codex".into(),
                caller_key_id: "k1".into(),
                caller_key_name: "Key".into(),
                start,
                end: start + 4000,
                first_token: Some(start + 1000),
                output: 300
            }
        );
        // 取消请求同样占用并发时段，已记录的首字仍可用于分配输出。
        assert_eq!(
            (
                recent[1].caller_key_name.as_str(),
                recent[1].first_token,
                recent[1].output
            ),
            ("dev", Some(start + 100), 20)
        );
    }

    #[test]
    fn trend_backfills_across_midnight_without_changing_daily_totals() {
        use chrono::TimeZone;
        let day = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let midnight = Local
            .from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .unwrap();
        let mut ledger = UsageLedger::new(day);
        for (id, minutes_ago) in [(1, 45), (2, 5)] {
            let start = midnight - chrono::Duration::minutes(minutes_ago);
            let row = json!({"route_id":id,"t":start.to_rfc3339(),"session":"s","status":200,
                "in":1,"out":60,"ms":120_000,"ttft_ms":2_000});
            ledger.ingest(row.to_string().as_bytes());
            ledger.ingest(row.to_string().as_bytes());
        }
        let recent = ledger.recent_requests(midnight.timestamp_millis());
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].end, midnight.timestamp_millis() - 180_000);
        assert_eq!(ledger.day_stats().0.requests, 0);
    }

    #[test]
    fn model_cost_rows_filter_aliases_sources_and_handed_on() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        for (id, session, agent, caller, handed_on) in [
            (1, "current", "claude-desktop", "k1", false),
            (2, "prior", "claude-desktop", "k1", false),
            (3, "current", "codex", "k2", false),
            (4, "current", "claude-desktop", "k1", true),
        ] {
            let row = json!({"route_id":id,"t":now.to_rfc3339(),"session":session,"agent":agent,
                "callerKeyId":caller,"model":"m","status":200,"in":1,"out":2,"handed_on":handed_on});
            ledger.ingest(row.to_string().as_bytes());
        }
        let aliases = HashMap::from([("prior".into(), "current".into())]);
        let rows = ledger.model_cost_rows(
            Some("current"),
            Some(r#"["Claude Desktop","k1"]"#),
            &aliases,
        );
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.session == "prior"));
        assert!(rows.iter().any(|r| r.session == "current"));
    }

    #[test]
    fn model_usage_and_cost_rows_prefer_served_model_over_group() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        for row in [
            json!({"route_id": 1, "t": now.to_rfc3339(), "session": "s1", "agent": "claude",
                "provider": "smallcat-magpie", "host": "magpie.smallcat.top",
                "model": "group/smart-split", "served": "glm-5.3", "effort": "high",
                "status": 200, "in": 100, "out": 40, "ms": 2000, "ttft_ms": 1000}),
            json!({"route_id": 2, "t": now.to_rfc3339(), "session": "s1", "agent": "claude",
                "provider": "smallcat-magpie", "host": "magpie.smallcat.top",
                "model": "group/smart-split", "served": "deepseek-v4.1-flash", "effort": "high",
                "status": 200, "in": 50, "out": 20, "ms": 1500, "ttft_ms": 500}),
            json!({"route_id": 3, "t": now.to_rfc3339(), "session": "s1", "agent": "claude",
                "provider": "smallcat-magpie", "host": "magpie.smallcat.top",
                "model": "group/smart-split", "effort": "high",
                "status": 499, "in": 0, "out": 0, "ms": 500}),
        ] {
            ledger.ingest(row.to_string().as_bytes());
        }
        let usage = ledger.snapshot("", "ready", None).model_usage;
        assert!(usage
            .iter()
            .any(|r| r.model == "glm-5.3" && r.tokens == 140 && r.output_tokens == 40));
        assert!(usage
            .iter()
            .any(|r| r.model == "deepseek-v4.1-flash" && r.tokens == 70 && r.output_tokens == 20));
        assert!(usage
            .iter()
            .any(|r| r.model == "group/smart-split" && r.outcome == "cancelled"));
        let cost_rows = ledger.model_cost_rows(None, None, &HashMap::new());
        let models: Vec<&str> = cost_rows.iter().map(|r| r.model.as_str()).collect();
        assert!(models.contains(&"glm-5.3"));
        assert!(models.contains(&"deepseek-v4.1-flash"));
        assert!(models.contains(&"group/smart-split"));
    }

    /// 一次扫描整月：跨月按本地日归属，重复、分类器、匿名、坏行与超长行都不计入。
    #[test]
    fn month_scan_assigns_local_days_and_excludes_non_requests() {
        let at = |year, month, day| {
            Local
                .with_ymd_and_hms(year, month, day, 12, 0, 0)
                .single()
                .unwrap()
                .to_rfc3339()
        };
        let before = at(2026, 3, 20);
        let first = at(2026, 4, 1);
        let late = at(2026, 4, 15);
        let after = at(2026, 5, 2);
        let mut lines = vec![
            month_line(&before, 1, "boundary", None),
            month_line(&first, 2, "kept", None),
            month_line(&first, 2, "kept", None),
            month_line(&late, 3, "kept", None),
            month_line(&late, 4, "classifier", Some("routing")),
            month_line(&late, 5, "", None),
            month_line(&after, 6, "next-month", None),
            "{not-json".into(),
        ];
        lines.push(format!(
            "{{\"route_id\":7,\"payload\":\"{}\"}}\n",
            "x".repeat(70_000)
        ));
        let (directory, path) = temp_log("month", &(lines.join("\n") + "\n"));
        let month_start = NaiveDate::from_ymd_opt(2026, 4, 1).unwrap();
        let month_end = NaiveDate::from_ymd_opt(2026, 4, 30).unwrap();

        let (days, earliest) = scan_month_usage(&path, month_start, month_end).unwrap();
        assert_eq!(days.len(), 30);
        assert_eq!(days.first().unwrap().date, month_start);
        assert_eq!(days.last().unwrap().date, month_end);
        // 三月的有效记录只用于确定最早日期，不进四月热力。
        assert_eq!(
            earliest,
            Some(
                DateTime::parse_from_rfc3339(&before)
                    .unwrap()
                    .with_timezone(&Local)
                    .date_naive()
            )
        );
        assert_eq!(days.iter().map(|day| day.requests).sum::<u64>(), 2);
        assert_eq!(days.iter().map(|day| day.tokens).sum::<u64>(), 250);
        let first_usage = days
            .iter()
            .find(|day| day.date == NaiveDate::from_ymd_opt(2026, 4, 1).unwrap())
            .unwrap();
        let late_usage = days
            .iter()
            .find(|day| day.date == NaiveDate::from_ymd_opt(2026, 4, 15).unwrap())
            .unwrap();
        assert_eq!((first_usage.requests, first_usage.tokens), (1, 125));
        assert_eq!((late_usage.requests, late_usage.tokens), (1, 125));
        assert!(days
            .iter()
            .filter(|day| day.date != first_usage.date && day.date != late_usage.date)
            .all(|day| day.requests == 0 && day.tokens == 0));

        let (single, _, _) = scan_day_stats(&path, first_usage.date).unwrap();
        assert_eq!(
            (single.requests, single.tokens),
            (first_usage.requests, first_usage.tokens)
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    /// UTC 时间按本地日期归属，跨时区的机器上也不会算到错误的月/日。
    #[test]
    fn month_scan_uses_local_date_for_utc_timestamp() {
        let stamp = "2026-04-01T12:00:00Z";
        let local_day = DateTime::parse_from_rfc3339(stamp)
            .unwrap()
            .with_timezone(&Local)
            .date_naive();
        let (directory, path) =
            temp_log("month-local", &(month_line(stamp, 1, "utc", None) + "\n"));
        let (days, _) = scan_month_usage(
            &path,
            NaiveDate::from_ymd_opt(2026, 4, 1).unwrap(),
            NaiveDate::from_ymd_opt(2026, 4, 30).unwrap(),
        )
        .unwrap();
        assert_eq!(days.len(), 30);
        assert_eq!(days.iter().map(|day| day.requests).sum::<u64>(), 1);
        let usage = days.iter().find(|day| day.date == local_day).unwrap();
        assert_eq!((usage.requests, usage.tokens), (1, 125));
        let _ = std::fs::remove_dir_all(directory);
    }

    /// 闰年二月必须给出 29 天，其中没有记录的日期也保留为 0。
    #[test]
    fn leap_february_returns_twenty_nine_days() {
        let stamp = Local
            .with_ymd_and_hms(2028, 2, 29, 12, 0, 0)
            .single()
            .unwrap()
            .to_rfc3339();
        let (directory, path) = temp_log("leap", &(month_line(&stamp, 1, "leap", None) + "\n"));
        let start = NaiveDate::from_ymd_opt(2028, 2, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2028, 2, 29).unwrap();
        let (days, earliest) = scan_month_usage(&path, start, end).unwrap();
        assert_eq!(days.len(), 29);
        assert_eq!(days[0].date, start);
        assert_eq!(days[28].date, end);
        assert_eq!(earliest, Some(end));
        assert_eq!(days.iter().map(|item| item.requests).sum::<u64>(), 1);
        assert_eq!(
            days.iter().find(|item| item.date == end).unwrap().tokens,
            125
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    /// 文件不存在时不能把整月伪装成全 0。
    #[test]
    fn missing_month_log_is_an_error() {
        let missing = std::env::temp_dir().join(format!(
            "magpie-hud-missing-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let start = NaiveDate::from_ymd_opt(2026, 4, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 4, 30).unwrap();
        let error = scan_month_usage(&missing, start, end).unwrap_err();
        assert!(error.contains("未找到"));
    }

    #[test]
    fn concurrent_records_keep_session_child_provider_and_host_identity() {
        let base = fixture(1, "parent-a", 200);
        let mut cases = vec![base.clone()];
        let mut session = base.clone();
        session["session"] = json!("parent-b");
        cases.push(session);
        for child in ["child-a", "child-b"] {
            let mut row = base.clone();
            row["subagent"] = json!(child);
            cases.push(row);
        }
        for host in ["host-a.example.com", "host-b.example.com"] {
            let mut row = base.clone();
            row["providerAccount"] = json!("");
            row["host"] = json!(host);
            cases.push(row);
        }
        let mut provider = base.clone();
        provider["provider"] = json!("other-vendor");
        cases.push(provider);
        let mut ledger = ledger();
        let mut history_ids = HashSet::new();
        for row in &cases {
            let bytes = row.to_string();
            ledger.ingest(bytes.as_bytes());
            ledger.ingest(bytes.as_bytes());
            match parse_history_line(bytes.as_bytes()) {
                ParsedHistoryLine::Record(record) => {
                    history_ids.insert(record.identity);
                }
                other => panic!("有效记录未解析：{other:?}"),
            }
        }
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(
            view.daily.requests, 7,
            "同毫秒的不同会话、子请求和账号不能被吞掉"
        );
        assert_eq!(view.daily.tokens, 7_000);
        assert_eq!(
            view.model_usage.iter().map(|row| row.requests).sum::<u64>(),
            7
        );
        assert_eq!(
            history_ids,
            ledger
                .records
                .iter()
                .map(|record| record.identity.clone())
                .collect()
        );
        assert_eq!(history_ids.len(), 7);
    }

    #[test]
    fn request_identity_escapes_fields_and_normalizes_account_fallback() {
        let mut first = fixture(1, "s", 200);
        first["providerAccount"] = json!("account|200");
        first["rid"] = json!("rid");
        let mut second = first.clone();
        second["providerAccount"] = json!("account");
        second["rid"] = json!("200|rid");
        let mut ledger = ledger();
        ledger.ingest(first.to_string().as_bytes());
        ledger.ingest(second.to_string().as_bytes());
        assert_eq!(ledger.records.len(), 2, "字段内分隔符不能拼出相同身份");
        let mut host = fixture(2, "s", 200);
        host.as_object_mut().unwrap().remove("providerAccount");
        host["host"] = json!("fallback.example.com");
        ledger.ingest(host.to_string().as_bytes());
        host["providerAccount"] = json!("");
        ledger.ingest(host.to_string().as_bytes());
        host["providerAccount"] = json!("fallback.example.com");
        host["host"] = json!("ignored.example.com");
        ledger.ingest(host.to_string().as_bytes());
        assert_eq!(
            ledger.records.len(),
            3,
            "缺省/空账号回退 host，显式账号优先，不重复计数"
        );
    }

    /// 履历窄解析与账本使用同一精确身份去重，并保留 served 与 handed_on 语义。
    #[test]
    fn history_parse_shares_ledger_identity() {
        let now = Local::now();
        let row = json!({"route_id":9,"t":now.to_rfc3339(),"session":"s","providerAccount":"a@b.c",
            "status":200,"rid":"r1","model":"m","served":"s9","in":1,"out":2});
        let bytes = row.to_string().into_bytes();
        let mut ledger = UsageLedger::new(now.date_naive());
        ledger.ingest(&bytes);
        ledger.ingest(&bytes);
        assert_eq!(ledger.records.len(), 1, "账本按身份去重");
        let record = match parse_history_line(&bytes) {
            ParsedHistoryLine::Record(record) => record,
            other => panic!("应当解析出记录，得到 {other:?}"),
        };
        assert_eq!(record.identity, ledger.records[0].identity);
        assert_eq!(record.model, "m");
        assert_eq!(record.served.as_deref(), Some("s9"));
        assert_eq!(
            (record.input, record.output, record.cache_read),
            (Some(1), Some(2), None)
        );
        assert!(!record.handed_on);
        // handed_on 行有自己的身份，但不是最终请求，由履历查询在入口排除。
        let handed = json!({"route_id":9,"t":now.to_rfc3339(),"session":"s","providerAccount":"c@d.e",
            "status":402,"handed_on":true});
        let record = match parse_history_line(handed.to_string().as_bytes()) {
            ParsedHistoryLine::Record(record) => record,
            other => panic!("应当解析出记录，得到 {other:?}"),
        };
        assert!(record.handed_on);
        assert_ne!(record.identity, ledger.records[0].identity);
    }

    #[test]
    fn trim_sessions_keeps_active_recent_quotas_sources_and_folds_model_usage() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let mut ledger = UsageLedger::new(day);
        let tz = Local::now().format("%:z").to_string();
        // 插入 12 条不同会话：前 2 条带独特账号与来源，后 10 条为同来源新会话
        for i in 0..12 {
            let (agent, provider, account) = match i {
                0 => ("Claude Code", "claude", "rare-account@example.com"),
                1 => ("Codex", "codex", "codex-account@example.com"),
                _ => ("Antigravity CLI", "antigravity", "Antigravity CLI"),
            };
            let line = serde_json::json!({
                "route_id": i + 1,
                "t": format!("2026-12-07T10:{:02}:00{tz}", i),
                "session": format!("s-{i}"),
                "agent": agent,
                "provider": provider,
                "providerAccount": account,
                "model": "gemini-4-neon",
                "effort": "high",
                "status": 200,
                "in": 100,
                "out": 50,
                "cache_read": 0,
                "ms": 2000,
                "ttft_ms": 500
            })
            .to_string();
            ledger.ingest(line.as_bytes());
        }
        let mut snapshot = ledger.snapshot("h", "ready", None);
        // 把非最近 3 条的 s-3 标记为活跃运行中
        if let Some(sess) = snapshot.sessions.iter_mut().find(|s| s.id == "s-3") {
            sess.routes[0].state = "running".into();
        }
        let total_tokens_before: u64 = snapshot.model_usage.iter().map(|m| m.tokens).sum();
        snapshot.trim_sessions(3);
        assert_eq!(snapshot.total_sessions, 12);
        // 保留：1 条活跃 (s-3) + 3 条最新非活跃 (s-11, s-10, s-9) + 2 条独特来源/账号兜底 (s-1, s-0) = 6 条
        let kept_ids: HashSet<_> = snapshot.sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(kept_ids.len(), 6);
        assert!(kept_ids.contains("s-3"));
        assert!(kept_ids.contains("s-11"));
        assert!(kept_ids.contains("s-10"));
        assert!(kept_ids.contains("s-9"));
        assert!(kept_ids.contains("s-1"));
        assert!(kept_ids.contains("s-0"));
        // 模型用量总计不丢失，且被裁会话折叠到了 session == ""
        let total_tokens_after: u64 = snapshot.model_usage.iter().map(|m| m.tokens).sum();
        assert_eq!(total_tokens_after, total_tokens_before);
        assert!(snapshot
            .model_usage
            .iter()
            .any(|m| m.session.is_empty() && m.requests == 6 && m.task_count == 6));
    }

    #[test]
    fn model_usage_aggregates_single_task_count_and_wall_duration() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let mut ledger = UsageLedger::new(day);
        let tz = Local::now().format("%:z").to_string();
        // 1) Antigravity 显式 turn=1：两步共享 turn_start_ms=t0，总墙钟 12s，模型耗时 7s。
        let t0 = DateTime::parse_from_rfc3339(&format!("2026-12-08T10:00:00{tz}"))
            .unwrap()
            .timestamp_millis();
        for line in [
            serde_json::json!({
                "rid": "agy:s-agy:1", "t": format!("2026-12-08T10:00:02{tz}"), "session": "s-agy",
                "agent": "Antigravity Desktop", "provider": "antigravity", "model": "gemini-4-neon",
                "effort": "high", "status": 200, "in": 1000, "out": 200, "cache_read": 0,
                "ms": 3000, "ttft_ms": 0, "agy_local": true, "turn": 1, "turn_start_ms": t0
            }),
            serde_json::json!({
                "rid": "agy:s-agy:2", "t": format!("2026-12-08T10:00:08{tz}"), "session": "s-agy",
                "agent": "Antigravity Desktop", "provider": "antigravity", "model": "gemini-4-neon",
                "effort": "high", "status": 200, "in": 1500, "out": 300, "cache_read": 0,
                "ms": 4000, "ttft_ms": 0, "agy_local": true, "turn": 1, "turn_start_ms": t0
            }),
            // 2) Magpie 网关：tool_calls -> stop 合成 1 个任务（墙钟 15s），下一条独立成第 2 个任务（墙钟 5s）。
            serde_json::json!({
                "route_id": 1, "t": format!("2026-12-08T10:01:00{tz}"), "session": "s-gw",
                "agent": "Claude Code", "provider": "anthropic", "model": "claude-fable-5-2",
                "effort": "high", "status": 200, "in": 500, "out": 100, "cache_read": 0,
                "ms": 4000, "ttft_ms": 500, "stop": "tool_calls"
            }),
            serde_json::json!({
                "route_id": 2, "t": format!("2026-12-08T10:01:10{tz}"), "session": "s-gw",
                "agent": "Claude Code", "provider": "anthropic", "model": "claude-fable-5-2",
                "effort": "high", "status": 200, "in": 600, "out": 150, "cache_read": 0,
                "ms": 5000, "ttft_ms": 500, "stop": "stop"
            }),
            serde_json::json!({
                "route_id": 3, "t": format!("2026-12-08T10:01:20{tz}"), "session": "s-gw",
                "agent": "Claude Code", "provider": "anthropic", "model": "claude-fable-5-2",
                "effort": "high", "status": 200, "in": 700, "out": 200, "cache_read": 0,
                "ms": 5000, "ttft_ms": 500, "stop": "stop"
            }),
        ] {
            ledger.ingest(line.to_string().as_bytes());
        }
        let snap = ledger.snapshot("h", "ready", None);
        let agy = snap
            .model_usage
            .iter()
            .find(|m| m.model == "gemini-4-neon")
            .unwrap();
        assert_eq!(agy.task_count, 1);
        assert_eq!(agy.task_duration_samples, 1);
        assert!(
            (agy.task_duration_ms - 12_000.0).abs() < 1.0,
            "应从 turn_start_ms 到末步完成计算 12s，得到 {}",
            agy.task_duration_ms
        );
        assert!((agy.task_model_ms - 7_000.0).abs() < 1.0);
        assert_eq!(agy.task_durations, vec![12_000]);
        assert_eq!(agy.task_model_durations, vec![7_000]);
        assert_eq!(
            agy.speed_tps_x10,
            vec![667, 750],
            "两条请求的 0.1 TPS 样本应为 66.7 和 75.0"
        );

        let gw = snap
            .model_usage
            .iter()
            .find(|m| m.model == "claude-fable-5-2")
            .unwrap();
        assert_eq!(gw.task_count, 2);
        assert_eq!(gw.task_duration_samples, 2);
        assert!(
            (gw.task_duration_ms - 20_000.0).abs() < 1.0,
            "两轮任务 15s + 5s = 20s，得到 {}",
            gw.task_duration_ms
        );
        assert!((gw.task_model_ms - 14_000.0).abs() < 1.0);
        assert_eq!(gw.task_durations, vec![15_000, 5_000]);
        assert_eq!(gw.task_model_durations, vec![9_000, 5_000]);
        assert_eq!(gw.speed_tps_x10, vec![286, 333, 444]);
    }
}
