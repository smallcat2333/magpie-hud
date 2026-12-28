use crate::usage::{DailyStats, Note, RouteCard, RouteSnapshot, SessionView};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FIRST_RESPONSE_WAIT_MS: u64 = 15_000;
const LIVE_RATE_INTERVAL_MS: i64 = 1_000;

#[derive(Default, Deserialize)]
pub struct TraceUpdate {
    pub seq: i64,
    pub pid: u32,
    #[serde(default)]
    pub ids: Vec<i64>,
    #[serde(default)]
    pub routes: Vec<LiveRoute>,
}

#[derive(Clone, Default, Deserialize)]
pub struct LiveRoute {
    pub id: i64,
    #[serde(default)]
    pub session: String,
    #[serde(default, deserialize_with = "source_text")]
    pub agent: String,
    #[serde(flatten)]
    pub source: LiveSource,

    #[serde(default)]
    pub folder: String,

    #[serde(default, rename = "subagentId")]
    pub subagent_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub provider: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default, rename = "firstText")]
    pub first_text: Option<u64>,
    /// 网关估算的累计输出 Token；正文尚未到达时为空。
    #[serde(default, rename = "estTok")]
    pub est_tok: Option<u64>,
    /// 网关时钟下最近一段正文的 Unix 毫秒时间戳。
    #[serde(default, rename = "contentAt")]
    pub content_at: Option<i64>,
    #[serde(default)]
    pub kind: String,

    #[serde(default)]
    pub group: Option<RouteGroup>,
    #[serde(default)]
    pub order: Option<Vec<Candidate>>,
    #[serde(default)]
    pub tries: Option<Vec<Attempt>>,

    #[serde(default)]
    pub time: Option<String>,

    #[serde(default)]
    pub status: Option<i64>,

    #[serde(default)]
    pub served: String,

    #[serde(default)]
    pub rule: Option<TraceRule>,

    #[serde(default)]
    pub nested: Vec<TraceNestedRule>,
}

#[derive(Clone, Default, Deserialize)]
pub struct TraceNestedRule {
    #[serde(default)]
    pub group: String,

    #[serde(default)]
    #[allow(dead_code)]
    pub name: String,
    #[serde(default)]
    pub rule: Option<TraceRule>,
}

#[derive(Clone, Default, Deserialize)]
pub struct TraceRule {
    #[serde(default)]
    pub n: Option<i64>,
    #[serde(default, rename = "use")]
    pub use_target: String,
    #[serde(default, rename = "pick")]
    pub pick: String,
    #[serde(default)]
    pub turn: Option<i64>,

    #[serde(default)]
    pub unready: bool,

    #[serde(default)]
    pub instead: String,
    #[serde(default)]
    pub held: bool,
    #[serde(default)]
    pub waits: bool,
    #[serde(default)]
    pub grown: bool,
    #[serde(default)]
    pub compact: bool,
    #[serde(default)]
    pub classified: TraceClassified,
}

#[derive(Clone, Default, Deserialize)]
pub struct TraceClassified {
    #[serde(default)]
    pub by: String,

    #[serde(default)]
    pub ms: Option<i64>,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub intent: String,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub sure: Option<f64>,
    #[serde(default)]
    pub fallback: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct RouteGroup {
    #[serde(default)]
    pub id: String,
    #[serde(default, rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub name: String,

    #[serde(default)]
    pub routing: String,
    #[serde(default)]
    pub subs: Vec<RouteSubgroup>,
}

#[derive(Clone, Default, Deserialize)]
pub struct RouteSubgroup {
    #[serde(default)]
    pub id: String,
    #[serde(default, rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub name: String,

    #[serde(default)]
    pub routing: String,

    #[serde(default, rename = "in")]
    pub parent: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct Candidate {
    pub id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub who: String,

    #[serde(default)]
    pub via: Vec<String>,

    #[serde(default)]
    pub fixed: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct Attempt {
    pub id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    #[serde(default)]
    pub fixed: String,

    #[serde(default)]
    pub picked: bool,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub status: Option<i64>,
    #[serde(default, rename = "firstText")]
    pub first_text: Option<u64>,

    #[serde(default)]
    pub served: String,
}

#[derive(Default, Deserialize, PartialEq)]
pub struct Activity {
    #[serde(default)]
    pub active: Vec<Active>,
}

impl Activity {
    /// 忽略常规递增的 `ms` 耗时字段比较活跃请求集合（前端已有本地计时器，后端默认 1s 轮询），
    /// 同时保留 `upstream` 跨越 `FIRST_RESPONSE_WAIT_MS`（15s 首字等待阈值）时的语义变化。
    pub fn semantically_eq(&self, other: &Self) -> bool {
        self.active.len() == other.active.len()
            && self
                .active
                .iter()
                .zip(other.active.iter())
                .all(|(a, b)| a.semantically_eq(b))
    }
}

#[derive(Default, Deserialize, PartialEq)]
pub struct Active {
    pub id: i64,
    #[serde(default)]
    pub session: String,
    #[serde(default, deserialize_with = "source_text")]
    pub agent: String,
    #[serde(flatten)]
    pub source: LiveSource,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub provider: String,
    pub started: String,
    pub ms: u64,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub route: i64,
}

impl Active {
    fn semantically_eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.session == other.session
            && self.agent == other.agent
            && self.source == other.source
            && self.model == other.model
            && self.provider == other.provider
            && self.started == other.started
            && self.phase == other.phase
            && self.route == other.route
            && (self.phase == "upstream" && self.ms >= FIRST_RESPONSE_WAIT_MS)
                == (other.phase == "upstream" && other.ms >= FIRST_RESPONSE_WAIT_MS)
    }
}

// Optional metadata from a client must not invalidate the whole trace/activity batch.
fn source_text<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    Ok(match serde_json::Value::deserialize(de)? {
        serde_json::Value::String(s) => s,
        _ => String::new(),
    })
}

#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct LiveSource {
    #[serde(deserialize_with = "source_text")]
    harness: String,
    #[serde(deserialize_with = "source_text")]
    client: String,
    #[serde(alias = "client_name", deserialize_with = "source_text")]
    client_name: String,
    #[serde(deserialize_with = "source_text")]
    originator: String,
    #[serde(alias = "user_agent", deserialize_with = "source_text")]
    user_agent: String,
    #[serde(deserialize_with = "source_text")]
    caller_key_id: String,
    #[serde(deserialize_with = "source_text")]
    caller_key_name: String,
}

impl LiveSource {
    fn hints(&self) -> impl Iterator<Item = &str> {
        [
            self.client_name.as_str(),
            self.client.as_str(),
            self.originator.as_str(),
            self.user_agent.as_str(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
    }
}

impl Active {
    fn harness<'a>(&'a self, route: &'a LiveRoute) -> &'a str {
        let explicit = if self.source.harness.trim().is_empty() {
            &route.source.harness
        } else {
            &self.source.harness
        };
        let agent = if self.agent.trim().is_empty() {
            &route.agent
        } else {
            &self.agent
        };
        crate::harness::resolve(
            explicit,
            agent,
            self.source
                .hints()
                .chain(route.source.hints())
                .chain([route.agent.as_str()]),
        )
    }
}

#[derive(Clone, Debug)]
pub struct TurnRecord {
    pub session: String,

    pub subagent: String,
    pub turn: i64,

    pub held: bool,
    pub intent: String,
    pub after: String,
    pub sure: Option<f64>,

    pub fallback: String,

    pub time_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionRuleView {
    pub group: String,
    pub classifier: Option<String>,
    pub duration_ms: Option<i64>,
    pub cached: bool,
    pub intent: Option<String>,
    pub intent_source: String,
    pub confidence: Option<f64>,
    pub target: Option<String>,
    pub effort: Option<String>,

    pub n: Option<i64>,

    pub turn: Option<i64>,

    pub unready: bool,

    pub instead: Option<String>,
    pub state: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionGroupView {
    pub id: Option<String>,
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    pub name: String,
    pub routing: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionStageView {
    pub key: String,
    pub group: DecisionGroupView,
    pub rule: Option<DecisionRuleView>,

    pub context: String,

    pub confirmed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionAttemptView {
    pub ordinal: i64,
    pub model: String,
    pub effort: Option<String>,
    pub state: String,

    pub group_chain: Vec<DecisionGroupView>,

    pub path_incomplete: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionCandidateItem {
    pub ordinal: i64,
    pub model: String,
    pub fixed: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionCandidatePlan {
    pub items: Vec<DecisionCandidateItem>,
    pub total: i64,
    pub omitted: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DecisionView {
    pub id: String,
    pub session: String,
    pub label: String,
    pub subagent: Option<String>,
    pub subagent_id: Option<String>,
    pub started_ms: Option<i64>,

    pub turn_key: Option<String>,
    pub user_turn: Option<i64>,
    pub continuation: bool,
    pub active: bool,
    pub state: String,

    pub wait_reason: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    pub rules: Vec<DecisionRuleView>,
    pub route_groups: Vec<String>,

    pub stages: Vec<DecisionStageView>,
    pub attempts: Vec<DecisionAttemptView>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_plan: Option<DecisionCandidatePlan>,
}

const TURN_HISTORY_CAP: usize = 8192;

#[derive(Clone, Copy)]
struct OutputSample {
    content_at: i64,
    est_tok: u64,
}

struct LiveOutputRate {
    first: OutputSample,
    latest: OutputSample,
    published_at: i64,
    published_rate: Option<f64>,
}

impl LiveOutputRate {
    fn new(sample: OutputSample) -> Self {
        Self {
            first: sample,
            latest: sample,
            published_at: sample.content_at,
            published_rate: None,
        }
    }

    fn observe(&mut self, sample: OutputSample) {
        if sample.est_tok < self.latest.est_tok {
            *self = Self::new(sample);
            return;
        }
        self.latest = sample;
        if sample.content_at.saturating_sub(self.published_at) < LIVE_RATE_INTERVAL_MS
            || sample.est_tok <= self.first.est_tok
        {
            return;
        }
        let span = sample.content_at.abs_diff(self.first.content_at);
        let rate = (sample.est_tok - self.first.est_tok) as f64 * 1000.0 / span as f64;
        self.published_at = sample.content_at;
        self.published_rate =
            (rate <= crate::usage::MAX_TRUSTED_TPS).then(|| (rate * 10.0).round() / 10.0);
    }
}
#[derive(Default)]
pub struct LiveState {
    pub seq: i64,
    pid: u32,
    routes: BTreeMap<i64, LiveRoute>,
    output_rates: HashMap<i64, LiveOutputRate>,
    auxiliary_sessions: HashSet<String>,

    turn_history: BTreeMap<i64, TurnRecord>,
    pub activity: Activity,
    pub names: HashMap<String, String>,

    pub aliases: HashMap<String, String>,

    pub child_labels: HashMap<(String, String), String>,
    /// Antigravity Desktop / CLI 的本地标题、子标签和运行中会话。
    pub agy_names: HashMap<String, String>,
    pub agy_child_labels: HashMap<String, String>,
    pub agy_running: Vec<crate::agy::AgyRunningSession>,
    /// Codex Desktop / CLI 的本地兜底标题、子标签和运行中会话。
    pub codex_names: HashMap<String, String>,
    pub codex_child_labels: HashMap<String, String>,
    pub codex_running: Vec<crate::codex::CodexRunningSession>,
    /// Pi（独立 CLI / Flow Coding 托管）本地兜底标题、标题别名和运行中会话。
    pub pi_names: HashMap<String, String>,
    pub pi_title_aliases: HashMap<String, String>,
    pub pi_running: Vec<crate::pi::PiRunningSession>,
    pub pi_key_pins: HashMap<String, String>,
    pub error: Option<String>,
}

impl LiveState {
    pub fn update(&mut self, update: TraceUpdate) {
        if self.pid != update.pid || update.seq < self.seq {
            self.routes.clear();
            self.output_rates.clear();
            self.turn_history.clear();

            if self.pid != 0 {
                self.activity = Activity::default();
            }
        }
        self.pid = update.pid;
        self.seq = update.seq;
        let ids: HashSet<_> = update.ids.into_iter().collect();
        self.routes.retain(|id, _| ids.contains(id));
        self.output_rates.retain(|id, _| ids.contains(id));
        for route in update.routes {
            if desktop_auxiliary(&route) && !route.session.is_empty() {
                self.auxiliary_sessions.insert(route.session.clone());
            }
            self.remember_turn(&route);
            self.sample_output(&route);
            self.routes.insert(route.id, route);
        }
        while self.turn_history.len() > TURN_HISTORY_CAP {
            self.turn_history.pop_first();
        }
    }

    fn sample_output(&mut self, route: &LiveRoute) {
        if route.done {
            self.output_rates.remove(&route.id);
            return;
        }
        let (Some(content_at), Some(est_tok)) = (route.content_at, route.est_tok) else {
            return;
        };
        if self
            .output_rates
            .get(&route.id)
            .is_some_and(|rate| content_at < rate.latest.content_at)
        {
            return;
        }
        if est_tok == 0 {
            self.output_rates.remove(&route.id);
            return;
        }
        let sample = OutputSample {
            content_at,
            est_tok,
        };
        self.output_rates
            .entry(route.id)
            .or_insert_with(|| LiveOutputRate::new(sample))
            .observe(sample);
    }
    fn remember_turn(&mut self, route: &LiveRoute) {
        if !route.kind.is_empty() || desktop_auxiliary(route) {
            return;
        }
        let Some(rule) = route.rule.as_ref() else {
            return;
        };
        if rule.compact {
            return;
        }
        let Some(turn) = rule.turn else { return };
        let time_ms = route
            .time
            .as_deref()
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
            .map(|time| time.timestamp_millis())
            .unwrap_or_default();
        self.turn_history.insert(
            route.id,
            TurnRecord {
                session: route.session.clone(),
                subagent: route.subagent_id.trim().to_owned(),
                turn,
                held: rule.held || rule.grown || rule.waits,
                intent: rule.classified.intent.trim().to_owned(),
                after: rule.classified.after.trim().to_owned(),
                sure: rule.classified.sure,
                fallback: rule.classified.fallback.trim().to_owned(),
                time_ms,
            },
        );
    }

    pub fn apply(&self, view: &mut RouteSnapshot) {
        let auxiliary_sessions: HashSet<_> = self
            .routes
            .values()
            .filter(|route| desktop_auxiliary(route))
            .map(|route| route.session.as_str())
            .collect();
        view.sessions.retain(|session| {
            !auxiliary_sessions.contains(session.id.as_str())
                && !self.auxiliary_sessions.contains(&session.id)
        });

        for session in &mut view.sessions {
            let session_id = session.id.clone();
            for card in session
                .routes
                .iter_mut()
                .chain(session.completed_subagents.iter_mut())
            {
                let Some(route) = card.route_id.and_then(|id| self.routes.get(&id)) else {
                    continue;
                };
                if !self.trace_matches_card(route, &session_id, card) {
                    continue;
                }
                if card.route_groups.is_empty() {
                    let chain = trace_chain(route);
                    if !chain.is_empty() {
                        card.route_groups = chain;
                    }
                }
                if card
                    .served
                    .as_ref()
                    .map(|served| served.is_empty())
                    .unwrap_or(true)
                    && !matches!(card.state.as_str(), "running" | "waiting")
                {
                    let served = trace_served(route);
                    if !served.is_empty() {
                        card.model = served.clone();
                        card.served = Some(served);
                    }
                }
            }
        }
        let mut active_sessions = HashSet::new();
        let mut child_sessions = HashSet::new();

        let previous_metrics: HashMap<_, _> = view
            .sessions
            .iter()
            .filter_map(|session| {
                session
                    .routes
                    .iter()
                    .find(|card| {
                        card.current
                            && card.tokens.is_some()
                            && !matches!(card.state.as_str(), "running" | "waiting")
                    })
                    .map(|card| (session.id.clone(), (card.tokens, card.tokens_per_second)))
            })
            .collect();
        let child_metrics: HashMap<_, _> = view
            .sessions
            .iter()
            .flat_map(|session| {
                session
                    .subagent_history
                    .iter()
                    .filter(|(_, card)| card.tokens.is_some())
                    .map(|(id, card)| {
                        (
                            (session.id.clone(), id.clone()),
                            (card.tokens, card.tokens_per_second),
                        )
                    })
            })
            .collect();
        for active in &self.activity.active {
            let route = self.routes.get(&active.route);
            if route.is_some_and(|r| r.kind == "routing" || desktop_auxiliary(r)) {
                continue;
            }

            let Some(trace) = route else { continue };
            let harness = active.harness(trace);
            let source = if active.source.caller_key_id.is_empty()
                && active.source.caller_key_name.is_empty()
            {
                &trace.source
            } else {
                &active.source
            };
            let child = route
                .map(|r| r.subagent_id.trim())
                .filter(|id| !id.is_empty());
            let session_id = if active.session.is_empty() {
                route.map(|r| r.session.as_str()).unwrap_or("")
            } else {
                &active.session
            };

            if session_id.is_empty() {
                continue;
            }
            if let Some(route) = route {
                if !route.session.is_empty()
                    && (active.session.is_empty()
                        || self.canonical(&active.session) == self.canonical(&route.session))
                    && !route.rule.as_ref().is_some_and(|rule| rule.compact)
                {
                    view.decisions
                        .push(self.decision_view(route, active, session_id));
                }
            }
            let started = DateTime::parse_from_rfc3339(&active.started).ok();
            let time = started
                .map(|t| t.with_timezone(&Local).format("%H:%M:%S").to_string())
                .unwrap_or_else(|| "--:--:--".into());
            let attempt = route
                .and_then(|r| r.tries.as_deref())
                .unwrap_or_default()
                .last();
            let settling = route.is_some_and(|r| r.done);
            let retrying = !settling && attempt.is_some_and(|a| a.done);
            let first_response_seen = route.is_some_and(|r| r.first_text.is_some())
                || attempt.is_some_and(|a| a.first_text.is_some());

            let slow_first_response = !settling
                && !retrying
                && active.phase == "upstream"
                && active.ms >= FIRST_RESPONSE_WAIT_MS
                && !first_response_seen;
            let waiting = route.is_none()
                || retrying
                || slow_first_response
                || matches!(active.phase.as_str(), "slot" | "rpm");
            let phase = if waiting { "waiting" } else { "running" };
            let detail = if route.is_none() {
                "请求已开始 · 等待路由信息"
            } else if settling {
                "请求仍活跃 · 等待请求结束"
            } else if retrying {
                "请求中 · 等待路由切换"
            } else {
                match active.phase.as_str() {
                    "slot" => "等待账号并发空位",
                    "rpm" => "等待请求速率额度",
                    "upstream" if slow_first_response => "请求超过 15 秒 · 首字状态未确认",
                    "upstream" if first_response_seen => "请求中 · 已收到上游正文",
                    "upstream" => "请求中 · 等待或接收上游流",
                    _ => "路由处理中",
                }
            };
            let candidate = route.and_then(|r| attempt.and_then(|a| selected_candidate(r, a)));
            let account = candidate
                .map(|c| c.who.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("正在选择账号");
            let model = attempt
                .map(|a| a.model.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("正在选择模型");
            let effort = attempt
                .map(|a| a.effort.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("待定");
            let provider = candidate
                .map(|c| c.provider.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            let label = self.name(session_id);
            let note = Note {
                time: time.clone(),
                kind: "进行中".into(),
                text: format!(
                    "{label} · {account} ({model}) · {effort} · {detail} · {:.1}s",
                    active.ms as f64 / 1000.0
                ),
            };
            let previous = if route.is_none() {
                None
            } else if let Some(child_id) = child {
                child_metrics
                    .get(&(session_id.to_owned(), child_id.to_owned()))
                    .copied()
            } else {
                previous_metrics.get(session_id).copied()
            };
            let in_progress = route.filter(|r| !r.done);
            let live_output_tokens = in_progress.and_then(|r| r.est_tok);
            let live_tokens_per_second = in_progress
                .filter(|r| r.content_at.is_some() && live_output_tokens.is_some())
                .and_then(|r| self.output_rates.get(&r.id))
                .and_then(|rate| rate.published_rate);
            let second = Note {
                time: time.clone(),
                kind: "统计".into(),
                text: if live_tokens_per_second.is_some() {
                    let scope = if child.is_some() {
                        "该子 Agent 的"
                    } else {
                        "该会话的"
                    };
                    let tokens = if previous.is_some() {
                        "Token 为上轮已完成请求"
                    } else {
                        "暂无上轮 Token 记录"
                    };
                    format!("{scope} TPS 为本轮实时估算（网关按已输出 Token 推算），{tokens}；本轮结束后更新为精确值，当日统计仅含已完成请求")
                } else if child.is_some() {
                    if previous.is_some() {
                        "卡片数值为该子 Agent 上轮已完成请求；本轮结束后更新，当日统计仅含已完成请求".into()
                    } else {
                        "该子 Agent 暂无上轮记录，本次 Token / TPS 等待完成；当日统计仅含已完成请求"
                            .into()
                    }
                } else if previous.is_some() {
                    "卡片数值为该会话上轮已完成请求；本轮结束后更新，当日统计仅含已完成请求".into()
                } else {
                    "该会话暂无上轮记录，本次 Token / TPS 等待完成；当日统计仅含已完成请求".into()
                },
            };
            let card = RouteCard {
                id: format!("live-{}-{}", self.pid, active.id),
                session_id: session_id.into(),
                history_session: route
                    .filter(|r| r.session != session_id)
                    .map(|r| r.session.clone()),
                session_label: label.clone(),
                account: account.into(),
                pin: None,
                model: model.into(),
                provider: provider.into(),
                effort: effort.into(),
                state: phase.into(),
                detail: detail.into(),
                error: None,
                time,
                current: true,
                route_id: (active.route > 0).then_some(active.route),
                tokens: previous.and_then(|(tokens, _)| tokens),
                tokens_per_second: previous.and_then(|(_, speed)| speed),
                live_tokens_per_second,
                live_output_tokens,
                metrics_are_previous: previous.is_some(),
                subagent_id: child.map(str::to_owned),
                subagent_label: child.map(|id| self.child_label(session_id, id)),
                route_groups: route
                    .map(|r| route_chain(r, attempt, candidate))
                    .unwrap_or_default(),
                served: attempt
                    .and_then(|item| nonempty(&item.served))
                    .or_else(|| route.and_then(|item| nonempty(&item.served))),
                updated_at: started.and_then(|start| updated_at(start, active.ms)),
                note: note.clone(),
            };
            if child.is_some() {
                child_sessions.insert(session_id.to_owned());

                if let Some(session) = view.sessions.iter_mut().find(|s| s.id == session_id) {
                    if let Some(existing) = session
                        .subagents
                        .iter_mut()
                        .find(|item| item.subagent_id == card.subagent_id)
                    {
                        if card.route_id > existing.route_id {
                            *existing = card;
                        }
                    } else {
                        session.subagents.push(card);
                    }
                } else {
                    view.sessions.push(SessionView {
                        id: session_id.into(),
                        label,
                        timestamp_ms: started.map(|t| t.timestamp_millis()).unwrap_or(0),
                        latest_sequence: 0,
                        agent: harness.into(),
                        request: String::new(),
                        routes: Vec::new(),
                        subagents: vec![card],
                        completed_subagents: Vec::new(),
                        subagent_history: HashMap::new(),
                        quota_routes: Vec::new(),
                        notes: [note, second],
                        daily: DailyStats::default(),
                        caller_key_id: source.caller_key_id.clone(),
                        caller_key_name: source.caller_key_name.clone(),
                        via: String::new(),
                        local_direct: false,
                    });
                }
                continue;
            }
            if let Some(session) = view.sessions.iter_mut().find(|s| s.id == session_id) {
                if active_sessions.insert(session_id.to_owned()) {
                    session.routes.clear();
                    if harness != crate::harness::UNKNOWN {
                        session.agent = harness.into();
                    }
                    if !source.caller_key_id.is_empty() || !source.caller_key_name.is_empty() {
                        session.caller_key_id.clone_from(&source.caller_key_id);
                        session.caller_key_name.clone_from(&source.caller_key_name);
                    }
                    session.local_direct = false;
                    session.request = active.model.clone();
                    session.notes = [note, second];
                }
                session.routes.insert(0, card);
            } else {
                active_sessions.insert(session_id.to_owned());

                view.sessions.push(SessionView {
                    id: session_id.into(),
                    label,
                    timestamp_ms: started.map(|t| t.timestamp_millis()).unwrap_or(0),
                    latest_sequence: 0,
                    agent: harness.into(),
                    request: active.model.clone(),
                    routes: vec![card],
                    subagents: Vec::new(),
                    completed_subagents: Vec::new(),
                    subagent_history: HashMap::new(),
                    quota_routes: Vec::new(),
                    notes: [note, second],
                    daily: DailyStats::default(),
                    caller_key_id: source.caller_key_id.clone(),
                    caller_key_name: source.caller_key_name.clone(),
                    via: String::new(),
                    local_direct: false,
                });
            }
        }
        for agy in &self.agy_running {
            let session_id = agy.root_session_id.as_str();
            if session_id.is_empty() {
                continue;
            }
            let child = agy.subagent_id.as_deref().filter(|id| !id.is_empty());
            let label = if !agy.title.is_empty() {
                agy.title.clone()
            } else {
                self.name(session_id)
            };
            let model = if !agy.model.is_empty() {
                agy.model.clone()
            } else {
                "Antigravity".into()
            };
            let effort = if !agy.effort.is_empty() {
                agy.effort.clone()
            } else {
                "运行中".into()
            };
            let time = crate::agy::format_running_time(agy.started_ms);
            let detail = "Antigravity 运行中 · 完成后更新 TPS";
            // 不把墙钟秒数拼入 note.text，避免 500ms 轮询无意义触发全量快照重绘。
            let note = Note {
                time: time.clone(),
                kind: "进行中".into(),
                text: format!("{label} · {} ({model}) · {effort} · {detail}", agy.agent),
            };
            let previous = if let Some(child_id) = child {
                child_metrics
                    .get(&(session_id.to_owned(), child_id.to_owned()))
                    .copied()
            } else {
                previous_metrics.get(session_id).copied()
            };
            let second = Note {
                time: time.clone(),
                kind: "统计".into(),
                text: if previous.is_some() {
                    "卡片数值为上轮已完成步骤；本步完成后事后更新 Token 与 TPS".into()
                } else {
                    "Antigravity 正在处理；本步完成后更新 Token 与 TPS".into()
                },
            };
            let card = RouteCard {
                id: format!("agy-live-{}", agy.conversation_id),
                session_id: session_id.into(),
                history_session: None,
                session_label: label.clone(),
                account: agy.agent.clone(),
                pin: None,
                model: model.clone(),
                provider: crate::agy::PROVIDER.into(),
                effort,
                state: "running".into(),
                detail: detail.into(),
                error: None,
                time,
                current: true,
                route_id: None,
                tokens: previous.and_then(|(tokens, _)| tokens),
                tokens_per_second: previous.and_then(|(_, speed)| speed),
                live_tokens_per_second: None,
                live_output_tokens: None,
                metrics_are_previous: previous.is_some(),
                subagent_id: child.map(str::to_owned),
                subagent_label: child.map(|id| {
                    agy.child_label
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| self.child_label(session_id, id))
                }),
                route_groups: Vec::new(),
                served: None,
                updated_at: Some(agy.updated_at.clone()),
                note: note.clone(),
            };
            if child.is_some() {
                child_sessions.insert(session_id.to_owned());
                if let Some(session) = view.sessions.iter_mut().find(|s| s.id == session_id) {
                    if let Some(existing) = session
                        .subagents
                        .iter_mut()
                        .find(|item| item.subagent_id == card.subagent_id)
                    {
                        *existing = card;
                    } else {
                        session.subagents.push(card);
                    }
                } else {
                    view.sessions.push(SessionView {
                        id: session_id.into(),
                        label,
                        timestamp_ms: agy.started_ms,
                        latest_sequence: 0,
                        agent: agy.agent.clone(),
                        request: String::new(),
                        routes: Vec::new(),
                        subagents: vec![card],
                        completed_subagents: Vec::new(),
                        subagent_history: HashMap::new(),
                        quota_routes: Vec::new(),
                        notes: [note, second],
                        daily: DailyStats::default(),
                        caller_key_id: String::new(),
                        caller_key_name: String::new(),
                        via: String::new(),
                        local_direct: true,
                    });
                }
                continue;
            }
            if let Some(session) = view.sessions.iter_mut().find(|s| s.id == session_id) {
                if active_sessions.insert(session_id.to_owned()) {
                    session.routes.clear();
                    session.agent = agy.agent.clone();
                    session.request = model;
                    session.notes = [note, second];
                }
                session.routes.insert(0, card);
            } else {
                active_sessions.insert(session_id.to_owned());
                view.sessions.push(SessionView {
                    id: session_id.into(),
                    label,
                    timestamp_ms: agy.started_ms,
                    latest_sequence: 0,
                    agent: agy.agent.clone(),
                    request: model,
                    routes: vec![card],
                    subagents: Vec::new(),
                    completed_subagents: Vec::new(),
                    subagent_history: HashMap::new(),
                    quota_routes: Vec::new(),
                    notes: [note, second],
                    daily: DailyStats::default(),
                    caller_key_id: String::new(),
                    caller_key_name: String::new(),
                    via: String::new(),
                    local_direct: true,
                });
            }
        }
        for codex in &self.codex_running {
            let session_id = codex.root_session_id.as_str();
            if session_id.is_empty() {
                continue;
            }
            let child = codex.subagent_id.as_deref().filter(|id| !id.is_empty());
            let label = self
                .names
                .get(session_id)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    if !codex.title.is_empty() {
                        codex.title.clone()
                    } else {
                        self.name(session_id)
                    }
                });
            let model = if !codex.model.is_empty() {
                codex.model.clone()
            } else {
                "codex".into()
            };
            let effort = if !codex.effort.is_empty() {
                codex.effort.clone()
            } else {
                "运行中".into()
            };
            let time = crate::codex::format_running_time(codex.started_ms);
            let detail = "运行中 · 完成后更新 TPS";
            let note = Note {
                time: time.clone(),
                kind: "进行中".into(),
                text: format!("{label} · {} ({model}) · {effort} · {detail}", codex.agent),
            };
            let previous = if let Some(child_id) = child {
                child_metrics
                    .get(&(session_id.to_owned(), child_id.to_owned()))
                    .copied()
            } else {
                previous_metrics.get(session_id).copied()
            };
            let second = Note {
                time: time.clone(),
                kind: "统计".into(),
                text: if previous.is_some() {
                    "卡片数值为上轮已完成步骤；本步完成后事后更新 Token 与 TPS".into()
                } else {
                    "正在处理；本步完成后更新 Token 与 TPS".into()
                },
            };
            let card = RouteCard {
                id: format!("codex-live-{}", codex.conversation_id),
                session_id: session_id.into(),
                history_session: None,
                session_label: label.clone(),
                account: codex.agent.clone(),
                pin: None,
                model: model.clone(),
                provider: crate::codex::PROVIDER.into(),
                effort,
                state: "running".into(),
                detail: detail.into(),
                error: None,
                time,
                current: true,
                route_id: None,
                tokens: previous.and_then(|(tokens, _)| tokens),
                tokens_per_second: previous.and_then(|(_, speed)| speed),
                live_tokens_per_second: None,
                live_output_tokens: None,
                metrics_are_previous: previous.is_some(),
                subagent_id: child.map(str::to_owned),
                subagent_label: child.map(|id| {
                    codex
                        .child_label
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| self.child_label(session_id, id))
                }),
                route_groups: Vec::new(),
                served: None,
                updated_at: Some(codex.updated_at.clone()),
                note: note.clone(),
            };
            if child.is_some() {
                child_sessions.insert(session_id.to_owned());
                if let Some(session) = view.sessions.iter_mut().find(|s| s.id == session_id) {
                    if let Some(existing) = session
                        .subagents
                        .iter_mut()
                        .find(|item| item.subagent_id == card.subagent_id)
                    {
                        *existing = card;
                    } else {
                        session.subagents.push(card);
                    }
                } else {
                    view.sessions.push(SessionView {
                        id: session_id.into(),
                        label,
                        timestamp_ms: codex.started_ms,
                        latest_sequence: 0,
                        agent: codex.agent.clone(),
                        request: String::new(),
                        routes: Vec::new(),
                        subagents: vec![card],
                        completed_subagents: Vec::new(),
                        subagent_history: HashMap::new(),
                        quota_routes: Vec::new(),
                        notes: [note, second],
                        daily: DailyStats::default(),
                        caller_key_id: String::new(),
                        caller_key_name: String::new(),
                        via: String::new(),
                        local_direct: true,
                    });
                }
                continue;
            }
            if let Some(session) = view.sessions.iter_mut().find(|s| s.id == session_id) {
                if active_sessions.insert(session_id.to_owned()) {
                    session.routes.clear();
                    session.agent = codex.agent.clone();
                    session.request = model;
                    session.notes = [note, second];
                }
                session.routes.insert(0, card);
            } else {
                active_sessions.insert(session_id.to_owned());
                view.sessions.push(SessionView {
                    id: session_id.into(),
                    label,
                    timestamp_ms: codex.started_ms,
                    latest_sequence: 0,
                    agent: codex.agent.clone(),
                    request: model,
                    routes: vec![card],
                    subagents: Vec::new(),
                    completed_subagents: Vec::new(),
                    subagent_history: HashMap::new(),
                    quota_routes: Vec::new(),
                    notes: [note, second],
                    daily: DailyStats::default(),
                    caller_key_id: String::new(),
                    caller_key_name: String::new(),
                    via: String::new(),
                    local_direct: true,
                });
            }
        }
        for pi in &self.pi_running {
            let session_id = pi.root_session_id.as_str();
            if session_id.is_empty() {
                continue;
            }
            let label = self
                .names
                .get(session_id)
                .or_else(|| {
                    self.pi_title_aliases
                        .get(session_id)
                        .and_then(|alias| self.names.get(alias))
                })
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    if !pi.title.is_empty() {
                        pi.title.clone()
                    } else {
                        self.name(session_id)
                    }
                });
            let model = if !pi.model.is_empty() {
                pi.model.clone()
            } else {
                "pi".into()
            };
            let effort = if !pi.effort.is_empty() {
                pi.effort.clone()
            } else {
                "运行中".into()
            };
            let time = crate::pi::format_running_time(pi.started_ms);
            let detail = "运行中 · 完成后更新 TPS";
            let note = Note {
                time: time.clone(),
                kind: "进行中".into(),
                text: format!("{label} · {} ({model}) · {effort} · {detail}", pi.agent),
            };
            let previous = previous_metrics.get(session_id).copied();
            let second = Note {
                time: time.clone(),
                kind: "统计".into(),
                text: if previous.is_some() {
                    "卡片数值为上轮已完成步骤；本步完成后事后更新 Token 与 TPS".into()
                } else {
                    "正在处理；本步完成后更新 Token 与 TPS".into()
                },
            };
            let card = RouteCard {
                id: format!("pi-live-{}", pi.conversation_id),
                session_id: session_id.into(),
                history_session: None,
                session_label: label.clone(),
                account: pi.account.clone(),
                pin: pi.pin.clone(),
                model: model.clone(),
                provider: pi.provider.clone(),
                effort,
                state: "running".into(),
                detail: detail.into(),
                error: None,
                time,
                current: true,
                route_id: None,
                tokens: previous.and_then(|(tokens, _)| tokens),
                tokens_per_second: previous.and_then(|(_, speed)| speed),
                live_tokens_per_second: None,
                live_output_tokens: None,
                metrics_are_previous: previous.is_some(),
                subagent_id: None,
                subagent_label: None,
                route_groups: Vec::new(),
                served: None,
                updated_at: Some(pi.updated_at.clone()),
                note: note.clone(),
            };
            if let Some(session) = view.sessions.iter_mut().find(|s| s.id == session_id) {
                if active_sessions.insert(session_id.to_owned()) {
                    session.routes.clear();
                    session.agent = pi.agent.clone();
                    session.request = model;
                    session.notes = [note, second];
                }
                session.routes.insert(0, card);
            } else {
                active_sessions.insert(session_id.to_owned());
                view.sessions.push(SessionView {
                    id: session_id.into(),
                    label,
                    timestamp_ms: pi.started_ms,
                    latest_sequence: 0,
                    agent: pi.agent.clone(),
                    request: model,
                    routes: vec![card],
                    subagents: Vec::new(),
                    completed_subagents: Vec::new(),
                    subagent_history: HashMap::new(),
                    quota_routes: Vec::new(),
                    notes: [note, second],
                    daily: DailyStats::default(),
                    caller_key_id: String::new(),
                    caller_key_name: String::new(),
                    via: String::new(),
                    local_direct: true,
                });
            }
        }
        for route in self.routes.values().filter(|route| {
            route.done
                && route.kind.is_empty()
                && !route.session.is_empty()
                && !desktop_auxiliary(route)
                && !route.rule.as_ref().is_some_and(|rule| rule.compact)
        }) {
            if view.decisions.iter().any(|decision| {
                decision.id
                    == format!(
                        "{}:{}:{}:{}",
                        self.pid, route.id, route.session, route.subagent_id
                    )
            }) {
                continue;
            }
            let active = Active {
                session: route.session.clone(),
                ..Active::default()
            };
            let mut decision = self.decision_view(route, &active, &route.session);
            decision.active = false;
            view.decisions.push(decision);
        }
        for session in &mut view.sessions {
            session.label = self.name(&session.id);
            if let Some(rest) = session.notes[1].text.strip_prefix("未命名会话 · ") {
                session.notes[1].text = format!("{} · {rest}", session.label);
            }
            for card in &mut session.routes {
                card.session_label = session.label.clone();
                if session.local_direct && session.agent == crate::pi::AGENT && card.pin.is_none() {
                    if let Some(pin) = self.pi_key_pins.get(&card.provider.to_ascii_lowercase()) {
                        card.pin = Some(pin.clone());
                    }
                }
            }
            for card in &mut session.quota_routes {
                if session.local_direct && session.agent == crate::pi::AGENT && card.pin.is_none() {
                    if let Some(pin) = self.pi_key_pins.get(&card.provider.to_ascii_lowercase()) {
                        card.pin = Some(pin.clone());
                    }
                }
            }
            for card in &mut session.subagents {
                card.session_label = session.label.clone();
                if session.local_direct && session.agent == crate::pi::AGENT && card.pin.is_none() {
                    if let Some(pin) = self.pi_key_pins.get(&card.provider.to_ascii_lowercase()) {
                        card.pin = Some(pin.clone());
                    }
                }
                if let Some(id) = card.subagent_id.as_deref() {
                    card.subagent_label = Some(self.child_label(&session.id, id));
                }
            }
            for card in &mut session.completed_subagents {
                card.session_label = session.label.clone();
                if let Some(id) = card.subagent_id.as_deref() {
                    card.subagent_label = Some(self.child_label(&session.id, id));
                }
            }
        }

        view.sessions
            .sort_by_key(|s| !(active_sessions.contains(&s.id) || child_sessions.contains(&s.id)));
        let aliases_changed = self.suppress_alias_roots(view);
        self.fold_model_usage(view);
        if let Some(session) = view.sessions.first() {
            view.notes = session.notes.clone();
        }

        let visible: HashSet<_> = view
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect();
        let shown = active_sessions
            .union(&child_sessions)
            .filter(|id| visible.contains(id.as_str()))
            .count();
        if shown > 0 && view.state != "warning" {
            view.state = "ready".into();
            view.watch_label = format!("{shown} 个会话请求中");
        } else if aliases_changed
            && shown == 0
            && view.state != "warning"
            && view.state != "missing"
        {
            view.watch_label = if view.sessions.is_empty() {
                "等待今日记录".into()
            } else {
                "当日记录 · 只读监视".into()
            };
        }
    }

    fn decision_view(&self, route: &LiveRoute, active: &Active, session: &str) -> DecisionView {
        let stages = decision_stages(route);
        let rules = stages
            .iter()
            .filter_map(|stage| stage.rule.clone())
            .collect();
        let tries = route.tries.as_deref().unwrap_or_default();
        let terminal = tries.last();
        let candidate = terminal.and_then(|attempt| selected_candidate(route, attempt));
        let attempts = tries
            .iter()
            .enumerate()
            .map(|(index, attempt)| {
                let (chain, incomplete) = decision_attempt_chain(route, attempt);
                DecisionAttemptView {
                    ordinal: index as i64 + 1,
                    model: attempt.model.trim().to_owned(),
                    effort: nonempty(&attempt.effort),
                    state: (if !attempt.done {
                        "running"
                    } else {
                        decision_status(attempt.status)
                    })
                    .to_owned(),
                    group_chain: chain,
                    path_incomplete: incomplete,
                }
            })
            .collect();
        let started_ms = route
            .time
            .as_deref()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .or_else(|| DateTime::parse_from_rfc3339(&active.started).ok())
            .map(|value| value.timestamp_millis());
        let (state, phase, wait_reason) = if route.done {
            (decision_status(route.status), None, None)
        } else {
            let phase = decision_phase(active);
            (
                history_phase(route, Some(active)),
                Some(phase),
                decision_wait_reason(route, active),
            )
        };
        DecisionView {
            id: format!(
                "{}:{}:{}:{}",
                self.pid, route.id, route.session, route.subagent_id
            ),
            session: session.into(),
            label: self.name(session),
            subagent: (!route.subagent_id.trim().is_empty())
                .then(|| self.child_label(session, &route.subagent_id)),
            subagent_id: nonempty(&route.subagent_id),
            started_ms,
            turn_key: route
                .rule
                .as_ref()
                .and_then(|rule| rule.turn.filter(|turn| *turn > 0))
                .map(|turn| {
                    let group = route.group.as_ref().map(|group| {
                        if group.id.is_empty() {
                            &group.reference
                        } else {
                            &group.id
                        }
                    });
                    serde_json::json!([self.pid, route.session, route.subagent_id, group, turn])
                        .to_string()
                }),
            user_turn: route
                .rule
                .as_ref()
                .and_then(|rule| rule.turn.filter(|turn| *turn > 0)),
            continuation: route
                .rule
                .as_ref()
                .is_some_and(|rule| rule.held || rule.waits || rule.grown),
            active: true,
            state: state.to_owned(),
            wait_reason: wait_reason.map(str::to_owned),
            phase: phase.map(str::to_owned),
            rules,
            route_groups: route_chain(route, terminal, candidate),
            stages,
            attempts,
            candidate_plan: candidate_plan(route),
        }
    }

    fn suppress_alias_roots(&self, view: &mut RouteSnapshot) -> bool {
        if self.aliases.is_empty() {
            return false;
        }
        let mut groups = HashMap::<String, Vec<usize>>::new();
        for (index, session) in view.sessions.iter().enumerate() {
            groups
                .entry(self.canonical(&session.id).to_owned())
                .or_default()
                .push(index);
        }
        let mut hidden: HashMap<usize, HashSet<String>> = HashMap::new();
        for (canonical, members) in groups.iter().filter(|(_, members)| members.len() > 1) {
            let canonical_index = members
                .iter()
                .copied()
                .find(|index| view.sessions[*index].id == *canonical);
            let priors: Vec<_> = members
                .iter()
                .copied()
                .filter(|index| Some(*index) != canonical_index)
                .collect();

            let canonical_marks: Vec<_> = canonical_index
                .into_iter()
                .flat_map(|index| view.sessions[index].routes.iter())
                .filter(|card| {
                    matches!(
                        card.state.as_str(),
                        "success" | "recovered" | "running" | "waiting"
                    )
                })
                .filter_map(root_mark)
                .collect();
            for &prior in &priors {
                for card in &view.sessions[prior].routes {
                    if canonical_marks
                        .iter()
                        .any(|mark| root_mark(card).is_some_and(|time| time < *mark))
                    {
                        hidden.entry(prior).or_default().insert(card.id.clone());
                    }
                }
            }

            for &source in &priors {
                let active: Vec<_> = view.sessions[source]
                    .routes
                    .iter()
                    .filter(|card| matches!(card.state.as_str(), "running" | "waiting"))
                    .filter_map(root_mark)
                    .collect();
                for &target in &priors {
                    if target == source {
                        continue;
                    }
                    for card in &view.sessions[target].routes {
                        if !matches!(
                            card.state.as_str(),
                            "success" | "recovered" | "running" | "waiting"
                        ) && active
                            .iter()
                            .any(|mark| root_mark(card).is_some_and(|time| time < *mark))
                        {
                            hidden.entry(target).or_default().insert(card.id.clone());
                        }
                    }
                }
            }
        }
        if hidden.is_empty() {
            return false;
        }
        for (index, ids) in &hidden {
            view.sessions[*index]
                .routes
                .retain(|card| !ids.contains(&card.id));
        }

        let mut quota_moves = Vec::new();
        let mut removed = HashSet::new();
        for members in groups.values() {
            if members.len() < 2 {
                continue;
            }
            let canonical = self.canonical(&view.sessions[members[0]].id).to_owned();
            let Some(keeper) = members
                .iter()
                .copied()
                .find(|index| view.sessions[*index].id == canonical)
            else {
                continue;
            };
            for index in members.iter().copied().filter(|index| *index != keeper) {
                let session = &view.sessions[index];
                if hidden.contains_key(&index) {
                    quota_moves.push((keeper, index, session.quota_routes.clone()));
                }
                if hidden.contains_key(&index)
                    && session.routes.is_empty()
                    && session.subagents.is_empty()
                    && session.completed_subagents.is_empty()
                {
                    removed.insert(index);
                }
            }
        }

        for (keeper, source, quota_routes) in quota_moves {
            for card in quota_routes {
                let duplicate = view.sessions[keeper]
                    .quota_routes
                    .iter()
                    .position(|existing| {
                        existing.provider.eq_ignore_ascii_case(&card.provider)
                            && existing.account == card.account
                            && existing.pin == card.pin
                    });
                match duplicate {
                    Some(index)
                        if card.updated_at.as_deref()
                            > view.sessions[keeper].quota_routes[index]
                                .updated_at
                                .as_deref() =>
                    {
                        view.sessions[keeper].quota_routes[index] = card;
                    }
                    Some(_) => {}
                    None => view.sessions[keeper].quota_routes.push(card),
                }
            }
            if !removed.contains(&source) {
                view.sessions[source].quota_routes.clear();
            }
        }
        if !removed.is_empty() {
            view.sessions = view
                .sessions
                .drain(..)
                .enumerate()
                .filter_map(|(index, session)| (!removed.contains(&index)).then_some(session))
                .collect();
        }
        true
    }

    fn canonical<'a>(&'a self, id: &'a str) -> &'a str {
        self.aliases.get(id).map(String::as_str).unwrap_or(id)
    }

    fn trace_matches_card(&self, route: &LiveRoute, session_id: &str, card: &RouteCard) -> bool {
        let card_session = card.history_session.as_deref().unwrap_or(session_id);
        if !route.session.is_empty()
            && self.canonical(&route.session) != self.canonical(card_session)
        {
            return false;
        }

        let card_child = card.subagent_id.as_deref().unwrap_or("");
        if card_child != route.subagent_id.trim() {
            return false;
        }

        if let (Some(route_time), card_time) = (route.time.as_deref(), card.time.as_str()) {
            if !route_time.is_empty() && card_time != "--:--:--" {
                return match DateTime::parse_from_rfc3339(route_time) {
                    Ok(start) => {
                        start.with_timezone(&Local).format("%H:%M:%S").to_string() == card_time
                    }
                    Err(_) => false,
                };
            }
        }
        true
    }

    fn fold_model_usage(&self, view: &mut RouteSnapshot) {
        if self.aliases.is_empty() {
            return;
        }
        for request in &mut view.recent_requests {
            if let Some(canonical) = self.aliases.get(&request.session) {
                request.session.clone_from(canonical);
            }
        }
        let mut folded: Vec<crate::usage::ModelUsage> = Vec::new();
        let mut index =
            HashMap::<(String, String, String, String, String, String, String), usize>::new();
        for row in view.model_usage.drain(..) {
            let session = self.canonical(&row.session).to_owned();
            let key = (
                session.clone(),
                row.agent.clone(),
                row.caller_key_id.clone(),
                row.caller_key_name.clone(),
                row.model.clone(),
                row.effort.clone(),
                row.outcome.clone(),
            );
            if let Some(existing) = index.get(&key).copied() {
                folded[existing].requests += row.requests;
                folded[existing].tokens = folded[existing].tokens.saturating_add(row.tokens);
                folded[existing].unknown_token_requests += row.unknown_token_requests;
                folded[existing].output_tokens = folded[existing]
                    .output_tokens
                    .saturating_add(row.output_tokens);
                folded[existing].generation_ms += row.generation_ms;
                folded[existing].speed_samples += row.speed_samples;
                folded[existing].cache_read_tokens = folded[existing]
                    .cache_read_tokens
                    .saturating_add(row.cache_read_tokens);
                folded[existing].cache_denominator_tokens = folded[existing]
                    .cache_denominator_tokens
                    .saturating_add(row.cache_denominator_tokens);
                folded[existing].task_count += row.task_count;
                folded[existing].task_duration_ms += row.task_duration_ms;
                folded[existing].task_duration_samples += row.task_duration_samples;
                folded[existing].task_model_ms += row.task_model_ms;
                folded[existing].task_model_raw_ms += row.task_model_raw_ms;
                folded[existing].ttft_total_ms += row.ttft_total_ms;
                folded[existing].ttft_samples += row.ttft_samples;
                folded[existing]
                    .speed_tps_x10
                    .extend_from_slice(&row.speed_tps_x10);
                folded[existing]
                    .ttft_ms_samples
                    .extend_from_slice(&row.ttft_ms_samples);
                folded[existing]
                    .task_durations
                    .extend_from_slice(&row.task_durations);
                folded[existing]
                    .task_model_durations
                    .extend_from_slice(&row.task_model_durations);
                folded[existing]
                    .task_model_raw_durations
                    .extend_from_slice(&row.task_model_raw_durations);
            } else {
                index.insert(key, folded.len());
                folded.push(crate::usage::ModelUsage { session, ..row });
            }
        }
        for row in &mut folded {
            row.cap_samples();
        }
        view.model_usage = folded;
    }

    fn name(&self, id: &str) -> String {
        self.names
            .get(id)
            .or_else(|| {
                self.pi_title_aliases
                    .get(id)
                    .and_then(|alias| self.names.get(alias))
            })
            .or_else(|| self.agy_names.get(id))
            .or_else(|| self.codex_names.get(id))
            .or_else(|| self.pi_names.get(id))
            .cloned()
            .unwrap_or_else(|| {
                if id.is_empty() {
                    "未标记会话".into()
                } else {
                    "未命名会话".into()
                }
            })
    }

    fn child_label(&self, session: &str, child: &str) -> String {
        self.child_labels
            .get(&(session.to_owned(), child.to_owned()))
            .or_else(|| self.agy_child_labels.get(child))
            .or_else(|| self.codex_child_labels.get(child))
            .cloned()
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| fallback_child_label(child))
    }
}

#[derive(Clone, Debug)]
pub struct LiveHistoryRoute {
    pub route_id: i64,

    pub session: String,

    pub subagent: String,

    pub started_ms: Option<i64>,

    pub model: String,
    pub effort: String,

    pub account: String,
    pub provider: String,

    pub served: String,

    pub route_groups: Vec<String>,
    pub rule_target: Option<String>,
    pub rule_effort: Option<String>,

    pub rule_intent: Option<String>,
    pub rule_sure: Option<f64>,

    pub status: Option<i64>,

    pub phase: &'static str,

    pub eligible_overlay: bool,
}

#[derive(Debug)]
pub struct HistoryScope {
    pub family: HashSet<String>,
    pub routes: Vec<LiveHistoryRoute>,

    pub turns: HashMap<i64, TurnRecord>,
}

const HISTORY_SETTLE_MS: i64 = 10 * 60_000;

impl LiveState {
    pub fn history_scope(&self, session: &str, subagent: Option<&str>) -> HistoryScope {
        let canonical = self.aliases.get(session).cloned();
        let mut family = HashSet::new();
        family.insert(session.to_owned());
        if let Some(canonical) = &canonical {
            family.insert(canonical.clone());
        }
        for (history_id, target) in &self.aliases {
            if target == session || Some(target) == canonical.as_ref() {
                family.insert(history_id.clone());
            }
        }
        let now_ms = Local::now().timestamp_millis();
        let mut routes = Vec::new();
        for route in self.routes.values() {
            if route.kind == "routing" || desktop_auxiliary(route) {
                continue;
            }
            let child = route.subagent_id.trim();
            match subagent {
                Some(wanted) if route.session != session || child != wanted => continue,

                None if !family.contains(&route.session) || !child.is_empty() => continue,
                _ => {}
            }
            if route.session.is_empty() {
                continue;
            }
            let started_ms = route
                .time
                .as_deref()
                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                .map(|time| time.timestamp_millis());

            let terminal = route.tries.as_deref().unwrap_or_default().last();
            let candidate = terminal.and_then(|attempt| selected_candidate(route, attempt));
            let activity = self.activity.active.iter().find(|active| {
                active.route == route.id
                    && (active.session.is_empty() || active.session == route.session)
            });
            let eligible_overlay = if route.done {
                started_ms.is_some_and(|start| now_ms.saturating_sub(start) <= HISTORY_SETTLE_MS)
            } else {
                activity.is_some()
            };
            routes.push(LiveHistoryRoute {
                route_id: route.id,
                session: route.session.clone(),
                subagent: child.to_owned(),
                started_ms,
                model: terminal
                    .map(|attempt| attempt.model.as_str())
                    .filter(|m| !m.is_empty())
                    .unwrap_or_default()
                    .to_owned(),
                effort: terminal
                    .map(|attempt| attempt.effort.as_str())
                    .filter(|e| !e.is_empty())
                    .unwrap_or_default()
                    .to_owned(),
                account: candidate
                    .map(|c| c.who.as_str())
                    .filter(|w| !w.is_empty())
                    .unwrap_or_default()
                    .to_owned(),
                provider: candidate
                    .map(|c| c.provider.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                served: terminal
                    .map(|a| a.served.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(route.served.as_str())
                    .to_owned(),
                route_groups: route_chain(route, terminal, candidate),
                rule_target: route
                    .rule
                    .as_ref()
                    .map(|rule| rule.use_target.as_str())
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned),
                rule_effort: route
                    .rule
                    .as_ref()
                    .map(|rule| rule.pick.as_str())
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned),
                rule_intent: route
                    .rule
                    .as_ref()
                    .map(|rule| rule.classified.intent.as_str())
                    .filter(|i| !i.is_empty())
                    .map(str::to_owned),
                rule_sure: route.rule.as_ref().and_then(|rule| rule.classified.sure),
                status: route.status,
                phase: history_phase(route, activity),
                eligible_overlay,
            });
        }
        routes.sort_by_key(|route| std::cmp::Reverse(route.route_id));

        let turns = self
            .turn_history
            .iter()
            .filter(|(_, record)| match subagent {
                Some(wanted) => record.session == session && record.subagent == wanted,
                None => family.contains(&record.session) && record.subagent.is_empty(),
            })
            .map(|(id, record)| (*id, record.clone()))
            .collect();
        HistoryScope {
            family,
            routes,
            turns,
        }
    }
}

fn history_phase(route: &LiveRoute, activity: Option<&Active>) -> &'static str {
    if route.done {
        return "awaiting_usage";
    }
    let Some(active) = activity else {
        return "running";
    };
    let attempt = route.tries.as_deref().unwrap_or_default().last();
    let retrying = attempt.is_some_and(|attempt| attempt.done);
    let first_seen =
        route.first_text.is_some() || attempt.is_some_and(|attempt| attempt.first_text.is_some());
    let slow_first =
        active.phase == "upstream" && active.ms >= FIRST_RESPONSE_WAIT_MS && !first_seen;
    if retrying || slow_first || matches!(active.phase.as_str(), "slot" | "rpm") {
        "waiting"
    } else {
        "running"
    }
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn decision_status(status: Option<i64>) -> &'static str {
    match status {
        Some(status) if (200..300).contains(&status) => "success",
        Some(499) => "cancelled",
        Some(status) if status >= 400 => "failed",
        _ => "unknown",
    }
}

fn decision_rule(group: &str, rule: &TraceRule) -> DecisionRuleView {
    let classified = &rule.classified;
    let state = if rule.waits {
        "missing"
    } else if rule.grown {
        "revised"
    } else if rule.held {
        "held"
    } else if !classified.by.is_empty() || !classified.intent.is_empty() {
        "classified"
    } else {
        "unknown"
    };
    let (intent, intent_source) = if !classified.intent.trim().is_empty() {
        (
            nonempty(&classified.intent),
            if classified.fallback == "previous" {
                "previous"
            } else {
                "measured"
            },
        )
    } else if !classified.after.trim().is_empty() {
        (nonempty(&classified.after), "after")
    } else {
        (None, "none")
    };
    DecisionRuleView {
        group: group.into(),
        classifier: nonempty(&classified.by),
        duration_ms: classified
            .ms
            .filter(|ms| *ms >= 0 && !rule.held && !rule.waits),
        cached: classified.cached && !rule.held && !rule.waits,
        intent,
        intent_source: intent_source.to_owned(),
        confidence: classified
            .sure
            .filter(|value| value.is_finite() && (0.0..=1.0).contains(value)),
        target: nonempty(&rule.use_target),
        effort: nonempty(&rule.pick),
        n: rule.n,
        turn: rule.turn,
        unready: rule.unready,
        instead: nonempty(&rule.instead),
        state: state.to_owned(),
    }
}

fn decision_phase(active: &Active) -> &'static str {
    match active.phase.as_str() {
        "slot" => "slot",
        "rpm" => "rpm",
        "upstream" => "upstream",
        _ => "unknown",
    }
}

fn decision_wait_reason(route: &LiveRoute, active: &Active) -> Option<&'static str> {
    if history_phase(route, Some(active)) != "waiting" {
        return None;
    }
    let attempt = route.tries.as_deref().unwrap_or_default().last();
    if attempt.is_some_and(|attempt| attempt.done) {
        return Some("retry");
    }
    let first_seen =
        route.first_text.is_some() || attempt.is_some_and(|attempt| attempt.first_text.is_some());
    if active.phase == "upstream" && active.ms >= FIRST_RESPONSE_WAIT_MS && !first_seen {
        return Some("first_response");
    }
    match active.phase.as_str() {
        "slot" => Some("slot"),
        "rpm" => Some("rpm"),
        _ => Some("unknown"),
    }
}

fn known_routing(value: &str) -> Option<String> {
    matches!(value, "order" | "rotate" | "usage").then(|| value.to_owned())
}

fn decision_stages(route: &LiveRoute) -> Vec<DecisionStageView> {
    let Some(group) = route
        .group
        .as_ref()
        .filter(|group| !group.name.trim().is_empty())
    else {
        return Vec::new();
    };
    let mut stages = vec![DecisionStageView {
        key: "root".into(),
        group: DecisionGroupView {
            id: nonempty(&group.id),
            reference: nonempty(&group.reference),
            name: group.name.clone(),
            routing: known_routing(&group.routing),
        },
        rule: route
            .rule
            .as_ref()
            .map(|rule| decision_rule(&group.name, rule)),
        context: "recorded".to_owned(),
        confirmed: true,
    }];

    let mut parent = group.id.trim().to_owned();
    let mut lineage = !parent.is_empty();
    for (index, nested) in route.nested.iter().enumerate() {
        let Some(subgroup) = exact_subgroup(group, &nested.group) else {
            continue;
        };
        let linked = lineage
            && !subgroup.parent.is_empty()
            && subgroup.parent == parent
            && !subgroup.id.trim().is_empty();
        if !linked {
            lineage = false;
        }
        let identity = subgroup.id.trim();
        let reference = subgroup.reference.trim();
        stages.push(DecisionStageView {
            key: format!("nested:{}:{}:{}", index, identity, reference),
            group: DecisionGroupView {
                id: nonempty(identity),
                reference: nonempty(reference),
                name: subgroup.name.clone(),
                routing: known_routing(&subgroup.routing),
            },
            rule: nested
                .rule
                .as_ref()
                .map(|rule| decision_rule(&subgroup.name, rule)),
            context: "recorded".to_owned(),
            confirmed: linked,
        });
        if linked {
            parent = identity.to_owned();
        }
    }
    stages
}

fn exact_subgroup<'a>(group: &'a RouteGroup, identity: &str) -> Option<&'a RouteSubgroup> {
    let identity = identity.trim();
    if identity.is_empty() {
        return None;
    }
    let mut matched = group
        .subs
        .iter()
        .filter(|subgroup| subgroup.id == identity || subgroup.reference == identity);
    let subgroup = matched.next()?;
    matched.next().is_none().then_some(subgroup)
}

fn decision_attempt_chain(route: &LiveRoute, attempt: &Attempt) -> (Vec<DecisionGroupView>, bool) {
    let Some(group) = route
        .group
        .as_ref()
        .filter(|group| !group.name.trim().is_empty())
    else {
        return (Vec::new(), false);
    };
    let root = DecisionGroupView {
        id: nonempty(&group.id),
        reference: nonempty(&group.reference),
        name: group.name.clone(),
        routing: known_routing(&group.routing),
    };

    let Some(candidate) = selected_candidate(route, attempt) else {
        return (vec![root], true);
    };
    let rows: Vec<_> = route
        .order
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|row| {
            row.id == attempt.id
                && row.model == candidate.model
                && row.fixed == attempt.fixed
                && row.provider == candidate.provider
                && row.who == candidate.who
        })
        .collect();
    let mut paths = Vec::new();
    let mut incomplete = false;
    for row in &rows {
        let mut path = Vec::new();
        let mut parent = group.id.trim();
        for via in &row.via {
            let Some(subgroup) = exact_subgroup(group, via) else {
                incomplete = true;
                break;
            };
            if subgroup.name.trim().is_empty() {
                incomplete = true;
                break;
            }

            if parent.is_empty()
                || subgroup.parent.is_empty()
                || subgroup.parent != parent
                || subgroup.id.trim().is_empty()
            {
                incomplete = true;
                break;
            }
            path.push(DecisionGroupView {
                id: nonempty(&subgroup.id),
                reference: nonempty(&subgroup.reference),
                name: subgroup.name.clone(),
                routing: known_routing(&subgroup.routing),
            });
            parent = subgroup.id.trim();
        }
        paths.push(path);
    }
    if paths.is_empty() {
        return (vec![root], true);
    }
    let mut common = paths.remove(0);
    for path in &paths {
        let length = common
            .iter()
            .zip(path)
            .take_while(|(left, right)| left.id == right.id && left.reference == right.reference)
            .count();

        if length < path.len() || length < common.len() {
            incomplete = true;
        }
        common.truncate(length);
    }
    let mut chain = vec![root];
    chain.extend(common);
    (chain, incomplete)
}

fn candidate_plan(route: &LiveRoute) -> Option<DecisionCandidatePlan> {
    let order = route.order.as_deref().filter(|order| !order.is_empty())?;
    let total = order.len() as i64;
    let shown = order.len().min(12);
    Some(DecisionCandidatePlan {
        items: order
            .iter()
            .take(shown)
            .enumerate()
            .map(|(index, candidate)| DecisionCandidateItem {
                ordinal: index as i64 + 1,
                model: candidate.model.trim().to_owned(),
                fixed: nonempty(&candidate.fixed),
            })
            .collect(),
        total,
        omitted: total - shown as i64,
    })
}

fn desktop_auxiliary(route: &LiveRoute) -> bool {
    if !route.subagent_id.is_empty()
        || crate::harness::resolve(&route.source.harness, &route.agent, route.source.hints())
            != "Claude Desktop"
    {
        return false;
    }
    let folder = route.folder.replace('\\', "/");
    let parts: Vec<_> = folder.trim_end_matches('/').split('/').collect();
    parts.len() >= 2
        && parts[parts.len() - 2] == "ccd-session-secrets"
        && parts
            .last()
            .is_some_and(|name| name.strip_prefix("fork-").is_some_and(|id| !id.is_empty()))
}

fn selected_candidate<'a>(route: &'a LiveRoute, attempt: &Attempt) -> Option<&'a Candidate> {
    if attempt.id.is_empty() {
        return None;
    }
    let candidates: Vec<_> = route
        .order
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|candidate| candidate.id == attempt.id && candidate.fixed == attempt.fixed)
        .collect();
    let exact: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|candidate| !attempt.model.is_empty() && candidate.model == attempt.model)
        .collect();
    let pool: Vec<_> = if exact.is_empty() {
        if !attempt.model.is_empty()
            && candidates
                .iter()
                .any(|candidate| !candidate.model.is_empty())
        {
            return None;
        }
        candidates
    } else {
        exact
    };
    let mut identity: Option<&Candidate> = None;
    for candidate in pool {
        if let Some(chosen) = identity {
            if chosen.provider != candidate.provider || chosen.who != candidate.who {
                return None;
            }
        } else if candidate.provider.is_empty() && candidate.who.is_empty() {
            return None;
        } else {
            identity = Some(candidate);
        }
    }
    identity
}

fn route_chain(
    route: &LiveRoute,
    attempt: Option<&Attempt>,
    candidate: Option<&Candidate>,
) -> Vec<String> {
    let Some(group) = route.group.as_ref() else {
        return Vec::new();
    };
    if group.name.trim().is_empty() {
        return Vec::new();
    }
    let mut chain = vec![group.name.clone()];
    let Some(attempt) = attempt.filter(|attempt| !attempt.id.is_empty()) else {
        return chain;
    };
    let Some(candidate) = candidate else {
        return chain;
    };
    let mut paths = route
        .order
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|row| {
            row.id == attempt.id
                && row.model == candidate.model
                && row.fixed == attempt.fixed
                && row.provider == candidate.provider
                && row.who == candidate.who
        })
        .map(|row| {
            let mut path = Vec::new();
            for via in &row.via {
                let Some(subgroup) = group
                    .subs
                    .iter()
                    .find(|sub| sub.id == *via || sub.reference == *via)
                else {
                    break;
                };
                if subgroup.name.trim().is_empty() {
                    break;
                }
                path.push(subgroup.name.clone());
            }
            path
        });
    if let Some(mut common) = paths.next() {
        for path in paths {
            let length = common
                .iter()
                .zip(&path)
                .take_while(|(left, right)| left == right)
                .count();
            common.truncate(length);
        }
        chain.extend(common);
    }
    chain
}

fn trace_served(route: &LiveRoute) -> String {
    let tries = route.tries.as_deref().unwrap_or_default();
    tries
        .iter()
        .rev()
        .find(|attempt| attempt.done && !attempt.served.trim().is_empty())
        .or_else(|| tries.last())
        .map(|attempt| attempt.served.trim())
        .filter(|served| !served.is_empty())
        .unwrap_or(route.served.trim())
        .to_owned()
}

fn trace_chain(route: &LiveRoute) -> Vec<String> {
    let tries = route.tries.as_deref().unwrap_or_default();
    let attempt = tries
        .iter()
        .rev()
        .find(|attempt| attempt.picked && attempt.done)
        .or_else(|| tries.iter().rev().find(|attempt| attempt.picked))
        .or_else(|| (tries.len() == 1).then(|| &tries[0]));
    let candidate = attempt.and_then(|attempt| selected_candidate(route, attempt));
    route_chain(route, attempt, candidate)
}

fn updated_at(start: DateTime<chrono::FixedOffset>, elapsed_ms: u64) -> Option<String> {
    let elapsed = i64::try_from(elapsed_ms).ok()?;
    let finished = start.timestamp_millis().checked_add(elapsed)?;
    DateTime::from_timestamp_millis(finished)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn root_mark(card: &RouteCard) -> Option<DateTime<chrono::FixedOffset>> {
    DateTime::parse_from_rfc3339(card.updated_at.as_deref()?).ok()
}

pub(crate) fn fallback_child_label(id: &str) -> String {
    let short: String = id.chars().take(8).collect();
    format!("子 Agent {short}")
}

#[derive(Clone, Default, Deserialize)]
struct ChildMeta {
    #[serde(default)]
    description: String,
    #[serde(default)]
    name: String,
}

#[derive(Default)]
pub struct ChildTitles {
    files: HashMap<PathBuf, (std::time::SystemTime, u64, Option<String>)>,

    parents: HashMap<String, PathBuf>,
    retry_missing: bool,
}

impl ChildTitles {
    pub fn scan(
        &mut self,
        wanted: &HashSet<(String, String)>,
    ) -> HashMap<(String, String), String> {
        let root = crate::paths::directories_base()
            .join(".claude")
            .join("projects");
        self.scan_root(Some(&root), wanted)
    }

    pub fn scan_root(
        &mut self,
        root: Option<&Path>,
        wanted: &HashSet<(String, String)>,
    ) -> HashMap<(String, String), String> {
        let mut found = HashSet::new();
        let mut result = HashMap::new();
        let Some(root) = root.filter(|path| path.is_dir()) else {
            self.files.clear();
            self.parents.clear();
            self.retry_missing = false;
            return result;
        };
        let mut by_parent: HashMap<&str, Vec<&str>> = HashMap::new();
        for (parent, child) in wanted {
            if safe_session_id(parent) && safe_child_id(child) {
                by_parent.entry(parent).or_default().push(child);
            }
        }
        let unknown = by_parent
            .keys()
            .any(|parent| !self.parents.contains_key(*parent));
        if unknown && !self.retry_missing {
            self.parents = index_parent_dirs(root);
            self.retry_missing = by_parent
                .keys()
                .any(|parent| !self.parents.contains_key(*parent));
        } else if unknown {
            self.retry_missing = false;
        }
        for (parent, children) in by_parent {
            let Some(session_dir) = self.parents.get(parent).cloned() else {
                continue;
            };
            if !session_dir.is_dir() {
                self.parents.remove(parent);
                self.retry_missing = false;
                continue;
            }
            for child in children {
                let path = session_dir
                    .join("subagents")
                    .join(format!("agent-{child}.meta.json"));
                found.insert(path.clone());
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if !meta.is_file() || meta.len() > 64 * 1024 {
                    continue;
                }
                let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                if !self
                    .files
                    .get(&path)
                    .is_some_and(|(time, len, _)| *time == modified && *len == meta.len())
                {
                    if let Ok(bytes) = fs::read(&path) {
                        if let Some(label) = serde_json::from_slice::<ChildMeta>(&bytes)
                            .ok()
                            .and_then(child_meta_label)
                        {
                            self.files
                                .insert(path.clone(), (modified, meta.len(), Some(label)));
                        } else if let Some(previous) = self
                            .files
                            .get(&path)
                            .and_then(|(_, _, label)| label.clone())
                        {
                            self.files
                                .insert(path.clone(), (modified, meta.len(), Some(previous)));
                        }
                    }
                }
                if let Some(label) = self
                    .files
                    .get(&path)
                    .and_then(|(_, _, label)| label.clone())
                {
                    result.insert((parent.to_owned(), child.to_owned()), label);
                }
            }
        }
        self.files.retain(|path, _| found.contains(path));
        result
    }
}

fn index_parent_dirs(root: &Path) -> HashMap<String, PathBuf> {
    let mut parents: HashMap<String, Option<PathBuf>> = HashMap::new();
    let mut remember = |name: String, path: PathBuf| {
        let path = path.canonicalize().unwrap_or(path);
        parents
            .entry(name)
            .and_modify(|existing| {
                if existing.as_ref().is_some_and(|old| old != &path) {
                    *existing = None;
                }
            })
            .or_insert(Some(path));
    };
    let Ok(entries) = fs::read_dir(root) else {
        return HashMap::new();
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if let Some(name) = entry
            .file_name()
            .to_str()
            .filter(|name| safe_session_id(name))
        {
            remember(name.to_owned(), entry.path());
        }
        let Ok(sessions) = fs::read_dir(entry.path()) else {
            continue;
        };
        for session in sessions.flatten() {
            if !session.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if let Some(name) = session
                .file_name()
                .to_str()
                .filter(|name| safe_session_id(name))
            {
                remember(name.to_owned(), session.path());
            }
        }
    }
    parents
        .into_iter()
        .filter_map(|(name, path)| path.map(|path| (name, path)))
        .collect()
}

fn child_meta_label(meta: ChildMeta) -> Option<String> {
    let description = meta
        .description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let name = meta.name.split_whitespace().collect::<Vec<_>>().join(" ");
    (!description.is_empty())
        .then_some(description)
        .or((!name.is_empty()).then_some(name))
}

fn safe_session_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-')
}

fn safe_child_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

pub fn wanted_children(view: &RouteSnapshot) -> HashSet<(String, String)> {
    let mut wanted = HashSet::new();
    for session in &view.sessions {
        for card in session
            .subagents
            .iter()
            .chain(&session.completed_subagents)
            .chain(session.subagent_history.values())
        {
            if let Some(child) = card.subagent_id.as_deref().filter(|id| !id.is_empty()) {
                wanted.insert((session.id.clone(), child.to_owned()));
            }
        }
    }
    wanted
}

pub fn gateway_url(host: &str) -> Result<String, String> {
    let authority = host
        .strip_prefix("http://")
        .unwrap_or(host)
        .trim_end_matches('/');
    let address = ["127.0.0.1:", "localhost:", "[::1]:"]
        .iter()
        .find_map(|prefix| {
            let port = authority.strip_prefix(prefix)?;
            if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let port = port.parse::<u16>().ok().filter(|port| *port > 0)?;

            let ip = if *prefix == "[::1]:" {
                "[::1]"
            } else {
                "127.0.0.1"
            };
            Some(format!("http://{ip}:{port}"))
        });
    address.ok_or_else(|| "实时路由地址必须是本机回环 HTTP 地址和端口".into())
}

pub fn client(timeout: Duration) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(timeout))
            .build(),
    )
}

pub(crate) const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;

pub fn read_json<T: serde::de::DeserializeOwned>(
    agent: &ureq::Agent,
    url: &str,
) -> Result<T, String> {
    let mut response = agent
        .get(url)
        .call()
        .map_err(|e| format!("实时路由读取失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!("实时路由读取失败：HTTP {}", response.status()));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_JSON_BYTES)
        .read_to_string()
        .map_err(|e| format!("实时路由响应读取失败（上限 8 MiB）：{e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("实时路由字段无效：{e}"))
}

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DesktopTitle {
    session_id: String,
    #[serde(default)]
    cli_session_id: String,
    #[serde(default)]
    unarchived_cli_session_id: String,
    #[serde(default)]
    pre_clear_cli_session_id: String,
    #[serde(default)]
    prior_cli_session_ids: Vec<String>,
    #[serde(default)]
    title: String,
}

#[derive(Clone, Deserialize)]
struct CustomTitleFile {
    version: u32,
    agent: String,
    sessions: Vec<CustomSessionTitle>,
}

#[derive(Clone, Deserialize)]
struct CustomSessionTitle {
    session: String,
    title: String,
}

#[derive(Default)]
pub struct CustomTitles {
    files: HashMap<PathBuf, (std::time::SystemTime, u64, CustomTitleFile)>,
}

impl CustomTitles {
    pub fn scan(&mut self) -> HashMap<String, String> {
        let directory = crate::paths::config_path().with_file_name("session-titles");
        self.scan_directory(&directory)
    }

    fn scan_directory(&mut self, directory: &Path) -> HashMap<String, String> {
        use std::io::Read;
        const MAX_BYTES: u64 = 1024 * 1024;
        let mut paths: Vec<_> = fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_file())
                    && entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "json")
            })
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        paths.truncate(128);
        let mut found = HashSet::new();
        let mut result = HashMap::new();
        for path in paths {
            found.insert(path.clone());
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
            if metadata.len() <= MAX_BYTES
                && !self
                    .files
                    .get(&path)
                    .is_some_and(|(time, len, _)| *time == modified && *len == metadata.len())
            {
                let mut bytes = Vec::new();
                if fs::File::open(&path)
                    .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
                    .is_ok()
                    && bytes.len() as u64 <= MAX_BYTES
                {
                    if let Ok(data) = serde_json::from_slice::<CustomTitleFile>(&bytes) {
                        if data.version == 1
                            && !data.agent.trim().is_empty()
                            && data.sessions.len() <= 4096
                        {
                            self.files
                                .insert(path.clone(), (modified, metadata.len(), data));
                        }
                    }
                }
            }
            if let Some((_, _, data)) = self.files.get(&path) {
                for entry in &data.sessions {
                    if entry.session.len() > 256 || !safe_child_id(&entry.session) {
                        continue;
                    }
                    let title: String = entry
                        .title
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(160)
                        .collect();
                    if !title.is_empty() {
                        add_title(&mut result, &entry.session, &title, 0);
                    }
                }
            }
        }
        self.files.retain(|path, _| found.contains(path));
        result
            .into_iter()
            .filter(|(_, (_, title))| !title.is_empty())
            .map(|(id, (_, title))| (id, title))
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CliTitleRow {
    #[serde(rename = "type")]
    kind: String,
    session_id: String,
    custom_title: String,
}

#[derive(Default)]
struct CliTitleCursor {
    modified: Option<std::time::SystemTime>,
    len: u64,
    offset: u64,
    title: Option<String>,
    incomplete_scan: bool,
}

#[derive(Default)]
pub struct CliTitles {
    files: HashMap<PathBuf, CliTitleCursor>,
    /// 按项目目录缓存 mtime -> (session_id -> jsonl 路径)，避免每次做 projects × sessions 笛卡尔积 stat。
    dir_index: HashMap<PathBuf, (Option<std::time::SystemTime>, HashMap<String, PathBuf>)>,
    /// 扁平化 `session_id -> 所有候选 jsonl 路径（按路径有序）` 反向索引，
    /// 命中时完全跳过 1000+ 项目目录的 stat 遍历，同时保留多项目同名 ID 的冲突判定语义。
    session_paths: HashMap<String, Vec<PathBuf>>,
    /// 缺失会话 ID 负缓存（下次允许因该 ID 触发目录刷新的时间点），避免单个非 Claude 会话 ID 每轮打穿 60s 刷新周期。
    missing_retry_at: HashMap<String, std::time::Instant>,
    last_root: Option<PathBuf>,
    last_dir_refresh: Option<std::time::Instant>,
    pending_catchup: bool,
}

impl CliTitles {
    pub fn scan(&mut self, wanted: &HashSet<String>) -> HashMap<String, String> {
        let home = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::paths::directories_base().join(".claude"));
        self.scan_root(&home.join("projects"), wanted)
    }

    pub fn catching_up(&self) -> bool {
        self.pending_catchup
    }

    pub fn scan_root(&mut self, root: &Path, wanted: &HashSet<String>) -> HashMap<String, String> {
        // 单轮最多扫描 16MB，避免启动瞬间同时读完数百 MB Claude 会话日志打满 CPU/磁盘。
        const SCAN_BUDGET: u64 = 16 * 1024 * 1024;
        const DIR_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
        let mut budget = SCAN_BUDGET;
        let mut pending = false;
        let mut found = HashSet::new();
        let mut result = HashMap::new();
        let now = std::time::Instant::now();
        let root_changed = self.last_root.as_deref() != Some(root);
        let any_unindexed_due = wanted.iter().filter(|id| safe_session_id(id)).any(|id| {
            !self.session_paths.contains_key(id.as_str())
                && self
                    .missing_retry_at
                    .get(id.as_str())
                    .is_none_or(|retry_at| now >= *retry_at)
        });
        let dir_refresh_due = root_changed
            || any_unindexed_due
            || self
                .last_dir_refresh
                .is_none_or(|t| t.elapsed() >= DIR_REFRESH_INTERVAL);
        if dir_refresh_due {
            if root_changed {
                self.dir_index.clear();
                self.session_paths.clear();
                self.missing_retry_at.clear();
                self.last_root = Some(root.to_path_buf());
            }
            let project_dirs = directories(root);
            let project_set: HashSet<PathBuf> = project_dirs.iter().cloned().collect();
            let prev_len = self.dir_index.len();
            self.dir_index.retain(|dir, _| project_set.contains(dir));
            let mut index_changed = self.dir_index.len() != prev_len;
            for project in &project_dirs {
                let dir_mtime = fs::metadata(project).ok().and_then(|m| m.modified().ok());
                let needs_reindex = self.dir_index.get(project).is_none_or(|(cached_mtime, _)| {
                    *cached_mtime != dir_mtime || dir_mtime.is_none()
                });
                if needs_reindex {
                    if let Ok(entries) = fs::read_dir(project) {
                        let mut entries_map = HashMap::new();
                        for entry in entries.flatten() {
                            let name = entry.file_name();
                            let Some(name_str) = name.to_str() else {
                                continue;
                            };
                            let Some(id) = name_str.strip_suffix(".jsonl") else {
                                continue;
                            };
                            if safe_session_id(id) {
                                entries_map.insert(id.to_owned(), entry.path());
                            }
                        }
                        self.dir_index
                            .insert(project.clone(), (dir_mtime, entries_map));
                        index_changed = true;
                    }
                }
            }
            if index_changed || self.session_paths.is_empty() {
                self.session_paths.clear();
                for (_, entries_map) in self.dir_index.values() {
                    for (id, path) in entries_map {
                        self.session_paths
                            .entry(id.clone())
                            .or_default()
                            .push(path.clone());
                    }
                }
                for paths in self.session_paths.values_mut() {
                    paths.sort();
                }
            }
            let next_retry = now + DIR_REFRESH_INTERVAL;
            self.missing_retry_at.retain(|id, _| {
                wanted.contains(id) && !self.session_paths.contains_key(id.as_str())
            });
            for id in wanted.iter().filter(|id| safe_session_id(id)) {
                if !self.session_paths.contains_key(id.as_str()) {
                    self.missing_retry_at.insert(id.clone(), next_retry);
                }
            }
            self.last_dir_refresh = Some(now);
        }
        for id in wanted.iter().filter(|id| safe_session_id(id)) {
            let Some(paths) = self.session_paths.get(id.as_str()).cloned() else {
                continue;
            };
            let mut missing_paths = Vec::new();
            for path in paths {
                let meta = match fs::metadata(&path) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        missing_paths.push(path);
                        continue;
                    }
                    Err(_) => continue,
                };
                if !meta.is_file() {
                    continue;
                }
                found.insert(path.clone());
                let cursor = self.files.entry(path.clone()).or_default();
                let modified = meta.modified().ok();
                let file_len = meta.len();
                let needs_read =
                    cursor.incomplete_scan || cursor.modified != modified || cursor.len != file_len;
                if needs_read {
                    if file_len < cursor.offset
                        || (!cursor.incomplete_scan
                            && cursor.modified != modified
                            && file_len <= cursor.len)
                    {
                        *cursor = CliTitleCursor::default();
                    }
                    if budget > 0 {
                        if let Ok((read_bytes, finished)) =
                            read_cli_titles(&path, id, cursor, budget)
                        {
                            budget = budget.saturating_sub(read_bytes);
                            cursor.incomplete_scan = !finished;
                            if finished {
                                cursor.modified = modified;
                                cursor.len = file_len;
                            } else {
                                pending = true;
                            }
                        }
                    } else {
                        cursor.incomplete_scan = true;
                        pending = true;
                    }
                }
                if let Some(title) = &cursor.title {
                    add_title(&mut result, id, title, 0);
                }
            }
            if !missing_paths.is_empty() {
                if let Some(list) = self.session_paths.get_mut(id.as_str()) {
                    list.retain(|p| !missing_paths.contains(p));
                    if list.is_empty() {
                        self.session_paths.remove(id.as_str());
                    }
                }
                for missing in &missing_paths {
                    if let Some(parent) = missing.parent() {
                        self.dir_index.remove(parent);
                    }
                }
                self.missing_retry_at.remove(id.as_str());
                self.last_dir_refresh = None;
            }
        }
        self.files.retain(|path, _| found.contains(path));
        self.pending_catchup = pending;
        result
            .into_iter()
            .filter(|(_, (_, title))| !title.is_empty())
            .map(|(id, (_, title))| (id, title))
            .collect()
    }
}

fn contains_custom_title(haystack: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"custom-title\"";
    if haystack.len() < NEEDLE.len() {
        return false;
    }
    let mut i = 0;
    let limit = haystack.len() - NEEDLE.len();
    while i <= limit {
        let Some(offset) = haystack[i..=limit].iter().position(|&b| b == b'"') else {
            return false;
        };
        let pos = i + offset;
        if haystack[pos..].starts_with(NEEDLE) {
            return true;
        }
        i = pos + 1;
    }
    false
}

fn read_cli_titles(
    path: &Path,
    id: &str,
    cursor: &mut CliTitleCursor,
    max_bytes: u64,
) -> std::io::Result<(u64, bool)> {
    use std::io::{BufRead, Seek, SeekFrom};
    const MAX_TITLE_LINE: usize = 16 * 1024;
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(cursor.offset))?;
    let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
    let mut line = Vec::new();
    let mut oversized = false;
    let mut position = cursor.offset;
    let mut read_total = 0u64;
    let mut finished = true;
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        let end = bytes.iter().position(|byte| *byte == b'\n');
        let count = end.map_or(bytes.len(), |index| index + 1);
        if !oversized {
            if line.len() + count <= MAX_TITLE_LINE {
                line.extend_from_slice(&bytes[..count]);
            } else {
                oversized = true;
                line.clear();
            }
        }
        position += count as u64;
        read_total += count as u64;
        reader.consume(count);
        if end.is_some() {
            if !oversized && contains_custom_title(&line) {
                if let Ok(row) = serde_json::from_slice::<CliTitleRow>(&line) {
                    if row.kind == "custom-title" && row.session_id == id {
                        let title: String = row
                            .custom_title
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(160)
                            .collect();
                        cursor.title = (!title.is_empty()).then_some(title);
                    }
                }
            }
            cursor.offset = position;
            line.clear();
            oversized = false;
            if read_total >= max_bytes {
                finished = false;
                break;
            }
        }
    }
    Ok((read_total, finished))
}

#[derive(Default)]
pub struct Titles {
    files: HashMap<PathBuf, (std::time::SystemTime, u64, DesktopTitle)>,
    codex: crate::title_index::CodexTitles,

    aliases: HashMap<String, String>,
}

impl Titles {
    pub fn scan(&mut self, roots: &[PathBuf]) -> HashMap<String, String> {
        let codex = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::paths::directories_base().join(".codex"))
            .join("session_index.jsonl");
        self.scan_paths(roots, &codex)
    }

    fn scan_paths(&mut self, roots: &[PathBuf], codex: &Path) -> HashMap<String, String> {
        let mut found = HashSet::new();
        let mut result = HashMap::<String, (u8, String)>::new();
        for root in roots {
            for kind in ["claude-code-sessions", "local-agent-mode-sessions"] {
                for profile in directories(&root.join(kind)) {
                    for org in directories(&profile) {
                        if let Ok(entries) = fs::read_dir(org) {
                            for entry in entries.flatten() {
                                let path = entry.path();
                                if !entry.file_name().to_string_lossy().starts_with("local_")
                                    || path.extension().is_none_or(|e| e != "json")
                                {
                                    continue;
                                }
                                found.insert(path.clone());
                                let Ok(meta) = entry.metadata() else { continue };
                                if meta.len() > 8 * 1024 * 1024 {
                                    continue;
                                }
                                let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                                if !self
                                    .files
                                    .get(&path)
                                    .is_some_and(|(m, len, _)| *m == modified && *len == meta.len())
                                {
                                    if let Ok(bytes) = fs::read(&path) {
                                        if let Ok(title) =
                                            serde_json::from_slice::<DesktopTitle>(&bytes)
                                        {
                                            self.files.insert(
                                                path.clone(),
                                                (modified, meta.len(), title),
                                            );
                                        }
                                    }
                                }
                                if let Some((_, _, title)) = self.files.get(&path) {
                                    add_title(&mut result, &title.cli_session_id, &title.title, 2);
                                    add_title(
                                        &mut result,
                                        &title.unarchived_cli_session_id,
                                        &title.title,
                                        2,
                                    );
                                    if let Some(id) = title.session_id.strip_prefix("local_") {
                                        add_title(
                                            &mut result,
                                            id,
                                            &title.title,
                                            if title.cli_session_id.is_empty() {
                                                2
                                            } else {
                                                1
                                            },
                                        );
                                    }
                                    add_title(
                                        &mut result,
                                        &title.pre_clear_cli_session_id,
                                        &title.title,
                                        1,
                                    );
                                    for id in &title.prior_cli_session_ids {
                                        add_title(&mut result, id, &title.title, 1);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        self.files.retain(|path, _| found.contains(path));
        self.aliases = alias_links(self.files.values().map(|(_, _, title)| title));

        result.extend(
            self.codex
                .scan(codex)
                .into_iter()
                .map(|(id, name)| (id, (2, name))),
        );
        result
            .into_iter()
            .filter(|(_, (_, name))| !name.is_empty())
            .map(|(id, (_, name))| (id, name))
            .collect()
    }

    pub fn catching_up(&self) -> bool {
        self.codex.catching_up()
    }

    pub fn aliases(&self) -> HashMap<String, String> {
        self.aliases.clone()
    }
}

fn alias_links<'a>(titles: impl Iterator<Item = &'a DesktopTitle>) -> HashMap<String, String> {
    let mut claims = HashMap::<&str, HashSet<&str>>::new();
    let mut canonical_ids = HashSet::<&str>::new();
    let mut rows = Vec::new();
    for title in titles {
        let canonical = [&title.cli_session_id, &title.unarchived_cli_session_id]
            .into_iter()
            .map(String::as_str)
            .find(|id| !id.is_empty())
            .or_else(|| title.session_id.strip_prefix("local_"))
            .unwrap_or("");
        if canonical.is_empty() || !safe_session_id(canonical) {
            continue;
        }
        canonical_ids.insert(canonical);
        rows.push((canonical, title));
    }
    for (canonical, title) in rows {
        for alias in [
            &title.unarchived_cli_session_id,
            &title.pre_clear_cli_session_id,
        ]
        .into_iter()
        .chain(title.prior_cli_session_ids.iter())
        {
            if alias.is_empty()
                || alias == canonical
                || !safe_session_id(alias)
                || canonical_ids.contains(alias.as_str())
            {
                continue;
            }
            claims.entry(alias.as_str()).or_default().insert(canonical);
        }
    }
    claims
        .into_iter()
        .filter_map(|(alias, canonicals)| {
            let mut canonicals = canonicals.into_iter();
            let canonical = canonicals.next()?;
            canonicals
                .next()
                .is_none()
                .then(|| (alias.to_owned(), canonical.to_owned()))
        })
        .collect()
}

fn add_title(names: &mut HashMap<String, (u8, String)>, id: &str, title: &str, rank: u8) {
    if id.is_empty() {
        return;
    }
    let name = title.split_whitespace().collect::<Vec<_>>().join(" ");
    match names.get_mut(id) {
        Some((old_rank, old_name)) if rank > *old_rank => {
            *old_rank = rank;
            *old_name = name;
        }
        Some((old_rank, old_name)) if rank == *old_rank && *old_name != name => old_name.clear(),
        None => {
            names.insert(id.into(), (rank, name));
        }
        _ => {}
    }
}

fn directories(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

pub fn desktop_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for var in ["LOCALAPPDATA", "APPDATA"] {
        if let Some(base) = std::env::var_os(var) {
            for name in ["Claude", "Claude-3p"] {
                roots.push(PathBuf::from(&base).join(name));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let base = crate::paths::directories_base()
            .join("Library")
            .join("Application Support");
        for name in ["Claude", "Claude-3p"] {
            roots.push(base.join(name));
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::UsageLedger;

    #[test]
    fn activity_semantically_eq_tracks_first_response_wait_threshold() {
        let mut a = Active {
            id: 1,
            session: "s1".into(),
            phase: "upstream".into(),
            ms: FIRST_RESPONSE_WAIT_MS - 1,
            ..Default::default()
        };
        let mut b = Active {
            id: 1,
            session: "s1".into(),
            phase: "upstream".into(),
            ms: 1_000,
            ..Default::default()
        };
        assert!(a.semantically_eq(&b), "同在阈值下方忽略 ms 递增");
        b.ms = FIRST_RESPONSE_WAIT_MS;
        assert!(
            !a.semantically_eq(&b),
            "upstream 跨越 FIRST_RESPONSE_WAIT_MS 必须触发刷新"
        );
        a.ms = FIRST_RESPONSE_WAIT_MS + 5_000;
        assert!(a.semantically_eq(&b), "同在阈值上方忽略 ms 递增");
    }

    #[test]
    fn cli_titles_preserves_duplicate_conflict_and_negative_cache() {
        let root = std::env::temp_dir().join(format!("hud-cli-titles-dup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let p1 = root.join("proj-a");
        let p2 = root.join("proj-b");
        fs::create_dir_all(&p1).unwrap();
        fs::create_dir_all(&p2).unwrap();
        let dup_id = "22222222-2222-4222-8222-222222222222";
        let missing_id = "33333333-3333-4333-8333-333333333333";
        fs::write(
            p1.join(format!("{dup_id}.jsonl")),
            format!("{{\"type\":\"custom-title\",\"sessionId\":\"{dup_id}\",\"customTitle\":\"标题A\"}}\n"),
        )
        .unwrap();
        fs::write(
            p2.join(format!("{dup_id}.jsonl")),
            format!("{{\"type\":\"custom-title\",\"sessionId\":\"{dup_id}\",\"customTitle\":\"标题B\"}}\n"),
        )
        .unwrap();

        let mut titles = CliTitles::default();
        let wanted: HashSet<String> = [dup_id.into(), missing_id.into()].into_iter().collect();
        let out = titles.scan_root(&root, &wanted);
        assert!(
            !out.contains_key(dup_id),
            "多项目同名 session 标题冲突时应清空不可靠标题"
        );
        assert!(
            titles.missing_retry_at.contains_key(missing_id),
            "持续缺失的 session ID 应进入负缓存避免每轮全扫目录"
        );
        let first_refresh = titles.last_dir_refresh;
        let _ = titles.scan_root(&root, &wanted);
        assert_eq!(
            titles.last_dir_refresh, first_refresh,
            "负缓存期内不应因缺失 ID 重复刷新目录"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_titles_follow_exact_ids_latest_complete_metadata_and_rewrites() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("hud-cli-titles-{}", std::process::id()));
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let id = "11111111-1111-4111-8111-111111111111";
        let other = "22222222-2222-4222-8222-222222222222";
        let path = project.join(format!("{id}.jsonl"));
        let row = |session: &str, title: &str| {
            serde_json::json!({
                "type":"custom-title", "sessionId":session, "customTitle":title
            })
            .to_string()
        };
        let first = row(id, "  本机  标题  ");
        fs::write(
            &path,
            format!(
                "{first}\n{{\"type\":\"user\",\"message\":\"不要当作标题\"}}\n{}\n",
                row(other, "错误 ID")
            ),
        )
        .unwrap();
        let wanted = HashSet::from([id.to_string()]);
        let mut titles = CliTitles::default();
        assert_eq!(titles.scan_root(&root, &wanted)[id], "本机 标题");
        let initial_offset = titles.files[&path].offset;
        assert_eq!(titles.scan_root(&root, &wanted)[id], "本机 标题");
        assert_eq!(titles.files[&path].offset, initial_offset);
        let renamed = row(id, "最新会话名称");
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{}", "x".repeat(200_000)).unwrap();
        write!(file, "{renamed}").unwrap();
        file.flush().unwrap();
        assert_eq!(titles.scan_root(&root, &wanted)[id], "本机 标题");
        writeln!(file).unwrap();
        file.flush().unwrap();
        assert_eq!(titles.scan_root(&root, &wanted)[id], "最新会话名称");
        drop(file);
        fs::write(&path, format!("{}\n", row(id, "重写后标题"))).unwrap();
        assert_eq!(titles.scan_root(&root, &wanted)[id], "重写后标题");
        assert!(titles
            .scan_root(&root, &HashSet::from(["../escape".into()]))
            .is_empty());
        fs::remove_file(&path).unwrap();
        assert!(titles.scan_root(&root, &wanted).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completed_card_reuses_trace_chain_without_renewing_time() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let row = serde_json::json!({"route_id":7,"t":now.to_rfc3339(),"session":"alpha",
            "providerAccount":"one@example.com","provider":"codex","model":"gpt-test",
            "status":200,"in":10,"out":10,"ms":2000,"req":"group/smart-split"});
        ledger.ingest(row.to_string().as_bytes());
        let mut live = LiveState::default();
        live.routes.insert(
            7,
            LiveRoute {
                id: 7,
                session: "alpha".into(),
                done: true,
                group: Some(RouteGroup {
                    name: "自动".into(),
                    subs: vec![RouteSubgroup {
                        id: "sub-a".into(),
                        name: "干活".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                order: Some(vec![Candidate {
                    id: "seat".into(),
                    provider: "codex".into(),
                    model: "gpt-test".into(),
                    who: "one@example.com".into(),
                    via: vec!["sub-a".into()],
                    ..Default::default()
                }]),
                tries: Some(vec![Attempt {
                    id: "seat".into(),
                    model: "gpt-test".into(),
                    picked: true,
                    done: true,
                    ..Default::default()
                }]),
                ..Default::default()
            },
        );
        let mut view = ledger.snapshot("h", "ready", None);
        let baseline_time = view.sessions[0].routes[0].updated_at.clone();
        live.apply(&mut view);
        let card = view.sessions[0]
            .routes
            .iter()
            .find(|card| card.route_id == Some(7) && !card.id.starts_with("live-"))
            .unwrap();
        assert_eq!(card.route_groups, vec!["自动", "干活"]);
        assert_eq!(card.updated_at, baseline_time, "复用组链不得改写完成时间");

        live.routes.clear();
        live.routes.insert(
            70,
            LiveRoute {
                id: 70,
                group: Some(RouteGroup {
                    name: "其他".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let mut unmatched = ledger.snapshot("h", "ready", None);
        live.apply(&mut unmatched);
        let card = unmatched.sessions[0]
            .routes
            .iter()
            .find(|card| card.route_id == Some(7) && !card.id.starts_with("live-"))
            .unwrap();
        assert!(card.route_groups.is_empty());
        assert_eq!(card.updated_at, baseline_time);
    }

    #[test]
    fn served_enrichment_requires_exact_session_subagent_and_time() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let row = serde_json::json!({"route_id":7,"t":now.to_rfc3339(),"session":"alpha",
            "subagent":"child-a","providerAccount":"one@example.com","provider":"codex",
            "model":"sent-model","status":200,"in":10,"out":10,"ms":2000});
        ledger.ingest(row.to_string().as_bytes());
        let base = || ledger.snapshot("h", "ready", None);

        let mut live = LiveState::default();
        live.routes.insert(
            7,
            LiveRoute {
                id: 7,
                session: "beta".into(),
                served: "borrowed".into(),
                time: Some(now.to_rfc3339()),
                done: true,
                ..Default::default()
            },
        );
        let mut view = base();
        live.apply(&mut view);
        let card = &view.sessions[0].completed_subagents[0];
        assert_eq!(card.served, None, "不同会话不能借用 served");
        assert_eq!(card.model, "sent-model");

        live.routes.insert(
            7,
            LiveRoute {
                id: 7,
                session: "alpha".into(),
                subagent_id: String::new(),
                served: "root-served".into(),
                time: Some(now.to_rfc3339()),
                done: true,
                ..Default::default()
            },
        );
        let mut view = base();
        live.apply(&mut view);
        assert_eq!(
            view.sessions[0].completed_subagents[0].served, None,
            "根 trace 不能覆盖子卡片"
        );

        let earlier = now - chrono::Duration::hours(2);
        live.routes.insert(
            7,
            LiveRoute {
                id: 7,
                session: "alpha".into(),
                subagent_id: "child-a".into(),
                served: "later-served".into(),
                time: Some(earlier.to_rfc3339()),
                done: true,
                ..Default::default()
            },
        );
        let mut view = base();
        live.apply(&mut view);
        assert_eq!(
            view.sessions[0].completed_subagents[0].served, None,
            "不同时刻不能借用 served"
        );

        live.routes.insert(
            7,
            LiveRoute {
                id: 7,
                session: "alpha".into(),
                subagent_id: "child-a".into(),
                served: "exact-served".into(),
                time: Some(now.to_rfc3339()),
                done: true,
                ..Default::default()
            },
        );
        let mut view = base();
        live.apply(&mut view);
        let card = &view.sessions[0].completed_subagents[0];
        assert_eq!(card.served.as_deref(), Some("exact-served"));
        assert_eq!(card.model, "exact-served");
    }

    #[test]
    fn live_overlay_does_not_count_unfinished_usage() {
        let now = Local::now();
        let mut live = LiveState::default();
        live.names.insert("alpha".into(), "HUD / 实时会话".into());
        live.activity.active.push(Active {
            id: 1,
            session: "alpha".into(),
            agent: "claude-desktop".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 10,
            ..Active::default()
        });
        live.routes.insert(
            10,
            LiveRoute {
                id: 10,
                session: "alpha".into(),
                ..LiveRoute::default()
            },
        );
        let ledger = UsageLedger::new(now.date_naive());
        let mut view = ledger.snapshot("127.0.0.1:3425", "ready", None);
        live.apply(&mut view);
        assert_eq!(view.sessions[0].label, "HUD / 实时会话");
        assert_eq!(view.sessions[0].routes[0].state, "running");
        assert_eq!(
            view.sessions[0].routes[0].detail,
            "请求中 · 等待或接收上游流"
        );
        assert_eq!(view.sessions[0].routes[0].tokens, None);
        assert!(!view.sessions[0].routes[0].metrics_are_previous);
        assert_eq!(view.daily.requests, 0);
        live.activity.active.clear();
        let mut finished = ledger.snapshot("h", "ready", None);
        live.apply(&mut finished);
        assert!(finished.sessions.is_empty());
    }

    fn output_sample_route(content_at: i64, est_tok: u64) -> LiveRoute {
        LiveRoute {
            id: 10,
            session: "alpha".into(),
            content_at: Some(content_at),
            est_tok: Some(est_tok),
            ..Default::default()
        }
    }

    fn update_output_sample(live: &mut LiveState, content_at: i64, est_tok: u64) {
        live.update(TraceUpdate {
            pid: 1,
            seq: live.seq + 1,
            ids: vec![10],
            routes: vec![output_sample_route(content_at, est_tok)],
        });
    }

    #[test]
    fn live_tps_uses_first_positive_sample_and_throttles_publication() {
        let now = Local::now();
        let ledger = UsageLedger::new(now.date_naive());
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 1,
            route: 10,
            session: "alpha".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            ..Default::default()
        });
        for (content_at, est_tok, expected) in [
            (900, 0, None),
            (1000, 100, None),
            (1400, 110, None),
            (1999, 130, None),
            (2080, 137, Some(34.3)),
            (3079, 220, Some(34.3)),
            (3080, 227, Some(61.1)),
        ] {
            update_output_sample(&mut live, content_at, est_tok);
            let mut view = ledger.snapshot("h", "ready", None);
            live.apply(&mut view);
            let card = &view.sessions[0].routes[0];
            assert_eq!(card.live_tokens_per_second, expected, "{content_at}");
            assert_eq!(card.live_output_tokens, Some(est_tok));
            assert_eq!(view.daily.requests, 0);
        }
    }

    #[test]
    fn live_tps_ignores_backwards_time_and_resets_after_token_decrease() {
        let mut live = LiveState::default();
        for (content_at, est_tok, expected) in [
            (1000, 100, None),
            (2000, 100, None),
            (2100, 210, Some(100.0)),
            (2099, 300, Some(100.0)),
            (3100, 250, Some(71.4)),
            (3500, 20, None),
            (4499, 55, None),
            (4500, 60, Some(40.0)),
        ] {
            update_output_sample(&mut live, content_at, est_tok);
            assert_eq!(
                live.output_rates[&10].published_rate, expected,
                "{content_at}"
            );
        }
        update_output_sample(&mut live, 5000, 0);
        assert!(live.output_rates.is_empty());
        update_output_sample(&mut live, 6500, 200);
        assert_eq!(live.output_rates[&10].published_rate, None);
    }

    #[test]
    fn live_tps_clears_on_completion_eviction_pid_change_and_seq_rollback() {
        let done = LiveRoute {
            done: true,
            ..output_sample_route(3000, 300)
        };
        for (cause, update) in [
            (
                "done",
                TraceUpdate {
                    pid: 1,
                    seq: 3,
                    ids: vec![10],
                    routes: vec![done],
                },
            ),
            (
                "eviction",
                TraceUpdate {
                    pid: 1,
                    seq: 3,
                    ..Default::default()
                },
            ),
            (
                "pid",
                TraceUpdate {
                    pid: 2,
                    seq: 3,
                    ids: vec![10],
                    ..Default::default()
                },
            ),
            (
                "seq",
                TraceUpdate {
                    pid: 1,
                    seq: 1,
                    ids: vec![10],
                    ..Default::default()
                },
            ),
        ] {
            let mut live = LiveState::default();
            update_output_sample(&mut live, 1000, 100);
            update_output_sample(&mut live, 2000, 200);
            assert_eq!(live.output_rates[&10].published_rate, Some(100.0));
            live.update(update);
            assert!(live.output_rates.is_empty(), "{cause}");
        }
    }

    #[test]
    fn live_tps_handles_missing_gateway_fields() {
        let now = Local::now();
        let ledger = UsageLedger::new(now.date_naive());
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 1,
            route: 10,
            session: "alpha".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            ..Default::default()
        });
        update_output_sample(&mut live, 1000, 100);
        update_output_sample(&mut live, 2000, 200);
        assert_eq!(live.output_rates[&10].published_rate, Some(100.0));
        for (json, expected_tokens) in [
            (r#"{"id":10,"session":"alpha"}"#, None),
            (
                r#"{"id":10,"session":"alpha","estTok":null,"contentAt":null}"#,
                None,
            ),
            (r#"{"id":10,"session":"alpha","contentAt":3000}"#, None),
            (r#"{"id":10,"session":"alpha","estTok":300}"#, Some(300)),
        ] {
            live.update(TraceUpdate {
                pid: 1,
                seq: live.seq + 1,
                ids: vec![10],
                routes: vec![serde_json::from_str(json).unwrap()],
            });
            let mut view = ledger.snapshot("h", "ready", None);
            live.apply(&mut view);
            let session = &view.sessions[0];
            let card = &session.routes[0];
            assert_eq!(card.state, "running");
            assert_eq!(card.live_tokens_per_second, None);
            assert_eq!(card.live_output_tokens, expected_tokens);
            assert_eq!(
                session.notes[1].text,
                "该会话暂无上轮记录，本次 Token / TPS 等待完成；当日统计仅含已完成请求"
            );
        }
    }

    #[test]
    fn live_tps_discards_rates_above_the_trusted_limit() {
        let mut live = LiveState::default();
        for (content_at, est_tok, expected) in [
            (1000, 10, None),
            (2000, 2010, Some(2000.0)),
            (3000, 4011, None),
            (4000, 5510, Some(1833.3)),
        ] {
            update_output_sample(&mut live, content_at, est_tok);
            assert_eq!(
                live.output_rates[&10].published_rate, expected,
                "{content_at}"
            );
        }
    }

    #[test]
    fn live_tps_card_fields_serialize_and_preserve_previous_metrics() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let row = serde_json::json!({"route_id":1,"t":now.to_rfc3339(),"session":"alpha",
            "providerAccount":"test@example.com","provider":"codex","model":"test","status":200,
            "in":100,"out":100,"cache_read":800,"ms":3000,"ttft_ms":1000});
        ledger.ingest(row.to_string().as_bytes());
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 1,
            route: 10,
            session: "alpha".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            ..Default::default()
        });
        live.update(
            serde_json::from_str(
                r#"{"pid":1,"seq":1,"ids":[10],
            "routes":[{"id":10,"session":"alpha","estTok":120,"contentAt":1000}]}"#,
            )
            .unwrap(),
        );
        update_output_sample(&mut live, 2000, 140);
        let baseline = ledger.snapshot("h", "ready", None);
        let mut view = baseline.clone();
        live.apply(&mut view);
        let session = &view.sessions[0];
        let card = &session.routes[0];
        assert_eq!(card.tokens, Some(1000));
        assert_eq!(card.tokens_per_second, Some(50.0));
        assert!(card.metrics_are_previous);
        assert_eq!(view.daily, baseline.daily);
        assert!(session.notes[1].text.contains("TPS 为本轮实时估算"));
        assert!(session.notes[1].text.contains("Token 为上轮已完成请求"));
        let json = serde_json::to_value(card).unwrap();
        assert_eq!(json["liveTokensPerSecond"], 20.0);
        assert_eq!(json["liveOutputTokens"], 140);

        live.update(TraceUpdate {
            pid: 1,
            seq: 3,
            ids: vec![10],
            routes: vec![LiveRoute {
                done: true,
                ..output_sample_route(3000, 150)
            }],
        });
        let mut settling = baseline.clone();
        live.apply(&mut settling);
        for card in [
            &baseline.sessions[0].routes[0],
            &settling.sessions[0].routes[0],
        ] {
            let json = serde_json::to_value(card).unwrap();
            assert!(json.get("liveTokensPerSecond").is_none());
            assert!(json.get("liveOutputTokens").is_none());
        }
    }
    #[test]
    fn harness_from_trace_and_concurrency_uses_the_same_client_and_caller_as_usage() {
        let now = Local::now();
        let mut live = LiveState::default();
        let trace: TraceUpdate = serde_json::from_value(serde_json::json!({
            "seq":1,"pid":1,"routes":[
                {"id":1,"session":"alpha","harness":"codeium","callerKeyId":"key-1"},
                {"id":2,"session":"beta","agent":"claude-code"}
            ]
        }))
        .unwrap();
        live.routes
            .extend(trace.routes.into_iter().map(|r| (r.id, r)));
        live.activity = serde_json::from_value(serde_json::json!({"active":[
            {"id":1,"route":1,"agent":"codex","ms":50,"started":now.to_rfc3339()},
            {"id":2,"route":2,"harness":"Gemini_CLI","ms":10,"started":now.to_rfc3339()}
        ]}))
        .unwrap();
        let mut view = UsageLedger::new(now.date_naive()).snapshot("h", "ready", None);
        live.apply(&mut view);
        let alpha = view.sessions.iter().find(|s| s.id == "alpha").unwrap();
        assert_eq!(alpha.agent, "Windsurf");
        assert_eq!(alpha.caller_key_id, "key-1");
        assert!(view
            .sessions
            .iter()
            .any(|s| s.id == "beta" && s.agent == "Gemini CLI"));
    }

    #[test]
    fn live_request_keeps_known_caller_until_usage_arrives() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let row = serde_json::json!({"route_id":3,"t":now.to_rfc3339(),"session":"alpha",
            "agent":"claude","callerKeyId":"key-1","callerKeyName":"杨润杰",
            "providerAccount":"one@example.com","provider":"codex","model":"gpt-test",
            "status":200,"in":10,"out":10,"ms":2000,"req":"group/smart-split"});
        ledger.ingest(row.to_string().as_bytes());
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 2,
            session: "alpha".into(),
            agent: "claude".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 11,
            ..Active::default()
        });
        live.routes.insert(
            11,
            LiveRoute {
                id: 11,
                session: "alpha".into(),
                ..LiveRoute::default()
            },
        );
        let mut view = ledger.snapshot("h", "ready", None);
        live.apply(&mut view);
        assert_eq!(view.sessions.len(), 1);
        assert_eq!(view.sessions[0].caller_key_id, "key-1");
        assert_eq!(view.sessions[0].caller_key_name, "杨润杰");

        live.activity.active.push(Active {
            id: 3,
            session: "beta".into(),
            agent: "claude".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 12,
            ..Active::default()
        });
        live.routes.insert(
            12,
            LiveRoute {
                id: 12,
                session: "beta".into(),
                ..LiveRoute::default()
            },
        );
        live.apply(&mut view);

        let beta = view
            .sessions
            .iter()
            .find(|session| session.id == "beta")
            .unwrap();
        assert!(beta.caller_key_id.is_empty() && beta.caller_key_name.is_empty());
    }

    #[test]
    fn active_request_stays_visible_through_waiting_and_trace_completion() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let row = serde_json::json!({"route_id":1,"t":now.to_rfc3339(),"session":"alpha",
            "providerAccount":"old@example.com","provider":"grok","model":"grok-old","status":200,
            "in":100,"out":100,"ms":3000,"ttft_ms":1000});
        ledger.ingest(row.to_string().as_bytes());
        let baseline = ledger.snapshot("h", "ready", None);
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 2,
            session: "alpha".into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            ms: 120_000,
            ..Default::default()
        });
        let mut pending = baseline.clone();
        live.apply(&mut pending);
        assert_eq!(pending.sessions[0].routes, baseline.sessions[0].routes);
        assert_eq!(pending.sessions[0].routes[0].state, "success");
        assert_eq!(pending.daily, baseline.daily);

        live.activity.active[0].route = 10;
        live.activity.active[0].phase = "upstream".into();
        live.activity.active[0].ms = FIRST_RESPONSE_WAIT_MS - 1;
        live.routes.insert(
            10,
            LiveRoute {
                id: 10,
                session: "alpha".into(),
                order: Some(vec![Candidate {
                    id: "seat".into(),
                    provider: "codex".into(),
                    model: "gpt-test".into(),
                    who: "current@example.com".into(),
                    ..Default::default()
                }]),
                tries: Some(vec![Attempt {
                    id: "seat".into(),
                    model: "gpt-test".into(),
                    effort: "xhigh".into(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        );
        let mut upstream = baseline.clone();
        live.apply(&mut upstream);
        assert_eq!(upstream.sessions[0].routes[0].state, "running");
        assert_eq!(
            upstream.sessions[0].routes[0].detail,
            "请求中 · 等待或接收上游流"
        );
        assert_eq!(
            upstream.sessions[0].routes[0].account,
            "current@example.com"
        );

        for phase in ["slot", "rpm"] {
            live.activity.active[0].phase = phase.into();
            let mut queued = baseline.clone();
            live.apply(&mut queued);
            assert_eq!(queued.sessions[0].routes[0].state, "waiting");
            assert_eq!(queued.daily, baseline.daily);
        }
        live.activity.active[0].phase = "upstream".into();
        live.routes.get_mut(&10).unwrap().tries.as_mut().unwrap()[0].done = true;
        let mut retrying = baseline.clone();
        live.apply(&mut retrying);
        assert_eq!(retrying.sessions[0].routes[0].state, "waiting");
        assert_eq!(
            retrying.sessions[0].routes[0].detail,
            "请求中 · 等待路由切换"
        );
        live.routes.get_mut(&10).unwrap().tries.as_mut().unwrap()[0].done = false;
        live.routes.get_mut(&10).unwrap().first_text = Some(90_000);
        let mut streaming = baseline.clone();
        live.apply(&mut streaming);
        assert_eq!(streaming.sessions[0].routes[0].state, "running");
        live.routes.get_mut(&10).unwrap().done = true;
        let mut settling = baseline.clone();
        live.apply(&mut settling);
        assert_eq!(settling.sessions[0].routes[0].state, "running");
        assert_eq!(
            settling.sessions[0].routes[0].detail,
            "请求仍活跃 · 等待请求结束"
        );
        assert_eq!(settling.daily, baseline.daily);

        live.activity.active.clear();
        let mut finished = baseline.clone();
        live.apply(&mut finished);
        assert_eq!(finished.sessions[0].routes[0].state, "success");
        assert_eq!(finished.daily, baseline.daily);
    }

    #[test]
    fn first_response_warning_uses_active_elapsed_without_mutating_usage() {
        let now = Local::now();
        let baseline = UsageLedger::new(now.date_naive()).snapshot("h", "ready", None);
        for child in ["", "child-one"] {
            let mut live = LiveState::default();
            live.routes.insert(
                10,
                LiveRoute {
                    id: 10,
                    session: "alpha".into(),
                    subagent_id: child.into(),
                    ..Default::default()
                },
            );
            live.activity.active.push(Active {
                id: 1,
                session: "alpha".into(),
                route: 10,
                agent: "test".into(),
                started: now.to_rfc3339(),
                phase: "upstream".into(),
                ..Default::default()
            });
            for (elapsed, expected) in [
                (0, "running"),
                (14_999, "running"),
                (15_000, "waiting"),
                (15_000, "waiting"),
                (30_000, "waiting"),
            ] {
                live.activity.active[0].ms = elapsed;
                let mut view = baseline.clone();
                live.apply(&mut view);
                let session = &view.sessions[0];
                let card = if child.is_empty() {
                    &session.routes[0]
                } else {
                    &session.subagents[0]
                };
                assert_eq!(card.state, expected, "{child}: elapsed={elapsed}");
                if expected == "waiting" {
                    assert_eq!(card.detail, "请求超过 15 秒 · 首字状态未确认");
                    assert!(card.note.text.contains("首字状态未确认"));
                }
                assert_eq!(view.daily, baseline.daily);
            }

            live.routes.get_mut(&10).unwrap().tries = Some(vec![Attempt::default()]);
            let mut repeated = baseline.clone();
            live.apply(&mut repeated);
            let card = if child.is_empty() {
                &repeated.sessions[0].routes[0]
            } else {
                &repeated.sessions[0].subagents[0]
            };
            assert_eq!(card.state, "waiting");
            for from_attempt in [true, false] {
                let route = live.routes.get_mut(&10).unwrap();
                route.first_text = (!from_attempt).then_some(0);
                route.tries.as_mut().unwrap()[0].first_text = from_attempt.then_some(0);
                let mut streaming = baseline.clone();
                live.apply(&mut streaming);
                let card = if child.is_empty() {
                    &streaming.sessions[0].routes[0]
                } else {
                    &streaming.sessions[0].subagents[0]
                };
                assert_eq!(card.state, "running");
                assert_eq!(card.detail, "请求中 · 已收到上游正文");
            }
            live.routes.get_mut(&10).unwrap().done = true;
            let mut settling = baseline.clone();
            live.apply(&mut settling);
            let card = if child.is_empty() {
                &settling.sessions[0].routes[0]
            } else {
                &settling.sessions[0].subagents[0]
            };
            assert_eq!(card.state, "running");
            live.activity.active.clear();
            let mut gone = baseline.clone();
            live.apply(&mut gone);
            assert!(gone.sessions.is_empty());

            live.activity.active.push(Active {
                id: 2,
                session: "alpha".into(),
                route: 11,
                agent: "test".into(),
                started: now.to_rfc3339(),
                ms: 500,
                phase: "upstream".into(),
                ..Default::default()
            });
            live.routes.insert(
                11,
                LiveRoute {
                    id: 11,
                    session: "alpha".into(),
                    subagent_id: child.into(),
                    ..Default::default()
                },
            );
            let mut fresh = baseline.clone();
            live.apply(&mut fresh);
            let card = if child.is_empty() {
                &fresh.sessions[0].routes[0]
            } else {
                &fresh.sessions[0].subagents[0]
            };
            assert_eq!(card.state, "running");
            assert_eq!(fresh.daily, baseline.daily);
        }
    }

    #[test]
    fn pending_identity_moves_to_child_when_trace_arrives() {
        let now = Local::now();
        let baseline = UsageLedger::new(now.date_naive()).snapshot("h", "ready", None);
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 1,
            route: 10,
            session: "alpha".into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            ..Default::default()
        });
        let mut pending = baseline.clone();
        live.apply(&mut pending);
        assert!(pending.sessions.is_empty());
        live.routes.insert(
            10,
            LiveRoute {
                id: 10,
                session: "alpha".into(),
                subagent_id: "child-one".into(),
                ..Default::default()
            },
        );
        let mut known = baseline.clone();
        live.apply(&mut known);
        assert!(known.sessions[0].routes.is_empty());
        assert_eq!(known.sessions[0].subagents[0].state, "running");
        assert_eq!(
            known.sessions[0].subagents[0].subagent_id.as_deref(),
            Some("child-one")
        );
        live.routes.get_mut(&10).unwrap().subagent_id.clear();
        let mut root = baseline.clone();
        live.apply(&mut root);
        assert_eq!(root.sessions[0].routes[0].state, "running");
        assert!(root.sessions[0].subagents.is_empty());
        live.routes.get_mut(&10).unwrap().kind = "routing".into();
        let mut internal = baseline;
        live.apply(&mut internal);
        assert!(internal.sessions.is_empty());
    }

    #[test]
    fn skips_every_sessionless_active_request() {
        let now = Local::now();
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 1,
            session: String::new(),
            agent: "claude-desktop".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 10,
            ..Active::default()
        });
        live.routes.insert(
            10,
            LiveRoute {
                id: 10,
                ..LiveRoute::default()
            },
        );
        let ledger = UsageLedger::new(now.date_naive());
        let mut view = ledger.snapshot("127.0.0.1:3425", "ready", None);
        live.apply(&mut view);
        assert!(view.sessions.is_empty());
    }

    #[test]
    fn active_metrics_reference_previous_round_in_same_session() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        for (id, session, account, output) in [
            (1, "alpha", "old", 900),
            (2, "alpha", "latest", 100),
            (3, "beta", "other", 200),
        ] {
            let row = serde_json::json!({"route_id":id,"t":now.to_rfc3339(),"session":session,
                "providerAccount":account,"provider":"codex","model":"gpt-test","status":200,
                "in":100,"out":output,"cache_read":800,"ms":3000,"ttft_ms":1000});
            ledger.ingest(row.to_string().as_bytes());
        }
        let baseline = ledger.snapshot("h", "ready", None);
        let mut live = LiveState::default();
        for (id, session) in [
            (10, "alpha"),
            (11, "alpha"),
            (12, "beta"),
            (13, "first-round"),
        ] {
            live.routes.insert(
                id,
                LiveRoute {
                    id,
                    session: session.into(),
                    first_text: Some(1),
                    ..LiveRoute::default()
                },
            );
            live.activity.active.push(Active {
                id,
                session: session.into(),
                agent: "test".into(),
                started: now.to_rfc3339(),
                phase: "upstream".into(),
                route: id,
                ..Default::default()
            });
        }
        let mut view = baseline.clone();
        live.apply(&mut view);
        for session in &view.sessions {
            for card in &session.routes {
                match session.id.as_str() {
                    "alpha" => {
                        assert_eq!(card.tokens, Some(1_000));
                        assert_eq!(card.tokens_per_second, Some(50.0));
                        assert!(card.metrics_are_previous);
                    }
                    "beta" => {
                        assert_eq!(card.tokens, Some(1_100));
                        assert_eq!(card.tokens_per_second, Some(100.0));
                        assert!(card.metrics_are_previous);
                    }
                    _ => {
                        assert_eq!(card.tokens, None);
                        assert!(!card.metrics_are_previous);
                    }
                }
                assert_eq!(card.state, "running");
            }
        }
        assert_eq!(
            view.sessions
                .iter()
                .find(|session| session.id == "alpha")
                .unwrap()
                .routes
                .len(),
            2
        );
        assert_eq!(view.daily, baseline.daily);
        live.activity.active.clear();
        let mut finished = baseline;
        live.apply(&mut finished);
        assert!(finished
            .sessions
            .iter()
            .flat_map(|session| &session.routes)
            .all(|card| !card.metrics_are_previous));
    }

    #[test]
    fn active_children_mount_without_replacing_completed_root() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let root = serde_json::json!({"route_id":1,"t":now.to_rfc3339(),"session":"alpha",
            "providerAccount":"root@example.com","provider":"codex","model":"gpt-root","status":200,
            "in":100,"out":100,"cache_read":800,"ms":3000,"ttft_ms":1000});
        let child = serde_json::json!({"route_id":2,"t":now.to_rfc3339(),"session":"alpha","subagent":"child-aaaaaaaa",
            "providerAccount":"child@example.com","provider":"codex","model":"gpt-child","status":200,
            "in":100,"out":200,"cache_read":800,"ms":3000,"ttft_ms":1000});
        ledger.ingest(root.to_string().as_bytes());
        ledger.ingest(child.to_string().as_bytes());
        let baseline = ledger.snapshot("h", "ready", None);
        let mut live = LiveState::default();
        live.routes.insert(
            21,
            LiveRoute {
                id: 21,
                session: "alpha".into(),
                subagent_id: "child-aaaaaaaa".into(),
                ..Default::default()
            },
        );
        live.routes.insert(
            22,
            LiveRoute {
                id: 22,
                session: "alpha".into(),
                subagent_id: "child-bbbbbbbb".into(),
                ..Default::default()
            },
        );
        live.routes.insert(
            23,
            LiveRoute {
                id: 23,
                session: "alpha".into(),
                subagent_id: "child-aaaaaaaa".into(),
                ..Default::default()
            },
        );
        for (id, route) in [(101, 21), (102, 22), (103, 23), (104, 99)] {
            live.activity.active.push(Active {
                id,
                session: "alpha".into(),
                agent: "test".into(),
                started: now.to_rfc3339(),
                phase: "upstream".into(),
                route,
                ..Default::default()
            });
        }
        let unresolved = std::mem::take(&mut live.activity.active);
        live.activity.active.push(Active {
            id: 104,
            session: "alpha".into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 99,
            ..Default::default()
        });
        let mut pending = baseline.clone();
        live.apply(&mut pending);
        assert_eq!(pending.sessions[0].routes, baseline.sessions[0].routes);
        assert!(pending.sessions[0].subagents.is_empty());
        live.activity.active = unresolved;
        let mut view = baseline.clone();
        live.apply(&mut view);
        let session = view
            .sessions
            .iter()
            .find(|session| session.id == "alpha")
            .unwrap();
        assert_eq!(session.routes.len(), 1);
        assert_eq!(
            session.routes,
            baseline
                .sessions
                .iter()
                .find(|session| session.id == "alpha")
                .unwrap()
                .routes
        );
        assert_eq!(session.routes[0].state, "success");
        assert_eq!(session.subagents.len(), 2);
        let known = session
            .subagents
            .iter()
            .find(|card| card.subagent_id.as_deref() == Some("child-aaaaaaaa"))
            .unwrap();
        assert_eq!(known.route_id, Some(23));
        assert_eq!(known.tokens, Some(1_100));
        assert!(known.metrics_are_previous);
        assert_eq!(known.subagent_label.as_deref(), Some("子 Agent child-aa"));
        let fresh = session
            .subagents
            .iter()
            .find(|card| card.subagent_id.as_deref() == Some("child-bbbbbbbb"))
            .unwrap();
        assert_eq!(fresh.tokens, None);
        assert!(!session
            .subagents
            .iter()
            .any(|card| card.route_id == Some(99)));
        assert_eq!(view.daily, baseline.daily);
        assert_eq!(session.daily.requests, 2);
    }

    #[test]
    fn child_only_session_keeps_root_routes_empty() {
        let now = Local::now();
        let mut live = LiveState::default();
        live.routes.insert(
            7,
            LiveRoute {
                id: 7,
                session: "solo".into(),
                subagent_id: "child-only".into(),
                ..Default::default()
            },
        );
        live.activity.active.push(Active {
            id: 1,
            session: "solo".into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 7,
            ..Default::default()
        });
        let mut view = UsageLedger::new(now.date_naive()).snapshot("h", "ready", None);
        live.apply(&mut view);
        assert!(view.sessions[0].routes.is_empty());
        assert_eq!(view.sessions[0].subagents.len(), 1);
        assert!(view.sessions[0].request.is_empty());
    }

    #[test]
    fn root_live_replaces_completed_root_without_duplicating() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let root = serde_json::json!({"route_id":1,"t":now.to_rfc3339(),"session":"alpha",
            "providerAccount":"root@example.com","provider":"codex","model":"gpt-root","status":200,
            "in":100,"out":100,"cache_read":800,"ms":3000,"ttft_ms":1000});
        let failed = serde_json::json!({"route_id":2,"t":now.to_rfc3339(),"session":"alpha",
            "providerAccount":"old@example.com","provider":"codex","model":"gpt-root","status":503,
            "in":100,"out":0,"ms":1000,"ttft_ms":100});
        ledger.ingest(failed.to_string().as_bytes());
        ledger.ingest(root.to_string().as_bytes());
        let mut live = LiveState::default();
        live.routes.insert(
            30,
            LiveRoute {
                id: 30,
                session: "alpha".into(),
                first_text: Some(1),
                ..Default::default()
            },
        );
        live.activity.active.push(Active {
            id: 8,
            session: "alpha".into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 30,
            ..Default::default()
        });
        let mut view = ledger.snapshot("h", "ready", None);
        live.apply(&mut view);
        let routes = &view.sessions[0].routes;
        assert_eq!(
            routes.iter().filter(|card| card.state == "running").count(),
            1
        );
        assert!(!routes
            .iter()
            .any(|card| card.state == "success" || card.state == "recovered"));
        assert!(!routes.iter().any(|card| card.state == "failed"));
        let running = routes.iter().find(|card| card.state == "running").unwrap();
        assert_eq!(running.tokens, Some(1_000));
        assert!(running.metrics_are_previous);
        assert!(running.subagent_id.is_none());
        live.routes.insert(
            40,
            LiveRoute {
                id: 40,
                session: "alpha".into(),
                subagent_id: "child-with-root".into(),
                first_text: Some(1),
                ..Default::default()
            },
        );
        live.activity.active.push(Active {
            id: 9,
            session: "alpha".into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 40,
            ..Default::default()
        });
        live.apply(&mut view);
        assert_eq!(view.sessions[0].subagents.len(), 1);
        assert_eq!(view.watch_label, "1 个会话请求中");
        let later = serde_json::json!({"route_id":3,"t":now.to_rfc3339(),"session":"alpha",
            "providerAccount":"later@example.com","provider":"codex","model":"gpt-root","status":503,
            "in":10,"out":0,"ms":500,"ttft_ms":100});
        ledger.ingest(later.to_string().as_bytes());
        let mut after = ledger.snapshot("h", "ready", None);
        live.apply(&mut after);

        assert_eq!(after.sessions[0].routes.len(), 1);
        assert_eq!(after.sessions[0].routes[0].state, "running");

        live.activity.active.clear();
        let mut settled = ledger.snapshot("h", "ready", None);
        live.apply(&mut settled);
        assert!(settled.sessions[0]
            .routes
            .iter()
            .any(|card| card.state == "failed" && card.account == "later@example.com"));
    }

    #[test]
    fn child_labels_match_exact_parent_and_cover_active_and_completed() {
        let root =
            std::env::temp_dir().join(format!("magpie-hud-child-meta-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let parent = "11111111-1111-1111-1111-111111111111";
        let other = "22222222-2222-2222-2222-222222222222";
        let project = root.join("encoded-cwd");
        let session = project.join(parent).join("subagents");
        let other_dir = project.join(other).join("subagents");
        let outside = root.join("other-project").join(other).join("subagents");
        fs::create_dir_all(&session).unwrap();
        fs::create_dir_all(&other_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            session.join("agent-child-one.meta.json"),
            br#"{"description":"Read quota","prompt":"do not keep"}"#,
        )
        .unwrap();
        fs::write(
            other_dir.join("agent-child-one.meta.json"),
            br#"{"description":"Wrong parent"}"#,
        )
        .unwrap();
        fs::write(
            outside.join("agent-child-one.meta.json"),
            br#"{"description":"Outside"}"#,
        )
        .unwrap();
        let mut titles = ChildTitles::default();
        let mut wanted = HashSet::new();
        wanted.insert((parent.into(), "child-one".into()));
        wanted.insert((other.into(), "child-one".into()));
        wanted.insert((
            "33333333-3333-3333-3333-333333333333".into(),
            "child-one".into(),
        ));
        wanted.insert((parent.into(), "../child-one".into()));
        let labels = titles.scan_root(Some(&project), &wanted);
        assert_eq!(
            labels
                .get(&(parent.into(), "child-one".into()))
                .map(String::as_str),
            Some("Read quota")
        );
        assert_eq!(
            labels
                .get(&(other.into(), "child-one".into()))
                .map(String::as_str),
            Some("Wrong parent")
        );
        assert_eq!(labels.len(), 2);
        let broken = session.join("agent-child-one.meta.json");
        fs::write(&broken, b"...................................").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        let file = fs::File::options().write(true).open(&broken).unwrap();
        file.set_modified(later).unwrap();
        let retained = titles.scan_root(Some(&project), &wanted);
        assert_eq!(
            retained
                .get(&(parent.into(), "child-one".into()))
                .map(String::as_str),
            Some("Read quota")
        );
        let _ = fs::remove_dir_all(&root);

        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let row = serde_json::json!({"route_id":1,"t":now.to_rfc3339(),"session":parent,"subagent":"child-one",
            "providerAccount":"child@example.com","provider":"codex","model":"gpt-child","status":200,
            "in":10,"out":10,"cache_read":10,"ms":2000,"ttft_ms":500});
        ledger.ingest(row.to_string().as_bytes());
        let mut live = LiveState::default();
        live.child_labels
            .insert((parent.into(), "child-one".into()), "Read quota".into());
        live.routes.insert(
            8,
            LiveRoute {
                id: 8,
                session: parent.into(),
                subagent_id: "child-two".into(),
                ..Default::default()
            },
        );
        live.activity.active.push(Active {
            id: 3,
            session: parent.into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 8,
            ..Default::default()
        });
        let mut view = ledger.snapshot("h", "ready", None);
        live.apply(&mut view);
        let session = view
            .sessions
            .iter()
            .find(|session| session.id == parent)
            .unwrap();
        assert_eq!(
            session.completed_subagents[0].subagent_label.as_deref(),
            Some("Read quota")
        );
        assert!(!session.completed_subagents[0].current);
        let active = session
            .subagents
            .iter()
            .find(|card| card.subagent_id.as_deref() == Some("child-two"))
            .unwrap();
        assert_eq!(active.subagent_label.as_deref(), Some("子 Agent child-tw"));
        assert!(session.routes.iter().all(|card| card.subagent_id.is_none()));
    }

    #[test]
    fn duplicate_parent_directories_do_not_claim_a_label() {
        let root =
            std::env::temp_dir().join(format!("magpie-hud-child-conflict-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let parent = "44444444-4444-4444-4444-444444444444";
        for project in ["project-a", "project-b"] {
            let dir = root.join(project).join(parent).join("subagents");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("agent-child-one.meta.json"),
                format!(r#"{{"description":"{project}"}}"#),
            )
            .unwrap();
        }
        let mut wanted = HashSet::new();
        wanted.insert((parent.into(), "child-one".into()));
        let labels = ChildTitles::default().scan_root(Some(&root), &wanted);
        assert!(labels.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn selected_candidate_accepts_duplicate_model_rows_with_same_identity() {
        let route = LiveRoute {
            order: Some(vec![
                Candidate {
                    id: "seat".into(),
                    provider: "provider-a".into(),
                    model: "model-a".into(),
                    who: "account-a".into(),
                    ..Default::default()
                },
                Candidate {
                    id: "seat".into(),
                    provider: "provider-a".into(),
                    model: "model-a".into(),
                    who: "account-a".into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let selected = selected_candidate(
            &route,
            &Attempt {
                id: "seat".into(),
                model: "model-a".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            selected.map(|candidate| (candidate.provider.as_str(), candidate.who.as_str())),
            Some(("provider-a", "account-a"))
        );
    }

    #[test]
    fn selected_candidate_accepts_missing_model_only_with_same_identity() {
        let route = LiveRoute {
            order: Some(vec![
                Candidate {
                    id: "seat".into(),
                    provider: "provider-a".into(),
                    model: "model-a".into(),
                    who: "account-a".into(),
                    ..Default::default()
                },
                Candidate {
                    id: "seat".into(),
                    provider: "provider-a".into(),
                    model: "model-b".into(),
                    who: "account-a".into(),
                    ..Default::default()
                },
                Candidate {
                    id: "other-seat".into(),
                    provider: "provider-b".into(),
                    model: "model-a".into(),
                    who: "account-b".into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let selected = selected_candidate(
            &route,
            &Attempt {
                id: "seat".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            selected.map(|candidate| (candidate.provider.as_str(), candidate.who.as_str())),
            Some(("provider-a", "account-a"))
        );
    }

    #[test]
    fn selected_candidate_rejects_conflicting_account_or_provider() {
        for (provider, who) in [("provider-a", "account-b"), ("provider-b", "account-a")] {
            let route = LiveRoute {
                order: Some(vec![
                    Candidate {
                        id: "seat".into(),
                        provider: "provider-a".into(),
                        model: "model-a".into(),
                        who: "account-a".into(),
                        ..Default::default()
                    },
                    Candidate {
                        id: "seat".into(),
                        provider: provider.into(),
                        model: "model-a".into(),
                        who: who.into(),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            };
            for model in ["model-a", ""] {
                assert!(
                    selected_candidate(
                        &route,
                        &Attempt {
                            id: "seat".into(),
                            model: model.into(),
                            ..Default::default()
                        }
                    )
                    .is_none(),
                    "conflicting identity must remain unknown, with model {model:?}"
                );
            }
        }
    }

    #[test]
    fn alias_roots_hide_older_cancelled_rows_from_prior_cli_ids() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let current = "092398da-37c9-43d9-bf87-3ae8e5d8ec16";
        let prior = [
            "57594e5e-f162-433e-870a-dc6dd3b9c37c",
            "2cceaf1c-1d50-43e2-ab93-c7ad4c3098d8",
        ];
        let mut record = |route_id, session: &str, account: &str, status, seconds: i64| {
            let time = now - chrono::Duration::seconds(seconds);
            let row = serde_json::json!({"route_id":route_id,"t":time.to_rfc3339(),"session":session,
                "providerAccount":account,"provider":"codex","model":"gpt-test",
                "status":status,"in":100,"out":100,"ms":1000});
            ledger.ingest(row.to_string().as_bytes());
        };
        record(1, prior[0], "first@example.com", 499, 90);
        record(2, prior[1], "second@example.com", 499, 60);
        record(3, current, "current@example.com", 200, 10);
        let baseline = ledger.snapshot("h", "ready", None);
        assert!(baseline
            .sessions
            .iter()
            .any(|session| session.id == prior[0]));
        assert!(baseline
            .sessions
            .iter()
            .any(|session| session.id == prior[1]));

        let mut live = LiveState::default();
        live.names.insert(current.into(), "VACS / ID 提取".into());
        for id in prior {
            live.names.insert(id.into(), "VACS / ID 提取".into());
        }
        for id in prior {
            live.aliases.insert(id.into(), current.into());
        }
        let mut view = baseline.clone();
        live.apply(&mut view);
        assert!(view.sessions.iter().all(|session| session.id != prior[0]));
        assert!(view.sessions.iter().all(|session| session.id != prior[1]));
        let first = view
            .sessions
            .iter()
            .find(|session| session.id == current)
            .unwrap();
        let shown = first.clone();
        assert_eq!(shown.routes.len(), 1);
        assert_eq!(shown.routes[0].state, "success");

        assert_eq!(view.daily, baseline.daily);
        let quota_accounts = |sessions: &[SessionView]| {
            let mut accounts: Vec<_> = sessions
                .iter()
                .flat_map(|session| session.quota_routes.iter())
                .map(|card| (card.provider.clone(), card.account.clone()))
                .collect();
            accounts.sort();
            accounts
        };
        assert_eq!(
            quota_accounts(&view.sessions),
            quota_accounts(&baseline.sessions)
        );
        assert_eq!(first.quota_routes.len(), 3, "隐藏别名的额度来源并入当前行");
        let total: u64 = baseline
            .sessions
            .iter()
            .map(|session| session.daily.requests)
            .sum();
        assert_eq!(total, 3);

        assert_eq!(
            first.daily,
            baseline
                .sessions
                .iter()
                .find(|session| session.id == current)
                .unwrap()
                .daily
        );
    }

    #[test]
    fn alias_suppression_keeps_independent_sessions_and_active_roots() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let current = "11111111-1111-4111-8111-111111111111";
        let unrelated = "22222222-2222-4222-8222-222222222222";
        let prior = "33333333-3333-4333-8333-333333333333";
        for (route_id, session, status, seconds) in [
            (1, unrelated, 499, 80),
            (2, prior, 499, 60),
            (3, current, 200, 10),
        ] {
            let time = now - chrono::Duration::seconds(seconds);
            let row = serde_json::json!({"route_id":route_id,"t":time.to_rfc3339(),"session":session,
                "providerAccount":"one@example.com","provider":"codex","model":"gpt-test",
                "status":status,"in":10,"out":10,"ms":1000});
            ledger.ingest(row.to_string().as_bytes());
        }
        let baseline = ledger.snapshot("h", "ready", None);
        let mut live = LiveState::default();
        live.aliases.insert(prior.into(), current.into());
        for id in [current, unrelated, prior] {
            live.names.insert(id.into(), "同名 / 会话".into());
        }
        let mut view = baseline.clone();
        live.apply(&mut view);

        assert!(view.sessions.iter().any(|session| session.id == unrelated
            && session.routes.iter().any(|card| card.state == "cancelled")));
        assert!(view.sessions.iter().all(|session| session.id != prior));

        live.routes.insert(
            80,
            LiveRoute {
                id: 80,
                session: prior.into(),
                first_text: Some(1),
                ..Default::default()
            },
        );
        live.activity.active.push(Active {
            id: 8,
            session: prior.into(),
            agent: "claude-desktop".into(),
            started: now.to_rfc3339(),
            phase: "upstream".into(),
            route: 80,
            ..Default::default()
        });
        let mut active = baseline.clone();
        live.apply(&mut active);
        let running = active
            .sessions
            .iter()
            .find(|session| session.id == prior)
            .unwrap();
        assert_eq!(running.routes.len(), 1);
        assert_eq!(running.routes[0].state, "running");
        assert!(active.sessions.iter().any(|session| session.id == current));
        assert_eq!(active.daily, baseline.daily);
    }

    #[test]
    fn alias_suppression_preserves_child_identity_and_content() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        let current = "44444444-4444-4444-8444-444444444444";
        let prior = "55555555-5555-4555-8555-555555555555";
        for (route_id, session, subagent, account, status, seconds) in [
            (1, current, "", "current@example.com", 200, 30),
            (2, prior, "child-prior", "child@example.com", 200, 40),
            (3, prior, "", "prior@example.com", 499, 50),
        ] {
            let time = now - chrono::Duration::seconds(seconds);
            let row = serde_json::json!({"route_id":route_id,"t":time.to_rfc3339(),"session":session,
                "subagent":subagent,"providerAccount":account,"provider":"codex",
                "model":"gpt-test","status":status,"in":10,"out":10,"ms":1000});
            ledger.ingest(row.to_string().as_bytes());
        }
        let baseline = ledger.snapshot("h", "ready", None);
        let mut live = LiveState::default();
        live.aliases.insert(prior.into(), current.into());
        let mut view = baseline.clone();
        live.apply(&mut view);

        let old = view
            .sessions
            .iter()
            .find(|session| session.id == prior)
            .unwrap();
        assert_eq!(old.completed_subagents.len(), 1);
        assert_eq!(
            old.completed_subagents[0].subagent_id.as_deref(),
            Some("child-prior")
        );
        assert!(old.routes.is_empty());
        let shown = view
            .sessions
            .iter()
            .find(|session| session.id == current)
            .unwrap();
        assert!(shown.completed_subagents.is_empty());
        assert_eq!(view.daily, baseline.daily);

        let accounts = |session: &SessionView| {
            let mut accounts: Vec<_> = session
                .quota_routes
                .iter()
                .map(|card| card.account.clone())
                .collect();
            accounts.sort();
            accounts
        };
        assert_eq!(
            accounts(shown),
            vec![
                "child@example.com",
                "current@example.com",
                "prior@example.com"
            ]
        );
        assert!(
            accounts(old).is_empty(),
            "保留的子 Agent 行不再持有已并入当前 ID 的额度来源"
        );
    }

    #[test]
    fn model_usage_folds_only_explicit_session_aliases() {
        let mut ledger = UsageLedger::new(Local::now().date_naive());
        let now = Local::now().to_rfc3339();
        for (id, session) in [(1, "current"), (2, "prior"), (3, "other")] {
            let row = serde_json::json!({"route_id":id,"t":now,"session":session,"agent":"claude-desktop",
                "model":"m","effort":"high","status":200,"in":10,"out":20,"ms":3000,"ttft_ms":1000});
            ledger.ingest(row.to_string().as_bytes());
        }
        let mut view = ledger.snapshot("", "ready", None);
        let mut live = LiveState::default();
        live.aliases.insert("prior".into(), "current".into());
        live.apply(&mut view);
        assert_eq!(
            view.model_usage
                .iter()
                .filter(|row| row.session == "current")
                .map(|row| row.requests)
                .sum::<u64>(),
            2
        );
        assert!(view.model_usage.iter().any(|row| row.session == "other"));
        assert!(!view.model_usage.iter().any(|row| row.session == "prior"));
        let canonical = view
            .model_usage
            .iter()
            .find(|row| row.session == "current")
            .unwrap();
        assert_eq!(
            (
                canonical.tokens,
                canonical.output_tokens,
                canonical.generation_ms,
                canonical.speed_samples
            ),
            (60, 40, 4000.0, 2)
        );
    }

    #[test]
    fn custom_titles_read_exact_sessions_and_retain_valid_snapshot() {
        let directory =
            std::env::temp_dir().join(format!("magpie-hud-custom-titles-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("example-agent.json");
        let data = serde_json::json!({"version": 1, "agent": "Example Agent", "sessions": [
            {"session": "example-session-1", "title": "  Example Agent /\n设备排查  ", "updatedAt": "2026-10-29T14:00:00+08:00"},
            {"session": "../invalid", "title": "不能匹配"},
            {"session": "empty", "title": "  "}
        ]});
        fs::write(&path, data.to_string()).unwrap();
        let mut titles = CustomTitles::default();
        let initial = titles.scan_directory(&directory);
        assert_eq!(initial.len(), 1);
        assert_eq!(initial["example-session-1"], "Example Agent / 设备排查");
        fs::write(&path, "{\"version\":").unwrap();
        assert_eq!(
            titles.scan_directory(&directory),
            initial,
            "写入中保留上次有效快照"
        );
        fs::write(
            &path,
            serde_json::json!({"version": 2, "agent": "Example Agent", "sessions": []}).to_string(),
        )
        .unwrap();
        assert_eq!(
            titles.scan_directory(&directory),
            initial,
            "未知协议不替换已有快照"
        );
        fs::write(
            directory.join("other.json"),
            serde_json::json!({"version": 1, "agent": "Other", "sessions": [
                {"session": "example-session-1", "title": "冲突名称"},
                {"session": "separate", "title": "独立会话"}
            ]})
            .to_string(),
        )
        .unwrap();
        let conflicting = titles.scan_directory(&directory);
        assert!(!conflicting.contains_key("example-session-1"));
        assert_eq!(conflicting["separate"], "独立会话");
        fs::remove_file(&path).unwrap();
        fs::remove_file(directory.join("other.json")).unwrap();
        assert!(
            titles.scan_directory(&directory).is_empty(),
            "删除文件应移除标题"
        );
        fs::remove_dir(&directory).unwrap();
    }

    #[test]
    fn title_aliases_follow_explicit_metadata_only() {
        let title = |session: &str, cli: &str, prior: &[&str]| DesktopTitle {
            session_id: session.into(),
            cli_session_id: cli.into(),
            prior_cli_session_ids: prior.iter().map(|id| (*id).to_string()).collect(),
            title: "VACS / ID 提取".into(),
            ..Default::default()
        };
        let current = "092398da-37c9-43d9-bf87-3ae8e5d8ec16";
        let prior = "57594e5e-f162-433e-870a-dc6dd3b9c37c";
        let same_title = "66666666-6666-4666-8666-666666666666";
        let aliases = alias_links(
            [
                title(
                    "local_05b47592-aab9-4657-86df-9c6cdbb8b1a1",
                    current,
                    &[prior],
                ),
                title(&format!("local_{same_title}"), same_title, &[]),
            ]
            .iter(),
        );
        assert_eq!(aliases.get(prior).map(String::as_str), Some(current));
        assert_eq!(aliases.len(), 1, "同名独立会话不应产生关联");

        let conflict = alias_links(
            [
                title(
                    "local_77777777-7777-4777-8777-777777777777",
                    current,
                    &[prior],
                ),
                title(
                    "local_88888888-8888-4888-8888-888888888888",
                    same_title,
                    &[prior],
                ),
            ]
            .iter(),
        );
        assert!(conflict.is_empty());

        let reassigned = alias_links(
            [
                title(
                    "local_77777777-7777-4777-8777-777777777777",
                    current,
                    &[prior],
                ),
                title("local_88888888-8888-4888-8888-888888888888", prior, &[]),
            ]
            .iter(),
        );
        assert!(reassigned.is_empty());

        let fallback = alias_links(
            [title(
                "local_99999999-9999-4999-8999-999999999999",
                "",
                &[prior],
            )]
            .iter(),
        );
        assert_eq!(
            fallback.get(prior).map(String::as_str),
            Some("99999999-9999-4999-8999-999999999999")
        );

        let unarchived = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let fallback = alias_links(
            [DesktopTitle {
                session_id: "local_99999999-9999-4999-8999-999999999999".into(),
                unarchived_cli_session_id: unarchived.into(),
                prior_cli_session_ids: vec![prior.into()],
                title: "VACS / ID 提取".into(),
                ..Default::default()
            }]
            .iter(),
        );
        assert_eq!(fallback.get(prior).map(String::as_str), Some(unarchived));
        assert!(!fallback.contains_key(unarchived));
    }

    #[test]
    fn titles_scan_exposes_alias_links_without_merging_titles() {
        let root =
            std::env::temp_dir().join(format!("magpie-hud-title-alias-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let org = root
            .join("claude-code-sessions")
            .join("profile")
            .join("org");
        fs::create_dir_all(&org).unwrap();
        let current = "092398da-37c9-43d9-bf87-3ae8e5d8ec16";
        let prior = "57594e5e-f162-433e-870a-dc6dd3b9c37c";
        fs::write(
            org.join("local_05b47592-aab9-4657-86df-9c6cdbb8b1a1.json"),
            serde_json::json!({"sessionId":"local_05b47592-aab9-4657-86df-9c6cdbb8b1a1",
                "cliSessionId":current,"priorCliSessionIds":[prior],"title":"VACS / ID 提取",
                "messages":[{"body":"do not read"}]})
            .to_string(),
        )
        .unwrap();
        let mut titles = Titles::default();
        let names = titles.scan(std::slice::from_ref(&root));
        assert_eq!(
            names.get(current).map(String::as_str),
            Some("VACS / ID 提取")
        );
        assert_eq!(names.get(prior).map(String::as_str), Some("VACS / ID 提取"));
        assert_eq!(
            titles.aliases().get(prior).map(String::as_str),
            Some(current)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_incremental_titles_keep_source_precedence_and_exact_ids() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("hud-title-merge-{}", std::process::id()));
        let org = root.join("claude-code-sessions/profile/org");
        fs::create_dir_all(&org).unwrap();
        let current = "11111111-1111-4111-8111-111111111111";
        let prior = "22222222-2222-4222-8222-222222222222";
        fs::write(
            org.join("local_sample.json"),
            serde_json::json!({"sessionId":"local_sample",
            "cliSessionId":current,"priorCliSessionIds":[prior],"title":"Desktop title"})
            .to_string(),
        )
        .unwrap();
        let codex = root.join("session_index.jsonl");
        fs::write(
            &codex,
            format!(
                "{}\n",
                serde_json::json!({"id":current,"thread_name":"Codex title"})
            ),
        )
        .unwrap();
        let mut titles = Titles::default();
        let names = titles.scan_paths(std::slice::from_ref(&root), &codex);
        assert_eq!(names[current], "Codex title");
        assert_eq!(names[prior], "Desktop title");
        assert_eq!(titles.aliases()[prior], current);
        assert!(!names.contains_key("11111111"));
        let mut file = fs::OpenOptions::new().append(true).open(&codex).unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({"id":current,"thread_name":"Renamed"})
        )
        .unwrap();
        assert_eq!(
            titles.scan_paths(std::slice::from_ref(&root), &codex)[current],
            "Renamed"
        );
        writeln!(
            file,
            "{}",
            serde_json::json!({"id":current,"thread_name":""})
        )
        .unwrap();
        assert!(!titles
            .scan_paths(std::slice::from_ref(&root), &codex)
            .contains_key(current));
        drop(file);
        fs::remove_file(&codex).unwrap();
        assert_eq!(
            titles.scan_paths(std::slice::from_ref(&root), &codex)[current],
            "Desktop title"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gateway_addresses_are_literal_loopback_only() {
        for (input, expected) in [
            ("127.0.0.1:3425", "http://127.0.0.1:3425"),
            ("http://localhost:3425/", "http://127.0.0.1:3425"),
            ("[::1]:3425", "http://[::1]:3425"),
        ] {
            assert_eq!(gateway_url(input).unwrap(), expected);
        }
        for input in [
            "example.com:3425",
            "localhost.example.com:3425",
            "https://localhost:3425",
            "127.0.0.1:3425@remote.example",
            "localhost:3425/path",
            "localhost:3425?x=1",
            "localhost:3425#remote",
            "localhost:0",
            "localhost:65536",
            "localhost:+3425",
            "localhost:",
        ] {
            assert!(gateway_url(input).is_err(), "{input}");
        }
    }

    fn json_test_response(headers: &str, body: String) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let response = format!("HTTP/1.1 {headers}\r\nConnection: close\r\n\r\n{body}");
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).unwrap();

            let _ = socket.write_all(response.as_bytes());
        });
        (url, server)
    }

    #[test]
    fn gateway_json_enforces_size_with_and_without_content_length() {
        let agent = client(Duration::from_secs(5));
        let (url, server) =
            json_test_response("200 OK\r\nContent-Length: 11", "{\"ok\":true}".into());
        assert_eq!(
            read_json::<serde_json::Value>(&agent, &url).unwrap()["ok"],
            true
        );
        server.join().unwrap();
        for length_header in [false, true] {
            let body = format!("\"{}\"", "x".repeat(MAX_JSON_BYTES as usize));
            let headers = if length_header {
                format!("200 OK\r\nContent-Length: {}", body.len())
            } else {
                "200 OK".into()
            };
            let (url, server) = json_test_response(&headers, body);
            assert!(read_json::<serde_json::Value>(&agent, &url)
                .unwrap_err()
                .contains("上限 8 MiB"));
            server.join().unwrap();
        }
    }

    #[test]
    fn gateway_client_rejects_redirects() {
        let (url, server) = json_test_response(
            "302 Found\r\nLocation: http://example.com/\r\nContent-Length: 0",
            String::new(),
        );
        let error =
            read_json::<serde_json::Value>(&client(Duration::from_secs(3)), &url).unwrap_err();
        assert!(error.contains("实时路由读取失败"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn handles_restart_and_exact_title_identity() {
        let mut live = LiveState::default();
        live.update(TraceUpdate {
            pid: 1,
            seq: 10,
            ids: vec![1],
            routes: vec![LiveRoute {
                id: 1,
                ..Default::default()
            }],
        });
        live.activity.active.push(Active {
            id: 1,
            route: 1,
            ..Active::default()
        });
        live.update(TraceUpdate {
            pid: 2,
            seq: 1,
            ..Default::default()
        });
        assert!(live.routes.is_empty());
        assert!(
            live.activity.active.is_empty(),
            "旧进程的 activity 不得沿用到新网关"
        );
        let mut names = HashMap::new();
        add_title(&mut names, "id", "old", 1);
        add_title(&mut names, "id", "current", 2);
        assert_eq!(names["id"].1, "current");
        add_title(&mut names, "id", "conflict", 2);
        assert_eq!(names["id"].1, "");
        assert!(gateway_url("127.0.0.1:3425").is_ok());
        assert!(gateway_url("example.com:3425").is_err());
        let route = LiveRoute {
            provider: "grok".into(),
            order: Some(vec![
                Candidate {
                    id: "grok".into(),
                    provider: "grok".into(),
                    model: "grok-test".into(),
                    who: "grok@example.com".into(),
                    ..Default::default()
                },
                Candidate {
                    id: "codex".into(),
                    provider: "codex".into(),
                    model: "gpt-6.1".into(),
                    who: "gpt@example.com".into(),
                    ..Default::default()
                },
                Candidate {
                    id: "codex".into(),
                    provider: "codex".into(),
                    model: "gpt-6".into(),
                    who: "other@example.com".into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let selected = selected_candidate(
            &route,
            &Attempt {
                id: "codex".into(),
                model: "gpt-6.1".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            selected.map(|c| (c.provider.as_str(), c.who.as_str())),
            Some(("codex", "gpt@example.com"))
        );
        assert!(selected_candidate(
            &route,
            &Attempt {
                id: "codex".into(),
                ..Default::default()
            }
        )
        .is_none());
        let legacy = LiveRoute {
            order: Some(vec![Candidate {
                id: "grok".into(),
                who: "grok@example.com".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert!(selected_candidate(
            &legacy,
            &Attempt {
                id: "grok".into(),
                model: "grok-test".into(),
                ..Default::default()
            }
        )
        .is_some());

        let shared = LiveRoute {
            order: Some(vec![
                Candidate {
                    id: "codex".into(),
                    provider: "codex".into(),
                    model: "gpt-6".into(),
                    who: "one@example.com".into(),
                    ..Default::default()
                },
                Candidate {
                    id: "codex".into(),
                    provider: "codex".into(),
                    model: "gpt-6.1".into(),
                    who: "one@example.com".into(),
                    ..Default::default()
                },
                Candidate {
                    id: "codex@two@example.com".into(),
                    provider: "codex".into(),
                    model: "gpt-6".into(),
                    who: "two@example.com".into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let signed_in = selected_candidate(
            &shared,
            &Attempt {
                id: "codex".into(),
                model: "gpt-6.1".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            signed_in.map(|c| (c.provider.as_str(), c.who.as_str())),
            Some(("codex", "one@example.com"))
        );

        assert!(selected_candidate(
            &shared,
            &Attempt {
                id: "codex".into(),
                model: "gpt-other".into(),
                ..Default::default()
            }
        )
        .is_none());
        let conflict = LiveRoute {
            order: Some(vec![
                Candidate {
                    id: "codex".into(),
                    provider: "codex".into(),
                    model: "gpt-6".into(),
                    who: "one@example.com".into(),
                    ..Default::default()
                },
                Candidate {
                    id: "codex".into(),
                    provider: "other".into(),
                    model: "gpt-6".into(),
                    who: "one@example.com".into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        assert!(selected_candidate(
            &conflict,
            &Attempt {
                id: "codex".into(),
                model: "gpt-6".into(),
                ..Default::default()
            }
        )
        .is_none());
    }

    #[test]
    fn route_chain_follows_selected_attempt_only() {
        let route = LiveRoute {
            group: Some(RouteGroup {
                name: "自动".into(),
                subs: vec![
                    RouteSubgroup {
                        id: "sub-a".into(),
                        reference: "ref-a".into(),
                        name: "干活".into(),
                        ..Default::default()
                    },
                    RouteSubgroup {
                        id: "sub-b".into(),
                        reference: "ref-b".into(),
                        name: "deepseek".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            order: Some(vec![
                Candidate {
                    id: "seat".into(),
                    provider: "p".into(),
                    model: "m".into(),
                    who: "a@example.com".into(),
                    via: vec!["ref-a".into()],
                    ..Default::default()
                },
                Candidate {
                    id: "other".into(),
                    provider: "p".into(),
                    model: "m".into(),
                    who: "b@example.com".into(),
                    via: vec!["sub-b".into()],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let attempt = Attempt {
            id: "seat".into(),
            model: "m".into(),
            ..Default::default()
        };
        let candidate = selected_candidate(&route, &attempt).unwrap();
        assert_eq!(
            route_chain(&route, Some(&attempt), Some(candidate)),
            vec!["自动", "干活"]
        );

        let legacy = LiveRoute {
            group: route.group.clone(),
            order: Some(vec![Candidate {
                id: "seat".into(),
                provider: "p".into(),
                model: "m".into(),
                who: "a@example.com".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let candidate = selected_candidate(&legacy, &attempt).unwrap();
        assert_eq!(
            route_chain(&legacy, Some(&attempt), Some(candidate)),
            vec!["自动"]
        );
    }

    #[test]
    fn route_chain_rejects_conflicting_or_unknown_via() {
        let group = Some(RouteGroup {
            name: "自动".into(),
            subs: vec![RouteSubgroup {
                id: "sub-a".into(),
                name: "干活".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let attempt = Attempt {
            id: "seat".into(),
            model: "m".into(),
            ..Default::default()
        };
        let candidate = Candidate {
            id: "seat".into(),
            provider: "p".into(),
            model: "m".into(),
            who: "a@example.com".into(),
            ..Default::default()
        };
        let conflicting = LiveRoute {
            group: group.clone(),
            order: Some(vec![
                Candidate {
                    via: vec!["sub-a".into()],
                    ..candidate.clone()
                },
                Candidate {
                    via: vec!["unknown".into()],
                    ..candidate.clone()
                },
            ]),
            ..Default::default()
        };
        assert_eq!(
            route_chain(&conflicting, Some(&attempt), Some(&candidate)),
            vec!["自动"]
        );
        let unknown = LiveRoute {
            group,
            order: Some(vec![Candidate {
                via: vec!["unknown".into()],
                ..candidate.clone()
            }]),
            ..Default::default()
        };
        assert_eq!(
            route_chain(&unknown, Some(&attempt), Some(&candidate)),
            vec!["自动"]
        );

        assert!(route_chain(&LiveRoute::default(), Some(&attempt), Some(&candidate)).is_empty());
    }

    #[test]
    fn desktop_temporary_fork_is_not_a_root_session_but_usage_is_kept() {
        let now = Local::now();
        let mut ledger = UsageLedger::new(now.date_naive());
        for (id, session) in [(1, "normal"), (2, "helper")] {
            ledger.ingest(
                serde_json::json!({"route_id":id,"t":now.to_rfc3339(),"session":session,
                "agent":"claude-desktop","provider":"fixture","model":"m","status":200,
                "in":2478,"out":27,"ms":2276})
                .to_string()
                .as_bytes(),
            );
        }
        let helper = LiveRoute {
            id: 2,
            session: "helper".into(),
            agent: "claude-desktop".into(),
            folder: "C:\\Temp\\ccd-session-secrets\\fork-fixture".into(),
            ..Default::default()
        };
        assert!(desktop_auxiliary(&helper));
        assert!(!desktop_auxiliary(&LiveRoute {
            folder: "project/fork-fixture".into(),
            ..helper.clone()
        }));
        assert!(!desktop_auxiliary(&LiveRoute {
            agent: "codex".into(),
            ..helper.clone()
        }));
        assert!(!desktop_auxiliary(&LiveRoute {
            subagent_id: "explicit-child".into(),
            ..helper.clone()
        }));
        let mut live = LiveState::default();
        live.update(TraceUpdate {
            pid: 1,
            seq: 1,
            ids: vec![2],
            routes: vec![helper],
        });
        live.activity.active.push(Active {
            id: 1,
            route: 2,
            session: "helper".into(),
            agent: "claude-desktop".into(),
            started: now.to_rfc3339(),
            ..Default::default()
        });
        let mut view = ledger.snapshot("h", "ready", None);
        let daily = view.daily.clone();
        live.apply(&mut view);
        assert_eq!(
            view.sessions
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["normal"]
        );
        assert_eq!(view.daily, daily);

        live.update(TraceUpdate {
            pid: 2,
            seq: 0,
            ..Default::default()
        });
        let mut view = ledger.snapshot("h", "ready", None);
        live.apply(&mut view);
        assert_eq!(view.sessions.len(), 1);
        assert_eq!(view.sessions[0].id, "normal");
        assert_eq!(view.daily.requests, 2);
    }

    #[test]
    fn nested_route_chain_preserves_order_and_common_prefix() {
        let candidate = Candidate {
            id: "seat".into(),
            provider: "p".into(),
            model: "m".into(),
            who: "fixture@example.com".into(),
            via: vec!["worker".into(), "group/gpt".into()],
            ..Default::default()
        };
        let attempt = Attempt {
            id: "seat".into(),
            model: "m".into(),
            picked: true,
            done: true,
            ..Default::default()
        };
        let mut route = LiveRoute {
            group: Some(RouteGroup {
                name: "自动".into(),
                subs: vec![
                    RouteSubgroup {
                        id: "worker".into(),
                        name: "干活".into(),
                        ..Default::default()
                    },
                    RouteSubgroup {
                        id: "gpt".into(),
                        reference: "group/gpt".into(),
                        name: "GPT重置狂欢".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            order: Some(vec![candidate.clone()]),
            tries: Some(vec![attempt.clone()]),
            ..Default::default()
        };
        assert_eq!(
            route_chain(&route, Some(&attempt), Some(&candidate)),
            vec!["自动", "干活", "GPT重置狂欢"]
        );
        assert_eq!(trace_chain(&route), vec!["自动", "干活", "GPT重置狂欢"]);
        route.order.as_mut().unwrap().push(Candidate {
            via: vec!["worker".into()],
            ..candidate.clone()
        });
        assert_eq!(trace_chain(&route), vec!["自动", "干活"]);

        route.order.as_mut().unwrap().push(Candidate {
            via: Vec::new(),
            ..candidate
        });
        assert_eq!(trace_chain(&route), vec!["自动"]);
        route.tries = None;
        assert_eq!(trace_chain(&route), vec!["自动"]);
    }

    #[test]
    fn route_chain_distinguishes_fixed_members_of_the_same_model() {
        let mut route: LiveRoute = serde_json::from_value(serde_json::json!({
            "id":1,
            "group":{"name":"自动","subs":[{"id":"worker","name":"干活"},{"id":"nano","name":"高速"}]},
            "order":[
                {"id":"zcode","provider":"zcode","model":"GLM-5.3-Flash","who":"fixture","via":["worker"],"fixed":"max"},
                {"id":"zcode","provider":"zcode","model":"GLM-5.3-Flash","who":"fixture","via":["nano"]}
            ],
            "tries":[{"id":"zcode","model":"GLM-5.3-Flash","effort":"high","picked":true,"done":true}]
        })).unwrap();
        assert_eq!(trace_chain(&route), vec!["自动", "高速"]);
        route.tries.as_mut().unwrap()[0].fixed = "max".into();
        assert_eq!(trace_chain(&route), vec!["自动", "干活"]);
        route.tries.as_mut().unwrap()[0].fixed = "xhigh".into();
        assert_eq!(
            trace_chain(&route),
            vec!["自动"],
            "没有匹配成员时不借用另一条路径"
        );
        route.tries.as_mut().unwrap()[0].fixed.clear();
        let duplicate = Candidate {
            via: Vec::new(),
            ..route.order.as_ref().unwrap()[1].clone()
        };
        route.order.as_mut().unwrap().push(duplicate);
        assert_eq!(
            trace_chain(&route),
            vec!["自动"],
            "固定强度相同而路径仍歧义时保留共同前缀"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_desktop_roots_include_application_support() {
        let base = crate::paths::directories_base().join("Library/Application Support");
        let roots = desktop_roots();
        assert!(roots.contains(&base.join("Claude")));
        assert!(roots.contains(&base.join("Claude-3p")));
    }

    #[test]
    fn active_card_updated_at_tracks_elapsed_time() {
        let now = Local::now();
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 1,
            session: "alpha".into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            ms: 3_200,
            phase: "upstream".into(),
            route: 10,
            ..Active::default()
        });
        live.routes.insert(
            10,
            LiveRoute {
                id: 10,
                session: "alpha".into(),
                ..LiveRoute::default()
            },
        );
        let ledger = UsageLedger::new(now.date_naive());
        let mut view = ledger.snapshot("h", "ready", None);
        live.apply(&mut view);
        let card = &view.sessions[0].routes[0];
        assert_eq!(card.updated_at, updated_at(now.into(), 3_200));
        assert!(card.updated_at.as_deref().unwrap().ends_with('Z'));
        assert_eq!(card.time.len(), 8);

        assert!(card.route_groups.is_empty());
    }

    #[test]
    fn active_card_handles_extreme_elapsed_time_and_recovers() {
        let now = Local::now();
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 1,
            session: "alpha".into(),
            agent: "test".into(),
            started: now.to_rfc3339(),
            ms: u64::MAX,
            phase: "upstream".into(),
            route: 10,
            ..Active::default()
        });
        live.routes.insert(
            10,
            LiveRoute {
                id: 10,
                session: "alpha".into(),
                ..LiveRoute::default()
            },
        );
        let ledger = UsageLedger::new(now.date_naive());
        for elapsed in [u64::MAX, i64::MAX as u64, 0, 3_200] {
            live.activity.active[0].ms = elapsed;
            let mut view = ledger.snapshot("h", "ready", None);
            live.apply(&mut view);
            let timestamp = &view.sessions[0].routes[0].updated_at;
            if elapsed > i64::MAX as u64 / 2 {
                assert!(timestamp.is_none(), "超出日期范围时省略更新时间");
            } else {
                assert!(timestamp
                    .as_deref()
                    .is_some_and(|value| DateTime::parse_from_rfc3339(value).is_ok()));
            }
        }
    }

    #[test]
    fn active_elapsed_time_rejects_negative_and_non_numeric_values() {
        for ms in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("100"),
            serde_json::Value::Null,
        ] {
            let payload = serde_json::json!({"id":1, "agent":"test", "started":"2026-11-06T00:00:00Z", "ms":ms});
            assert!(serde_json::from_value::<Active>(payload).is_err());
        }
    }

    #[test]
    fn history_whitelist_keeps_rule_summary_and_terminal_fields() {
        let now = Local::now();
        let payload = serde_json::json!({
            "id": 31, "seq": 1, "time": now.to_rfc3339(), "session": "alpha", "agent": "test",
            "model": "gpt-test", "provider": "codex", "status": 200, "served": "served-x", "done": true,
            "rule": {"n": 2, "use": "group/worker", "when": ["tokens > 1000"], "held": true, "pick": "xhigh", "future": [1]},
            "tries": [{"id": "seat", "model": "gpt-test", "effort": "high", "start": now.to_rfc3339(),
                        "done": true, "status": 200, "served": "served-try", "firstText": 400}]
        });
        let route: LiveRoute = serde_json::from_value(payload).unwrap();
        let rule = route.rule.as_ref().unwrap();
        assert_eq!(rule.use_target, "group/worker");
        assert_eq!(rule.pick, "xhigh");
        assert_eq!(route.status, Some(200));
        assert_eq!(route.served, "served-x");
        let attempt = route.tries.as_deref().unwrap().last().unwrap();
        assert_eq!(attempt.served, "served-try");

        let mut live = LiveState::default();
        live.routes.insert(31, route);
        let scope = live.history_scope("alpha", None);
        assert_eq!(scope.routes.len(), 1);
        let summary = &scope.routes[0];
        assert_eq!(summary.served, "served-try");
        assert_eq!(summary.phase, "awaiting_usage");
        assert_eq!(summary.rule_target.as_deref(), Some("group/worker"));
        assert_eq!(summary.rule_effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn history_scope_filters_family_child_and_phase() {
        let now = Local::now();
        let mut live = LiveState::default();
        live.aliases.insert("h1".into(), "cur".into());
        live.aliases.insert("h2".into(), "cur".into());
        live.aliases.insert("other".into(), "nope".into());
        let rfc = |ms_ago: i64| (now - chrono::Duration::milliseconds(ms_ago)).to_rfc3339();
        let base = |id: i64, session: &str| LiveRoute {
            id,
            session: session.into(),
            time: Some(rfc(1_000)),
            tries: Some(vec![Attempt {
                id: "seat".into(),
                model: "gpt-test".into(),
                ..Attempt::default()
            }]),
            ..LiveRoute::default()
        };

        live.routes.insert(1, base(1, "cur"));
        live.activity.active.push(Active {
            id: 11,
            session: "cur".into(),
            agent: "test".into(),
            started: rfc(1_000),
            ms: 2_000,
            phase: "upstream".into(),
            route: 1,
            ..Active::default()
        });

        let mut child = base(2, "h1");
        child.subagent_id = "c1".into();
        live.routes.insert(2, child);

        let mut routing = base(3, "cur");
        routing.kind = "routing".into();
        live.routes.insert(3, routing);

        let mut auxiliary = base(4, "aux-s");
        auxiliary.agent = "claude-desktop".into();
        auxiliary.folder = "C:/x/ccd-session-secrets/fork-1".into();
        live.routes.insert(4, auxiliary);

        live.routes.insert(5, base(5, "h2"));
        live.activity.active.push(Active {
            id: 15,
            session: "h2".into(),
            agent: "test".into(),
            started: rfc(1_000),
            ms: 100,
            phase: "slot".into(),
            route: 5,
            ..Active::default()
        });

        let mut stale = base(6, "cur");
        stale.done = true;
        stale.time = Some(rfc(11 * 60_000));
        live.routes.insert(6, stale);

        let mut settling = base(7, "cur");
        settling.done = true;
        settling.time = Some(rfc(5 * 60_000));
        live.routes.insert(7, settling);

        live.activity.active.push(Active {
            id: 18,
            session: "stranger".into(),
            agent: "test".into(),
            started: rfc(1_000),
            ms: 100,
            phase: "upstream".into(),
            route: 99,
            ..Active::default()
        });

        let scope = live.history_scope("h1", None);
        assert_eq!(
            scope.family,
            ["h1", "cur", "h2"]
                .iter()
                .map(|id| id.to_string())
                .collect::<std::collections::HashSet<_>>()
        );
        let root_ids: Vec<i64> = scope.routes.iter().map(|route| route.route_id).collect();

        assert_eq!(
            root_ids,
            vec![7, 6, 5, 1],
            "根履历只含家族内的根请求，剔除子/分类器/辅助"
        );
        assert_eq!(
            scope.routes.iter().find(|r| r.route_id == 7).unwrap().phase,
            "awaiting_usage"
        );
        assert!(
            scope
                .routes
                .iter()
                .find(|r| r.route_id == 7)
                .unwrap()
                .eligible_overlay
        );
        assert!(
            !scope
                .routes
                .iter()
                .find(|r| r.route_id == 6)
                .unwrap()
                .eligible_overlay
        );
        assert_eq!(
            scope.routes.iter().find(|r| r.route_id == 1).unwrap().phase,
            "running"
        );

        let child_scope = live.history_scope("h1", Some("c1"));
        assert_eq!(child_scope.routes.len(), 1);
        assert_eq!(child_scope.routes[0].subagent, "c1");
        assert_eq!(child_scope.routes[0].route_id, 2);
        assert!(
            !child_scope.routes[0].eligible_overlay,
            "无活跃证据的 trace 不生成运行行"
        );
        assert!(live.history_scope("cur", Some("c1")).routes.is_empty());

        let waiting = live.history_scope("h2", None);
        assert_eq!(
            waiting
                .routes
                .iter()
                .find(|route| route.route_id == 5)
                .unwrap()
                .phase,
            "waiting"
        );
    }

    #[test]
    fn turn_history_accumulates_filters_and_clears() {
        let now = Local::now();
        let mut live = LiveState::default();
        let route = |id: i64, session: &str, sub: &str, kind: &str, turn: Option<i64>| LiveRoute {
            id,
            session: session.into(),
            subagent_id: sub.into(),
            kind: kind.into(),
            time: Some(now.to_rfc3339()),
            rule: Some(TraceRule {
                turn,
                ..TraceRule::default()
            }),
            ..LiveRoute::default()
        };
        live.update(TraceUpdate {
            seq: 1,
            pid: 7,
            ids: vec![1, 2, 3, 4, 5],
            routes: vec![
                route(1, "s1", "", "", Some(3)),
                route(2, "s1", "", "title_generation", Some(1)),
                route(3, "s1", "c1", "", Some(1)),
                route(4, "s2", "", "", Some(1)),
                route(5, "s1", "", "", None),
            ],
        });
        let root = live.history_scope("s1", None);
        assert_eq!(root.turns.len(), 1);
        assert_eq!(root.turns[&1].turn, 3);
        assert_eq!(root.turns[&1].time_ms, now.timestamp_millis());
        let child = live.history_scope("s1", Some("c1"));
        assert_eq!(child.turns.len(), 1);
        assert_eq!(child.turns[&3].turn, 1);
        assert!(live
            .history_scope("s2", None)
            .turns
            .iter()
            .all(|(id, _)| *id != 1));

        live.update(TraceUpdate {
            seq: 1,
            pid: 8,
            ids: vec![],
            routes: vec![],
        });
        assert!(live.history_scope("s1", None).turns.is_empty());
    }

    #[test]
    fn turn_history_recognizes_waits_and_grown_continuations() {
        let mut live = LiveState::default();
        let rules = [
            serde_json::json!({"turn": 1}),
            serde_json::json!({"turn": 1, "held": true}),
            serde_json::json!({"turn": 1, "waits": true}),
            serde_json::json!({"turn": 1, "grown": true}),
            serde_json::json!({"turn": 1, "compact": true, "waits": true}),
        ];
        let routes: Vec<LiveRoute> = rules
            .into_iter()
            .enumerate()
            .map(|(index, rule)| {
                serde_json::from_value(serde_json::json!({
                    "id": index + 1, "session": "s1",
                    "time": "2026-10-25T12:00:00+08:00", "rule": rule,
                }))
                .unwrap()
            })
            .collect();
        live.update(TraceUpdate {
            pid: 7,
            seq: 1,
            ids: vec![1, 2, 3, 4, 5],
            routes,
        });
        let scope = live.history_scope("s1", None);
        assert_eq!(scope.turns.len(), 4, "压缩调用仍不参与折叠");
        assert!(!scope.turns[&1].held, "无续行标记的请求是开口");
        for id in [2, 3, 4] {
            assert!(scope.turns[&id].held, "held、waits、grown 均是同轮续行");
        }
    }

    #[test]
    fn decision_view_uses_trace_evidence_and_ignores_unrelated_sessions() {
        let mut live = LiveState::default();
        let route: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 101, "session": "s1", "time": "2026-10-27T12:00:00+08:00",
            "group": {"name": "自动", "subs": [{"id": "worker", "name": "干活"}]},
            "order": [{"id": "seat", "provider": "test", "who": "fixture", "model": "m2", "via": ["worker"]}],
            "rule": {"turn": 2, "use": "group/worker", "pick": "high",
                "classified": {"by": "other/classifier", "intent": "编码", "sure": 0.8,
                    "intents": ["PRIVATE"], "error": "PRIVATE"}, "when": ["PRIVATE"]},
            "nested": [{"group": "worker", "name": "干活", "rule": {"turn": 2, "waits": true}}],
            "tries": [{"id": "old", "model": "m1", "done": true, "status": 503},
                {"id": "seat", "model": "m2", "effort": "high", "done": false}]
        })).unwrap();
        live.update(TraceUpdate {
            pid: 7,
            seq: 1,
            ids: vec![101],
            routes: vec![route.clone()],
        });
        live.activity.active.push(Active {
            id: 20,
            session: "s1".into(),
            agent: "test".into(),
            started: "2026-10-27T12:00:00+08:00".into(),
            route: 101,
            ..Active::default()
        });
        let mut snapshot = crate::usage::UsageLedger::new(Local::now().date_naive())
            .snapshot("local", "ready", None);
        live.apply(&mut snapshot);
        assert_eq!(snapshot.decisions.len(), 1);
        let decision = &snapshot.decisions[0];
        assert!(decision.active);
        assert_eq!(
            decision.rules[0].classifier.as_deref(),
            Some("other/classifier")
        );
        assert_eq!(decision.rules[0].intent.as_deref(), Some("编码"));
        assert_eq!(decision.rules[1].state, "missing");
        assert_eq!(decision.route_groups, vec!["自动", "干活"]);
        assert_eq!(decision.attempts[0].state, "failed");
        assert_eq!(decision.attempts[1].state, "running");
        assert!(!serde_json::to_string(decision).unwrap().contains("PRIVATE"));
        live.activity.active[0].session = "other".into();
        let mut conflicting = crate::usage::UsageLedger::new(Local::now().date_naive())
            .snapshot("local", "ready", None);
        live.apply(&mut conflicting);
        assert!(conflicting.decisions.is_empty(), "身份冲突不归到错误会话");
        let mut completed = route;
        completed.done = true;
        completed.status = Some(200);
        live.update(TraceUpdate {
            pid: 7,
            seq: 2,
            ids: vec![101],
            routes: vec![completed],
        });
        live.activity.active.clear();
        let mut snapshot = crate::usage::UsageLedger::new(Local::now().date_naive())
            .snapshot("local", "ready", None);
        live.apply(&mut snapshot);
        assert!(!snapshot.decisions[0].active);
        assert_eq!(snapshot.decisions[0].state, "success");
    }

    #[test]
    fn decision_turn_identity_isolates_scope_and_tracks_continuations() {
        let mut live = LiveState {
            pid: 7,
            ..LiveState::default()
        };
        let mut route: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 1, "session": "s1", "group": {"id": "auto", "name": "自动"},
            "rule": {"turn": 3, "classified": {"by": "typesafe/jev-latest", "ms": 224}}
        }))
        .unwrap();
        let opening = live.decision_view(&route, &Active::default(), "s1");
        assert_eq!(opening.user_turn, Some(3));
        assert!(!opening.continuation);
        route.id = 2;
        route.rule.as_mut().unwrap().held = true;
        let followup = live.decision_view(&route, &Active::default(), "s1");
        assert_eq!(opening.turn_key, followup.turn_key);
        assert!(followup.continuation);
        route.subagent_id = "child".into();
        assert_ne!(
            opening.turn_key,
            live.decision_view(&route, &Active::default(), "s1")
                .turn_key
        );
        route.subagent_id.clear();
        route.rule.as_mut().unwrap().turn = Some(4);
        assert_ne!(
            opening.turn_key,
            live.decision_view(&route, &Active::default(), "s1")
                .turn_key
        );
        route.rule.as_mut().unwrap().turn = None;
        assert!(live
            .decision_view(&route, &Active::default(), "s1")
            .turn_key
            .is_none());
        route.rule.as_mut().unwrap().turn = Some(3);
        live.pid = 8;
        assert_ne!(
            opening.turn_key,
            live.decision_view(&route, &Active::default(), "s1")
                .turn_key
        );
    }

    #[test]
    fn decision_timing_keeps_missing_cache_and_reuse_distinct() {
        for (record, duration, cached) in [
            (
                serde_json::json!({"classified": {"by": "typesafe/jev-latest", "ms": 224}}),
                Some(224),
                false,
            ),
            (
                serde_json::json!({"classified": {"by": "typesafe/jev-latest", "ms": 1220}}),
                Some(1220),
                false,
            ),
            (
                serde_json::json!({"classified": {"ms": 0, "cached": true}}),
                Some(0),
                true,
            ),
            (serde_json::json!({"classified": {"ms": -1}}), None, false),
            (
                serde_json::json!({"classified": {"by": "typesafe/jev-latest"}}),
                None,
                false,
            ),
            (
                serde_json::json!({"held": true, "classified": {"ms": 224, "cached": true}}),
                None,
                false,
            ),
            (
                serde_json::json!({"waits": true, "classified": {"ms": 224}}),
                None,
                false,
            ),
            (
                serde_json::json!({"grown": true, "classified": {"ms": 2100}}),
                Some(2100),
                false,
            ),
        ] {
            let rule: TraceRule = serde_json::from_value(record).unwrap();
            let view = decision_rule("自动", &rule);
            assert_eq!((view.duration_ms, view.cached), (duration, cached));
            let serialized = serde_json::to_value(view).unwrap();
            assert_eq!(serialized["durationMs"], serde_json::json!(duration));
        }
    }

    #[test]
    fn decision_stages_keep_rule_detail_and_source_order() {
        let route: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 7,
            "group": {"id": "root", "ref": "group/auto", "name": "自动", "routing": "order",
                "subs": [
                    {"id": "worker", "ref": "group/worker", "name": "干活", "routing": "rotate", "in": "root"},
                    {"id": "later", "ref": "group/later", "name": "收尾", "routing": "usage", "in": "root"},
                    {"id": "nameless", "name": "干活", "in": "root"}
                ]},
            "rule": {"n": 5, "turn": 7, "use": "group/worker", "pick": "high", "unready": true,
                "instead": "group/later", "classified": {"by": "fixture/classifier", "intent": "编码"}},
            "nested": [
                {"group": "worker", "name": "同名干扰", "rule": {"n": 1, "turn": 7, "held": true}},
                {"group": "later", "name": "同名干扰", "rule": {"n": 0, "turn": 7, "waits": true}},
                {"name": "干活", "rule": {"n": 9, "turn": 7}}
            ]
        })).unwrap();
        let stages = decision_stages(&route);
        assert_eq!(
            stages
                .iter()
                .map(|stage| stage.key.as_str())
                .collect::<Vec<_>>(),
            vec![
                "root",
                "nested:0:worker:group/worker",
                "nested:1:later:group/later"
            ]
        );
        let root = &stages[0];
        assert_eq!(
            (
                root.group.id.as_deref(),
                root.group.reference.as_deref(),
                root.group.routing.as_deref()
            ),
            (Some("root"), Some("group/auto"), Some("order"))
        );
        let rule = root.rule.as_ref().unwrap();
        assert_eq!(
            (rule.n, rule.turn, rule.unready, rule.instead.as_deref()),
            (Some(5), Some(7), true, Some("group/later"))
        );
        assert_eq!(rule.state, "classified");
        assert_eq!(stages[1].group.name, "干活");
        assert_eq!(stages[1].group.routing.as_deref(), Some("rotate"));
        assert!(stages[1].confirmed, "in 指向根组，父子有证据");
        assert_eq!(stages[1].rule.as_ref().unwrap().state, "held");

        assert!(!stages[2].confirmed);
        assert_eq!(stages[2].group.name, "收尾");
        assert_eq!(stages[2].rule.as_ref().unwrap().n, Some(0));
        assert_eq!(stages[2].rule.as_ref().unwrap().state, "missing");
        assert!(stages.iter().all(|stage| stage.context == "recorded"));

        let missing: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 71, "group": {"name": "自动"}, "rule": {"turn": 7}
        }))
        .unwrap();
        assert_eq!(decision_stages(&missing)[0].rule.as_ref().unwrap().n, None);
    }

    #[test]
    fn decision_attempts_keep_distinct_chains_without_dropping_blank_models() {
        let route: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 8,
            "group": {"id": "root", "name": "自动", "routing": "order", "subs": [
                {"id": "worker", "name": "干活", "routing": "rotate", "in": "root"},
                {"id": "fast", "name": "高速", "routing": "usage", "in": "root"}
            ]},
            "order": [
                {"id": "first", "provider": "fixture", "who": "one", "model": "m1", "via": ["worker"]},
                {"id": "second", "provider": "fixture", "who": "two", "model": "m2", "via": ["fast"]}
            ],
            "tries": [
                {"id": "first", "model": "m1", "effort": "high", "done": true, "status": 503},
                {"id": "second", "model": "", "done": false}
            ]
        })).unwrap();
        let live = LiveState::default();
        let decision = live.decision_view(&route, &Active::default(), "s1");
        assert_eq!(decision.attempts.len(), 2);
        assert_eq!(decision.attempts[0].ordinal, 1);
        assert_eq!(
            decision.attempts[0]
                .group_chain
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            vec!["自动", "干活"]
        );
        assert!(!decision.attempts[0].path_incomplete);
        assert_eq!(decision.attempts[1].ordinal, 2);
        assert!(
            decision.attempts[1].model.is_empty(),
            "模型未记录的尝试不跳过"
        );
        assert_eq!(
            decision.attempts[1]
                .group_chain
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            vec!["自动", "高速"]
        );
        assert_eq!(decision.attempts[1].state, "running");
    }

    #[test]
    fn decision_chain_rejects_ambiguous_names_and_broken_parents() {
        let route: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 9,
            "group": {"id": "root", "name": "自动", "subs": [
                {"id": "worker-a", "name": "干活", "in": "root"},
                {"id": "worker-b", "name": "干活", "in": "root"},
                {"id": "child", "name": "深层", "in": "worker-a"},
                {"id": "stray", "name": "错挂", "in": "other"}
            ]},
            "order": [{"id": "seat", "provider": "fixture", "who": "one", "model": "m",
                "via": ["worker-a", "child", "stray", "missing"]}],
            "tries": [{"id": "seat", "model": "m", "done": false}]
        }))
        .unwrap();
        let (chain, incomplete) =
            decision_attempt_chain(&route, route.tries.as_ref().unwrap().last().unwrap());
        assert_eq!(
            chain
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            vec!["自动", "干活", "深层"]
        );
        assert!(incomplete, "父子错误与未知层级之后的路径不确认");
        let ambiguous: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 10,
            "group": {"id": "root", "name": "自动", "subs": [
                {"id": "worker-a", "ref": "shared", "name": "甲", "in": "root"},
                {"id": "worker-b", "ref": "shared", "name": "乙", "in": "root"}
            ]},
            "order": [{"id": "seat", "provider": "fixture", "who": "one", "model": "m", "via": ["shared"]}],
            "tries": [{"id": "seat", "model": "m"}]
        })).unwrap();
        let (chain, incomplete) = decision_attempt_chain(
            &ambiguous,
            ambiguous.tries.as_ref().unwrap().last().unwrap(),
        );
        assert_eq!(
            chain.len(),
            1,
            "同一 ref 指向两个子组时不按同名或同 ref 猜测"
        );
        assert!(incomplete);

        let unknown: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 12, "group": {"id": "root", "name": "自动"},
            "order": [
                {"id": "seat", "provider": "a", "who": "one", "model": "m"},
                {"id": "seat", "provider": "b", "who": "two", "model": "m"}
            ],
            "tries": [{"id": "seat", "model": "m"}]
        }))
        .unwrap();
        let (chain, incomplete) =
            decision_attempt_chain(&unknown, unknown.tries.as_ref().unwrap().last().unwrap());
        assert_eq!(chain.len(), 1);
        assert!(incomplete, "候选身份冲突时不能把入口组当成完整路径");

        let forked: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 13, "group": {"id": "root", "name": "自动", "subs": [
                {"id": "worker", "name": "干活", "in": "root"},
                {"id": "left", "name": "甲", "in": "worker"},
                {"id": "right", "name": "乙", "in": "worker"}
            ]},
            "order": [
                {"id": "seat", "provider": "fixture", "who": "one", "model": "m", "via": ["worker", "left"]},
                {"id": "seat", "provider": "fixture", "who": "one", "model": "m", "via": ["worker", "right"]}
            ],
            "tries": [{"id": "seat", "model": "m"}]
        })).unwrap();
        let (chain, incomplete) =
            decision_attempt_chain(&forked, forked.tries.as_ref().unwrap().last().unwrap());
        assert_eq!(
            chain
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            vec!["自动", "干活"]
        );
        assert!(incomplete, "公共前缀被截短后必须标路径不完整");

        let unlinked: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 14, "group": {"id": "root", "name": "自动", "subs": [
                {"id": "worker", "name": "干活"}
            ]},
            "order": [{"id": "seat", "provider": "fixture", "who": "one", "model": "m", "via": ["worker"]}],
            "tries": [{"id": "seat", "model": "m"}]
        })).unwrap();
        let (chain, incomplete) =
            decision_attempt_chain(&unlinked, unlinked.tries.as_ref().unwrap().last().unwrap());
        assert_eq!(chain.len(), 1);
        assert!(incomplete, "缺 in 不能当成已确认的父子关系");
    }

    #[test]
    fn candidate_plan_truncates_and_keeps_account_identity_private() {
        let order: Vec<_> = (0..15)
            .map(|index| {
                serde_json::json!({
                    "id": format!("account-{index}"), "provider": format!("provider-{index}"),
                    "who": format!("user-{index}@example.com"), "model": format!("model-{index}"),
                    "fixed": "max", "routing": "rotate", "name": "PRIVATE-ACCOUNT"
                })
            })
            .collect();
        let route: LiveRoute = serde_json::from_value(serde_json::json!({
            "id": 11, "session": "s1", "group": {"name": "自动", "routing": "custom-secret"},
            "rule": {"n": 1, "turn": 1, "when": ["PRIVATE"], "classified": {"error": "PRIVATE"}},
            "order": order,
            "tries": [{"id": "account-0", "model": "model-0", "fixed": "max", "done": false}]
        }))
        .unwrap();
        let mut live = LiveState::default();
        live.activity.active.push(Active {
            id: 1,
            session: "s1".into(),
            agent: "test".into(),
            started: "2026-10-27T12:00:00+08:00".into(),
            phase: "mystery".into(),
            route: 11,
            ..Active::default()
        });
        live.routes.insert(11, route);
        let mut snapshot = crate::usage::UsageLedger::new(Local::now().date_naive())
            .snapshot("local", "ready", None);
        live.apply(&mut snapshot);
        let decision = &snapshot.decisions[0];
        let plan = decision.candidate_plan.as_ref().unwrap();
        assert_eq!((plan.items.len(), plan.total, plan.omitted), (12, 15, 3));
        assert_eq!(plan.items[0].model, "model-0");
        assert_eq!(plan.items[11].ordinal, 12);
        assert_eq!(decision.phase.as_deref(), Some("unknown"));
        assert_eq!(
            decision.stages[0].group.routing, None,
            "未知策略字符串不外发"
        );
        let json = serde_json::to_string(decision).unwrap();
        for secret in [
            "account-0",
            "provider-0",
            "user-0@example.com",
            "PRIVATE",
            "custom-secret",
        ] {
            assert!(!json.contains(secret), "{secret} 不得进入判定区");
        }
    }

    #[test]
    fn turn_history_evicts_oldest_beyond_cap() {
        let now = Local::now();
        let mut live = LiveState::default();
        for batch in 0..=(TURN_HISTORY_CAP / 500) {
            let routes: Vec<LiveRoute> = (0..500)
                .map(|index| LiveRoute {
                    id: (batch * 500 + index) as i64 + 1,
                    session: "s1".into(),
                    time: Some(now.to_rfc3339()),
                    rule: Some(TraceRule {
                        turn: Some(1),
                        ..TraceRule::default()
                    }),
                    ..LiveRoute::default()
                })
                .collect();
            let ids: Vec<i64> = routes.iter().map(|route| route.id).collect();
            live.update(TraceUpdate {
                seq: 1,
                pid: 7,
                ids,
                routes,
            });
        }
        assert_eq!(live.turn_history.len(), TURN_HISTORY_CAP);
        assert!(!live.turn_history.contains_key(&1), "最旧条目已淘汰");
        assert!(live
            .turn_history
            .contains_key(&(live.turn_history.len() as i64)));
    }
}
