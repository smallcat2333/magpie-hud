use crate::{http, live, telemetry, usage};
use chrono::{Datelike, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DateStatsView {
    pub date: String,
    pub earliest_date: String,
    pub latest_date: String,
    pub daily: usage::DailyStats,
    pub agent_stats: Vec<usage::AgentStats>,
    pub model_usage: Vec<usage::ModelUsage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_prices: BTreeMap<String, crate::agy::ModelPrice>,
    pub cost_error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MonthUsageView {
    pub month: String,
    pub earliest_date: String,
    pub latest_date: String,
    pub days: Vec<MonthDayUsage>,
    pub agent_days: Vec<MonthAgentUsage>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MonthAgentUsage {
    pub agent: String,
    pub caller_key_id: String,
    pub caller_key_name: String,
    pub days: Vec<MonthDayUsage>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MonthDayUsage {
    pub date: String,
    pub tokens: u64,
    pub requests: u64,
}

pub const DEFAULT_RECENT_DAYS: u32 = 7;
pub const MAX_RECENT_DAYS: u32 = 14;
pub(crate) const RECENT_DAYS_GATEWAY_TIMEOUT: Duration = Duration::from_millis(1500);
const RECENT_DAYS_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DayMetricPoint {
    pub date: String,
    pub tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_denominator_tokens: u64,
    pub cache_hit_rate: Option<f64>,
    pub requests: u64,
    pub tokens_per_second: Option<f64>,
    pub cost: Option<f64>,
    pub priced_requests: u64,
    pub cost_per_call: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub task_count: u64,
    pub task_duration_ms: Option<f64>,
    pub task_model_ms: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AgentRecentDays {
    pub agent: String,
    pub caller_key_id: String,
    pub caller_key_name: String,
    pub days: Vec<DayMetricPoint>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RecentDaysView {
    pub end_date: String,
    pub days: Vec<DayMetricPoint>,
    pub agent_days: Vec<AgentRecentDays>,
}

#[derive(Clone, Debug)]
pub(crate) struct DayPoints {
    pub date: NaiveDate,
    pub overall: DayMetricPoint,
    pub agents: Vec<(String, String, String, DayMetricPoint)>,
}

#[derive(Clone)]
struct CachedDayStats {
    host: String,
    file_created: Option<SystemTime>,
    file_modified: Option<SystemTime>,
    file_len: u64,
    read_at: Instant,
    view: DateStatsView,
}

#[derive(Clone)]
struct CachedRecentDays {
    host: String,
    file_modified: Option<SystemTime>,
    file_len: u64,
    read_at: Instant,
    includes_end_day: bool,
    points: Vec<DayPoints>,
}

#[derive(Default)]
pub struct HistoryCache {
    days: HashMap<NaiveDate, CachedDayStats>,
    recent_days: HashMap<(NaiveDate, u32), CachedRecentDays>,
}

impl HistoryCache {
    pub fn fresh(
        &self,
        day: NaiveDate,
        host: &str,
        created: Option<SystemTime>,
        modified: Option<SystemTime>,
        len: u64,
        today: NaiveDate,
    ) -> Option<DateStatsView> {
        let cached = self.days.get(&day)?;
        if cached.host == host
            && cached.file_created == created
            && cached.file_modified == modified
            && cached.file_len == len
            && cached.read_at.elapsed() < Duration::from_secs(60)
            && cached.view.cost_error.is_none()
        {
            let mut view = cached.view.clone();
            view.latest_date = today.to_string();
            Some(view)
        } else {
            None
        }
    }

    pub fn store(
        &mut self,
        day: NaiveDate,
        host: String,
        created: Option<SystemTime>,
        modified: Option<SystemTime>,
        len: u64,
        view: DateStatsView,
    ) {
        if view.cost_error.is_some() {
            return;
        }
        if self.days.len() >= 32 {
            self.days.clear();
        }
        self.days.insert(
            day,
            CachedDayStats {
                host,
                file_created: created,
                file_modified: modified,
                file_len: len,
                read_at: Instant::now(),
                view,
            },
        );
    }

    pub(crate) fn fresh_recent(
        &self,
        end_day: NaiveDate,
        days: u32,
        host: &str,
        modified: Option<SystemTime>,
        len: u64,
        includes_end_day: bool,
    ) -> Option<Vec<DayPoints>> {
        let cached = self.recent_days.get(&(end_day, days))?;
        if cached.host == host
            && cached.file_modified == modified
            && cached.file_len == len
            && cached.includes_end_day == includes_end_day
            && cached.read_at.elapsed() < RECENT_DAYS_CACHE_TTL
        {
            Some(cached.points.clone())
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn store_recent(
        &mut self,
        end_day: NaiveDate,
        days: u32,
        host: String,
        modified: Option<SystemTime>,
        len: u64,
        includes_end_day: bool,
        points: Vec<DayPoints>,
    ) {
        if self.recent_days.len() >= 16 {
            self.recent_days.clear();
        }
        self.recent_days.insert(
            (end_day, days),
            CachedRecentDays {
                host,
                file_modified: modified,
                file_len: len,
                read_at: Instant::now(),
                includes_end_day,
                points,
            },
        );
    }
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

fn iqr_summary_u32(
    values: &[u32],
    paired: Option<&[Option<u32>]>,
    allow_zero: bool,
) -> Option<(f64, Option<f64>)> {
    let mut pairs: Vec<(f64, Option<f64>)> = Vec::with_capacity(values.len());
    for (i, &raw) in values.iter().enumerate() {
        if !allow_zero && raw == 0 {
            continue;
        }
        let p = paired
            .and_then(|arr| arr.get(i).copied().flatten())
            .map(|v| v as f64);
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

fn day_metric_point_from_iter<'a>(
    date: NaiveDate,
    daily: &usage::DailyStats,
    model_usage: impl Iterator<Item = &'a usage::ModelUsage>,
) -> DayMetricPoint {
    let mut ttft_samples = Vec::new();
    let mut task_durations = Vec::new();
    let mut task_model_durations: Vec<Option<u32>> = Vec::new();
    let mut scoped_task_count = 0_u64;
    for row in model_usage {
        scoped_task_count = scoped_task_count.saturating_add(row.task_count);
        ttft_samples.extend_from_slice(&row.ttft_ms_samples);
        if !row.task_durations.is_empty() {
            let has_model = row.task_model_durations.len() == row.task_durations.len();
            for (idx, &dur) in row.task_durations.iter().enumerate() {
                task_durations.push(dur);
                task_model_durations.push(has_model.then(|| row.task_model_durations[idx]));
            }
        }
    }
    let ttft_ms = iqr_summary_u32(&ttft_samples, None, true)
        .map(|(mean, _)| mean)
        .or(daily.ttft_ms);
    let (task_duration_ms, task_model_ms) = if let Some((mean, paired)) =
        iqr_summary_u32(&task_durations, Some(&task_model_durations), false)
    {
        (Some(mean), paired)
    } else {
        (daily.task_duration_ms, daily.task_model_ms)
    };
    let task_count = if scoped_task_count > 0 {
        scoped_task_count
    } else {
        daily.task_count
    };
    DayMetricPoint {
        date: date.to_string(),
        tokens: daily.tokens,
        input_tokens: daily.input_tokens,
        output_tokens: daily.output_tokens,
        cache_read_tokens: daily.cache_read_tokens,
        cache_denominator_tokens: daily.cache_denominator_tokens,
        cache_hit_rate: daily.cache_hit_rate,
        requests: daily.requests,
        tokens_per_second: daily.tokens_per_second,
        cost: daily.cost,
        priced_requests: daily.priced_requests,
        cost_per_call: daily.cost_per_call,
        ttft_ms,
        task_count,
        task_duration_ms,
        task_model_ms,
    }
}

pub fn day_metric_point(
    date: NaiveDate,
    daily: &usage::DailyStats,
    model_usage: &[usage::ModelUsage],
) -> DayMetricPoint {
    day_metric_point_from_iter(date, daily, model_usage.iter())
}

pub(crate) fn day_points(
    date: NaiveDate,
    daily: &usage::DailyStats,
    agent_stats: &[usage::AgentStats],
    model_usage: &[usage::ModelUsage],
) -> DayPoints {
    let overall = day_metric_point(date, daily, model_usage);
    let agents = agent_stats
        .iter()
        .map(|group| {
            let group_name_key = if group.caller_key_id.is_empty() {
                group.caller_key_name.as_str()
            } else {
                ""
            };
            let point = day_metric_point_from_iter(
                date,
                &group.daily,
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
            (
                group.agent.clone(),
                group.caller_key_id.clone(),
                group.caller_key_name.clone(),
                point,
            )
        })
        .collect();
    DayPoints {
        date,
        overall,
        agents,
    }
}

pub(crate) fn assemble_recent_days(end_day: NaiveDate, day_list: &[DayPoints]) -> RecentDaysView {
    type AgentKey = (String, String, String);
    struct AgentBucket {
        caller_key_name: String,
        days: Vec<DayMetricPoint>,
        total_requests: u64,
    }
    let total_days = day_list.len();
    let days: Vec<DayMetricPoint> = day_list.iter().map(|d| d.overall.clone()).collect();
    let mut order: Vec<AgentKey> = Vec::new();
    let mut groups: HashMap<AgentKey, AgentBucket> = HashMap::new();
    for (idx, day) in day_list.iter().enumerate() {
        for (agent, caller_key_id, caller_key_name, point) in &day.agents {
            let name_key = if caller_key_id.is_empty() {
                caller_key_name.clone()
            } else {
                String::new()
            };
            let key = (agent.clone(), caller_key_id.clone(), name_key);
            let entry = groups.entry(key.clone()).or_insert_with(|| {
                order.push(key);
                let blanks = day_list
                    .iter()
                    .map(|d| DayMetricPoint {
                        date: d.date.to_string(),
                        ..Default::default()
                    })
                    .collect();
                AgentBucket {
                    caller_key_name: caller_key_name.clone(),
                    days: blanks,
                    total_requests: 0,
                }
            });
            if !caller_key_name.is_empty() {
                entry.caller_key_name.clone_from(caller_key_name);
            }
            if idx < total_days {
                entry.days[idx] = point.clone();
            }
            entry.total_requests = entry.total_requests.saturating_add(point.requests);
        }
    }
    let mut ranked: Vec<(u64, AgentRecentDays)> = order
        .into_iter()
        .filter_map(|key| {
            let bucket = groups.remove(&key)?;
            Some((
                bucket.total_requests,
                AgentRecentDays {
                    agent: key.0,
                    caller_key_id: key.1,
                    caller_key_name: bucket.caller_key_name,
                    days: bucket.days,
                },
            ))
        })
        .collect();
    ranked.sort_by(|(l_req, l), (r_req, r)| {
        r_req
            .cmp(l_req)
            .then_with(|| l.agent.cmp(&r.agent))
            .then_with(|| l.caller_key_id.cmp(&r.caller_key_id))
            .then_with(|| l.caller_key_name.cmp(&r.caller_key_name))
    });
    RecentDaysView {
        end_date: end_day.to_string(),
        days,
        agent_days: ranked.into_iter().map(|(_, group)| group).collect(),
    }
}

pub struct FetchedDay {
    pub daily: usage::DailyStats,
    pub agent_stats: Vec<usage::AgentStats>,
    pub model_usage: Vec<usage::ModelUsage>,
    pub model_prices: BTreeMap<String, crate::agy::ModelPrice>,
    pub scanned_earliest: Option<NaiveDate>,
    pub cost_error: Option<String>,
}

pub fn view_from_snapshot(snapshot: &usage::RouteSnapshot, today: NaiveDate) -> DateStatsView {
    DateStatsView {
        date: snapshot.date.clone(),
        earliest_date: snapshot.earliest_date.clone(),
        latest_date: today.to_string(),
        daily: snapshot.daily.clone(),
        agent_stats: snapshot.agent_stats.clone(),
        model_usage: snapshot.model_usage.clone(),
        model_prices: snapshot.model_prices.clone(),
        cost_error: snapshot.cost_error.clone(),
    }
}

pub fn assemble_day(
    day: NaiveDate,
    today: NaiveDate,
    snapshot_earliest: &str,
    fetched: FetchedDay,
) -> DateStatsView {
    let mut current_earliest =
        NaiveDate::parse_from_str(snapshot_earliest, "%Y-%m-%d").unwrap_or(today);
    if let Some(earliest) = fetched.scanned_earliest {
        current_earliest = current_earliest.min(earliest);
    }
    DateStatsView {
        date: day.to_string(),
        earliest_date: current_earliest.to_string(),
        latest_date: today.to_string(),
        daily: fetched.daily,
        agent_stats: fetched.agent_stats,
        model_usage: fetched.model_usage,
        model_prices: fetched.model_prices,
        cost_error: fetched.cost_error,
    }
}

pub fn parse_date(input: &str, today: NaiveDate) -> Result<NaiveDate, String> {
    let day = NaiveDate::parse_from_str(input.trim(), "%Y-%m-%d")
        .map_err(|_| "日期格式无效，应为 YYYY-MM-DD".to_string())?;
    if day.format("%Y-%m-%d").to_string() != input.trim() {
        return Err("日期格式无效，应为 YYYY-MM-DD".into());
    }
    if day > today {
        return Err("不能查看未来日期的统计".into());
    }
    Ok(day)
}

pub fn fetch_day(
    path: &Path,
    host: &str,
    day: NaiveDate,
    include_unassociated: bool,
    classify_http: bool,
) -> Result<FetchedDay, String> {
    fetch_day_with_extra(
        path,
        None,
        &crate::agy::AgyPricing::default(),
        host,
        day,
        include_unassociated,
        classify_http,
    )
}

pub fn fetch_day_with_extra(
    path: &Path,
    extra_path: Option<&Path>,
    pricing: &crate::agy::AgyPricing,
    host: &str,
    day: NaiveDate,
    include_unassociated: bool,
    classify_http: bool,
) -> Result<FetchedDay, String> {
    let extras: Vec<std::path::PathBuf> = extra_path.into_iter().map(Path::to_path_buf).collect();
    fetch_day_with_extras(
        path,
        &extras,
        pricing,
        host,
        day,
        include_unassociated,
        classify_http,
    )
}

pub fn fetch_day_with_extras(
    path: &Path,
    extra_paths: &[std::path::PathBuf],
    pricing: &crate::agy::AgyPricing,
    host: &str,
    day: NaiveDate,
    include_unassociated: bool,
    classify_http: bool,
) -> Result<FetchedDay, String> {
    let mut gateway_online = true;
    fetch_day_with_options(
        path,
        extra_paths,
        pricing,
        host,
        day,
        include_unassociated,
        classify_http,
        Duration::from_secs(5),
        &mut gateway_online,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fetch_day_with_options(
    path: &Path,
    extra_paths: &[std::path::PathBuf],
    pricing: &crate::agy::AgyPricing,
    host: &str,
    day: NaiveDate,
    include_unassociated: bool,
    classify_http: bool,
    gateway_timeout: Duration,
    gateway_online: &mut bool,
) -> Result<FetchedDay, String> {
    let paths: Vec<&Path> = std::iter::once(path)
        .chain(extra_paths.iter().map(std::path::PathBuf::as_path))
        .collect();
    let usage::DayStatsScan {
        mut daily,
        mut agent_stats,
        model_usage,
        earliest: scanned_earliest,
        local_costs,
        has_gateway,
    } = usage::scan_day_stats_many(&paths, day, include_unassociated, pricing)?;
    let period = format!("{day}..{day}");
    let mut gateway_applied = false;
    let mut cost_error = if has_gateway || local_costs.is_empty() {
        if *gateway_online {
            match live::gateway_url(host) {
                Ok(base) => {
                    let agent = http::client(gateway_timeout);
                    let url = format!("{base}/v1/magpie/usage?period={period}");
                    match http::read_json::<telemetry::Usage>(&agent, &url, classify_http) {
                        Ok(usage) => match telemetry::apply_history_usage(
                            &mut daily,
                            &mut agent_stats,
                            day,
                            &period,
                            &usage,
                        ) {
                            Ok(()) => {
                                gateway_applied = true;
                                None
                            }
                            Err(err) => Some(err),
                        },
                        Err(error) => {
                            *gateway_online = false;
                            Some(error)
                        }
                    }
                }
                Err(error) => {
                    *gateway_online = false;
                    Some(error)
                }
            }
        } else {
            Some("Magpie 网关不可达".into())
        }
    } else {
        None
    };
    if telemetry::apply_local_history_costs(
        &mut daily,
        &mut agent_stats,
        &local_costs,
        gateway_applied,
        has_gateway,
    ) {
        cost_error = None;
    }
    let model_prices = pricing.prices_for_models(model_usage.iter().map(|m| m.model.as_str()));
    Ok(FetchedDay {
        daily,
        agent_stats,
        model_usage,
        model_prices,
        scanned_earliest,
        cost_error,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn fetch_recent_days_with_extra(
    path: &Path,
    extra_path: Option<&Path>,
    pricing: &crate::agy::AgyPricing,
    host: &str,
    date: &str,
    days: u32,
    today: NaiveDate,
    include_unassociated: bool,
    classify_http: bool,
) -> Result<RecentDaysView, String> {
    let clamped = days.clamp(1, MAX_RECENT_DAYS);
    let end_day = parse_date(date, today)?;
    let start_day = end_day - chrono::Duration::days(i64::from(clamped - 1));
    let extras: Vec<std::path::PathBuf> = extra_path.into_iter().map(Path::to_path_buf).collect();
    let mut gateway_online = true;
    let mut collected = Vec::with_capacity(clamped as usize);
    let mut day = start_day;
    loop {
        let fetched = fetch_day_with_options(
            path,
            &extras,
            pricing,
            host,
            day,
            include_unassociated,
            classify_http,
            RECENT_DAYS_GATEWAY_TIMEOUT,
            &mut gateway_online,
        )?;
        collected.push(day_points(
            day,
            &fetched.daily,
            &fetched.agent_stats,
            &fetched.model_usage,
        ));
        if day >= end_day {
            break;
        }
        day = day.succ_opt().ok_or("日期超出支持范围")?;
    }
    Ok(assemble_recent_days(end_day, &collected))
}

pub fn month_usage(
    path: &Path,
    month: &str,
    today: NaiveDate,
    include_unassociated: bool,
) -> Result<MonthUsageView, String> {
    month_usage_with_extra(path, None, month, today, include_unassociated)
}

pub fn month_usage_with_extra(
    path: &Path,
    extra_path: Option<&Path>,
    month: &str,
    today: NaiveDate,
    include_unassociated: bool,
) -> Result<MonthUsageView, String> {
    let extras: Vec<std::path::PathBuf> = extra_path.into_iter().map(Path::to_path_buf).collect();
    month_usage_with_extras(path, &extras, month, today, include_unassociated)
}

pub fn month_usage_with_extras(
    path: &Path,
    extra_paths: &[std::path::PathBuf],
    month: &str,
    today: NaiveDate,
    include_unassociated: bool,
) -> Result<MonthUsageView, String> {
    let (month, start, end) = parse_month(month.trim(), today)?;
    let paths: Vec<&Path> = std::iter::once(path)
        .chain(extra_paths.iter().map(std::path::PathBuf::as_path))
        .collect();
    let (days, agent_days, scanned_earliest) =
        usage::scan_month_scoped_usage_many(&paths, start, end, include_unassociated)?;
    let today = Local::now().date_naive();
    let earliest = scanned_earliest
        .map(|date| date.min(today))
        .unwrap_or(today);
    Ok(MonthUsageView {
        month,
        earliest_date: earliest.to_string(),
        latest_date: today.to_string(),
        agent_days: agent_days
            .into_iter()
            .map(
                |(agent, caller_key_id, caller_key_name, days)| MonthAgentUsage {
                    agent,
                    caller_key_id,
                    caller_key_name,
                    days: days
                        .into_iter()
                        .map(|day| MonthDayUsage {
                            date: day.date.to_string(),
                            tokens: day.tokens,
                            requests: day.requests,
                        })
                        .collect(),
                },
            )
            .collect(),
        days: days
            .into_iter()
            .map(|day| MonthDayUsage {
                date: day.date.to_string(),
                tokens: day.tokens,
                requests: day.requests,
            })
            .collect(),
    })
}

pub fn parse_month(
    input: &str,
    today: NaiveDate,
) -> Result<(String, NaiveDate, NaiveDate), String> {
    if input.len() != 7 || input.as_bytes().get(4) != Some(&b'-') {
        return Err("月份格式无效，应为 YYYY-MM".into());
    }
    let start = NaiveDate::parse_from_str(&format!("{input}-01"), "%Y-%m-%d")
        .map_err(|_| "月份格式无效，应为 YYYY-MM".to_string())?;
    if start.format("%Y-%m").to_string() != input {
        return Err("月份格式无效，应为 YYYY-MM".into());
    }
    let next = if start.month() == 12 {
        NaiveDate::from_ymd_opt(start.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(start.year(), start.month() + 1, 1)
    }
    .ok_or("月份超出支持范围")?;
    let end = next.pred_opt().ok_or("月份超出支持范围")?;
    let this_month =
        NaiveDate::from_ymd_opt(today.year(), today.month(), 1).ok_or("无法确定当前月份")?;
    if start > this_month {
        return Err("不能查看未来月份的热力日历".into());
    }
    Ok((input.to_string(), start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_and_future_months_before_scanning() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 23).unwrap();
        let (label, start, end) = parse_month("2026-02", today).unwrap();
        assert_eq!(label, "2026-02");
        assert_eq!(start, NaiveDate::from_ymd_opt(2026, 2, 1).unwrap());
        assert_eq!(end, NaiveDate::from_ymd_opt(2026, 2, 28).unwrap());
        let (_, _, leap_end) = parse_month("2024-02", today).unwrap();
        assert_eq!(leap_end, NaiveDate::from_ymd_opt(2024, 2, 29).unwrap());
        assert!(parse_month("2028-02", today)
            .unwrap_err()
            .contains("未来月份"));
        assert!(parse_month("2026-11", today)
            .unwrap_err()
            .contains("未来月份"));
        for invalid in [
            "2026-13", "2026-00", "2026-1", "2026-1-", "2026/01", "2026-01x", "12026-01",
            "2026-1a", "",
        ] {
            assert!(parse_month(invalid, today).is_err(), "{invalid} 不应通过");
        }
        let (_, _, december_end) = parse_month("2025-12", today).unwrap();
        assert_eq!(december_end, NaiveDate::from_ymd_opt(2025, 12, 31).unwrap());
    }

    #[test]
    fn daily_stats_accumulates_input_tokens_alongside_output_and_cache() {
        let day = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let mut ledger = usage::UsageLedger::new(day);
        let stamp = day
            .and_hms_opt(11, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .unwrap()
            .to_rfc3339();
        let line1 = serde_json::json!({
            "t": stamp,
            "rid": "r1",
            "session": "s1",
            "agent": "Claude Code",
            "provider": "claude",
            "providerAccount": "a@example.com",
            "model": "claude-opus-4-6",
            "effort": "high",
            "in": 1200,
            "out": 300,
            "cache_read": 4800,
            "ms": 2500,
            "ttft_ms": 500,
            "status": 200
        })
        .to_string();
        let line2 = serde_json::json!({
            "t": stamp,
            "rid": "r2",
            "session": "s2",
            "agent": "Codex",
            "provider": "codex",
            "providerAccount": "b@example.com",
            "model": "gpt-6.2-sol",
            "effort": "medium",
            "in": 800,
            "out": 200,
            "cache_read": 1200,
            "ms": 2000,
            "ttft_ms": 400,
            "status": 200
        })
        .to_string();
        ledger.ingest(line1.as_bytes());
        ledger.ingest(line2.as_bytes());

        let (daily, agents, _) = ledger.day_stats();
        assert_eq!(daily.input_tokens, 2000);
        assert_eq!(daily.output_tokens, 500);
        assert_eq!(daily.cache_read_tokens, 6000);
        assert_eq!(daily.tokens, 8500);
        assert_eq!(daily.cache_denominator_tokens, 8000);

        let claude = agents
            .iter()
            .find(|a| a.agent == "Claude Code")
            .expect("claude agent stats");
        assert_eq!(claude.daily.input_tokens, 1200);
        assert_eq!(claude.daily.output_tokens, 300);
        assert_eq!(claude.daily.cache_read_tokens, 4800);

        let snap = ledger.snapshot("127.0.0.1:8080", "ok", None);
        assert_eq!(snap.daily.input_tokens, 2000);
        let s1 = snap.sessions.iter().find(|s| s.id == "s1").unwrap();
        assert_eq!(s1.daily.input_tokens, 1200);
    }

    #[test]
    fn day_metric_point_computes_iqr_and_falls_back_to_daily() {
        let date = NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
        let daily = usage::DailyStats {
            requests: 5,
            tokens: 10_000,
            input_tokens: 2_000,
            output_tokens: 1_000,
            cache_read_tokens: 7_000,
            cache_denominator_tokens: 9_000,
            cache_hit_rate: Some(7_000.0 / 9_000.0),
            tokens_per_second: Some(80.0),
            cost: Some(0.25),
            priced_requests: 5,
            cost_per_call: Some(0.05),
            ttft_ms: Some(999.0),
            task_count: 3,
            task_duration_ms: Some(4000.0),
            task_model_ms: Some(2500.0),
            ..Default::default()
        };

        // 5 samples with extreme low/high outliers: Q1=200, Q3=400 -> kept [200, 300, 400], mean=300
        let model_row = usage::ModelUsage {
            agent: "Claude Code".into(),
            model: "claude-opus-4-6".into(),
            task_count: 5,
            ttft_ms_samples: vec![10, 200, 300, 400, 9000],
            task_durations: vec![100, 2000, 3000, 4000, 90_000],
            task_model_durations: vec![50, 1000, 1500, 2000, 40_000],
            ..Default::default()
        };
        let point = day_metric_point(date, &daily, &[model_row]);
        assert_eq!(point.date, "2026-10-21");
        assert_eq!(point.input_tokens, 2_000);
        assert_eq!(point.output_tokens, 1_000);
        assert_eq!(point.cache_read_tokens, 7_000);
        assert_eq!(point.task_count, 5);
        assert!((point.ttft_ms.unwrap() - 300.0).abs() < 1e-6);
        assert!((point.task_duration_ms.unwrap() - 3000.0).abs() < 1e-6);
        assert!((point.task_model_ms.unwrap() - 1500.0).abs() < 1e-6);

        // Without model samples, falls back to daily stats.
        let fallback = day_metric_point(date, &daily, &[]);
        assert_eq!(fallback.ttft_ms, Some(999.0));
        assert_eq!(fallback.task_duration_ms, Some(4000.0));
        assert_eq!(fallback.task_model_ms, Some(2500.0));
        assert_eq!(fallback.task_count, 3);
    }

    #[test]
    fn fetch_recent_days_short_circuits_offline_gateway() {
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(false).unwrap();
            // Accept first connection and immediately close without response to trigger HTTP error.
            if let Ok((stream, _)) = listener.accept() {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "hud-core-recent-offline-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.jsonl");
        let end_day = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let mut lines = String::new();
        for offset in (0..4).rev() {
            let d = end_day - chrono::Duration::days(offset);
            let ts = d
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_local_timezone(Local)
                .single()
                .unwrap()
                .to_rfc3339();
            lines.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "t": ts,
                    "rid": format!("r-{offset}"),
                    "session": format!("s-{offset}"),
                    "agent": "Claude Code",
                    "provider": "claude",
                    "providerAccount": "a@example.com",
                    "model": "claude-opus-4-6",
                    "effort": "high",
                    "in": 100 * (offset + 1),
                    "out": 50,
                    "cache_read": 200,
                    "ms": 1500,
                    "ttft_ms": 300,
                    "status": 200
                })
            ));
        }
        std::fs::write(&path, lines).unwrap();

        let view = fetch_recent_days_with_extra(
            &path,
            None,
            &crate::agy::AgyPricing::default(),
            &addr.to_string(),
            &end_day.to_string(),
            4,
            end_day,
            false,
            false,
        )
        .unwrap();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "网关失败后应短路后续日期 HTTP"
        );
        assert_eq!(view.end_date, "2026-10-20");
        assert_eq!(view.days.len(), 4);
        assert_eq!(view.days[0].date, "2026-10-17");
        assert_eq!(view.days[3].date, "2026-10-20");
        assert_eq!(view.days[0].input_tokens, 400);
        assert_eq!(view.days[3].input_tokens, 100);
    }
}
