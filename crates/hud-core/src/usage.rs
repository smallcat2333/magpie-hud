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

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HourlyStats {
    pub tokens: u64,
    pub cost: Option<f64>,

    #[serde(default)]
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
    pub output_tokens: u64,
    pub generation_ms: f64,
    pub speed_samples: u64,
    pub tokens_per_second: Option<f64>,

    pub cache_hit_rate: Option<f64>,

    pub cache_read_tokens: u64,
    pub cache_denominator_tokens: u64,

    pub cost_per_call: Option<f64>,

    pub hourly: [HourlyStats; 24],
}

impl DailyStats {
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

const MAX_TRUSTED_TPS: f64 = 2000.0;

const MIN_TRUSTED_WINDOW_MS: f64 = 1000.0;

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
}

impl Record {
    fn success(&self) -> bool {
        self.status
            .is_some_and(|status| (200..300).contains(&status))
    }

    fn speed_duration(&self) -> Option<f64> {
        let duration = self.generation_ms?;
        (self.success() && trustworthy_speed(self.output, duration)).then_some(duration)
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RouteCard {
    pub id: String,
    pub session_id: String,
    pub session_label: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_session: Option<String>,
    pub account: String,
    pub model: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served: Option<String>,
    pub provider: String,
    pub effort: String,
    pub state: String,
    pub detail: String,
    pub error: Option<String>,
    pub time: String,
    pub current: bool,
    pub route_id: Option<i64>,
    pub tokens: Option<u64>,
    pub tokens_per_second: Option<f64>,
    #[serde(default)]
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
    pub date: String,

    pub earliest_date: String,
    pub state: String,
    pub watch_label: String,
    pub magpie_host: String,
    pub sessions: Vec<SessionView>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<crate::live::DecisionView>,
    pub daily: DailyStats,

    #[serde(default)]
    pub agent_stats: Vec<AgentStats>,

    #[serde(default)]
    pub model_usage: Vec<ModelUsage>,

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
    seen: HashSet<String>,
    pub revision: u64,
    malformed: u64,
    include_unassociated: bool,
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
            seen: HashSet::new(),
            revision: 0,
            malformed: 0,
            include_unassociated: false,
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
        if record_day < self.day || record_day > self.end_day {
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
        let duration = raw.ms.as_finite_f64();
        let ttft = raw.ttft_ms.as_finite_f64();
        let generation = duration
            .zip(ttft)
            .map(|(ms, ttft)| ms - ttft)
            .filter(|ms| *ms > 0.0);
        let agent = raw.agent.as_str().unwrap_or("Agent 未提供");
        let cache_unknown = raw.cache_unknown.as_bool().unwrap_or(false);
        let time = std::str::from_utf8(&time_bytes)
            .unwrap_or("00:00:00")
            .to_owned();
        self.records.push(Record {
            identity,
            route_id: raw.route_id.as_i64(),
            subagent: raw.subagent.as_str().unwrap_or("").into(),
            timestamp_ms,
            day: record_day,
            hour,
            sequence: self.records.len() as u64,
            time,
            session: session.into(),
            agent: if agent == "claude-desktop" {
                "Claude Desktop".into()
            } else {
                agent.into()
            },
            caller_key_id: raw.caller_key_id.as_str().unwrap_or("").into(),
            caller_key_name: raw.caller_key_name.as_str().unwrap_or("").into(),
            request: raw.req.as_str().unwrap_or("请求模型未提供").into(),
            account: raw
                .provider_account
                .as_str()
                .or_else(|| raw.host.as_str())
                .unwrap_or("账号未提供")
                .into(),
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
                        (input + cache > 0.0).then(|| cache / (input + cache) * 100.0)
                    })
            },
            generation_ms: generation,
            credits: raw.credits.as_finite_f64(),
        });
        self.malformed = 0;
        self.revision += 1;
    }

    pub(crate) fn snapshot_key(&self) -> (u64, Option<NaiveDate>) {
        (self.revision, self.earliest_day)
    }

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
        let warning = error.is_some() || self.malformed > 0;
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
            sessions,
            decisions: Vec::new(),
            daily,
            agent_stats,
            model_usage: model_usage(&self.records),
            caller_key_names: self
                .caller_key_names
                .iter()
                .map(|(id, (_, name))| (id.clone(), name.clone()))
                .collect(),
            quotas: Vec::new(),
            quota_error: None,
            cost_error: None,
            notes,
            error: error
                .or_else(|| (self.malformed > 0).then(|| "日志中有无效行，已保留有效记录".into())),
        }
    }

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
                }
            })
            .collect()
    }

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
    let mut ledger = UsageLedger::spanning(start, end);
    ledger.set_include_unassociated(include_unassociated);
    let missing = crate::tail::scan_range_into(path, &mut ledger, start, end)?;
    if missing {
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

fn model_usage(records: &[Record]) -> Vec<ModelUsage> {
    let mut order = Vec::new();
    let mut groups: HashMap<ModelUsageKey, ModelUsage> = HashMap::new();
    for record in records.iter().filter(|record| !record.handed_on) {
        let (id, name, via) =
            source_of(&record.caller_key_id, &record.caller_key_name, &record.via);
        let name_key = if id.is_empty() {
            name.clone()
        } else {
            String::new()
        };
        let model = record.shown_model().to_owned();
        let key = (
            record.session.clone(),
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
                    session: record.session.clone(),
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
            }
        }
    }
    order
        .into_iter()
        .filter_map(|key| groups.remove(&key))
        .collect()
}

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
    let mut ledger = UsageLedger::spanning(start, end);
    ledger.set_include_unassociated(include_unassociated);
    let missing = crate::tail::scan_range_into(path, &mut ledger, start, end)?;
    if missing {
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
        _ => agent.into(),
    }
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
    req: JsonScalar<'a>,
    #[serde(default, borrow, rename = "providerAccount")]
    provider_account: JsonScalar<'a>,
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
        account: raw
            .provider_account
            .as_str()
            .or_else(|| raw.host.as_str())
            .unwrap_or("账号未提供")
            .into(),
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
        assert_eq!(view.state, "warning");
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
}
