use crate::agy::AgyPricing;
use crate::live::{HistoryScope, LiveHistoryRoute, TurnRecord};
use crate::usage::{
    is_continuation_stop, is_terminal_stop, parse_history_line_filtered, FilteredHistoryLine,
    HistoryLineFilter, RawHistoryRecord, MAX_TASK_DURATION_MS, TASK_IDLE_GAP_MS, TASK_TOOL_GAP_MS,
};
#[cfg(test)]
use chrono::Local;
use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 200;

pub const DAY_WINDOW: i64 = 7;

pub const MAX_SCAN_BYTES: u64 = 4 * 1024 * 1024;

pub const MIN_SCAN_BYTES: u64 = 1024 * 1024;
pub const MAX_CONFIGURABLE_SCAN_BYTES: u64 = 64 * 1024 * 1024;

const MAX_LINE_BYTES: usize = 64 * 1024;
const CHUNK_SIZE: usize = 64 * 1024;

const MAX_DISCARD_BYTES: u64 = 1024 * 1024;

const MATCH_TOLERANCE_MS: i64 = 1_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
pub struct RouteHistoryRow {
    pub id: String,

    pub session: String,
    pub subagent: Option<String>,
    pub route_id: Option<i64>,

    pub timestamp: i64,

    pub model: String,
    pub served: Option<String>,
    pub effort: String,
    pub provider: String,
    pub account: String,

    pub tokens: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,

    pub tokens_per_second: Option<f64>,
    pub status: Option<u16>,

    pub outcome: String,
    pub tries: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_groups: Vec<String>,
    pub rule_target: Option<String>,
    pub rule_effort: Option<String>,

    pub rule_intent: Option<String>,

    pub rule_sure: Option<f64>,

    pub rule_after: Option<String>,

    pub rule_fallback: Option<String>,

    pub turn: Option<i64>,

    #[serde(skip)]
    pub turn_held: bool,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_ms: Option<f64>,
    /// 单次请求总耗时（毫秒，日志 ms 字段）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    /// 单次请求估算费用（USD）；按本地定价目录计算，未收录时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip)]
    pub stop: String,
    #[serde(skip)]
    pub turn_start_ms: Option<i64>,
    #[serde(skip)]
    pub local_source: bool,
    #[serde(skip)]
    pub timestamp_is_end: bool,
}

impl RouteHistoryRow {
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
            (self.timestamp.saturating_sub(dur), self.timestamp)
        } else {
            (self.timestamp, self.timestamp.saturating_add(dur))
        }
    }

    fn start_timestamp_ms(&self) -> i64 {
        self.interval_ms().0
    }

    fn end_timestamp_ms(&self) -> i64 {
        self.interval_ms().1
    }
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
pub struct RouteHistoryGroup {
    pub id: String,

    pub turn: Option<i64>,

    pub count: usize,

    pub timestamp: i64,

    pub rule_intent: Option<String>,
    pub rule_sure: Option<f64>,

    pub intent_source: String,

    pub rule_target: Option<String>,
    pub route_groups: Vec<String>,

    pub models: Vec<String>,
    pub efforts: Vec<String>,

    pub tokens: Option<u64>,

    pub tokens_per_second: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub cost_priced: usize,
    pub outcome: String,

    pub requests: Vec<RouteHistoryRow>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
pub struct RouteHistoryData {
    pub session: String,
    pub subagent: Option<String>,
    pub start_date: String,
    pub end_date: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_start_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_end_date: Option<String>,

    #[serde(default)]
    pub scan_budget_bytes: u64,
    pub bytes_scanned: u64,
    pub byte_limited: bool,
    pub row_limited: bool,

    pub group_limited: bool,
    pub groups: Vec<RouteHistoryGroup>,
    pub rows: Vec<RouteHistoryRow>,
    pub warnings: Vec<String>,
}

fn outcome_of(status: Option<u16>) -> &'static str {
    match status {
        Some(status) if (200..300).contains(&status) => "success",
        Some(499) => "cancelled",
        Some(_) => "failed",
        None => "unknown",
    }
}

fn tokens_of(record: &RawHistoryRecord) -> Option<u64> {
    let (input, output) = (record.input?, record.output?);
    Some(
        input
            .saturating_add(output)
            .saturating_add(record.cache_read.unwrap_or(0)),
    )
}

fn tps_of(record: &RawHistoryRecord) -> Option<f64> {
    if outcome_of(record.status) != "success" {
        return None;
    }
    let generation = record
        .duration_ms
        .zip(record.ttft_ms)
        .map(|(ms, ttft)| ms - ttft)
        .filter(|ms| *ms > 0.0)?;
    Some(record.output? as f64 * 1000.0 / generation)
}

fn generation_of(record: &RawHistoryRecord) -> Option<f64> {
    if outcome_of(record.status) != "success" {
        return None;
    }
    record
        .duration_ms
        .zip(record.ttft_ms)
        .map(|(ms, ttft)| ms - ttft)
        .filter(|ms| *ms > 0.0)
}

fn completed_row(record: RawHistoryRecord, pricing: Option<&AgyPricing>) -> RouteHistoryRow {
    let tokens = tokens_of(&record);
    let tokens_per_second = tps_of(&record);
    let generation_ms = generation_of(&record);
    let cost = pricing.and_then(|p| {
        let inp = record.input?;
        let out = record.output?;
        let cache = record.cache_read.unwrap_or(0);
        let served = record.served.as_deref().filter(|s| !s.is_empty());
        served
            .and_then(|name| p.price(name, inp, out, cache))
            .or_else(|| p.price(&record.model, inp, out, cache))
    });
    RouteHistoryRow {
        id: record.identity.clone(),
        session: record.session.clone(),
        subagent: (!record.subagent.is_empty()).then(|| record.subagent.clone()),
        route_id: record.route_id,
        timestamp: record.timestamp_ms,
        model: record.model.clone(),
        served: record.served.clone(),
        effort: record.effort.clone(),
        provider: record.provider.clone(),
        account: record.account.clone(),
        tokens,
        input: record.input,
        output: record.output,
        cache_read: record.cache_read,
        tokens_per_second,
        status: record.status,
        outcome: outcome_of(record.status).into(),
        tries: record.tries,
        route_groups: Vec::new(),
        rule_target: None,
        rule_effort: None,
        rule_intent: None,
        rule_sure: None,
        rule_after: None,
        rule_fallback: None,
        turn: record.turn,
        turn_held: false,
        generation_ms,
        duration_ms: record.duration_ms,
        cost,
        stop: record.stop,
        turn_start_ms: record.turn_start_ms,
        local_source: record.local_source,
        timestamp_is_end: record.timestamp_is_end,
    }
}

struct ScanOutcome {
    records: Vec<RawHistoryRecord>,
    bytes_scanned: u64,
    byte_limited: bool,
    covered_start: Option<NaiveDate>,
    covered_end: Option<NaiveDate>,
    malformed: u64,
    warnings: Vec<String>,
}

#[derive(PartialEq, Eq)]
struct ScanKey {
    path: PathBuf,
    family: Vec<String>,
    child: Option<String>,
    start_day: NaiveDate,
    end_day: NaiveDate,
    max_bytes: u64,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
            created: meta.created().ok(),
        })
    }
}

struct CachedScan {
    key: ScanKey,
    stamp: FileStamp,
    scan: Arc<ScanOutcome>,
}

#[derive(Default)]
struct CompletedCache {
    entries: VecDeque<CachedScan>,
}

impl CompletedCache {
    fn scan(
        &mut self,
        path: &Path,
        family: &HashSet<String>,
        child: Option<&str>,
        start_day: NaiveDate,
        end_day: NaiveDate,
        max_bytes: u64,
    ) -> Result<Arc<ScanOutcome>, String> {
        let mut identities: Vec<_> = family.iter().cloned().collect();
        identities.sort();
        let key = ScanKey {
            path: path.to_owned(),
            family: identities,
            child: child.map(str::to_owned),
            start_day,
            end_day,
            max_bytes,
        };
        let before = FileStamp::read(path);
        if let Some(stamp) = &before {
            if let Some(index) = self
                .entries
                .iter()
                .position(|entry| entry.key == key && &entry.stamp == stamp)
            {
                if let Some(entry) = self.entries.remove(index) {
                    let result = Arc::clone(&entry.scan);
                    self.entries.push_back(entry);
                    return Ok(result);
                }
            }
        }
        let scan = Arc::new(scan_completed(
            path, family, child, start_day, end_day, max_bytes,
        )?);
        self.entries.retain(|entry| entry.key != key);

        if let Some(stamp) = before.filter(|stamp| Some(stamp) == FileStamp::read(path).as_ref()) {
            const MAX_CACHED_RECORDS: usize = 20_000;
            if scan.records.len() <= MAX_CACHED_RECORDS {
                self.entries.push_back(CachedScan {
                    key,
                    stamp,
                    scan: Arc::clone(&scan),
                });
                while self.entries.len() > 4
                    || self
                        .entries
                        .iter()
                        .map(|entry| entry.scan.records.len())
                        .sum::<usize>()
                        > MAX_CACHED_RECORDS
                {
                    self.entries.pop_front();
                }
            }
        }
        Ok(scan)
    }
}

fn cached_completed(
    path: &Path,
    family: &HashSet<String>,
    child: Option<&str>,
    start_day: NaiveDate,
    end_day: NaiveDate,
    max_bytes: u64,
) -> Result<Arc<ScanOutcome>, String> {
    static CACHE: OnceLock<Mutex<CompletedCache>> = OnceLock::new();
    CACHE
        .get_or_init(|| Mutex::new(CompletedCache::default()))
        .lock()
        .map_err(|_| "履历缓存锁损坏".to_string())?
        .scan(path, family, child, start_day, end_day, max_bytes)
}

fn scan_completed(
    path: &Path,
    family: &HashSet<String>,
    child: Option<&str>,
    start_day: NaiveDate,
    end_day: NaiveDate,
    max_bytes: u64,
) -> Result<ScanOutcome, String> {
    let mut file = match File::open(path) {
        Ok(file) => file,

        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ScanOutcome {
                records: Vec::new(),
                bytes_scanned: 0,
                byte_limited: false,
                covered_start: None,
                covered_end: None,
                malformed: 0,
                warnings: vec!["用量日志文件未找到，仅显示当前实时请求".into()],
            });
        }
        Err(error) => return Err(format!("无法读取日志：{error}")),
    };
    let length = file.metadata().map_err(|e| e.to_string())?.len();
    let window_start = length.saturating_sub(max_bytes);
    let mut warnings = Vec::new();
    if window_start > 0 {
        let mut aligned = false;

        file.seek(SeekFrom::Start(window_start - 1))
            .map_err(|e| e.to_string())?;
        let mut probe = [0u8; 1];
        if file.read(&mut probe).map_err(|e| e.to_string())? == 1 && probe[0] == b'\n' {
            file.seek(SeekFrom::Start(window_start))
                .map_err(|e| e.to_string())?;
            aligned = true;
        }
        if !aligned {
            file.seek(SeekFrom::Start(window_start))
                .map_err(|e| e.to_string())?;

            let mut buffer = vec![0u8; CHUNK_SIZE];
            let mut discarded: u64 = 0;
            while !aligned && discarded <= MAX_DISCARD_BYTES {
                let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
                if count == 0 {
                    break;
                }
                discarded += count as u64;
                if let Some(index) = buffer[..count].iter().position(|byte| *byte == b'\n') {
                    let after = window_start + discarded - (count as u64 - index as u64 - 1);
                    file.seek(SeekFrom::Start(after))
                        .map_err(|e| e.to_string())?;
                    aligned = true;
                }
            }
            if !aligned {
                warnings.push("日志末尾窗口内没有完整行，未读取到记录".into());
                return Ok(ScanOutcome {
                    records: Vec::new(),
                    bytes_scanned: discarded,
                    byte_limited: true,
                    covered_start: None,
                    covered_end: None,
                    malformed: 0,
                    warnings,
                });
            }
        }
    } else {
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    }

    let eof = length;
    let mut position = file.stream_position().map_err(|e| e.to_string())?;
    let mut pending: Vec<u8> = Vec::new();
    let mut skipping_long = false;
    let mut malformed: u64 = 0;
    let mut sequence: u64 = 0;
    let mut seen: HashSet<String> = HashSet::new();
    let mut records: Vec<(i64, u64, RawHistoryRecord)> = Vec::new();
    let mut covered_start: Option<NaiveDate> = None;
    let mut covered_end: Option<NaiveDate> = None;
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let filter = HistoryLineFilter {
        family,
        child,
        start_day,
        end_day,
    };
    while position < eof {
        let amount = ((eof - position) as usize).min(CHUNK_SIZE);
        let count = file
            .read(&mut buffer[..amount])
            .map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        position += count as u64;
        for segment in buffer[..count].split_inclusive(|byte| *byte == b'\n') {
            let complete = segment.last() == Some(&b'\n');
            let line_slice: Option<&[u8]> = if complete && !skipping_long && pending.is_empty() {
                if segment.len() > MAX_LINE_BYTES {
                    malformed += 1;
                    None
                } else {
                    Some(segment)
                }
            } else {
                if !skipping_long {
                    if pending.len() + segment.len() > MAX_LINE_BYTES {
                        pending.clear();
                        skipping_long = true;
                        malformed += 1;
                    } else {
                        pending.extend_from_slice(segment);
                    }
                }
                if complete {
                    if !skipping_long {
                        Some(&pending)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(bytes) = line_slice {
                sequence += 1;
                match parse_history_line_filtered(bytes, &filter) {
                    FilteredHistoryLine::Matched(record) => {
                        covered_start = Some(
                            covered_start.map_or(record.day, |current| current.min(record.day)),
                        );
                        covered_end =
                            Some(covered_end.map_or(record.day, |current| current.max(record.day)));
                        if seen.insert(record.identity.clone()) {
                            records.push((record.timestamp_ms, sequence, *record));
                        }
                    }
                    FilteredHistoryLine::CoveredOnly(day) => {
                        covered_start = Some(covered_start.map_or(day, |current| current.min(day)));
                        covered_end = Some(covered_end.map_or(day, |current| current.max(day)));
                    }
                    FilteredHistoryLine::Malformed => malformed += 1,
                    FilteredHistoryLine::Ignored => {}
                }
            }
            if complete {
                pending.clear();
                skipping_long = false;
            }
        }
    }

    records.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    Ok(ScanOutcome {
        records: records.into_iter().map(|(_, _, record)| record).collect(),
        bytes_scanned: eof - window_start,
        byte_limited: window_start > 0,
        covered_start,
        covered_end,
        malformed,
        warnings,
    })
}

fn trace_agrees(live: &LiveHistoryRoute, row: &RouteHistoryRow) -> bool {
    let model_agrees = live.model.is_empty() || row.model.is_empty() || live.model == row.model;
    let account_agrees =
        live.account.is_empty() || row.account.is_empty() || live.account == row.account;
    let provider_agrees =
        live.provider.is_empty() || row.provider.is_empty() || live.provider == row.provider;
    let status_agrees = live
        .status
        .zip(row.status)
        .is_none_or(|(live_status, row_status)| live_status == row_status as i64);
    model_agrees && account_agrees && provider_agrees && status_agrees
}

fn is_live_row(row: &RouteHistoryRow) -> bool {
    matches!(
        row.outcome.as_str(),
        "running" | "waiting" | "awaiting_usage"
    )
}

fn merge_live(rows: Vec<RouteHistoryRow>, live: &[LiveHistoryRoute]) -> Vec<RouteHistoryRow> {
    let mut matched: HashSet<usize> = HashSet::new();
    let mut enriched: Vec<RouteHistoryRow> = Vec::with_capacity(rows.len());
    for mut row in rows {
        if let Some(route_id) = row.route_id {
            let hit = live.iter().position(|live| {
                live.route_id == route_id
                    && live.session == row.session
                    && live.subagent == row.subagent.clone().unwrap_or_default()
                    && live
                        .started_ms
                        .is_some_and(|start| (start - row.timestamp).abs() <= MATCH_TOLERANCE_MS)
            });
            if let Some(index) = hit {
                matched.insert(index);
                let live = &live[index];

                if trace_agrees(live, &row) {
                    if row.route_groups.is_empty() && !live.route_groups.is_empty() {
                        row.route_groups = live.route_groups.clone();
                    }
                    if row.rule_target.is_none() {
                        row.rule_target = live.rule_target.clone();
                    }
                    if row.rule_effort.is_none() {
                        row.rule_effort = live.rule_effort.clone();
                    }
                    if row.rule_intent.is_none() {
                        row.rule_intent = live.rule_intent.clone();
                        row.rule_sure = live.rule_sure;
                    }
                    if row.served.is_none() && !live.served.is_empty() {
                        row.served = Some(live.served.clone());
                    }
                }
            }
        }
        enriched.push(row);
    }

    let mut rows: Vec<_> = live
        .iter()
        .enumerate()
        .filter(|(index, live)| {
            live.eligible_overlay && live.started_ms.is_some() && !matched.contains(index)
        })
        .map(|(_, live)| RouteHistoryRow {
            id: format!("live-{}", live.route_id),
            session: live.session.clone(),
            subagent: (!live.subagent.is_empty()).then(|| live.subagent.clone()),
            route_id: Some(live.route_id),
            timestamp: live.started_ms.unwrap_or_default(),
            model: live.model.clone(),
            served: (!live.served.is_empty()).then(|| live.served.clone()),
            effort: live.effort.clone(),
            provider: live.provider.clone(),
            account: live.account.clone(),
            tokens: None,
            input: None,
            output: None,
            cache_read: None,
            tokens_per_second: None,
            status: None,
            outcome: live.phase.to_string(),
            tries: 1,
            route_groups: live.route_groups.clone(),
            rule_target: live.rule_target.clone(),
            rule_effort: live.rule_effort.clone(),
            rule_intent: live.rule_intent.clone(),
            rule_sure: live.rule_sure,
            rule_after: None,
            rule_fallback: None,
            turn: None,
            turn_held: false,
            generation_ms: None,
            duration_ms: None,
            cost: None,
            stop: String::new(),
            turn_start_ms: None,
            local_source: false,
            timestamp_is_end: false,
        })
        .collect();
    rows.append(&mut enriched);
    rows
}

fn annotate_turns(rows: &mut [RouteHistoryRow], turns: &HashMap<i64, TurnRecord>) {
    for row in rows {
        let Some(route_id) = row.route_id else {
            continue;
        };
        let Some(record) = turns.get(&route_id) else {
            continue;
        };
        if record.session != row.session
            || record.subagent != row.subagent.clone().unwrap_or_default()
            || (record.time_ms - row.timestamp).abs() > MATCH_TOLERANCE_MS
        {
            continue;
        }
        row.turn = Some(record.turn);
        row.turn_held = record.held;
        if row.rule_intent.is_none() && !record.intent.is_empty() {
            row.rule_intent = Some(record.intent.clone());
            row.rule_sure = record.sure;
        }
        if row.rule_after.is_none() && !record.after.is_empty() {
            row.rule_after = Some(record.after.clone());
        }
        if row.rule_fallback.is_none() && !record.fallback.is_empty() {
            row.rule_fallback = Some(record.fallback.clone());
        }
    }
}

fn outcome_rank(outcome: &str) -> u8 {
    match outcome {
        "running" => 6,
        "waiting" => 5,
        "failed" => 4,
        "cancelled" => 3,
        "awaiting_usage" => 2,
        "unknown" => 1,
        _ => 0,
    }
}

fn group_rows(rows: Vec<RouteHistoryRow>) -> Vec<RouteHistoryGroup> {
    let mut ordered = rows;
    ordered.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
    // 本地直采（Antigravity）写入的 turn 序号同一轮内所有步均为同一值，标记非首步为 turn_held 以便自然合并。
    let mut seen_local_turn: HashSet<(String, String, i64)> = HashSet::new();
    for row in &mut ordered {
        if row.local_source {
            if let Some(turn) = row.turn {
                let key = (
                    row.session.clone(),
                    row.subagent.clone().unwrap_or_default(),
                    turn,
                );
                if !seen_local_turn.insert(key) {
                    row.turn_held = true;
                }
            }
        }
    }
    let mut groups: Vec<RouteHistoryGroup> = Vec::new();

    let mut latest: HashMap<(String, i64), usize> = HashMap::new();
    // (会话线, 子Agent) → 最近一个无显式 turn 组的 (组下标, 末步结束时间, 末步 stop, 是否 local_source)。
    let mut latest_unturned: HashMap<(String, String), (usize, i64, String, bool)> = HashMap::new();
    for row in ordered {
        let held = row.turn_held;
        let sub_key = row.subagent.clone().unwrap_or_default();
        let (row_start, row_end) = row.interval_ms();
        let row_stop = row.stop.clone();
        let row_local = row.local_source;
        let join = match row.turn {
            None => latest_unturned
                .get(&(row.session.clone(), sub_key.clone()))
                .and_then(|(idx, prev_end, prev_stop, prev_local)| {
                    let gap = row_start.saturating_sub(*prev_end);
                    let chain = if is_terminal_stop(prev_stop) {
                        false
                    } else if is_continuation_stop(prev_stop) {
                        gap <= TASK_TOOL_GAP_MS
                    } else if prev_stop.eq_ignore_ascii_case("completed")
                        || (*prev_local && row_local)
                    {
                        gap <= TASK_IDLE_GAP_MS
                    } else {
                        false
                    };
                    chain.then_some(*idx)
                }),
            Some(_) if !held => None,
            Some(turn) => latest.get(&(row.session.clone(), turn)).copied(),
        };
        let target_index = match join {
            Some(index) => {
                let group = &mut groups[index];
                group.count += 1;
                group.requests.push(row);
                index
            }
            None => {
                let index = groups.len();
                let turn = row.turn;
                let session = row.session.clone();
                if let Some(turn) = turn {
                    latest.insert((session.clone(), turn), index);
                    // 出现有显式 turn 的行时，中断该会话线的无 turn 续链。
                    latest_unturned.remove(&(session, sub_key.clone()));
                }
                groups.push(RouteHistoryGroup {
                    id: row.id.clone(),
                    turn,
                    count: 1,
                    timestamp: row.timestamp,
                    rule_intent: None,
                    rule_sure: None,
                    intent_source: "none".into(),
                    rule_target: None,
                    route_groups: Vec::new(),
                    models: Vec::new(),
                    efforts: Vec::new(),
                    tokens: None,
                    tokens_per_second: None,
                    duration_ms: None,
                    model_duration_ms: None,
                    cost: None,
                    cost_priced: 0,
                    outcome: String::new(),
                    requests: vec![row],
                });
                index
            }
        };
        if groups[target_index].turn.is_none() {
            let session = groups[target_index]
                .requests
                .last()
                .map(|r| r.session.clone())
                .unwrap_or_default();
            let prev_end = latest_unturned
                .get(&(session.clone(), sub_key.clone()))
                .filter(|(idx, _, _, _)| *idx == target_index)
                .map(|(_, end, _, _)| *end)
                .unwrap_or(row_end);
            latest_unturned.insert(
                (session, sub_key),
                (target_index, prev_end.max(row_end), row_stop, row_local),
            );
        }
    }
    for group in &mut groups {
        summarize_group(group);
    }
    groups.sort_by(|a, b| {
        let live = |group: &RouteHistoryGroup| group.requests.iter().any(is_live_row);
        live(b)
            .cmp(&live(a))
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| a.id.cmp(&b.id))
    });
    groups
}

fn summarize_group(group: &mut RouteHistoryGroup) {
    let opening = group
        .requests
        .iter()
        .find(|row| row.rule_intent.is_some() || row.rule_after.is_some())
        .or(group.requests.first());
    if let Some(opening) = opening {
        if let Some(intent) = opening.rule_intent.clone() {
            group.rule_intent = Some(intent);
            group.rule_sure = opening.rule_sure;
            group.intent_source = if opening.rule_fallback.as_deref() == Some("previous") {
                "previous".into()
            } else {
                "measured".into()
            };
        } else if let Some(after) = opening.rule_after.clone() {
            group.rule_intent = Some(after);
            group.intent_source = "after".into();
        }
        group.rule_target = opening.rule_target.clone();
        group.route_groups = opening.route_groups.clone();
    }
    let mut outcome = "success".to_owned();
    let mut tokens_known = true;
    let mut tokens: u64 = 0;
    let mut output: u64 = 0;
    let mut generation: f64 = 0.0;
    let mut generation_known = false;
    let mut model_ms: f64 = 0.0;
    let mut model_ms_known = false;
    let mut cost_sum: f64 = 0.0;
    let mut cost_priced: usize = 0;
    let first_ts = group
        .requests
        .iter()
        .map(RouteHistoryRow::start_timestamp_ms)
        .min()
        .unwrap_or(group.timestamp);
    let start_ms = group
        .requests
        .iter()
        .filter_map(|r| r.turn_start_ms)
        .filter(|&ts| ts <= first_ts && first_ts - ts <= 600_000)
        .min()
        .unwrap_or(first_ts);
    let mut end_ms = first_ts;
    for row in &group.requests {
        let model = row
            .served
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&row.model);
        if !model.is_empty() && !group.models.iter().any(|known| known == model) {
            group.models.push(model.to_owned());
        }
        if !row.effort.is_empty() && !group.efforts.iter().any(|known| known == &row.effort) {
            group.efforts.push(row.effort.clone());
        }
        if outcome_rank(&row.outcome) > outcome_rank(&outcome) {
            outcome = row.outcome.clone();
        }
        match row.tokens {
            Some(value) => tokens = tokens.saturating_add(value),
            None => tokens_known = false,
        }
        if let (Some(out), Some(ms)) = (row.output, row.generation_ms) {
            output = output.saturating_add(out);
            generation += ms;
            generation_known = true;
        }
        if let Some(ms) = row.duration_ms.filter(|ms| ms.is_finite() && *ms > 0.0) {
            model_ms += ms;
            model_ms_known = true;
            end_ms = end_ms.max(row.end_timestamp_ms());
        } else {
            end_ms = end_ms.max(row.end_timestamp_ms());
        }
        if let Some(cost) = row.cost.filter(|c| c.is_finite() && *c >= 0.0) {
            cost_sum += cost;
            cost_priced += 1;
        }
    }
    group.outcome = outcome;
    group.tokens = tokens_known.then_some(tokens);
    group.tokens_per_second = generation_known
        .then_some(output as f64 * 1000.0 / generation)
        .filter(|speed| speed.is_finite());
    let raw_wall = (end_ms - start_ms) as f64;
    group.duration_ms = if (100.0..=MAX_TASK_DURATION_MS).contains(&raw_wall) {
        Some(raw_wall.max(if model_ms_known {
            model_ms.min(MAX_TASK_DURATION_MS)
        } else {
            0.0
        }))
    } else if model_ms_known && (100.0..=MAX_TASK_DURATION_MS).contains(&model_ms) {
        Some(model_ms)
    } else {
        None
    };
    group.model_duration_ms = model_ms_known.then_some(model_ms);
    group.cost = (cost_priced > 0).then_some(cost_sum);
    group.cost_priced = cost_priced;
}

pub fn query(
    path: &Path,
    session: &str,
    subagent: Option<&str>,
    limit: usize,
    scope: HistoryScope,
    today: NaiveDate,
) -> Result<RouteHistoryData, String> {
    query_with_extra_and_pricing_budget(
        path,
        None,
        None,
        session,
        subagent,
        limit,
        scope,
        today,
        MAX_SCAN_BYTES,
    )
}

pub fn query_with_budget(
    path: &Path,
    session: &str,
    subagent: Option<&str>,
    limit: usize,
    scope: HistoryScope,
    today: NaiveDate,
    max_scan_bytes: u64,
) -> Result<RouteHistoryData, String> {
    query_with_extra_and_pricing_budget(
        path,
        None,
        None,
        session,
        subagent,
        limit,
        scope,
        today,
        max_scan_bytes,
    )
}

pub fn query_with_extra(
    path: &Path,
    extra_path: Option<&Path>,
    session: &str,
    subagent: Option<&str>,
    limit: usize,
    scope: HistoryScope,
    today: NaiveDate,
) -> Result<RouteHistoryData, String> {
    query_with_extra_and_pricing_budget(
        path,
        extra_path,
        None,
        session,
        subagent,
        limit,
        scope,
        today,
        MAX_SCAN_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn query_with_extra_and_pricing(
    path: &Path,
    extra_path: Option<&Path>,
    pricing: Option<&AgyPricing>,
    session: &str,
    subagent: Option<&str>,
    limit: usize,
    scope: HistoryScope,
    today: NaiveDate,
) -> Result<RouteHistoryData, String> {
    query_with_extra_and_pricing_budget(
        path,
        extra_path,
        pricing,
        session,
        subagent,
        limit,
        scope,
        today,
        MAX_SCAN_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn query_with_extra_and_pricing_budget(
    path: &Path,
    extra_path: Option<&Path>,
    pricing: Option<&AgyPricing>,
    session: &str,
    subagent: Option<&str>,
    limit: usize,
    scope: HistoryScope,
    today: NaiveDate,
    max_scan_bytes: u64,
) -> Result<RouteHistoryData, String> {
    let extras: Vec<std::path::PathBuf> = extra_path.into_iter().map(Path::to_path_buf).collect();
    query_with_extras_and_pricing_budget(
        path,
        &extras,
        pricing,
        session,
        subagent,
        limit,
        scope,
        today,
        max_scan_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn query_with_extras_and_pricing_budget(
    path: &Path,
    extra_paths: &[std::path::PathBuf],
    pricing: Option<&AgyPricing>,
    session: &str,
    subagent: Option<&str>,
    limit: usize,
    scope: HistoryScope,
    today: NaiveDate,
    max_scan_bytes: u64,
) -> Result<RouteHistoryData, String> {
    let budget = max_scan_bytes.clamp(MIN_SCAN_BYTES, MAX_CONFIGURABLE_SCAN_BYTES);
    let end_day = today;
    let start_day = today - Duration::days(DAY_WINDOW - 1);

    let scan_family: HashSet<String> = if subagent.is_some() {
        let mut exact = HashSet::new();
        exact.insert(session.to_owned());
        exact
    } else {
        scope.family.clone()
    };
    let scan = cached_completed(path, &scan_family, subagent, start_day, end_day, budget)?;
    let mut extra_scans = Vec::new();
    for extra in extra_paths {
        if extra.exists() {
            extra_scans.push(cached_completed(
                extra,
                &scan_family,
                subagent,
                start_day,
                end_day,
                budget,
            )?);
        }
    }
    let mut warnings = if extra_scans.iter().any(|s| !s.records.is_empty()) && !path.exists() {
        Vec::new()
    } else {
        scan.warnings.clone()
    };
    let covered_start = std::iter::once(scan.covered_start)
        .chain(extra_scans.iter().map(|s| s.covered_start))
        .flatten()
        .min()
        .map(|day| day.max(start_day));
    let covered_end = std::iter::once(scan.covered_end)
        .chain(extra_scans.iter().map(|s| s.covered_end))
        .flatten()
        .max()
        .map(|day| day.min(end_day));
    let (covered_start_date, covered_end_date) = match (covered_start, covered_end) {
        (Some(a), Some(b)) if a <= b => (Some(a.to_string()), Some(b.to_string())),
        _ => (None, None),
    };
    let byte_limited = scan.byte_limited || extra_scans.iter().any(|s| s.byte_limited);
    let malformed = scan.malformed + extra_scans.iter().map(|s| s.malformed).sum::<u64>();
    let bytes_scanned =
        scan.bytes_scanned + extra_scans.iter().map(|s| s.bytes_scanned).sum::<u64>();
    if byte_limited {
        let budget_mb = budget / (1024 * 1024);
        let covered_note = match (&covered_start_date, &covered_end_date) {
            (Some(a), Some(b)) if a == b => format!("，实际覆盖 {a}"),
            (Some(a), Some(b)) => format!("，实际覆盖 {a} 至 {b}"),
            _ => String::new(),
        };
        warnings.push(format!(
            "更早记录未读取（本次只读日志末尾 {budget_mb} MiB{covered_note}）"
        ));
    }
    if malformed > 0 {
        warnings.push(format!("跳过 {malformed} 条无法解析的超长或坏行"));
    }
    let mut seen_ids = HashSet::new();
    let mut completed: Vec<RouteHistoryRow> = Vec::new();
    for rec in scan
        .records
        .iter()
        .chain(extra_scans.iter().flat_map(|s| s.records.iter()))
    {
        if seen_ids.insert(rec.identity.clone()) {
            completed.push(completed_row(rec.clone(), pricing));
        }
    }
    completed.sort_by_key(|a| std::cmp::Reverse(a.timestamp));
    let mut rows = merge_live(completed, &scope.routes);

    annotate_turns(&mut rows, &scope.turns);
    let groups = group_rows(rows);

    let row_limited = groups.len() > limit;
    let groups: Vec<RouteHistoryGroup> = groups.into_iter().take(limit).collect();
    let rows: Vec<RouteHistoryRow> = groups
        .iter()
        .flat_map(|group| group.requests.iter().cloned())
        .collect();
    Ok(RouteHistoryData {
        session: session.to_owned(),
        subagent: subagent.map(str::to_owned),
        start_date: start_day.to_string(),
        end_date: end_day.to_string(),
        covered_start_date,
        covered_end_date,
        scan_budget_bytes: budget,
        bytes_scanned,
        byte_limited,
        row_limited,
        group_limited: row_limited,
        groups,
        rows,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn completed_cache_reuses_scans_and_invalidates_on_changes() {
        use std::io::Write;
        let path = temp_log("cache-invalidation");
        let today = Local::now().date_naive();
        let start = today - Duration::days(6);
        let parents = family(&["s1", "alias"]);
        let one = line(1, &at(0, 10), json!({"status":200,"in":1,"out":2}));
        std::fs::write(&path, format!("{one}\n")).unwrap();
        let mut cache = CompletedCache::default();
        let read = |cache: &mut CompletedCache| {
            cache
                .scan(&path, &parents, None, start, today, MAX_SCAN_BYTES)
                .unwrap()
        };
        let first = read(&mut cache);
        assert!(Arc::ptr_eq(&first, &read(&mut cache)));
        let reordered = cache
            .scan(
                &path,
                &family(&["alias", "s1"]),
                None,
                start,
                today,
                MAX_SCAN_BYTES,
            )
            .unwrap();
        assert!(Arc::ptr_eq(&first, &reordered), "集合顺序不影响缓存身份");
        let before = FileStamp::read(&path).unwrap();

        let two = one.replace("\"route_id\":1", "\"route_id\":2");
        assert_eq!(one.len(), two.len());
        std::fs::write(&path, format!("{two}\n")).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(before.modified + std::time::Duration::from_secs(1)),
            )
            .unwrap();
        let rewritten = read(&mut cache);
        assert!(!Arc::ptr_eq(&first, &rewritten));
        assert_eq!(rewritten.records[0].route_id, Some(2));
        writeln!(
            File::options().append(true).open(&path).unwrap(),
            "{}",
            line(3, &at(0, 11), json!({"status":200,"in":1,"out":2}))
        )
        .unwrap();
        let appended = read(&mut cache);
        assert_eq!(appended.records.len(), 2);
        assert!(!Arc::ptr_eq(&rewritten, &appended));
        for (parents, child, from, to, budget) in [
            (family(&["other"]), None, start, today, MAX_SCAN_BYTES),
            (family(&["s1"]), Some("child"), start, today, MAX_SCAN_BYTES),
            (
                parents.clone(),
                None,
                start + Duration::days(1),
                today + Duration::days(1),
                MAX_SCAN_BYTES,
            ),
            (parents.clone(), None, start, today, MAX_SCAN_BYTES / 2),
        ] {
            let different = cache
                .scan(&path, &parents, child, from, to, budget)
                .unwrap();
            assert!(!Arc::ptr_eq(&appended, &different));
        }
        assert!(cache.entries.len() <= 4);
        std::fs::write(&path, "").unwrap();
        assert!(read(&mut cache).records.is_empty(), "截断后不能复用旧行");
        std::fs::remove_file(&path).unwrap();
        let missing = read(&mut cache);
        assert!(missing.records.is_empty());
        assert!(!missing.warnings.is_empty());
        std::fs::write(&path, format!("{one}\n")).unwrap();
        assert_eq!(read(&mut cache).records.len(), 1, "重建后应读取新文件");
        let replacement = path.with_extension("replacement");
        std::fs::write(&replacement, format!("{two}\n")).unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(before.modified + std::time::Duration::from_secs(2)),
            )
            .unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            read(&mut cache).records[0].route_id,
            Some(2),
            "路径未变的替换文件也应使缓存失效"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn completed_cache_does_not_freeze_live_overlay_or_page_limit() {
        let path = temp_log("cache-overlay");
        let today = Local::now().date_naive();
        std::fs::write(
            &path,
            format!(
                "{}\n",
                line(1, &at(0, 10), json!({"status":200,"in":1,"out":2}))
            ),
        )
        .unwrap();
        let scope = |routes| HistoryScope {
            family: family(&["s1"]),
            routes,
            turns: HashMap::new(),
        };
        let first = query(&path, "s1", None, 50, scope(vec![]), today).unwrap();
        assert_eq!(first.rows.len(), 1);
        let running = live_row(2, Some(noon_today().timestamp_millis()), "running");
        let second = query(&path, "s1", None, 1, scope(vec![running]), today).unwrap();
        assert_eq!(second.rows.len(), 1);
        assert_eq!(second.rows[0].outcome, "running");
        assert!(second.row_limited);
        let waiting = live_row(2, Some(noon_today().timestamp_millis()), "waiting");
        let third = query(&path, "s1", None, 200, scope(vec![waiting]), today).unwrap();
        assert_eq!(third.rows.len(), 2);
        assert!(third.rows.iter().any(|row| row.outcome == "waiting"));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn completed_cache_handles_twenty_thousand_line_log() {
        use std::io::Write;
        use std::time::Instant;
        let path = temp_log("cache-large");
        let today = Local::now().date_naive();
        let time = at(0, 10);
        let mut file = std::io::BufWriter::new(File::create(&path).unwrap());
        for id in 1..=20_000 {
            writeln!(
                file,
                "{}",
                line(id, &time, json!({"status":200,"in":1,"out":2}))
            )
            .unwrap();
        }
        file.flush().unwrap();
        drop(file);
        let mut cache = CompletedCache::default();
        let parents = family(&["s1"]);
        let start = Instant::now();
        let first = cache
            .scan(
                &path,
                &parents,
                None,
                today - Duration::days(6),
                today,
                MAX_SCAN_BYTES,
            )
            .unwrap();
        let scan_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert!(!first.records.is_empty());
        let start = Instant::now();
        for _ in 0..60 {
            let cached = cache
                .scan(
                    &path,
                    &parents,
                    None,
                    today - Duration::days(6),
                    today,
                    MAX_SCAN_BYTES,
                )
                .unwrap();
            assert!(
                Arc::ptr_eq(&first, &cached),
                "未变日志必须复用同一份扫描结果"
            );
        }
        let hits_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        let data = query(
            &path,
            "s1",
            None,
            50,
            HistoryScope {
                family: parents,
                routes: vec![],
                turns: HashMap::new(),
            },
            today,
        )
        .unwrap();
        let query_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(data.rows.len(), 50);
        println!("history 20k-line sample: first scan {scan_ms:.2} ms; 60 cache hits {hits_ms:.2} ms; first 50-group query {query_ms:.2} ms");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    fn temp_log(name: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("magpie-hud-history-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("usage.jsonl")
    }

    fn at(days_ago: i64, hour: u32) -> String {
        use chrono::{Datelike, TimeZone};
        let day = Local::now().date_naive() - Duration::days(days_ago);
        Local
            .with_ymd_and_hms(day.year(), day.month(), day.day(), hour, 0, 0)
            .unwrap()
            .to_rfc3339()
    }

    fn line(route: i64, t: &str, extra: serde_json::Value) -> String {
        let mut value = json!({"route_id":route,"t":t,"session":"s1","providerAccount":"a@x.com","model":"m1","effort":"high"});
        if let serde_json::Value::Object(fields) = extra {
            for (key, field) in fields {
                value[key] = field;
            }
        }
        value.to_string()
    }

    fn family(set: &[&str]) -> HashSet<String> {
        set.iter().map(|id| id.to_string()).collect()
    }

    fn noon_today() -> chrono::DateTime<Local> {
        use chrono::TimeZone;
        let noon = Local::now().date_naive().and_hms_opt(12, 0, 0).unwrap();
        Local.from_local_datetime(&noon).unwrap()
    }

    fn live_row(route_id: i64, started_ms: Option<i64>, phase: &'static str) -> LiveHistoryRoute {
        LiveHistoryRoute {
            route_id,
            session: "s1".into(),
            subagent: String::new(),
            started_ms,
            model: "m-live".into(),
            effort: "high".into(),
            account: "a@x.com".into(),
            provider: String::new(),
            served: "served-live".into(),
            route_groups: vec!["自动".into(), "干活".into()],
            rule_target: Some("group/worker".into()),
            rule_effort: Some("xhigh".into()),
            rule_intent: None,
            rule_sure: None,
            status: None,
            phase,
            eligible_overlay: true,
        }
    }

    #[test]
    fn completed_rows_outcomes_and_missing_counters() {
        let path = temp_log("outcomes");
        let now = noon_today();
        let ok = line(
            1,
            &now.to_rfc3339(),
            json!({"status":200,"in":10,"out":20,"cache_read":30,"ms":2000,"ttft_ms":500}),
        );
        let failed = line(
            2,
            &(now - Duration::seconds(60)).to_rfc3339(),
            json!({"status":500,"in":1,"out":0,"tries":2}),
        );
        let cancelled = line(
            3,
            &(now - Duration::seconds(120)).to_rfc3339(),
            json!({"status":499}),
        );
        let unknown = line(4, &(now - Duration::seconds(180)).to_rfc3339(), json!({}));
        let zero = line(
            5,
            &(now - Duration::seconds(240)).to_rfc3339(),
            json!({"status":200,"in":0,"out":0,"cache_read":0,"ms":1500,"ttft_ms":500}),
        );
        let no_cache_field = line(
            6,
            &(now - Duration::seconds(300)).to_rfc3339(),
            json!({"status":200,"in":7,"out":3}),
        );
        let missing_out = line(
            7,
            &(now - Duration::seconds(360)).to_rfc3339(),
            json!({"status":200,"in":5}),
        );
        let child = line(
            8,
            &(now - Duration::seconds(420)).to_rfc3339(),
            json!({"status":200,"in":1,"out":1,"subagent":"c1"}),
        );
        let other_session = line(
            9,
            &(now - Duration::seconds(480)).to_rfc3339(),
            json!({"status":200,"session":"s2","in":1,"out":1}),
        );
        let handed_on = line(
            1,
            &(now - Duration::seconds(500)).to_rfc3339(),
            json!({"status":402,"in":2,"out":0,"handed_on":true,"providerAccount":"b@x.com"}),
        );
        let routing = json!({"kind":"routing","t":now.to_rfc3339(),"session":"s1"}).to_string();
        let malformed = "{\"oops".to_string();
        std::fs::write(
            &path,
            [
                ok.clone(),
                failed,
                cancelled,
                unknown,
                zero,
                no_cache_field,
                missing_out,
                child,
                other_session,
                handed_on,
                routing,
                malformed,
                ok,
            ]
            .join("\n")
                + "\n",
        )
        .unwrap();

        let scope_family = family(&["s1"]);
        let today = Local::now().date_naive();
        let scan = scan_completed(
            &path,
            &scope_family,
            None,
            today - Duration::days(6),
            today,
            MAX_SCAN_BYTES,
        )
        .unwrap();
        assert_eq!(scan.records.len(), 7);
        let rows: Vec<RouteHistoryRow> = scan
            .records
            .clone()
            .into_iter()
            .map(|rec| completed_row(rec, None))
            .collect();
        fn by_route(rows: &[RouteHistoryRow], id: i64) -> &RouteHistoryRow {
            rows.iter().find(|row| row.route_id == Some(id)).unwrap()
        }

        let success = by_route(&rows, 1);
        assert_eq!(success.outcome, "success");
        assert_eq!(success.tokens, Some(60));
        assert_eq!(success.input, Some(10));
        assert!((success.tokens_per_second.unwrap() - 20.0 * 1000.0 / 1500.0).abs() < 1e-9);
        assert_eq!(success.served, None);
        let failed_row = by_route(&rows, 2);
        assert_eq!(failed_row.outcome, "failed");
        assert_eq!(failed_row.tries, 2);
        assert_eq!(failed_row.tokens_per_second, None);
        assert_eq!(by_route(&rows, 3).outcome, "cancelled");
        let unknown_row = by_route(&rows, 4);
        assert_eq!(unknown_row.outcome, "unknown");
        assert_eq!(unknown_row.tokens, None);
        let zero_row = by_route(&rows, 5);
        assert_eq!(zero_row.tokens, Some(0));
        assert!((zero_row.tokens_per_second.unwrap() - 0.0).abs() < 1e-9);

        assert_eq!(by_route(&rows, 6).tokens, Some(10));
        assert_eq!(by_route(&rows, 7).tokens, None);

        assert!(rows
            .iter()
            .all(|row| row.route_id != Some(8) && row.route_id != Some(9)));
        assert_eq!(
            scan.records
                .iter()
                .filter(|record| record.route_id == Some(1))
                .count(),
            1
        );

        let child_scan = scan_completed(
            &path,
            &scope_family,
            Some("c1"),
            today - Duration::days(6),
            today,
            MAX_SCAN_BYTES,
        )
        .unwrap();
        assert_eq!(child_scan.records.len(), 1);
        assert_eq!(child_scan.records[0].subagent, "c1");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn limit_marks_row_limited() {
        let path = temp_log("limit");
        let now = noon_today();
        let content: Vec<String> = (1..=3)
            .map(|route| {
                line(
                    route,
                    &(now - Duration::seconds(route * 10)).to_rfc3339(),
                    json!({"status":200,"in":1,"out":1}),
                )
            })
            .collect();
        std::fs::write(&path, content.join("\n") + "\n").unwrap();
        let scope = crate::live::LiveState::default().history_scope("s1", None);
        let data = query(&path, "s1", None, 2, scope, Local::now().date_naive()).unwrap();
        assert_eq!(data.groups.len(), 2);
        assert!(data.row_limited);
        assert!(data.group_limited);

        assert_eq!(data.groups[0].requests[0].route_id, Some(1));
        assert_eq!(data.groups[1].requests[0].route_id, Some(2));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn byte_window_discards_partial_first_line() {
        let path = temp_log("window");
        let now = noon_today();
        let first = line(
            1,
            &(now - Duration::seconds(120)).to_rfc3339(),
            json!({"status":200,"in":1,"out":1}),
        );
        let second = line(
            2,
            &(now - Duration::seconds(60)).to_rfc3339(),
            json!({"status":200,"in":2,"out":2}),
        );
        std::fs::write(&path, format!("{first}\n{second}\n")).unwrap();
        let length = std::fs::metadata(&path).unwrap().len();

        let max_bytes = (second.len() as u64) + 8;
        let scope_family = family(&["s1"]);
        let today = Local::now().date_naive();
        let scan = scan_completed(
            &path,
            &scope_family,
            None,
            today - Duration::days(6),
            today,
            max_bytes,
        )
        .unwrap();
        assert!(scan.byte_limited);
        assert_eq!(scan.bytes_scanned, max_bytes.min(length));
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.records[0].route_id, Some(2));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn oversized_line_is_skipped() {
        let path = temp_log("oversized");
        let now = noon_today();
        let pad = "a".repeat(MAX_LINE_BYTES + 1024);
        let big = line(1, &now.to_rfc3339(), json!({"status":200,"pad":pad}));
        let after = line(
            2,
            &(now - Duration::seconds(30)).to_rfc3339(),
            json!({"status":200,"in":1,"out":1}),
        );
        std::fs::write(&path, format!("{big}\n{after}\n")).unwrap();
        let scope_family = family(&["s1"]);
        let today = Local::now().date_naive();
        let scan = scan_completed(
            &path,
            &scope_family,
            None,
            today - Duration::days(6),
            today,
            MAX_SCAN_BYTES,
        )
        .unwrap();
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.records[0].route_id, Some(2));
        assert_eq!(scan.malformed, 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn stale_done_trace_enriches_without_overlay_and_child_is_exact() {
        let path = temp_log("stale");
        let now = noon_today();

        let old = (now - Duration::minutes(30)).to_rfc3339();
        let root = line(1, &old, json!({"status":200,"in":1,"out":1}));
        let child = line(
            2,
            &(now - Duration::seconds(30)).to_rfc3339(),
            json!({"status":200,"in":1,"out":1,"subagent":"c1"}),
        );
        let alias_child = line(
            3,
            &(now - Duration::seconds(60)).to_rfc3339(),
            json!({"status":200,"in":1,"out":1,"session":"h1","subagent":"c1"}),
        );
        std::fs::write(&path, format!("{root}\n{child}\n{alias_child}\n")).unwrap();

        let mut live = crate::live::LiveState::default();
        live.aliases.insert("h1".into(), "s1".into());
        let old = (now - Duration::minutes(30)).to_rfc3339();
        let trace_route = crate::live::LiveRoute {
            id: 1,
            session: "s1".into(),
            done: true,
            time: Some(old),
            group: Some(crate::live::RouteGroup {
                name: "自动".into(),
                subs: vec![crate::live::RouteSubgroup {
                    id: "sub-a".into(),
                    name: "干活".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            order: Some(vec![crate::live::Candidate {
                id: "seat".into(),
                provider: "codex".into(),
                model: "m1".into(),
                who: "a@x.com".into(),
                via: vec!["sub-a".into()],
                ..Default::default()
            }]),
            tries: Some(vec![crate::live::Attempt {
                id: "seat".into(),
                model: "m1".into(),
                done: true,
                ..Default::default()
            }]),
            rule: Some(crate::live::TraceRule {
                use_target: "group/worker".into(),
                pick: "xhigh".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        live.update(crate::live::TraceUpdate {
            seq: 1,
            pid: 7,
            ids: vec![1],
            routes: vec![trace_route],
        });

        let scope = live.history_scope("s1", None);
        let data = query(&path, "s1", None, DEFAULT_LIMIT, scope, now.date_naive()).unwrap();
        assert_eq!(data.rows.len(), 1, "别名会话的子请求不进根履历");
        assert_eq!(
            data.rows[0].route_groups,
            vec!["自动".to_string(), "干活".to_string()]
        );
        assert_eq!(data.rows[0].rule_target.as_deref(), Some("group/worker"));
        assert!(data.rows.iter().all(|row| row.outcome != "awaiting_usage"));

        let child_scope = live.history_scope("s1", Some("c1"));
        let child_data = query(
            &path,
            "s1",
            Some("c1"),
            DEFAULT_LIMIT,
            child_scope,
            now.date_naive(),
        )
        .unwrap();
        assert_eq!(child_data.rows.len(), 1);
        assert_eq!(child_data.rows[0].route_id, Some(2));

        let alias_scope = live.history_scope("h1", Some("c1"));
        let alias_data = query(
            &path,
            "h1",
            Some("c1"),
            DEFAULT_LIMIT,
            alias_scope,
            now.date_naive(),
        )
        .unwrap();
        assert_eq!(alias_data.rows.len(), 1);
        assert_eq!(alias_data.rows[0].route_id, Some(3));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn date_window_excludes_older_days() {
        let path = temp_log("dates");
        let old = line(1, &at(8, 12), json!({"status":200,"in":1,"out":1}));
        let recent = line(2, &at(6, 12), json!({"status":200,"in":2,"out":2}));
        std::fs::write(&path, format!("{old}\n{recent}\n")).unwrap();
        let scope = crate::live::LiveState::default().history_scope("s1", None);
        let data = query(
            &path,
            "s1",
            None,
            DEFAULT_LIMIT,
            scope,
            Local::now().date_naive(),
        )
        .unwrap();
        assert_eq!(data.rows.len(), 1);
        assert_eq!(data.rows[0].route_id, Some(2));
        assert_eq!(
            data.start_date,
            (Local::now().date_naive() - Duration::days(6)).to_string()
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn live_merge_prefers_ledger_and_drops_matched() {
        let now = Local::now().timestamp_millis();
        let row_for = |id: &str, route: i64, model: &str, ts: i64| {
            completed_row(
                RawHistoryRecord {
                    identity: id.into(),
                    route_id: Some(route),
                    session: "s1".into(),
                    subagent: String::new(),
                    timestamp_ms: ts,
                    day: Local::now().date_naive(),
                    model: model.into(),
                    served: None,
                    provider: String::new(),
                    account: "a@x.com".into(),
                    effort: "high".into(),
                    status: Some(200),
                    tries: 1,
                    handed_on: false,
                    input: Some(10),
                    output: Some(20),
                    cache_read: None,
                    duration_ms: Some(2000.0),
                    ttft_ms: Some(500.0),
                    stop: String::new(),
                    turn: None,
                    turn_start_ms: None,
                    local_source: false,
                    timestamp_is_end: false,
                },
                None,
            )
        };
        let ledger = row_for("id-7", 7, "m1", now - 1000);
        let conflicting = row_for("id-12", 12, "m2", now - 1000);

        let mut matched = live_row(7, Some(now - 500), "awaiting_usage");
        matched.model = "m1".into();

        let mut disagree = live_row(12, Some(now - 500), "running");
        disagree.model = "m-live".into();

        let running = live_row(8, Some(now), "running");

        let no_time = live_row(9, None, "running");

        let stale = live_row(7, Some(now - MATCH_TOLERANCE_MS * 10), "running");
        let merged = merge_live(
            vec![ledger, conflicting],
            &[matched, disagree, running, no_time, stale],
        );

        let rows: Vec<RouteHistoryRow> = group_rows(merged)
            .into_iter()
            .flat_map(|group| group.requests)
            .collect();

        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].route_id, Some(8), "运行中的请求排在完成行之前");
        assert_eq!(rows[0].outcome, "running");
        assert_eq!(rows[0].tokens, None);
        let ledger = rows.iter().find(|row| row.id == "id-7").unwrap();
        assert_eq!(ledger.outcome, "success");
        assert_eq!(
            ledger.route_groups,
            vec!["自动".to_string(), "干活".to_string()]
        );
        assert_eq!(ledger.rule_target.as_deref(), Some("group/worker"));
        assert_eq!(ledger.served.as_deref(), Some("served-live"));

        let conflicting = rows.iter().find(|row| row.id == "id-12").unwrap();
        assert!(conflicting.route_groups.is_empty());
        assert_eq!(conflicting.served, None);
        assert_eq!(rows.iter().filter(|row| row.id == "live-7").count(), 1);
        assert!(rows.iter().all(|row| row.id != "live-12"));

        let mut old_done = live_row(7, Some(now - 1000), "awaiting_usage");
        old_done.model = "m1".into();
        old_done.eligible_overlay = false;
        let rows = merge_live(vec![row_for("id-7", 7, "m1", now - 1000)], &[old_done]);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].route_groups,
            vec!["自动".to_string(), "干活".to_string()]
        );
    }

    fn row_at(
        id: &str,
        route: i64,
        ts: i64,
        outcome: &str,
        tokens: Option<u64>,
    ) -> RouteHistoryRow {
        let mut row = completed_row(
            RawHistoryRecord {
                identity: id.into(),
                route_id: Some(route),
                session: "s1".into(),
                subagent: String::new(),
                timestamp_ms: ts,
                day: Local::now().date_naive(),
                model: "m1".into(),
                served: None,
                provider: String::new(),
                account: "a@x.com".into(),
                effort: "high".into(),
                status: match outcome {
                    "success" => Some(200),
                    "failed" => Some(500),
                    "cancelled" => Some(499),
                    _ => None,
                },
                tries: 1,
                handed_on: false,
                input: tokens,
                output: tokens,
                cache_read: None,
                duration_ms: Some(2000.0),
                ttft_ms: Some(1000.0),
                stop: String::new(),
                turn: None,
                turn_start_ms: None,
                local_source: false,
                timestamp_is_end: false,
            },
            None,
        );
        row.outcome = outcome.into();
        row.tokens = tokens;
        row
    }

    fn turn_of(
        route: i64,
        turn: i64,
        intent: &str,
        after: &str,
        time_ms: i64,
    ) -> (i64, TurnRecord) {
        held_turn_of(route, turn, false, intent, after, time_ms)
    }

    fn held_turn_of(
        route: i64,
        turn: i64,
        held: bool,
        intent: &str,
        after: &str,
        time_ms: i64,
    ) -> (i64, TurnRecord) {
        (
            route,
            TurnRecord {
                session: "s1".into(),
                subagent: String::new(),
                turn,
                held,
                intent: intent.into(),
                after: after.into(),
                sure: Some(0.9),
                fallback: String::new(),
                time_ms,
            },
        )
    }

    #[test]
    fn turns_fold_held_requests_into_groups() {
        let rows = vec![
            row_at("a", 1, 1_000, "success", Some(10)),
            row_at("b", 2, 2_000, "success", Some(20)),
            row_at("c", 3, 3_000, "success", Some(30)),
            row_at("d", 4, 4_000, "success", Some(40)),
            row_at("e", 5, 5_000, "failed", None),
        ];
        let turns = HashMap::from([
            turn_of(1, 1, "写功能", "", 1_000),
            held_turn_of(2, 1, true, "", "写功能", 2_000),
            turn_of(4, 2, "修 bug", "", 4_000),
            held_turn_of(5, 2, true, "", "", 5_000),
        ]);
        let mut annotated = rows;
        annotate_turns(&mut annotated, &turns);
        let groups = group_rows(annotated);

        assert_eq!(groups.len(), 3);
        let newest = &groups[0];
        assert_eq!(newest.turn, Some(2));
        assert_eq!(newest.count, 2);
        assert_eq!(newest.rule_intent.as_deref(), Some("修 bug"));
        assert_eq!(newest.intent_source, "measured");
        assert_eq!(newest.outcome, "failed", "组状态取最重的失败");
        assert_eq!(newest.tokens, None, "组内任一计数缺失则合计未知");
        let alone = &groups[1];
        assert_eq!(alone.turn, None);
        assert_eq!(alone.count, 1);
        assert_eq!(alone.requests[0].id, "c");
        let oldest = &groups[2];
        assert_eq!(oldest.turn, Some(1));
        assert_eq!(oldest.count, 2);
        assert_eq!(oldest.rule_intent.as_deref(), Some("写功能"));
        assert_eq!(oldest.tokens, Some(30), "输入与输出各 10、20，合计 30");
        assert!(oldest.tokens_per_second.is_some());

        assert_eq!(oldest.requests[0].id, "a");
        assert_eq!(oldest.requests[1].id, "b");

        let stale = HashMap::from([turn_of(1, 9, "旧轮", "", 1_000 + MATCH_TOLERANCE_MS * 5)]);
        let mut reused = vec![row_at("a", 1, 1_000, "success", Some(10))];
        annotate_turns(&mut reused, &stale);
        assert_eq!(reused[0].turn, None);

        let interleaved = vec![
            row_at("oa", 6, 6_000, "success", Some(1)),
            row_at("ob", 7, 7_000, "success", Some(1)),
            row_at("oc", 8, 8_000, "success", Some(1)),
            row_at("od", 9, 9_000, "success", Some(1)),
            row_at("oe", 10, 10_000, "success", Some(1)),
        ];
        let turns = HashMap::from([
            turn_of(6, 1, "写功能", "", 6_000),
            turn_of(7, 2, "修 bug", "", 7_000),
            held_turn_of(8, 2, true, "", "", 8_000),
            held_turn_of(9, 1, true, "", "", 9_000),
            held_turn_of(10, 2, true, "", "", 10_000),
        ]);
        let mut annotated = interleaved;
        annotate_turns(&mut annotated, &turns);
        let groups = group_rows(annotated);
        assert_eq!(groups.len(), 2, "两个轮次各自一组，续行不新开组");
        let turn_one = groups.iter().find(|group| group.turn == Some(1)).unwrap();
        assert_eq!(turn_one.count, 2, "轮次1 的续行跨过轮次2 的请求仍归本轮");
        assert_eq!(
            turn_one.rule_intent.as_deref(),
            Some("写功能"),
            "意图取轮次1 的开口"
        );
        let turn_two = groups.iter().find(|group| group.turn == Some(2)).unwrap();
        assert_eq!(turn_two.count, 3, "轮次2 的续行全部挂回轮次2 的开口");
        assert_eq!(
            turn_two.rule_intent.as_deref(),
            Some("修 bug"),
            "意图取轮次2 的开口"
        );

        let orphan = vec![
            row_at("xa", 11, 11_000, "success", Some(1)),
            row_at("xb", 12, 12_000, "success", Some(1)),
        ];
        let turns = HashMap::from([
            held_turn_of(11, 3, true, "", "", 11_000),
            held_turn_of(12, 3, true, "", "", 12_000),
        ]);
        let mut annotated = orphan;
        annotate_turns(&mut annotated, &turns);
        let groups = group_rows(annotated);
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].count, 2,
            "无开口的续行仍按轮次聚在一起，不逐条散开"
        );

        let out_of_order = vec![
            row_at("ya", 13, 13_000, "success", Some(1)),
            row_at("yb", 14, 14_000, "success", Some(1)),
        ];
        let turns = HashMap::from([
            held_turn_of(13, 4, true, "", "", 13_000),
            turn_of(14, 4, "", "", 14_000),
        ]);
        let mut annotated = out_of_order;
        annotate_turns(&mut annotated, &turns);
        let groups = group_rows(annotated);
        assert_eq!(groups.len(), 2, "开口总是新开组，不并入先到的续行组");
        assert_eq!(groups.iter().map(|group| group.count).sum::<usize>(), 2);

        let rows = vec![
            row_at("a", 1, 1_000, "success", Some(1)),
            row_at("b", 2, 2_000, "success", Some(1)),
            row_at("c", 3, 3_000, "success", Some(1)),
        ];
        let turns = HashMap::from([
            turn_of(1, 1, "", "", 1_000),
            held_turn_of(2, 1, true, "", "", 2_000),
        ]);
        let mut annotated = rows;
        annotate_turns(&mut annotated, &turns);
        let groups = group_rows(annotated);
        assert_eq!(groups.len(), 2, "前两行同轮合并，第三行无记录单独成组");

        let limited: Vec<_> = groups.into_iter().take(1).collect();
        assert_eq!(limited[0].count, 1);
        assert_eq!(limited[0].turn, None, "截断落在组边界，不把合并组拆开带入");
    }

    #[test]
    fn query_with_budget_reports_actual_covered_dates() {
        let path = temp_log("covered-dates");
        let now = noon_today();
        let today = now.date_naive();
        let two_days_ago = now - Duration::days(2);
        let early = line(
            1,
            &two_days_ago.to_rfc3339(),
            json!({"status": 200, "in": 10, "out": 5}),
        );
        let latest = line(
            2,
            &now.to_rfc3339(),
            json!({"status": 200, "in": 10, "out": 5}),
        );
        std::fs::write(&path, format!("{early}\n{latest}\n")).unwrap();
        let scope = HistoryScope {
            family: family(&["s1"]),
            routes: Vec::new(),
            turns: HashMap::new(),
        };
        let data = query_with_budget(&path, "s1", None, 50, scope, today, 8 * 1024 * 1024).unwrap();
        assert_eq!(data.scan_budget_bytes, 8 * 1024 * 1024);
        assert_eq!(
            data.covered_start_date.as_deref(),
            Some(two_days_ago.date_naive().to_string().as_str())
        );
        assert_eq!(
            data.covered_end_date.as_deref(),
            Some(today.to_string().as_str())
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn history_groups_compute_task_duration_cost_and_local_turns() {
        let pricing = AgyPricing::load(None, None);
        let make = |id: &str,
                    ts: i64,
                    ms: f64,
                    stop: &str,
                    turn: Option<i64>,
                    turn_start_ms: Option<i64>,
                    local: bool| {
            completed_row(
                RawHistoryRecord {
                    identity: id.into(),
                    route_id: None,
                    session: "s1".into(),
                    subagent: String::new(),
                    timestamp_ms: ts,
                    day: Local::now().date_naive(),
                    model: "gemini-4-neon".into(),
                    served: None,
                    provider: String::new(),
                    account: "a@x.com".into(),
                    effort: "high".into(),
                    status: Some(200),
                    tries: 1,
                    handed_on: false,
                    input: Some(1_000_000),
                    output: Some(100_000),
                    cache_read: Some(0),
                    duration_ms: Some(ms),
                    ttft_ms: Some(500.0),
                    stop: stop.into(),
                    turn,
                    turn_start_ms,
                    local_source: local,
                    timestamp_is_end: false,
                },
                Some(&pricing),
            )
        };
        // Antigravity 同轮两步应自动合并并按 turn_start_ms 算墙钟耗时与费用。
        let agy_rows = vec![
            make("a1", 102_000, 3_000.0, "", Some(1), Some(100_000), true),
            make("a2", 108_000, 4_000.0, "", Some(1), Some(100_000), true),
        ];
        let agy_groups = group_rows(agy_rows);
        assert_eq!(agy_groups.len(), 1);
        assert_eq!(agy_groups[0].count, 2);
        assert!((agy_groups[0].duration_ms.unwrap() - 12_000.0).abs() < 1.0);
        assert!((agy_groups[0].model_duration_ms.unwrap() - 7_000.0).abs() < 1.0);
        assert_eq!(agy_groups[0].cost_priced, 2);
        // builtin gemini-4-neon: $3/1M in + $15/1M out => 每步 $4.5，两步 $9.0
        assert!((agy_groups[0].cost.unwrap() - 9.0).abs() < 1e-6);

        // Magpie 无 TurnRecord 时按 tool_calls -> stop 折叠为一轮，之后的新请求单独成轮。
        let gw_rows = vec![
            make("g1", 200_000, 3_000.0, "tool_calls", None, None, false),
            make("g2", 208_000, 5_000.0, "stop", None, None, false),
            make("g3", 220_000, 4_000.0, "stop", None, None, false),
        ];
        let gw_groups = group_rows(gw_rows);
        assert_eq!(gw_groups.len(), 2);
        assert_eq!(gw_groups[0].count, 1);
        assert!((gw_groups[0].duration_ms.unwrap() - 4_000.0).abs() < 1.0);
        assert_eq!(gw_groups[1].count, 2);
        assert!((gw_groups[1].duration_ms.unwrap() - 13_000.0).abs() < 1.0);
        assert!((gw_groups[1].model_duration_ms.unwrap() - 8_000.0).abs() < 1.0);
    }
}
