use chrono::{DateTime, Local, NaiveDate, Offset, Timelike};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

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

pub const SNAPSHOT_RECENT_SESSION_CAP: usize = 30;
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HourlyStats {
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cost_partial: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DailyStats {
    pub requests: u64,
    pub tokens: u64,

    pub cost: Option<f64>,

    pub priced_requests: u64,

    pub unpriced_requests: u64,
    pub credits: Option<f64>,
    pub credited_requests: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub generation_ms: f64,
    pub speed_samples: u64,
    pub tokens_per_second: Option<f64>,

    pub cache_hit_rate: Option<f64>,

    pub cache_read_tokens: u64,
    pub cache_denominator_tokens: u64,

    pub cost_per_call: Option<f64>,

    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub ttft_total_ms: f64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub ttft_samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub task_count: u64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub task_duration_total_ms: f64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub task_duration_samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_model_ms: Option<f64>,

    pub hourly: [HourlyStats; 24],
}

impl DailyStats {
    fn add_with_exact_models(&mut self, record: &Record, exact_models: &HashSet<&str>) {
        if !record.handed_on {
            self.requests += 1;
        }
        self.tokens += record.tokens;
        self.input_tokens = self.input_tokens.saturating_add(record.input);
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
        if let Some(duration) = record.speed_duration_for(exact_models) {
            self.output_tokens += record.output;
            self.generation_ms += duration;
            self.speed_samples += 1;
            self.tokens_per_second = Some(self.output_tokens as f64 * 1000.0 / self.generation_ms);
        }
        if let Some(ttft) = record.valid_ttft() {
            self.ttft_total_ms += ttft;
            self.ttft_samples += 1;
            self.ttft_ms = Some(self.ttft_total_ms / self.ttft_samples as f64);
        }
    }
}

pub(crate) const MAX_TRUSTED_TPS: f64 = 2000.0;
const MIN_TRUSTED_WINDOW_MS: f64 = 1000.0;
const MAX_TRUSTED_TTFT_MS: f64 = 600_000.0;

pub(crate) fn trustworthy_speed(output: u64, generation_ms: f64) -> bool {
    generation_ms.is_finite()
        && generation_ms > 0.0
        && (generation_ms >= MIN_TRUSTED_WINDOW_MS
            || output as f64 * 1000.0 / generation_ms <= MAX_TRUSTED_TPS)
}

#[derive(Clone, Debug)]
struct Record {
    identity: String,
    route_id: Option<i64>,

    subagent: String,
    timestamp_ms: i64,
    order_ms: i64,
    day: NaiveDate,
    hour: usize,
    sequence: u64,
    time: String,
    session: String,
    agent: String,

    caller_key_id: String,
    caller_key_name: String,
    request: String,
    account: String,
    pin: Option<String>,

    model: String,
    served: Option<String>,

    via: String,
    provider: String,
    handed_on: bool,
    effort: String,
    status: Option<u16>,
    error: Option<String>,
    tries: u64,
    tokens: u64,

    tokens_known: bool,

    output_known: bool,
    input: u64,
    cache_read: u64,

    cache_unknown: bool,
    output: u64,
    duration_ms: Option<f64>,
    ttft_ms: Option<f64>,
    cache_hit_percent: Option<f64>,
    generation_ms: Option<f64>,
    credits: Option<f64>,
    /// 本地直采（不经过 Magpie 网关）的记录标记，如 Antigravity Desktop / CLI。
    local_source: bool,
    /// 本地直采记录自带的费用估算（USD），当定价目录未命中时作为兜底。
    local_cost: Option<f64>,
    /// 本地直采记录是否具备经会话数据库提取的真实首响时间戳（区分占位 0.0）。
    ttft_exact: bool,
    /// 日志 `t` 字段是否代表响应完成时间（Codex / Pi 为 true，区间 [t - ms, t]；Gateway / AGY 为 false，区间 [t, t + ms]）。
    timestamp_is_end: bool,
    /// 响应停止原因（如 tool_calls / tool_use / end_turn / stop / completed），用于无显式轮次时的任务切分。
    stop: String,
    /// 显式用户输入轮次序号（Antigravity transcript.jsonl 的 USER_INPUT 序号）。
    turn: Option<i64>,
    /// 该轮用户输入开始时间戳（毫秒），用于计算墙钟单任务耗时。
    turn_start_ms: Option<i64>,
}

impl Record {
    fn success(&self) -> bool {
        self.status
            .is_some_and(|status| (200..300).contains(&status))
    }

    fn has_exact_speed(&self) -> bool {
        !self.local_source || self.ttft_exact
    }

    fn speed_duration(&self) -> Option<f64> {
        let duration = self.generation_ms?;
        (self.success() && trustworthy_speed(self.output, duration)).then_some(duration)
    }

    fn speed_duration_for(&self, exact_models: &HashSet<&str>) -> Option<f64> {
        if !self.has_exact_speed() && exact_models.contains(self.shown_model()) {
            return None;
        }
        self.speed_duration()
    }

    fn interval_ms(&self) -> (i64, i64) {
        let dur = self
            .duration_ms
            .filter(|ms| ms.is_finite() && *ms > 0.0)
            .map(|ms| {
                if ms >= i64::MAX as f64 {
                    i64::MAX
                } else {
                    ms as i64
                }
            })
            .unwrap_or(0);
        if self.timestamp_is_end {
            (self.timestamp_ms.saturating_sub(dur), self.timestamp_ms)
        } else {
            (self.timestamp_ms, self.timestamp_ms.saturating_add(dur))
        }
    }

    fn start_timestamp_ms(&self) -> i64 {
        self.interval_ms().0
    }

    fn end_timestamp_ms(&self) -> i64 {
        self.interval_ms().1
    }

    fn valid_ttft(&self) -> Option<f64> {
        if self.handed_on || !self.success() || (self.local_source && !self.ttft_exact) {
            return None;
        }
        let ttft = self.ttft_ms?;
        if !ttft.is_finite() || !(0.0..=MAX_TRUSTED_TTFT_MS).contains(&ttft) {
            return None;
        }
        if let Some(dur) = self.duration_ms {
            if dur.is_finite() && dur > 0.0 && ttft > dur {
                return None;
            }
        }
        Some(ttft)
    }

    fn recency_key(&self) -> (i64, u64) {
        (self.order_ms, self.sequence)
    }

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

    fn updated_at(&self) -> Option<String> {
        let finished =
            finished_timestamp_ms(self.timestamp_ms, self.duration_ms, self.timestamp_is_end);
        DateTime::from_timestamp_millis(finished)
            .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    }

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
        if let Some(ttft) = self
            .ttft_ms
            .filter(|_| !self.local_source || self.ttft_exact)
        {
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RouteCard {
    pub id: String,
    pub session_id: String,
    pub session_label: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_session: Option<String>,
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    pub model: String,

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

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_label: Option<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_groups: Vec<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub note: Note,
}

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

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<RouteCard>,

    #[serde(
        default,
        rename = "completedSubagents",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub completed_subagents: Vec<RouteCard>,

    #[serde(skip)]
    pub subagent_history: HashMap<String, RouteCard>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota_routes: Vec<RouteCard>,
    pub notes: [Note; 2],
    pub daily: DailyStats,

    #[serde(default)]
    pub caller_key_id: String,

    #[serde(default)]
    pub caller_key_name: String,

    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub via: String,

    /// 该会话全部记录来自本地直采（不经过 Magpie 网关），如 Antigravity / 本机直连 Codex。
    #[serde(default, skip_serializing_if = "is_false")]
    pub local_direct: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AgentStats {
    pub agent: String,

    pub caller_key_id: String,

    pub caller_key_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub via: String,
    pub daily: DailyStats,

    #[serde(skip)]
    pub cost_sessions: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RouteSnapshot {
    pub revision: u64,

    pub ledger_revision: u64,
    #[serde(skip)]
    pub ledger_payload_key: u64,
    pub date: String,

    pub earliest_date: String,
    pub state: String,
    pub watch_label: String,
    pub magpie_host: String,
    pub sessions: Vec<SessionView>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub total_sessions: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<crate::live::DecisionView>,
    pub daily: DailyStats,

    #[serde(default)]
    pub agent_stats: Vec<AgentStats>,

    #[serde(default)]
    pub model_usage: Vec<ModelUsage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_prices: BTreeMap<String, crate::agy::ModelPrice>,
    #[serde(default)]
    pub recent_requests: Vec<RecentRequest>,
    pub caller_key_names: HashMap<String, String>,
    pub quotas: Vec<crate::telemetry::Quota>,
    pub quota_error: Option<String>,
    pub cost_error: Option<String>,
    pub notes: [Note; 2],
    pub error: Option<String>,
}

pub struct UsageLedger {
    day: NaiveDate,

    end_day: NaiveDate,
    earliest_day: Option<NaiveDate>,
    caller_key_names: HashMap<String, (i64, String)>,
    records: Vec<Record>,
    prior_requests: Vec<RecentRequest>,
    seen: HashSet<String>,
    pub revision: u64,
    malformed: u64,
    include_unassociated: bool,
    last_gateway_completed_ms: i64,
}

impl UsageLedger {
    pub fn new(day: NaiveDate) -> Self {
        Self::spanning(day, day)
    }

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
            last_gateway_completed_ms: i64::MIN,
        }
    }

    pub fn set_include_unassociated(&mut self, include: bool) {
        self.include_unassociated = include;
    }

    pub(crate) fn include_unassociated(&self) -> bool {
        self.include_unassociated
    }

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

    pub fn reset(&mut self) {
        let include = self.include_unassociated;
        let revision = self.revision + 1;
        *self = Self::new(self.day);
        self.include_unassociated = include;
        self.revision = revision;
    }

    pub fn ingest(&mut self, line: &[u8]) {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            return;
        }
        if trimmed[0] != b'{' {
            self.malformed += 1;
            self.revision += 1;
            return;
        }
        let Ok(raw) = serde_json::from_slice::<RawUsageLine<'_>>(trimmed) else {
            self.malformed += 1;
            self.revision += 1;
            return;
        };
        if raw.kind.as_str() == Some("routing") {
            return;
        }
        let session = raw.session.as_str().unwrap_or("");
        if session.is_empty() && !self.include_unassociated {
            return;
        }
        let timestamp = raw
            .t
            .as_str()
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok());
        let Some(timestamp) = timestamp else {
            self.malformed += 1;
            self.revision += 1;
            return;
        };
        let (record_day, hour, time_bytes) = local_date_time(&timestamp);
        self.earliest_day = Some(
            self.earliest_day
                .map_or(record_day, |earliest| earliest.min(record_day)),
        );
        let timestamp_ms = timestamp.timestamp_millis();
        if let (Some(id), Some(name)) = (raw.caller_key_id.as_str(), raw.caller_key_name.as_str()) {
            let update = self
                .caller_key_names
                .get(id)
                .is_none_or(|(previous, _)| timestamp_ms >= *previous);
            if update
                && self
                    .caller_key_names
                    .get(id)
                    .map(|(_, previous)| previous.as_str())
                    != Some(name)
            {
                self.caller_key_names
                    .insert(id.into(), (timestamp_ms, name.into()));
                self.revision += 1;
            } else if update {
                self.caller_key_names
                    .insert(id.into(), (timestamp_ms, name.into()));
            }
        }
        let duration = raw.ms.as_finite_f64();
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
        let identity = raw_record_identity(&raw, timestamp_ms);
        if !self.seen.insert(identity.clone()) {
            return;
        }
        let input_opt = raw.input.as_u64();
        let output_opt = raw.output.as_u64();
        let input = input_opt.unwrap_or(0);
        let output = output_opt.unwrap_or(0);
        let cache_read = raw.cache_read.as_u64().unwrap_or(0);
        let ttft = raw.ttft_ms.as_finite_f64();
        let generation = duration
            .zip(ttft)
            .map(|(ms, ttft)| ms - ttft)
            .filter(|ms| *ms > 0.0);
        let agent = crate::harness::resolve(
            raw.harness.as_str().unwrap_or_default(),
            raw.agent.as_str().unwrap_or_default(),
            [
                raw.client_name.as_str(),
                raw.client.as_str(),
                raw.originator.as_str(),
                raw.user_agent.as_str(),
            ]
            .into_iter()
            .flatten(),
        );
        let cache_unknown = raw.cache_unknown.as_bool().unwrap_or(false);
        let time = std::str::from_utf8(&time_bytes)
            .unwrap_or("00:00:00")
            .to_owned();
        let local_source = raw.local_source.as_bool().unwrap_or(false)
            || raw.agy_local.as_bool().unwrap_or(false)
            || raw.rid.as_str().is_some_and(|rid| {
                rid.starts_with(crate::agy::RID_PREFIX)
                    || rid.starts_with(crate::codex::RID_PREFIX)
                    || rid.starts_with(crate::pi::RID_PREFIX)
            });
        let timestamp_is_end = is_completion_timestamp(&raw, local_source, agent);
        let finished_ms = finished_timestamp_ms(timestamp_ms, duration, timestamp_is_end);
        let order_ms = if !local_source && !prior_day {
            let monotonic = finished_ms.max(self.last_gateway_completed_ms);
            self.last_gateway_completed_ms = monotonic;
            monotonic
        } else {
            finished_ms
        };
        let record = Record {
            identity,
            route_id: raw.route_id.as_i64(),
            subagent: raw.subagent.as_str().unwrap_or("").into(),
            timestamp_ms,
            order_ms,
            day: record_day,
            hour,
            sequence: self.records.len() as u64,
            time,
            session: session.into(),
            agent: agent.into(),
            caller_key_id: raw.caller_key_id.as_str().unwrap_or("").into(),
            caller_key_name: raw.caller_key_name.as_str().unwrap_or("").into(),
            request: raw.req.as_str().unwrap_or("请求模型未提供").into(),
            account: raw.display_account().into(),
            pin: raw
                .provider_pin
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            served: raw.served.as_str().map(str::to_owned),
            via: raw.via.as_str().unwrap_or("").into(),
            model: raw
                .model
                .as_str()
                .or_else(|| raw.served.as_str())
                .unwrap_or("服务模型未提供")
                .into(),
            handed_on: raw.handed_on.as_bool().unwrap_or(false),
            provider: raw.provider.as_str().unwrap_or("").into(),
            effort: raw.effort.as_str().unwrap_or("强度未提供").into(),
            status: raw.status.as_u64().and_then(|s| u16::try_from(s).ok()),
            error: raw.err.as_str().map(str::to_owned),
            tries: raw.tries.as_u64().unwrap_or(0).max(1),
            tokens: input.saturating_add(output).saturating_add(cache_read),
            tokens_known: input_opt.is_some() && output_opt.is_some(),
            output_known: output_opt.is_some(),
            input,
            cache_read,
            cache_unknown,
            output,
            duration_ms: duration,
            ttft_ms: ttft,
            cache_hit_percent: if cache_unknown {
                None
            } else {
                raw.input
                    .as_finite_f64()
                    .zip(raw.cache_read.as_finite_f64())
                    .and_then(|(input, cache)| {
                        (input + cache > 0.0).then_some(cache / (input + cache) * 100.0)
                    })
            },
            generation_ms: generation,
            credits: raw.credits.as_finite_f64(),
            local_source,
            local_cost: raw.local_cost.as_finite_f64().filter(|c| *c > 0.0),
            ttft_exact: raw.ttft_exact.as_bool().unwrap_or(false),
            timestamp_is_end,
            stop: raw.stop.as_str().unwrap_or("").into(),
            turn: raw.turn.as_i64(),
            turn_start_ms: raw.turn_start_ms.as_i64(),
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

    pub(crate) fn snapshot_key(&self) -> (u64, Option<NaiveDate>) {
        (self.revision, self.earliest_day)
    }

    pub fn snapshot(&self, host: &str, file_state: &str, error: Option<String>) -> RouteSnapshot {
        let exact_models = models_with_exact_speed(&self.records);
        let mut grouped: BTreeMap<&str, Vec<&Record>> = BTreeMap::new();
        let mut daily = DailyStats::default();
        for record in &self.records {
            daily.add_with_exact_models(record, &exact_models);
            if !record.session.is_empty() {
                grouped.entry(&record.session).or_default().push(record);
            }
        }
        let mut agent_stats = agent_groups(&self.records, &exact_models);
        let mut sessions = Vec::new();
        for (session, mut records) in grouped {
            records.sort_by_key(|record| record.recency_key());
            let latest = *records.last().unwrap();
            let root_records: Vec<_> = records
                .iter()
                .copied()
                .filter(|record| record.subagent.is_empty())
                .collect();
            let latest_root = root_records.last().copied();
            let label: String = if session.is_empty() {
                "未标记会话".into()
            } else {
                "未命名会话".into()
            };
            let mut account_history: HashMap<(String, &str), Vec<&Record>> = HashMap::new();
            let mut child_history: HashMap<&str, Vec<&Record>> = HashMap::new();
            let mut stats = DailyStats::default();
            for record in &records {
                stats.add_with_exact_models(record, &exact_models);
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
                    pin: record.pin.clone(),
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
                let latest_success = root_records
                    .iter()
                    .filter(|record| record.success())
                    .map(|record| record.recency_key())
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
                            && latest_success.is_none_or(|key| record.recency_key() > key));
                    if !retained {
                        continue;
                    }
                    let history_refs: Vec<_> = history
                        .iter()
                        .copied()
                        .filter(|item| item.subagent.is_empty())
                        .collect();
                    routes.push((
                        record.recency_key(),
                        card_for(record, current, &history_refs),
                    ));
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
                completed_subagents.push((record.recency_key(), card.clone()));
                subagent_history.insert((*child).to_owned(), card);
            }
            completed_subagents.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
            let completed_subagents: Vec<_> = completed_subagents
                .into_iter()
                .map(|(_, card)| card)
                .collect();
            type QuotaAccountKey = (String, String, Option<String>);
            type QuotaAccountEntry = ((i64, u64), RouteCard);
            let mut quota_by_account: HashMap<QuotaAccountKey, QuotaAccountEntry> = HashMap::new();
            for record in &records {
                let key = (
                    record.provider.to_ascii_lowercase(),
                    record.account.clone(),
                    record.pin.clone(),
                );
                let recency = record.recency_key();
                if quota_by_account
                    .get(&key)
                    .is_some_and(|(existing, _)| *existing >= recency)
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
                quota_by_account.insert(key, (recency, card_for(record, false, &history_refs)));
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
            sessions.push((
                latest.recency_key(),
                SessionView {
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
                    local_direct: records.iter().all(|record| record.local_source),
                },
            ));
        }
        sessions.sort_by(|(a_key, a), (b_key, b)| b_key.cmp(a_key).then_with(|| a.id.cmp(&b.id)));
        let mut sessions: Vec<SessionView> =
            sessions.into_iter().map(|(_, session)| session).collect();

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
        let model_usage = model_usage(&self.records);
        apply_model_usage_to_daily(&mut daily, model_usage.iter());
        for session in &mut sessions {
            apply_model_usage_to_daily(
                &mut session.daily,
                model_usage.iter().filter(|row| row.session == session.id),
            );
        }
        apply_model_usage_to_agents(&mut agent_stats, &model_usage);
        RouteSnapshot {
            revision: self.revision,
            ledger_revision: self.revision,
            ledger_payload_key: 0,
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
            model_usage,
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
    pub fn model_cost_rows(
        &self,
        session: Option<&str>,
        source_key: Option<&str>,
        aliases: &HashMap<String, String>,
    ) -> Vec<UsageDetailRow> {
        let exact_models = models_with_exact_speed(&self.records);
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
                source_key.is_none_or(|wanted| {
                    let (id, name, _) = source_of(&r.caller_key_id, &r.caller_key_name, &r.via);
                    let key = composed_source_key(&r.agent, &id, &name);
                    crate::harness::matches(wanted, &r.agent, &key)
                })
            })
            .map(|r| {
                let agent = r.agent.clone();
                let (id, name, via) = source_of(&r.caller_key_id, &r.caller_key_name, &r.via);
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
                    generation_ms: r.speed_duration_for(&exact_models),
                    cost_matchable: r.tokens_known,
                    local_source: r.local_source,
                    local_cost: r.local_cost,
                }
            })
            .collect()
    }

    pub fn local_cost_summary(
        &self,
        pricing: &crate::agy::AgyPricing,
    ) -> crate::agy::LocalCostSummary {
        let mut summary = crate::agy::LocalCostSummary::default();
        for r in self.records.iter().filter(|r| r.local_source) {
            let cost = r
                .tokens_known
                .then(|| pricing.price(&r.model, r.input, r.output, r.cache_read))
                .flatten()
                .or(r.local_cost);
            summary.record(&r.session, &r.agent, r.hour, cost);
        }
        summary
    }

    pub fn has_gateway_records(&self) -> bool {
        self.records.iter().any(|r| !r.local_source)
    }
    pub fn day_stats(&self) -> (DailyStats, Vec<AgentStats>, Option<NaiveDate>) {
        let exact_models = models_with_exact_speed(&self.records);
        let mut daily = DailyStats::default();
        for record in &self.records {
            daily.add_with_exact_models(record, &exact_models);
        }
        let mut agent_stats = agent_groups(&self.records, &exact_models);
        let usage = model_usage_grouped(&self.records, true);
        apply_model_usage_to_daily(&mut daily, usage.iter());
        apply_model_usage_to_agents(&mut agent_stats, &usage);
        (daily, agent_stats, self.earliest_day)
    }

    pub fn scoped_days_in_range(&self) -> Vec<(String, String, String, Vec<DayUsage>)> {
        let mut groups: BTreeMap<(String, String, String), BTreeMap<NaiveDate, DayUsage>> =
            BTreeMap::new();
        for record in &self.records {
            let (id, name, _) =
                source_of(&record.caller_key_id, &record.caller_key_name, &record.via);
            let name_key = if id.is_empty() { name } else { String::new() };
            let key = (record.agent.clone(), id, name_key);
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
    (session.agent.clone(), id, name)
}

impl RouteSnapshot {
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
                target.task_model_raw_ms += row.task_model_raw_ms;
                target.ttft_total_ms += row.ttft_total_ms;
                target.ttft_samples = target.ttft_samples.saturating_add(row.ttft_samples);
                target.speed_tps_x10.extend_from_slice(&row.speed_tps_x10);
                target
                    .ttft_ms_samples
                    .extend_from_slice(&row.ttft_ms_samples);
                target.task_durations.extend_from_slice(&row.task_durations);
                target
                    .task_model_durations
                    .extend_from_slice(&row.task_model_durations);
                target
                    .task_model_raw_durations
                    .extend_from_slice(&row.task_model_raw_durations);
            } else {
                index.insert(key, folded.len());
                folded.push(row);
            }
        }
        for row in &mut folded {
            row.cap_samples();
        }
        self.model_usage = folded;
    }

    fn delta_wire(&self) -> RouteSnapshotDeltaWire<'_> {
        RouteSnapshotDeltaWire {
            revision: self.revision,
            ledger_revision: self.ledger_revision,
            date: &self.date,
            earliest_date: &self.earliest_date,
            state: &self.state,
            watch_label: &self.watch_label,
            magpie_host: &self.magpie_host,
            sessions: &self.sessions,
            total_sessions: self.total_sessions,
            decisions: &self.decisions,
            daily: &self.daily,
            agent_stats: &self.agent_stats,
            ledger_unchanged: true,
            quotas: &self.quotas,
            quota_error: &self.quota_error,
            cost_error: &self.cost_error,
            notes: &self.notes,
            error: &self.error,
        }
    }

    pub fn to_wire_value(
        &self,
        omit_heavy_ledger: bool,
    ) -> Result<serde_json::Value, serde_json::Error> {
        if omit_heavy_ledger {
            serde_json::to_value(self.delta_wire())
        } else {
            serde_json::to_value(self)
        }
    }

    pub fn to_wire_json(&self, omit_heavy_ledger: bool) -> Result<String, serde_json::Error> {
        if omit_heavy_ledger {
            serde_json::to_string(&self.delta_wire())
        } else {
            serde_json::to_string(self)
        }
    }
}

fn slice_is_empty<T>(slice: &&[T]) -> bool {
    slice.is_empty()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RouteSnapshotDeltaWire<'a> {
    revision: u64,
    ledger_revision: u64,
    date: &'a str,
    earliest_date: &'a str,
    state: &'a str,
    watch_label: &'a str,
    magpie_host: &'a str,
    sessions: &'a [SessionView],
    #[serde(skip_serializing_if = "is_zero_usize")]
    total_sessions: usize,
    #[serde(skip_serializing_if = "slice_is_empty")]
    decisions: &'a [crate::live::DecisionView],
    daily: &'a DailyStats,
    agent_stats: &'a [AgentStats],
    ledger_unchanged: bool,
    quotas: &'a [crate::telemetry::Quota],
    quota_error: &'a Option<String>,
    cost_error: &'a Option<String>,
    notes: &'a [Note; 2],
    error: &'a Option<String>,
}

pub fn hydrate_delta_snapshot(value: &mut serde_json::Value, previous: &RouteSnapshot) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if obj
        .get("ledgerUnchanged")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return;
    }
    obj.remove("ledgerUnchanged");
    if !obj.contains_key("modelUsage") {
        if let Ok(v) = serde_json::to_value(&previous.model_usage) {
            obj.insert("modelUsage".into(), v);
        }
    }
    if !obj.contains_key("recentRequests") {
        if let Ok(v) = serde_json::to_value(&previous.recent_requests) {
            obj.insert("recentRequests".into(), v);
        }
    }
    if !obj.contains_key("callerKeyNames") {
        if let Ok(v) = serde_json::to_value(&previous.caller_key_names) {
            obj.insert("callerKeyNames".into(), v);
        }
    }
    if !obj.contains_key("modelPrices") && !previous.model_prices.is_empty() {
        if let Ok(v) = serde_json::to_value(&previous.model_prices) {
            obj.insert("modelPrices".into(), v);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DayUsage {
    pub date: NaiveDate,
    pub tokens: u64,
    pub requests: u64,
}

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

pub struct DayStatsScan {
    pub daily: DailyStats,
    pub agent_stats: Vec<AgentStats>,
    pub model_usage: Vec<ModelUsage>,
    pub earliest: Option<NaiveDate>,
    pub local_costs: crate::agy::LocalCostSummary,
    pub has_gateway: bool,
}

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
    let exact_models = models_with_exact_speed(&ledger.records);
    let mut daily = DailyStats::default();
    for record in &ledger.records {
        daily.add_with_exact_models(record, &exact_models);
    }
    let mut agent_stats = agent_groups(&ledger.records, &exact_models);
    let model_usage = model_usage_grouped(&ledger.records, true);
    apply_model_usage_to_daily(&mut daily, model_usage.iter());
    apply_model_usage_to_agents(&mut agent_stats, &model_usage);
    let earliest = ledger.earliest_day;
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

    #[serde(skip)]
    pub cost_matchable: bool,
    /// 本机周期按来源隔离，完整明细也需要透传此标记。
    #[serde(default, skip_serializing_if = "is_false")]
    pub local_source: bool,
    /// 本地直采记录自带的费用估算（USD），当定价目录未命中时作为兜底。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_cost: Option<f64>,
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
    let exact_models = models_with_exact_speed(&ledger.records);
    let mut rows: Vec<_> = ledger
        .records
        .iter()
        .map(|r| {
            let agent = r.agent.clone();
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
                generation_ms: r.speed_duration_for(&exact_models),
                cost_matchable: r.tokens_known,
                local_source: r.local_source,
                local_cost: r.local_cost,
            }
        })
        .collect();
    rows.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| a.id.cmp(&b.id)));
    Ok(rows)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelUsage {
    pub session: String,
    pub agent: String,
    pub caller_key_id: String,
    pub caller_key_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub via: String,

    pub outcome: String,
    pub model: String,
    pub effort: String,
    pub requests: u64,

    pub tokens: u64,
    pub unknown_token_requests: u64,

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
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub task_model_raw_ms: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub ttft_total_ms: f64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub ttft_samples: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speed_tps_x10: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ttft_ms_samples: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_durations: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_model_durations: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_model_raw_durations: Vec<u32>,
}

pub const MAX_MODEL_USAGE_SAMPLES: usize = 256;

fn cap_u32_samples(values: &mut Vec<u32>, cap: usize) {
    if values.len() <= cap {
        return;
    }
    values.sort_unstable();
    let len = values.len();
    let mut sampled = Vec::with_capacity(cap);
    for i in 0..cap {
        let idx = ((i as u64 * (len - 1) as u64) / (cap - 1) as u64) as usize;
        sampled.push(values[idx]);
    }
    *values = sampled;
}

fn cap_paired_task_samples(
    durations: &mut Vec<u32>,
    model_durations: &mut Vec<u32>,
    raw_durations: &mut Vec<u32>,
    cap: usize,
) {
    if durations.len() <= cap {
        cap_u32_samples(model_durations, cap);
        cap_u32_samples(raw_durations, cap);
        return;
    }
    let len = durations.len();
    let paired_model = model_durations.len() == len;
    let paired_raw = raw_durations.len() == len;
    let mut order: Vec<usize> = (0..len).collect();
    order.sort_unstable_by_key(|&i| durations[i]);
    let mut next_dur = Vec::with_capacity(cap);
    let mut next_model = if paired_model {
        Vec::with_capacity(cap)
    } else {
        Vec::new()
    };
    let mut next_raw = if paired_raw {
        Vec::with_capacity(cap)
    } else {
        Vec::new()
    };
    for i in 0..cap {
        let pick = order[((i as u64 * (len - 1) as u64) / (cap - 1) as u64) as usize];
        next_dur.push(durations[pick]);
        if paired_model {
            next_model.push(model_durations[pick]);
        }
        if paired_raw {
            next_raw.push(raw_durations[pick]);
        }
    }
    *durations = next_dur;
    if paired_model {
        *model_durations = next_model;
    } else {
        cap_u32_samples(model_durations, cap);
    }
    if paired_raw {
        *raw_durations = next_raw;
    } else {
        cap_u32_samples(raw_durations, cap);
    }
}

impl ModelUsage {
    pub(crate) fn cap_samples(&mut self) {
        cap_u32_samples(&mut self.speed_tps_x10, MAX_MODEL_USAGE_SAMPLES);
        cap_u32_samples(&mut self.ttft_ms_samples, MAX_MODEL_USAGE_SAMPLES);
        cap_paired_task_samples(
            &mut self.task_durations,
            &mut self.task_model_durations,
            &mut self.task_model_raw_durations,
            MAX_MODEL_USAGE_SAMPLES,
        );
    }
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

/// 趋势与近 1 小时 TPH 回填覆盖的时长。比 60 分钟窗口多留 10 分钟余量，快照缓存期间也够前端裁剪。
const RECENT_REQUEST_SPAN_MS: i64 = 70 * 60_000;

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
    /// 本次请求的总 Token（input + output + cache_read），用于近 1 小时每小时 Token 速度（TPH）。
    #[serde(default)]
    pub tokens: u64,
}

fn request_end(start: i64, duration: f64) -> Option<i64> {
    (duration.is_finite() && duration >= 1.0).then(|| start.saturating_add(duration as i64))
}

impl Record {
    fn recent_request(&self, cutoff: i64, latest: i64) -> Option<RecentRequest> {
        if self.handed_on || self.session.is_empty() {
            return None;
        }
        let (start, end) = if self.timestamp_is_end {
            let end = self.timestamp_ms;
            let start = match self
                .duration_ms
                .filter(|d| d.is_finite() && *d >= 1.0)
                .map(|d| end.saturating_sub(d as i64))
            {
                Some(start) => start,
                None if self.tokens > 0 => end,
                None => return None,
            };
            (start, end)
        } else {
            let start = self.timestamp_ms;
            let end = match self.duration_ms.and_then(|d| request_end(start, d)) {
                Some(end) => end,
                None if self.tokens > 0 => start,
                None => return None,
            };
            (start, end)
        };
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
            first_token: (end > start)
                .then(|| {
                    self.ttft_ms
                        .filter(|ms| *ms >= 0.0 && *ms < (end - start) as f64)
                        .map(|ms| start.saturating_add(ms as i64))
                })
                .flatten(),
            output: self.output,
            tokens: self.tokens,
        })
    }
}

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

fn models_with_exact_speed(records: &[Record]) -> HashSet<&str> {
    let mut models = HashSet::new();
    for record in records {
        if !record.handed_on
            && record.output_known
            && record.output > 0
            && record.has_exact_speed()
            && record.speed_duration().is_some()
        {
            models.insert(record.shown_model());
        }
    }
    models
}

fn model_usage(records: &[Record]) -> Vec<ModelUsage> {
    model_usage_grouped(records, false)
}

fn model_usage_grouped(records: &[Record], fold_sessions: bool) -> Vec<ModelUsage> {
    let exact_models = models_with_exact_speed(records);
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
                    task_model_raw_ms: 0.0,
                    ttft_total_ms: 0.0,
                    ttft_samples: 0,
                    speed_tps_x10: Vec::new(),
                    ttft_ms_samples: Vec::new(),
                    task_durations: Vec::new(),
                    task_model_durations: Vec::new(),
                    task_model_raw_durations: Vec::new(),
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
            if let Some(duration) = record.speed_duration_for(&exact_models) {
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
        if let Some(ttft) = record.valid_ttft() {
            group.ttft_total_ms += ttft;
            group.ttft_samples += 1;
            group
                .ttft_ms_samples
                .push(ttft.round().clamp(0.0, u32::MAX as f64) as u32);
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
            a.start_timestamp_ms()
                .cmp(&b.start_timestamp_ms())
                .then_with(|| a.end_timestamp_ms().cmp(&b.end_timestamp_ms()))
                .then_with(|| a.sequence.cmp(&b.sequence))
        });
        let mut tasks: Vec<Vec<&Record>> = Vec::new();
        let mut turned_tasks: HashMap<(i64, Option<i64>), usize> = HashMap::new();
        let mut last_unturned: Option<(usize, i64, &str)> = None;
        for record in timeline {
            if session_id.is_empty() {
                tasks.push(vec![record]);
                continue;
            }
            if let Some(turn) = record.turn {
                last_unturned = None;
                let key = (turn, record.turn_start_ms);
                if let Some(&idx) = turned_tasks.get(&key) {
                    tasks[idx].push(record);
                } else {
                    let idx = tasks.len();
                    tasks.push(vec![record]);
                    turned_tasks.insert(key, idx);
                }
            } else {
                let (rec_start, rec_end) = record.interval_ms();
                let join_idx = last_unturned.and_then(|(idx, prev_end_ms, prev_stop)| {
                    let gap = rec_start.saturating_sub(prev_end_ms);
                    let chain = if is_terminal_stop(prev_stop) {
                        false
                    } else if is_continuation_stop(prev_stop) {
                        gap <= TASK_TOOL_GAP_MS
                    } else {
                        gap <= TASK_IDLE_GAP_MS
                    };
                    chain.then_some((idx, prev_end_ms))
                });
                if let Some((idx, prev_end_ms)) = join_idx {
                    tasks[idx].push(record);
                    last_unturned = Some((idx, prev_end_ms.max(rec_end), record.stop.as_str()));
                } else {
                    let idx = tasks.len();
                    tasks.push(vec![record]);
                    last_unturned = Some((idx, rec_end, record.stop.as_str()));
                }
            }
        }
        for task in tasks {
            let Some(first_start_ms) = task.iter().map(|r| r.start_timestamp_ms()).min() else {
                continue;
            };
            let start_ms = task
                .iter()
                .filter_map(|r| r.turn_start_ms)
                .filter(|&ts| ts <= first_start_ms && first_start_ms - ts <= 600_000)
                .min()
                .unwrap_or(first_start_ms);
            let mut end_ms = first_start_ms;
            let mut raw_model_ms = 0.0;
            let mut intervals: Vec<(i64, i64)> = Vec::with_capacity(task.len());
            let mut bucket_scores: HashMap<ModelUsageKey, (u64, u64)> = HashMap::new();
            for r in &task {
                let dur = r
                    .duration_ms
                    .filter(|ms| ms.is_finite() && *ms > 0.0)
                    .unwrap_or(0.0);
                raw_model_ms += dur;
                let (r_start, r_end) = r.interval_ms();
                if dur > 0.0 && r_end > r_start {
                    intervals.push((r_start, r_end));
                }
                end_ms = end_ms.max(r_end);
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
            let union_model_ms = merged_interval_ms(&mut intervals);
            let raw_wall = (end_ms - start_ms) as f64;
            let wall_ms = if (100.0..=MAX_TASK_DURATION_MS).contains(&raw_wall) {
                Some(raw_wall.max(union_model_ms.min(MAX_TASK_DURATION_MS)))
            } else if (100.0..=MAX_TASK_DURATION_MS).contains(&union_model_ms) {
                Some(union_model_ms)
            } else {
                None
            };
            if let Some(wall) = wall_ms {
                let clamped_model = union_model_ms.min(wall);
                group.task_duration_ms += wall;
                group.task_duration_samples += 1;
                group.task_model_ms += clamped_model;
                group.task_model_raw_ms += raw_model_ms;
                group
                    .task_durations
                    .push(wall.round().clamp(1.0, u32::MAX as f64) as u32);
                group
                    .task_model_durations
                    .push(clamped_model.round().clamp(0.0, u32::MAX as f64) as u32);
                group
                    .task_model_raw_durations
                    .push(raw_model_ms.round().clamp(0.0, u32::MAX as f64) as u32);
            }
        }
    }
    order
        .into_iter()
        .filter_map(|key| {
            let mut row = groups.remove(&key)?;
            row.cap_samples();
            Some(row)
        })
        .collect()
}

fn merged_interval_ms(intervals: &mut [(i64, i64)]) -> f64 {
    if intervals.is_empty() {
        return 0.0;
    }
    intervals.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut total: i64 = 0;
    let (mut cur_start, mut cur_end) = intervals[0];
    for &(start, end) in &intervals[1..] {
        if start <= cur_end {
            cur_end = cur_end.max(end);
        } else {
            total = total.saturating_add(cur_end.saturating_sub(cur_start));
            cur_start = start;
            cur_end = end;
        }
    }
    total = total.saturating_add(cur_end.saturating_sub(cur_start));
    total.max(0) as f64
}

fn quantile_f64(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    if sorted.len() == 1 {
        return Some(sorted[0]);
    }
    let pos = p * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        Some(sorted[lo])
    } else {
        Some(sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64))
    }
}

fn iqr_stats_u32(
    values: &[u32],
    paired: Option<&[u32]>,
    allow_zero: bool,
) -> Option<(f64, Option<f64>)> {
    let mut pairs: Vec<(f64, Option<f64>)> = Vec::with_capacity(values.len());
    for (i, &raw) in values.iter().enumerate() {
        if !allow_zero && raw == 0 {
            continue;
        }
        let p = paired.and_then(|arr| arr.get(i).copied()).map(|v| v as f64);
        pairs.push((raw as f64, p));
    }
    if pairs.is_empty() {
        return None;
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let sorted: Vec<f64> = pairs.iter().map(|(v, _)| *v).collect();
    let q1 = quantile_f64(&sorted, 0.25)?;
    let q3 = quantile_f64(&sorted, 0.75)?;
    let mut sum = 0.0;
    let mut count = 0_usize;
    let mut paired_sum = 0.0;
    let mut paired_count = 0_usize;
    for &(v, p) in &pairs {
        if v >= q1 && v <= q3 {
            sum += v;
            count += 1;
            if let Some(pv) = p {
                paired_sum += pv;
                paired_count += 1;
            }
        }
    }
    if count == 0 {
        for &(v, p) in &pairs {
            sum += v;
            count += 1;
            if let Some(pv) = p {
                paired_sum += pv;
                paired_count += 1;
            }
        }
    }
    let mean = sum / count as f64;
    let paired_mean = (paired_count > 0).then_some(paired_sum / paired_count as f64);
    Some((mean, paired_mean))
}

fn apply_model_usage_to_daily<'a>(
    stats: &mut DailyStats,
    rows: impl Iterator<Item = &'a ModelUsage>,
) {
    let mut task_count = 0_u64;
    let mut task_duration_total_ms = 0.0_f64;
    let mut task_duration_samples = 0_u64;
    let mut task_durations = Vec::new();
    let mut task_model_durations = Vec::new();
    let mut ttft_samples = Vec::new();
    for row in rows {
        task_count = task_count.saturating_add(row.task_count);
        task_duration_total_ms += row.task_duration_ms;
        task_duration_samples = task_duration_samples.saturating_add(row.task_duration_samples);
        task_durations.extend_from_slice(&row.task_durations);
        task_model_durations.extend_from_slice(&row.task_model_durations);
        ttft_samples.extend_from_slice(&row.ttft_ms_samples);
    }
    stats.task_count = task_count;
    stats.task_duration_total_ms = task_duration_total_ms;
    stats.task_duration_samples = task_duration_samples;
    if let Some((mean, paired)) = iqr_stats_u32(
        &task_durations,
        (task_model_durations.len() == task_durations.len()).then_some(&task_model_durations),
        false,
    ) {
        stats.task_duration_ms = Some(mean);
        stats.task_model_ms = paired;
    } else if task_duration_samples > 0 {
        stats.task_duration_ms = Some(task_duration_total_ms / task_duration_samples as f64);
    }
    if let Some((mean, _)) = iqr_stats_u32(&ttft_samples, None, true) {
        stats.ttft_ms = Some(mean);
    }
}

fn apply_model_usage_to_agents(groups: &mut [AgentStats], model_usage: &[ModelUsage]) {
    for group in groups {
        let group_name_key = if group.caller_key_id.is_empty() {
            group.caller_key_name.as_str()
        } else {
            ""
        };
        apply_model_usage_to_daily(
            &mut group.daily,
            model_usage.iter().filter(|row| {
                let row_name_key = if row.caller_key_id.is_empty() {
                    row.caller_key_name.as_str()
                } else {
                    ""
                };
                row.agent == group.agent
                    && row.caller_key_id == group.caller_key_id
                    && row_name_key == group_name_key
            }),
        );
    }
}

fn agent_groups(records: &[Record], exact_models: &HashSet<&str>) -> Vec<AgentStats> {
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
        group.daily.add_with_exact_models(record, exact_models);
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

fn finished_timestamp_ms(
    timestamp_ms: i64,
    duration_ms: Option<f64>,
    timestamp_is_end: bool,
) -> i64 {
    if timestamp_is_end {
        return timestamp_ms;
    }
    let duration = duration_ms
        .filter(|ms| ms.is_finite() && *ms >= 0.0)
        .map(|ms| {
            if ms >= i64::MAX as f64 {
                i64::MAX
            } else {
                ms as i64
            }
        })
        .unwrap_or(0);
    timestamp_ms.saturating_add(duration)
}

fn is_completion_timestamp(raw: &RawUsageLine<'_>, local_source: bool, agent: &str) -> bool {
    if let Some(flag) = raw.t_is_end.as_bool() {
        return flag;
    }
    if raw.rid.as_str().is_some_and(|rid| {
        rid.starts_with(crate::codex::RID_PREFIX) || rid.starts_with(crate::pi::RID_PREFIX)
    }) {
        return true;
    }
    if !local_source
        || raw.agy_local.as_bool().unwrap_or(false)
        || raw
            .rid
            .as_str()
            .is_some_and(|rid| rid.starts_with(crate::agy::RID_PREFIX))
        || raw
            .provider
            .as_str()
            .is_some_and(|p| p.eq_ignore_ascii_case(crate::agy::PROVIDER))
    {
        return false;
    }
    raw.provider.as_str().is_some_and(|p| {
        p.eq_ignore_ascii_case(crate::codex::PROVIDER)
            || p.eq_ignore_ascii_case(crate::pi::PROVIDER)
    }) || agent.eq_ignore_ascii_case(crate::pi::AGENT)
}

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

pub(crate) fn local_date_time(
    timestamp: &DateTime<chrono::FixedOffset>,
) -> (NaiveDate, usize, [u8; 8]) {
    use std::cell::Cell;
    thread_local! {
        static CACHE: Cell<(i64, i32)> = const { Cell::new((i64::MIN, 0)) };
    }
    let secs = timestamp.timestamp();
    let utc_day = secs.div_euclid(86_400);
    let fixed_offset = CACHE.with(|cell| {
        let (cached_day, cached_offset) = cell.get();
        if cached_day == utc_day {
            return Some(cached_offset);
        }
        let day_start = utc_day.checked_mul(86_400)?;
        let start_dt = DateTime::from_timestamp(day_start, 0)?.with_timezone(&Local);
        let end_dt = DateTime::from_timestamp(day_start + 86_399, 0)?.with_timezone(&Local);
        let start_off = start_dt.offset().fix().local_minus_utc();
        let end_off = end_dt.offset().fix().local_minus_utc();
        if start_off == end_off {
            cell.set((utc_day, start_off));
            Some(start_off)
        } else {
            None
        }
    });
    if let Some(offset_secs) = fixed_offset {
        if let Some(local_secs) = secs.checked_add(i64::from(offset_secs)) {
            if let Some(dt) = DateTime::from_timestamp(local_secs, 0) {
                let naive = dt.naive_utc();
                let (h, m, s) = (naive.hour(), naive.minute(), naive.second());
                return (
                    naive.date(),
                    h as usize,
                    [
                        b'0' + (h / 10) as u8,
                        b'0' + (h % 10) as u8,
                        b':',
                        b'0' + (m / 10) as u8,
                        b'0' + (m % 10) as u8,
                        b':',
                        b'0' + (s / 10) as u8,
                        b'0' + (s % 10) as u8,
                    ],
                );
            }
        }
    }
    let local = timestamp.with_timezone(&Local);
    let (h, m, s) = (local.hour(), local.minute(), local.second());
    (
        local.date_naive(),
        h as usize,
        [
            b'0' + (h / 10) as u8,
            b'0' + (h % 10) as u8,
            b':',
            b'0' + (m / 10) as u8,
            b'0' + (m % 10) as u8,
            b':',
            b'0' + (s / 10) as u8,
            b'0' + (s % 10) as u8,
        ],
    )
}

#[derive(Default)]
enum JsonScalar<'a> {
    #[default]
    Missing,
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(Cow<'a, str>),
    Other,
}

impl<'de: 'a, 'a> Deserialize<'de> for JsonScalar<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> serde::de::Visitor<'de> for Visitor<'a> {
            type Value = JsonScalar<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(JsonScalar::Null)
            }
            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(JsonScalar::Bool(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(JsonScalar::Int(v))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(JsonScalar::Uint(v))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(JsonScalar::Float(v))
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(JsonScalar::Str(Cow::Borrowed(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(JsonScalar::Str(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(JsonScalar::Str(Cow::Owned(v)))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(JsonScalar::Other)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(JsonScalar::Other)
            }
        }
        deserializer.deserialize_any(Visitor(std::marker::PhantomData))
    }
}

impl<'a> JsonScalar<'a> {
    fn as_str(&self) -> Option<&str> {
        match self {
            JsonScalar::Str(s) if !s.is_empty() => Some(s.as_ref()),
            _ => None,
        }
    }
    fn as_i64(&self) -> Option<i64> {
        match *self {
            JsonScalar::Int(v) => Some(v),
            JsonScalar::Uint(v) => i64::try_from(v).ok(),
            _ => None,
        }
    }
    fn as_u64(&self) -> Option<u64> {
        match *self {
            JsonScalar::Uint(v) => Some(v),
            JsonScalar::Int(v) => u64::try_from(v).ok(),
            _ => None,
        }
    }
    fn as_finite_f64(&self) -> Option<f64> {
        let value = match *self {
            JsonScalar::Uint(v) => v as f64,
            JsonScalar::Int(v) => v as f64,
            JsonScalar::Float(v) => v,
            _ => return None,
        };
        (value.is_finite() && value >= 0.0).then_some(value)
    }
    fn as_bool(&self) -> Option<bool> {
        match *self {
            JsonScalar::Bool(v) => Some(v),
            _ => None,
        }
    }
    fn write_identity<'b>(&self, buf: &'b mut String) -> &'b str {
        use std::fmt::Write;
        buf.clear();
        match self {
            JsonScalar::Missing => "",
            JsonScalar::Null => "null",
            JsonScalar::Bool(true) => "true",
            JsonScalar::Bool(false) => "false",
            JsonScalar::Int(v) => {
                let _ = write!(buf, "{v}");
                buf.as_str()
            }
            JsonScalar::Uint(v) => {
                let _ = write!(buf, "{v}");
                buf.as_str()
            }
            JsonScalar::Float(v) => {
                if let Ok(s) = serde_json::to_string(v) {
                    *buf = s;
                }
                buf.as_str()
            }
            JsonScalar::Str(s) => {
                if let Ok(encoded) = serde_json::to_string(s.as_ref()) {
                    *buf = encoded;
                }
                buf.as_str()
            }
            JsonScalar::Other => "",
        }
    }
}

#[derive(Default, Deserialize)]
struct RawUsageLine<'a> {
    #[serde(default, borrow)]
    kind: JsonScalar<'a>,
    #[serde(default, borrow)]
    session: JsonScalar<'a>,
    #[serde(default, borrow)]
    t: JsonScalar<'a>,
    #[serde(default, borrow, rename = "callerKeyId")]
    caller_key_id: JsonScalar<'a>,
    #[serde(default, borrow, rename = "callerKeyName")]
    caller_key_name: JsonScalar<'a>,
    #[serde(default, borrow)]
    route_id: JsonScalar<'a>,
    #[serde(default, borrow)]
    subagent: JsonScalar<'a>,
    #[serde(default, borrow)]
    agent: JsonScalar<'a>,
    #[serde(default, borrow)]
    harness: JsonScalar<'a>,
    #[serde(default, borrow)]
    client: JsonScalar<'a>,
    #[serde(default, borrow, rename = "clientName", alias = "client_name")]
    client_name: JsonScalar<'a>,
    #[serde(default, borrow)]
    originator: JsonScalar<'a>,
    #[serde(default, borrow, rename = "userAgent", alias = "user_agent")]
    user_agent: JsonScalar<'a>,
    #[serde(default, borrow)]
    req: JsonScalar<'a>,
    #[serde(default, borrow, rename = "providerAccount")]
    provider_account: JsonScalar<'a>,
    #[serde(default, borrow, rename = "providerPin")]
    provider_pin: JsonScalar<'a>,
    #[serde(default, borrow)]
    host: JsonScalar<'a>,
    #[serde(default, borrow)]
    served: JsonScalar<'a>,
    #[serde(default, borrow)]
    via: JsonScalar<'a>,
    #[serde(default, borrow)]
    model: JsonScalar<'a>,
    #[serde(default, borrow)]
    handed_on: JsonScalar<'a>,
    #[serde(default, borrow)]
    provider: JsonScalar<'a>,
    #[serde(default, borrow)]
    effort: JsonScalar<'a>,
    #[serde(default, borrow)]
    status: JsonScalar<'a>,
    #[serde(default, borrow)]
    err: JsonScalar<'a>,
    #[serde(default, borrow)]
    tries: JsonScalar<'a>,
    #[serde(default, borrow, rename = "in")]
    input: JsonScalar<'a>,
    #[serde(default, borrow, rename = "out")]
    output: JsonScalar<'a>,
    #[serde(default, borrow)]
    cache_read: JsonScalar<'a>,
    #[serde(default, borrow)]
    cache_unknown: JsonScalar<'a>,
    #[serde(default, borrow)]
    ms: JsonScalar<'a>,
    #[serde(default, borrow)]
    ttft_ms: JsonScalar<'a>,
    #[serde(default, borrow)]
    credits: JsonScalar<'a>,
    #[serde(default, borrow)]
    rid: JsonScalar<'a>,
    #[serde(default, borrow)]
    local_source: JsonScalar<'a>,
    #[serde(default, borrow)]
    local_cost: JsonScalar<'a>,
    #[serde(default, borrow)]
    agy_local: JsonScalar<'a>,
    #[serde(default, borrow)]
    ttft_exact: JsonScalar<'a>,
    #[serde(default, borrow)]
    t_is_end: JsonScalar<'a>,
    #[serde(default, borrow)]
    stop: JsonScalar<'a>,
    #[serde(default, borrow)]
    turn: JsonScalar<'a>,
    #[serde(default, borrow)]
    turn_start_ms: JsonScalar<'a>,
}

impl RawUsageLine<'_> {
    // 旧直采账本用来源名代替账号。仅转换显示值，保留原始请求身份。
    fn display_account(&self) -> &str {
        let account = self
            .provider_account
            .as_str()
            .or_else(|| self.host.as_str());
        match account {
            Some("Codex Desktop") if self.provider.as_str() == Some(crate::codex::PROVIDER) => {
                crate::codex::AGENT_DESKTOP
            }
            _ => account.unwrap_or("账号未提供"),
        }
    }
}

fn raw_record_identity(raw: &RawUsageLine<'_>, timestamp_ms: i64) -> String {
    let mut route_buf = String::new();
    let mut status_buf = String::new();
    request_identity(
        raw.route_id.write_identity(&mut route_buf),
        timestamp_ms,
        raw.provider_account
            .as_str()
            .or_else(|| raw.host.as_str())
            .unwrap_or(""),
        raw.status.write_identity(&mut status_buf),
        raw.rid.as_str().unwrap_or(""),
        RequestScope {
            session: raw.session.as_str().unwrap_or(""),
            subagent: raw.subagent.as_str().unwrap_or(""),
            provider: raw.provider.as_str().unwrap_or(""),
        },
    )
}

pub(crate) struct RequestScope<'a> {
    pub session: &'a str,
    pub subagent: &'a str,
    pub provider: &'a str,
}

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

#[derive(Clone, Debug)]
pub(crate) struct RawHistoryRecord {
    pub identity: String,
    pub route_id: Option<i64>,
    pub session: String,
    pub subagent: String,
    pub timestamp_ms: i64,
    pub day: NaiveDate,
    pub model: String,
    pub served: Option<String>,
    pub provider: String,
    pub account: String,
    pub effort: String,
    pub status: Option<u16>,
    pub tries: u64,
    #[cfg(test)]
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
    pub timestamp_is_end: bool,
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) enum ParsedHistoryLine {
    Malformed,
    Ignored,
    Record(Box<RawHistoryRecord>),
}

#[cfg(test)]
pub(crate) fn parse_history_line(line: &[u8]) -> ParsedHistoryLine {
    parse_history_line_with(line, None)
}

pub(crate) struct HistoryLineFilter<'a> {
    pub family: &'a HashSet<String>,
    pub child: Option<&'a str>,
    pub start_day: NaiveDate,
    pub end_day: NaiveDate,
}

pub(crate) enum FilteredHistoryLine {
    Malformed,
    Ignored,
    CoveredOnly(NaiveDate),
    Matched(Box<RawHistoryRecord>),
}

pub(crate) fn parse_history_line_filtered(
    line: &[u8],
    filter: &HistoryLineFilter<'_>,
) -> FilteredHistoryLine {
    let trimmed = line.trim_ascii();
    if trimmed.is_empty() {
        return FilteredHistoryLine::Ignored;
    }
    if trimmed[0] != b'{' {
        return FilteredHistoryLine::Malformed;
    }
    let Ok(raw) = serde_json::from_slice::<RawUsageLine<'_>>(trimmed) else {
        return FilteredHistoryLine::Malformed;
    };
    if raw.kind.as_str() == Some("routing") {
        return FilteredHistoryLine::Ignored;
    }
    let session = raw.session.as_str().unwrap_or("");
    if session.is_empty() {
        return FilteredHistoryLine::Ignored;
    }
    let Some(timestamp) = raw
        .t
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
    else {
        return FilteredHistoryLine::Malformed;
    };
    let (day, _, _) = local_date_time(&timestamp);
    let subagent = raw.subagent.as_str().unwrap_or("");
    let scope_matches = filter.family.contains(session)
        && match filter.child {
            Some(wanted) => subagent == wanted,
            None => subagent.is_empty(),
        };
    let handed_on = raw.handed_on.as_bool().unwrap_or(false);
    if !scope_matches || handed_on || day < filter.start_day || day > filter.end_day {
        return FilteredHistoryLine::CoveredOnly(day);
    }
    FilteredHistoryLine::Matched(build_history_record(
        &raw, session, subagent, &timestamp, day,
    ))
}

#[cfg(test)]
fn parse_history_line_with(line: &[u8], _unused: Option<()>) -> ParsedHistoryLine {
    let trimmed = line.trim_ascii();
    if trimmed.is_empty() {
        return ParsedHistoryLine::Ignored;
    }
    if trimmed[0] != b'{' {
        return ParsedHistoryLine::Malformed;
    }
    let Ok(raw) = serde_json::from_slice::<RawUsageLine<'_>>(trimmed) else {
        return ParsedHistoryLine::Malformed;
    };
    if raw.kind.as_str() == Some("routing") {
        return ParsedHistoryLine::Ignored;
    }
    let session = raw.session.as_str().unwrap_or("");
    if session.is_empty() {
        return ParsedHistoryLine::Ignored;
    }
    let Some(timestamp) = raw
        .t
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
    else {
        return ParsedHistoryLine::Malformed;
    };
    let (day, _, _) = local_date_time(&timestamp);
    let subagent = raw.subagent.as_str().unwrap_or("");
    ParsedHistoryLine::Record(build_history_record(
        &raw, session, subagent, &timestamp, day,
    ))
}

fn build_history_record(
    raw: &RawUsageLine<'_>,
    session: &str,
    subagent: &str,
    timestamp: &DateTime<chrono::FixedOffset>,
    day: NaiveDate,
) -> Box<RawHistoryRecord> {
    let timestamp_ms = timestamp.timestamp_millis();
    let local_source = raw.local_source.as_bool().unwrap_or(false)
        || raw.agy_local.as_bool().unwrap_or(false)
        || raw.rid.as_str().is_some_and(|rid| {
            rid.starts_with(crate::agy::RID_PREFIX)
                || rid.starts_with(crate::codex::RID_PREFIX)
                || rid.starts_with(crate::pi::RID_PREFIX)
        });
    let timestamp_is_end =
        is_completion_timestamp(raw, local_source, raw.agent.as_str().unwrap_or(""));
    Box::new(RawHistoryRecord {
        identity: raw_record_identity(raw, timestamp_ms),
        route_id: raw.route_id.as_i64(),
        session: session.into(),
        subagent: subagent.into(),
        timestamp_ms,
        day,
        model: raw.model.as_str().unwrap_or("").into(),
        served: raw.served.as_str().map(str::to_owned),
        provider: raw.provider.as_str().unwrap_or("").into(),
        account: raw.display_account().into(),
        effort: raw.effort.as_str().unwrap_or("").into(),
        status: raw
            .status
            .as_u64()
            .and_then(|status| u16::try_from(status).ok()),
        tries: raw.tries.as_u64().unwrap_or(1).max(1),
        #[cfg(test)]
        handed_on: raw.handed_on.as_bool().unwrap_or(false),
        input: raw.input.as_u64(),
        output: raw.output.as_u64(),
        cache_read: raw.cache_read.as_u64(),
        duration_ms: raw.ms.as_finite_f64(),
        ttft_ms: raw.ttft_ms.as_finite_f64(),
        stop: raw.stop.as_str().unwrap_or("").into(),
        turn: raw.turn.as_i64(),
        turn_start_ms: raw.turn_start_ms.as_i64(),
        local_source,
        timestamp_is_end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn fixture(id: u64, session: &str, status: u16) -> Value {
        json!({"route_id":id,"t":format!("2026-10-20T00:00:{:02}+00:00",id),"session":session,"providerAccount":"one@example.com","agent":"claude-desktop","model":"gpt-test","effort":"high","status":status,"in":100,"out":100,"cache_read":800,"ms":3000,"ttft_ms":1000})
    }

    fn ledger() -> UsageLedger {
        UsageLedger::new(
            DateTime::parse_from_rfc3339("2026-10-20T00:00:00Z")
                .unwrap()
                .with_timezone(&Local)
                .date_naive(),
        )
    }

    #[test]
    fn harness_normalizes_ledger_month_model_and_caller_scopes() {
        let mut ledger = ledger();
        for (id, caller, source) in [
            (1, "a", json!({"harness":"codeium", "agent":"claude"})),
            (2, "a", json!({"agent":"Wind_surf"})),
            (3, "b", json!({"userAgent":"Windsurf/1.2.3 (test)"})),
            (4, "a", json!({"clientName":"cursor"})),
            (5, "a", json!({"harness":"My Custom Client"})),
            (
                6,
                "a",
                json!({"userAgent":"private/1.0", "provider":"codex"}),
            ),
        ] {
            let mut row = fixture(id, &format!("s{id}"), 200);
            row.as_object_mut().unwrap().remove("agent");
            row.as_object_mut()
                .unwrap()
                .extend(source.as_object().unwrap().clone());
            row["callerKeyId"] = json!(caller);
            ledger.ingest(row.to_string().as_bytes());
        }
        let snapshot = ledger.snapshot("h", "ready", None);
        assert_eq!(snapshot.daily.requests, 6);
        assert_eq!(snapshot.agent_stats.len(), 5);
        assert!(snapshot
            .agent_stats
            .iter()
            .any(|g| g.agent == "Windsurf" && g.daily.requests == 2));
        for name in ["Cursor", "My Custom Client", crate::harness::UNKNOWN] {
            assert!(snapshot.sessions.iter().any(|s| s.agent == name));
        }
        assert_eq!(
            snapshot
                .model_usage
                .iter()
                .filter(|r| r.agent == "Windsurf")
                .count(),
            3
        );
        assert_eq!(
            ledger
                .scoped_days_in_range()
                .iter()
                .filter(|g| g.0 == "Windsurf")
                .count(),
            2
        );
        let rows = ledger.model_cost_rows(None, Some("harness:Windsurf"), &HashMap::new());
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.iter().map(|r| r.tokens).sum::<u64>(), 3000);
        let rows = ledger.model_cost_rows(None, Some(r#"["Windsurf","a"]"#), &HashMap::new());
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn legacy_codex_desktop_and_chatgpt_share_source_and_account() {
        let mut ledger = ledger();
        for (id, name) in [(1, "Codex Desktop"), (2, "ChatGPT")] {
            let mut row = fixture(id, "desktop", 200);
            row["agent"] = json!(name);
            row["provider"] = json!("codex");
            row["providerAccount"] = json!(name);
            ledger.ingest(row.to_string().as_bytes());
        }
        let view = ledger.snapshot("h", "ready", None);
        assert_eq!(view.agent_stats.len(), 1);
        assert_eq!(view.agent_stats[0].agent, "ChatGPT");
        assert_eq!(view.sessions[0].quota_routes.len(), 1);
        assert_eq!(view.sessions[0].quota_routes[0].account, "ChatGPT");
    }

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

    #[test]
    fn completed_card_updated_at_uses_finish_time_and_stays_fixed() {
        let mut ledger = ledger();
        ledger.ingest(fixture(1, "alpha", 200).to_string().as_bytes());
        let first = ledger.snapshot("h", "ready", None);
        let card = &first.sessions[0].routes[0];
        assert_eq!(card.updated_at.as_deref(), Some("2026-10-20T00:00:04.000Z"));

        let expected_time = DateTime::parse_from_rfc3339("2026-10-20T00:00:01Z")
            .unwrap()
            .with_timezone(&Local)
            .format("%H:%M:%S")
            .to_string();
        assert_eq!(card.time, expected_time);
        assert!(card.route_groups.is_empty(), "日志没有完整组链，不能猜");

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

        assert!((hist_daily.tokens_per_second.unwrap() - 2000.0 / 22.0).abs() < 1e-6);
        assert!(hist_agents
            .iter()
            .all(|group| group.caller_key_id.is_empty()));
        let _ = std::fs::remove_dir_all(&directory);
    }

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
    fn recent_requests_keep_seventy_minutes_of_spans_for_trend_and_tph() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let old = now - chrono::Duration::minutes(80);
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
        assert_eq!(recent.len(), 2, "超出 70 分钟与已转交的请求不回填");
        assert_eq!(
            recent[0],
            RecentRequest {
                session: "s".into(),
                agent: "Codex".into(),
                caller_key_id: "k1".into(),
                caller_key_name: "Key".into(),
                start,
                end: start + 4000,
                first_token: Some(start + 1000),
                output: 300,
                tokens: 301,
            }
        );
        // 取消请求同样占用并发时段，已记录的首字仍可用于分配输出。
        assert_eq!(
            (
                recent[1].caller_key_name.as_str(),
                recent[1].first_token,
                recent[1].output,
                recent[1].tokens,
            ),
            ("dev", Some(start + 100), 20, 21)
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
        for (id, minutes_ago) in [(1, 80), (2, 5)] {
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
        assert_eq!(gw.task_model_raw_durations, vec![9_000, 5_000]);
        assert_eq!(gw.speed_tps_x10, vec![286, 333, 444]);
        assert_eq!(gw.ttft_samples, 3);
        assert_eq!(gw.ttft_ms_samples, vec![500, 500, 500]);
        assert_eq!(agy.ttft_samples, 0, "本地直采伪 0 TTFT 不应计入首响统计");
        assert!(agy.ttft_ms_samples.is_empty());
        assert_eq!(snap.daily.ttft_samples, 3);
        assert!((snap.daily.ttft_ms.unwrap() - 500.0).abs() < 1.0);
        assert_eq!(snap.daily.task_count, 3);
        assert!((snap.daily.task_duration_ms.unwrap() - 12_000.0).abs() < 1.0);

        // 带 ttft_exact=true 的本地直采记录应正常计入 TTFT，并按扣除 TTFT 后的生成时长计算 TPS。
        let exact_line = serde_json::json!({
            "rid": "agy:s-agy-exact:1", "t": format!("2026-12-08T10:05:00{tz}"), "session": "s-agy-exact",
            "agent": "Antigravity Desktop", "provider": "antigravity", "model": "gemini-4-hydra",
            "effort": "high", "status": 200, "in": 1000, "out": 400, "cache_read": 0,
            "ms": 6000, "ttft_ms": 4000, "ttft_exact": true, "agy_local": true, "turn": 1
        });
        ledger.ingest(exact_line.to_string().as_bytes());
        let snap2 = ledger.snapshot("h", "ready", None);
        let hydra = snap2
            .model_usage
            .iter()
            .find(|m| m.model == "gemini-4-hydra")
            .unwrap();
        assert_eq!(hydra.ttft_samples, 1);
        assert_eq!(hydra.ttft_ms_samples, vec![4000]);
        assert_eq!(hydra.speed_tps_x10, vec![2000], "400 tok / 2s = 200.0 TPS");
    }

    #[test]
    fn overlapping_requests_in_task_merge_model_intervals_and_preserve_raw_sum() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let mut ledger = UsageLedger::new(day);
        let tz = Local::now().format("%:z").to_string();
        for line in [
            serde_json::json!({
                "route_id": 11, "t": format!("2026-12-08T11:00:00{tz}"), "session": "s-par",
                "agent": "Claude Code", "provider": "anthropic", "model": "claude-fable-5-2",
                "effort": "high", "status": 200, "in": 500, "out": 100, "cache_read": 0,
                "ms": 4000, "ttft_ms": 400, "stop": "tool_calls"
            }),
            serde_json::json!({
                "route_id": 12, "t": format!("2026-12-08T11:00:01{tz}"), "session": "s-par",
                "agent": "Claude Code", "provider": "anthropic", "model": "claude-fable-5-2",
                "effort": "high", "status": 200, "in": 500, "out": 100, "cache_read": 0,
                "ms": 4000, "ttft_ms": 600, "stop": "stop"
            }),
        ] {
            ledger.ingest(line.to_string().as_bytes());
        }
        let snap = ledger.snapshot("h", "ready", None);
        let model = snap
            .model_usage
            .iter()
            .find(|m| m.model == "claude-fable-5-2")
            .unwrap();
        assert_eq!(model.task_count, 1);
        assert_eq!(model.task_durations, vec![5_000]);
        assert_eq!(model.task_model_durations, vec![5_000]);
        assert_eq!(model.task_model_raw_durations, vec![8_000]);
        assert!((model.task_model_ms - 5_000.0).abs() < 1.0);
        assert!((model.task_model_raw_ms - 8_000.0).abs() < 1.0);
        assert_eq!(model.ttft_ms_samples, vec![400, 600]);
    }

    #[test]
    fn model_usage_caps_oversized_samples_while_preserving_paired_alignment() {
        let mut row = ModelUsage {
            model: "gemini-4-neon".into(),
            ..Default::default()
        };
        for i in 0..400u32 {
            // 故意乱序输入，验证按 task_durations 排序后保持 paired 对齐
            let val = if i % 2 == 0 { 400 - i } else { i };
            row.speed_tps_x10.push(val * 10);
            row.ttft_ms_samples.push(val * 5);
            row.task_durations.push(val * 100);
            row.task_model_durations.push(val * 60);
            row.task_model_raw_durations.push(val * 70);
        }
        row.cap_samples();
        assert_eq!(row.speed_tps_x10.len(), MAX_MODEL_USAGE_SAMPLES);
        assert_eq!(row.ttft_ms_samples.len(), MAX_MODEL_USAGE_SAMPLES);
        assert_eq!(row.task_durations.len(), MAX_MODEL_USAGE_SAMPLES);
        assert_eq!(row.task_model_durations.len(), MAX_MODEL_USAGE_SAMPLES);
        assert_eq!(row.task_model_raw_durations.len(), MAX_MODEL_USAGE_SAMPLES);
        assert_eq!(row.speed_tps_x10.first().copied(), Some(10));
        assert_eq!(row.speed_tps_x10.last().copied(), Some(4000));
        for idx in 0..MAX_MODEL_USAGE_SAMPLES {
            let wall = row.task_durations[idx];
            assert_eq!(row.task_model_durations[idx] * 100, wall * 60);
            assert_eq!(row.task_model_raw_durations[idx] * 100, wall * 70);
        }

        // <= 256 样本保持原序不变
        let mut small = ModelUsage {
            speed_tps_x10: vec![300, 100, 200],
            task_durations: vec![5000, 1000],
            task_model_durations: vec![3000, 800],
            ..Default::default()
        };
        small.cap_samples();
        assert_eq!(small.speed_tps_x10, vec![300, 100, 200]);
        assert_eq!(small.task_durations, vec![5000, 1000]);
        assert_eq!(small.task_model_durations, vec![3000, 800]);
    }

    #[test]
    fn wire_delta_snapshot_omits_heavy_ledger_and_hydrates_identically() {
        let mut prices = BTreeMap::new();
        prices.insert(
            "gemini-4-neon".into(),
            crate::agy::ModelPrice {
                input: 3.0,
                output: 15.0,
                cache_read: 0.15,
                tiered: false,
            },
        );
        let mut caller_names = HashMap::new();
        caller_names.insert("k1".into(), "研发密钥".into());
        let snapshot = RouteSnapshot {
            revision: 7,
            ledger_revision: 3,
            ledger_payload_key: 42,
            date: "2026-12-08".into(),
            earliest_date: "2026-12-01".into(),
            state: "ready".into(),
            watch_label: "当日记录 · 只读监视".into(),
            magpie_host: "127.0.0.1:8787".into(),
            total_sessions: 2,
            model_usage: vec![ModelUsage {
                model: "gemini-4-neon".into(),
                requests: 5,
                tokens: 12000,
                ..Default::default()
            }],
            model_prices: prices,
            recent_requests: vec![RecentRequest {
                session: "s1".into(),
                agent: "Codex".into(),
                start: 1000,
                end: 2000,
                output: 50,
                ..Default::default()
            }],
            caller_key_names: caller_names,
            ..Default::default()
        };

        let full_value = snapshot.to_wire_value(false).unwrap();
        assert_eq!(full_value, serde_json::to_value(&snapshot).unwrap());
        assert!(full_value.get("ledgerUnchanged").is_none());
        assert!(full_value.get("ledgerPayloadKey").is_none());

        let delta_json = snapshot.to_wire_json(true).unwrap();
        let mut delta_value: serde_json::Value = serde_json::from_str(&delta_json).unwrap();
        assert_eq!(delta_value["ledgerUnchanged"], serde_json::json!(true));
        assert!(delta_value.get("modelUsage").is_none());
        assert!(delta_value.get("modelPrices").is_none());
        assert!(delta_value.get("recentRequests").is_none());
        assert!(delta_value.get("callerKeyNames").is_none());
        assert!(delta_value.get("daily").is_some());
        assert!(delta_value.get("agentStats").is_some());

        hydrate_delta_snapshot(&mut delta_value, &snapshot);
        assert!(delta_value.get("ledgerUnchanged").is_none());
        assert_eq!(delta_value, full_value);

        let restored: RouteSnapshot = serde_json::from_value(delta_value).unwrap();
        assert_eq!(restored.model_usage, snapshot.model_usage);
        assert_eq!(restored.model_prices, snapshot.model_prices);
        assert_eq!(restored.recent_requests, snapshot.recent_requests);
        assert_eq!(restored.caller_key_names, snapshot.caller_key_names);
    }

    #[test]
    fn session_view_marks_local_direct_only_when_all_records_bypass_gateway() {
        let mut ledger = ledger();
        let agy_row = json!({
            "t": "2026-10-20T01:00:00+00:00",
            "session": "agy-only",
            "agent": "Antigravity CLI",
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "status": 200,
            "in": 100,
            "out": 50,
            "ms": 2000,
            "agy_local": true,
            "rid": "agy:agy-only:1"
        });
        let gw_row = fixture(1, "gw-only", 200);
        ledger.ingest(agy_row.to_string().as_bytes());
        ledger.ingest(gw_row.to_string().as_bytes());

        let snap = ledger.snapshot("127.0.0.1:3425", "ready", None);
        let agy = snap.sessions.iter().find(|s| s.id == "agy-only").unwrap();
        let gw = snap.sessions.iter().find(|s| s.id == "gw-only").unwrap();
        assert!(agy.local_direct, "本地直采会话应标记 local_direct=true");
        assert!(!gw.local_direct, "网关会话应标记 local_direct=false");
    }

    #[test]
    fn sessions_and_records_sort_by_timestamp_across_out_of_order_ledgers() {
        let mut ledger = ledger();
        // 先读入 21:45 的 AGY 记录（sequence 较小），再读入 14:27 与 11:50 的 Pi 记录（sequence 较大），
        // 且同一会话内 11:50 晚于 14:27 被追加进账本。
        let agy_recent = json!({
            "t": "2026-10-20T13:45:00+00:00",
            "session": "agy-recent",
            "agent": "Antigravity CLI",
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "status": 200,
            "in": 100,
            "out": 50,
            "ms": 1500,
            "local_source": true,
            "rid": "agy:agy-recent:1"
        });
        let pi_mid = json!({
            "t": "2026-10-20T06:27:00+00:00",
            "session": "pi-afternoon",
            "agent": "Pi",
            "provider": "opencode-go",
            "model": "muse-ember-1.1",
            "status": 200,
            "in": 200,
            "out": 80,
            "ms": 2000,
            "local_source": true,
            "rid": "pi:pi-afternoon:2"
        });
        let pi_older_same_session = json!({
            "t": "2026-10-20T03:50:00+00:00",
            "session": "pi-afternoon",
            "agent": "Pi",
            "provider": "opencode-go",
            "model": "deepseek-v4.1-flash",
            "status": 200,
            "in": 120,
            "out": 40,
            "ms": 1200,
            "local_source": true,
            "rid": "pi:pi-afternoon:1"
        });
        let pi_earliest = json!({
            "t": "2026-10-20T03:42:00+00:00",
            "session": "pi-morning",
            "agent": "Pi",
            "provider": "opencode-go",
            "model": "muse-ember-1.1",
            "status": 200,
            "in": 150,
            "out": 60,
            "ms": 1800,
            "local_source": true,
            "rid": "pi:pi-morning:1"
        });
        let agy_tie = json!({
            "t": "2026-10-20T13:45:00+00:00",
            "session": "agy-recent-tie",
            "agent": "Antigravity CLI",
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "status": 200,
            "in": 90,
            "out": 30,
            "ms": 1500,
            "local_source": true,
            "rid": "agy:agy-recent-tie:1"
        });
        for row in [
            agy_recent,
            agy_tie,
            pi_mid,
            pi_older_same_session,
            pi_earliest,
        ] {
            ledger.ingest(row.to_string().as_bytes());
        }

        let snap = ledger.snapshot("127.0.0.1:3425", "ready", None);
        let ids: Vec<&str> = snap.sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["agy-recent-tie", "agy-recent", "pi-afternoon", "pi-morning"],
            "多账本读入顺序不应压过真实时间戳，且同毫秒仍按读入序号降序"
        );
        let pi_afternoon = snap
            .sessions
            .iter()
            .find(|s| s.id == "pi-afternoon")
            .unwrap();
        assert_eq!(
            pi_afternoon.routes[0].model, "muse-ember-1.1",
            "会话内即使更早的记录晚于较新记录读入，也应以时间戳最新的记录为当前卡片"
        );
    }

    #[test]
    fn interleaved_explicit_turns_do_not_fragment_tasks() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        let mut ledger = UsageLedger::new(day);
        let tz = Local::now().format("%:z").to_string();
        let t0 = DateTime::parse_from_rfc3339(&format!("2026-12-30T08:41:00{tz}"))
            .unwrap()
            .timestamp_millis();
        let ts = |sec: i64| {
            DateTime::from_timestamp_millis(t0 + sec * 1000)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        // 同 (session, subagent="") 下，根会话 turn=1 与两条历史脏数据 turn=2（不同 turn_start_ms）在时间上交错。
        let rows = [
            json!({"rid":"codex:r1","t":ts(10),"session":"root-1","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":1000,"out":200,"cache_read":0,"ms":10000,"ttft_ms":2000,"ttft_exact":true,"local_source":true,"turn":1,"turn_start_ms":t0}),
            json!({"rid":"codex:c1_1","t":ts(18),"session":"root-1","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":1000,"out":200,"cache_read":0,"ms":8000,"ttft_ms":2000,"ttft_exact":true,"local_source":true,"turn":2,"turn_start_ms":t0 + 10_000}),
            json!({"rid":"codex:r2","t":ts(22),"session":"root-1","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":1000,"out":200,"cache_read":0,"ms":10000,"ttft_ms":2000,"ttft_exact":true,"local_source":true,"turn":1,"turn_start_ms":t0}),
            json!({"rid":"codex:c2_1","t":ts(25),"session":"root-1","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":1000,"out":200,"cache_read":0,"ms":5000,"ttft_ms":1000,"ttft_exact":true,"local_source":true,"turn":2,"turn_start_ms":t0 + 20_000}),
            json!({"rid":"codex:c1_2","t":ts(28),"session":"root-1","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":1000,"out":200,"cache_read":0,"ms":9000,"ttft_ms":2000,"ttft_exact":true,"local_source":true,"turn":2,"turn_start_ms":t0 + 10_000}),
            json!({"rid":"codex:r3","t":ts(33),"session":"root-1","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":1000,"out":200,"cache_read":0,"ms":10000,"ttft_ms":2000,"ttft_exact":true,"local_source":true,"turn":1,"turn_start_ms":t0}),
            json!({"rid":"codex:c2_2","t":ts(34),"session":"root-1","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":1000,"out":200,"cache_read":0,"ms":8000,"ttft_ms":1000,"ttft_exact":true,"local_source":true,"turn":2,"turn_start_ms":t0 + 20_000}),
        ];
        for row in rows {
            ledger.ingest(row.to_string().as_bytes());
        }
        let snap = ledger.snapshot("h", "ready", None);
        let m = snap
            .model_usage
            .iter()
            .find(|u| u.model == "gpt-6.2-sol")
            .unwrap();
        assert_eq!(m.task_count, 3, "交错 turn 不应切碎为 7 条假任务");
        let mut wall = m.task_durations.clone();
        wall.sort_unstable();
        let mut model = m.task_model_durations.clone();
        model.sort_unstable();
        // turn=1: [0,33s] wall=33s, model=30s; turn=2(a): [10s,28s] wall=18s, model=17s; turn=2(b): [20s,34s] wall=14s, model=13s
        assert_eq!(wall, vec![14_000, 18_000, 33_000]);
        assert_eq!(model, vec![13_000, 17_000, 30_000]);
    }

    #[test]
    fn codex_and_pi_completion_timestamps_avoid_false_overlap_while_gateway_and_agy_keep_start_intervals(
    ) {
        let day = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        let mut ledger = UsageLedger::new(day);
        let tz = Local::now().format("%:z").to_string();
        let base = DateTime::parse_from_rfc3339(&format!("2026-12-30T10:00:00{tz}"))
            .unwrap()
            .timestamp_millis();
        let ts = |sec: i64| {
            DateTime::from_timestamp_millis(base + sec * 1000)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };

        // 1) Codex 串行两步：[0s, 10s] + 1s工具 + [11s, 14s]，t 为完成时间 10s / 14s
        for row in [
            json!({"rid":"codex:c1","t":ts(10),"session":"s-codex","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":500,"out":100,"cache_read":0,"ms":10000,"ttft_ms":2000,"ttft_exact":true,"local_source":true,"turn":1,"turn_start_ms":base}),
            json!({"rid":"codex:c2","t":ts(14),"session":"s-codex","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":500,"out":100,"cache_read":0,"ms":3000,"ttft_ms":1000,"ttft_exact":true,"local_source":true,"turn":1,"turn_start_ms":base}),
            // 2) Pi 串行两步：[0s, 8s] + 1s工具 + [9s, 12s]，t 为完成时间 8s / 12s
            json!({"rid":"pi:s-pi:1","t":ts(8),"session":"s-pi","agent":"Pi","provider":"muse","model":"muse-ember-1.1","effort":"high","status":200,"in":500,"out":100,"cache_read":0,"ms":8000,"ttft_ms":1000,"ttft_exact":true,"local_source":true,"stop":"tool_use","turn":1,"turn_start_ms":base}),
            json!({"rid":"pi:s-pi:2","t":ts(12),"session":"s-pi","agent":"Pi","provider":"muse","model":"muse-ember-1.1","effort":"high","status":200,"in":500,"out":100,"cache_read":0,"ms":3000,"ttft_ms":500,"ttft_exact":true,"local_source":true,"stop":"completed","turn":1,"turn_start_ms":base}),
            // 3) Gateway（哪怕 agent 叫 Pi）：t 为开始时间 [0s, 5s] + [6s, 10s]
            json!({"route_id":1,"t":ts(0),"session":"s-gw","agent":"Pi","provider":"anthropic","model":"claude-fable-5-2","effort":"high","status":200,"in":500,"out":100,"cache_read":0,"ms":5000,"ttft_ms":500,"stop":"tool_calls"}),
            json!({"route_id":2,"t":ts(6),"session":"s-gw","agent":"Pi","provider":"anthropic","model":"claude-fable-5-2","effort":"high","status":200,"in":500,"out":100,"cache_read":0,"ms":4000,"ttft_ms":500,"stop":"stop"}),
            // 4) AGY：t 为开始时间 [2s, 5s] + [8s, 12s]，turn_start_ms = 0s
            json!({"rid":"agy:s-agy:1","t":ts(2),"session":"s-agy","agent":"Antigravity Desktop","provider":"antigravity","model":"gemini-4-neon","effort":"high","status":200,"in":500,"out":100,"cache_read":0,"ms":3000,"ttft_ms":500,"ttft_exact":true,"agy_local":true,"turn":1,"turn_start_ms":base}),
            json!({"rid":"agy:s-agy:2","t":ts(8),"session":"s-agy","agent":"Antigravity Desktop","provider":"antigravity","model":"gemini-4-neon","effort":"high","status":200,"in":500,"out":100,"cache_read":0,"ms":4000,"ttft_ms":500,"ttft_exact":true,"agy_local":true,"turn":1,"turn_start_ms":base}),
        ] {
            ledger.ingest(row.to_string().as_bytes());
        }

        let snap = ledger.snapshot("h", "ready", None);

        let codex = snap
            .model_usage
            .iter()
            .find(|u| u.model == "gpt-6.2-sol")
            .unwrap();
        assert_eq!(codex.task_count, 1);
        assert_eq!(codex.task_durations, vec![14_000]);
        assert_eq!(codex.task_model_durations, vec![13_000]);
        assert_eq!(codex.task_model_raw_durations, vec![13_000]);

        let pi = snap
            .model_usage
            .iter()
            .find(|u| u.model == "muse-ember-1.1")
            .unwrap();
        assert_eq!(pi.task_count, 1);
        assert_eq!(pi.task_durations, vec![12_000]);
        assert_eq!(pi.task_model_durations, vec![11_000]);
        assert_eq!(pi.task_model_raw_durations, vec![11_000]);

        let gw = snap
            .model_usage
            .iter()
            .find(|u| u.model == "claude-fable-5-2")
            .unwrap();
        assert_eq!(gw.task_count, 1);
        assert_eq!(gw.task_durations, vec![10_000]);
        assert_eq!(gw.task_model_durations, vec![9_000]);
        assert_eq!(gw.task_model_raw_durations, vec![9_000]);

        let agy = snap
            .model_usage
            .iter()
            .find(|u| u.model == "gemini-4-neon")
            .unwrap();
        assert_eq!(agy.task_count, 1);
        assert_eq!(agy.task_durations, vec![12_000]);
        assert_eq!(agy.task_model_durations, vec![7_000]);
        assert_eq!(agy.task_model_raw_durations, vec![7_000]);

        // 校验 updated_at（finished_timestamp_ms）：Codex/Pi 不再多加一次 ms，Gateway/AGY 仍为 t + ms。
        let codex_sess = snap.sessions.iter().find(|s| s.id == "s-codex").unwrap();
        assert_eq!(
            codex_sess.routes[0].updated_at.as_deref(),
            Some(ts(14).as_str())
        );
        let pi_sess = snap.sessions.iter().find(|s| s.id == "s-pi").unwrap();
        assert_eq!(
            pi_sess.routes[0].updated_at.as_deref(),
            Some(ts(12).as_str())
        );
        let gw_sess = snap.sessions.iter().find(|s| s.id == "s-gw").unwrap();
        assert_eq!(
            gw_sess.routes[0].updated_at.as_deref(),
            Some(ts(10).as_str())
        );
        let agy_sess = snap.sessions.iter().find(|s| s.id == "s-agy").unwrap();
        assert_eq!(
            agy_sess.routes[0].updated_at.as_deref(),
            Some(ts(12).as_str())
        );
    }

    #[test]
    fn local_inexact_ttft_excluded_from_tps_when_model_has_exact_samples_and_falls_back_otherwise()
    {
        let day = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        let mut ledger = UsageLedger::new(day);
        let tz = Local::now().format("%:z").to_string();
        for row in [
            // 模型 A：2 条精确 ttft_exact=true（均 50.0 TPS）+ 2 条占位 ttft_ms=0.0 无 ttft_exact（整步 20.0 / 10.0 TPS）
            json!({"rid":"codex:ex1","t":format!("2026-12-30T11:00:10{tz}"),"session":"s-a","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":500,"out":200,"cache_read":0,"ms":6000,"ttft_ms":2000,"ttft_exact":true,"local_source":true,"turn":1}),
            json!({"rid":"codex:ex2","t":format!("2026-12-30T11:00:20{tz}"),"session":"s-a","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":500,"out":300,"cache_read":0,"ms":8000,"ttft_ms":2000,"ttft_exact":true,"local_source":true,"turn":1}),
            json!({"rid":"codex:inex1","t":format!("2026-12-30T11:00:25{tz}"),"session":"s-a","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":500,"out":80,"cache_read":0,"ms":4000,"ttft_ms":0.0,"local_source":true,"turn":1}),
            json!({"rid":"codex:inex2","t":format!("2026-12-30T11:00:30{tz}"),"session":"s-a2","agent":"ChatGPT","provider":"codex","model":"gpt-6.2-sol","effort":"high","status":200,"in":500,"out":40,"cache_read":0,"ms":4000,"ttft_ms":0.0,"local_source":true,"turn":1}),
            // 模型 B：完全没有 ttft_exact 样本，允许降级回退到整步 TPS（40.0 TPS）
            json!({"rid":"agy:s-b:1","t":format!("2026-12-30T11:01:00{tz}"),"session":"s-b","agent":"Antigravity Desktop","provider":"antigravity","model":"legacy-local-model","effort":"high","status":200,"in":500,"out":200,"cache_read":0,"ms":5000,"ttft_ms":0.0,"agy_local":true,"turn":1}),
        ] {
            ledger.ingest(row.to_string().as_bytes());
        }

        let snap = ledger.snapshot("h", "ready", None);
        let sol_rows: Vec<&ModelUsage> = snap
            .model_usage
            .iter()
            .filter(|u| u.model == "gpt-6.2-sol")
            .collect();
        let sol_samples: u64 = sol_rows.iter().map(|u| u.speed_samples).sum();
        let sol_gen_ms: f64 = sol_rows.iter().map(|u| u.generation_ms).sum();
        let sol_out: u64 = sol_rows.iter().map(|u| u.output_tokens).sum();
        let mut sol_tps: Vec<u32> = sol_rows
            .iter()
            .flat_map(|u| u.speed_tps_x10.iter().copied())
            .collect();
        sol_tps.sort_unstable();
        assert_eq!(
            sol_samples, 2,
            "已有精确样本的模型不应混入无 ttft_exact 的占位记录"
        );
        assert_eq!(sol_out, 500);
        assert!((sol_gen_ms - 10_000.0).abs() < 1e-6);
        assert_eq!(sol_tps, vec![500, 500]);

        let legacy = snap
            .model_usage
            .iter()
            .find(|u| u.model == "legacy-local-model")
            .unwrap();
        assert_eq!(legacy.speed_samples, 1);
        assert_eq!(legacy.speed_tps_x10, vec![400]);

        // DailyStats 同步过滤：500/10s (sol exact) + 200/5s (legacy fallback) = 700 / 15s
        assert_eq!(snap.daily.speed_samples, 3);
        assert!((snap.daily.tokens_per_second.unwrap() - (700.0 * 1000.0 / 15_000.0)).abs() < 1e-6);
    }
}
