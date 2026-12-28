use crate::{live, usage};
use chrono::{DateTime, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetailContext {
    pub metric: String,
    pub date: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub session: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DetailData {
    pub start: String,
    pub end: String,
    pub rows: Vec<usage::UsageDetailRow>,
    pub costs: Vec<CostGroup>,
    pub cycles: Vec<Cycle>,
    pub warnings: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CostGroup {
    pub session: String,
    pub row_ids: Vec<String>,
    pub cost: f64,
    pub priced: u64,
    pub unpriced: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Cycle {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_source: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_pool: Option<String>,
    pub provider: String,
    pub account: String,
    pub window: String,
    pub start: i64,
    pub end: i64,
    pub observed_at: i64,
    pub remaining: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    at: String,
    left: Option<f64>,
    start: Option<String>,
    resets_at: Option<String>,
}

pub fn parse_range(start: &str, end: &str) -> Result<(NaiveDate, NaiveDate), String> {
    let parse = |s: &str| {
        NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .ok()
            .filter(|date| date.to_string() == s)
            .ok_or_else(|| "日期格式应为 YYYY-MM-DD".to_string())
    };
    let a = parse(start)?;
    let b = parse(end)?;
    if a > b {
        return Err("开始日期不能晚于结束日期".into());
    }
    if b > Local::now().date_naive() {
        return Err("不能查询未来日期".into());
    }
    if (b - a).num_days() > 365 {
        return Err("一次最多查询 366 天，请缩小日期范围".into());
    }
    Ok((a, b))
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetailFilters {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_only: bool,
    #[serde(default)]
    pub source_keys: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default)]
    pub account_keys: Vec<String>,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub session: String,
}

impl DetailFilters {
    pub(crate) fn matches(&self, row: &usage::UsageDetailRow, account_key: &str) -> bool {
        (!self.local_only || row.local_source)
            && (self.source_keys.is_empty()
                || self
                    .source_keys
                    .iter()
                    .any(|key| crate::harness::matches(key, &row.agent, &row.source_key)))
            && (self.models.is_empty() || self.models.contains(&row.model))
            && (self.providers.is_empty() || self.providers.contains(&row.provider))
            && (self.account_keys.is_empty() || self.account_keys.iter().any(|k| *k == account_key))
            && (self.efforts.is_empty() || self.efforts.contains(&row.effort))
            && (self.session.is_empty() || self.session == row.session)
    }
}

fn read_price_page(
    client: &ureq::Agent,
    url: &str,
    classify_http: bool,
) -> Result<PricePage, String> {
    crate::http::read_json(client, url, classify_http)
}

pub fn query(
    path: &Path,
    host: &str,
    start: &str,
    end: &str,
    filters: &DetailFilters,
) -> Result<DetailData, String> {
    query_mode(path, host, start, end, filters, false, false)
}

pub fn query_mode(
    path: &Path,
    host: &str,
    start: &str,
    end: &str,
    filters: &DetailFilters,
    include_unassociated: bool,
    classify_http: bool,
) -> Result<DetailData, String> {
    query_mode_with_extra(
        path,
        None,
        &crate::agy::AgyPricing::default(),
        host,
        start,
        end,
        filters,
        include_unassociated,
        classify_http,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn query_mode_with_extra(
    path: &Path,
    extra_path: Option<&Path>,
    pricing: &crate::agy::AgyPricing,
    host: &str,
    start: &str,
    end: &str,
    filters: &DetailFilters,
    include_unassociated: bool,
    classify_http: bool,
) -> Result<DetailData, String> {
    let extras: Vec<std::path::PathBuf> = extra_path.into_iter().map(Path::to_path_buf).collect();
    query_mode_with_extras(
        path,
        &extras,
        Vec::new(),
        pricing,
        host,
        start,
        end,
        filters,
        include_unassociated,
        classify_http,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn query_mode_with_extras(
    path: &Path,
    extra_paths: &[std::path::PathBuf],
    local_cycles: Vec<Cycle>,
    pricing: &crate::agy::AgyPricing,
    host: &str,
    start: &str,
    end: &str,
    filters: &DetailFilters,
    include_unassociated: bool,
    classify_http: bool,
) -> Result<DetailData, String> {
    let (a, b) = parse_range(start, end)?;
    let paths: Vec<&Path> = std::iter::once(path)
        .chain(extra_paths.iter().map(std::path::PathBuf::as_path))
        .collect();
    let mut rows = usage::scan_detail_rows_many(&paths, a, b, include_unassociated)?;
    if rows.len() > 200_000 {
        return Err("所选范围超过 20 万条请求，请缩小日期范围".into());
    }

    rows.retain(|row| {
        let account_key = serde_json::to_string(&[&row.provider, &row.account]).unwrap_or_default();
        filters.matches(row, &account_key)
    });
    let mut data = DetailData {
        start: start.into(),
        end: end.into(),
        rows,
        costs: vec![],
        cycles: local_cycles,
        warnings: vec![],
    };
    let period = format!("{a}..{b}");
    if !data.rows.is_empty() {
        let mut gateway_rows = Vec::new();
        for row in &data.rows {
            if row.local_source {
                if row.cost_matchable {
                    if let Some(cost) = pricing
                        .price(&row.model, row.input, row.output, row.cache_read)
                        .or(row.local_cost)
                    {
                        data.costs.push(CostGroup {
                            session: row.session.clone(),
                            row_ids: vec![row.id.clone()],
                            cost,
                            priced: 1,
                            unpriced: 0,
                        });
                    }
                }
            } else {
                gateway_rows.push(row.clone());
            }
        }
        if !gateway_rows.is_empty() {
            match live::gateway_url(host) {
                Ok(base) => {
                    let scope = pricing_scope(&gateway_rows);
                    let client = live::client(Duration::from_secs(5));
                    let (costs, warnings) = request_costs(&gateway_rows, &period, |offset| {
                        read_price_page(&client, &format!("{base}/v1/magpie/usage/requests?period={period}&via=through&limit=500&offset={offset}{scope}"), classify_http)
                    });
                    data.costs.extend(costs);
                    data.warnings.extend(warnings);
                }
                Err(_) => data.warnings.push("网关地址无效，逐请求费用未读取".into()),
            }
        }
    }
    match read_cycles(
        &path.with_file_name("quota-history.json"),
        !data.cycles.is_empty(),
    ) {
        Ok((cycles, missing)) => {
            data.cycles.extend(cycles);
            if missing {
                data.warnings
                    .push("部分额度历史未记录周期边界，未推算为重置周期".into());
            }
        }
        Err(e) => data.warnings.push(e),
    }
    data.cycles.sort_by_key(|c| std::cmp::Reverse(c.start));
    Ok(data)
}

fn pricing_scope(rows: &[usage::UsageDetailRow]) -> String {
    let Some(first) = rows.first() else {
        return String::new();
    };
    let mut query = String::new();
    for (name, value, common) in [
        (
            "provider",
            first.provider.as_str(),
            rows.iter().all(|r| r.provider == first.provider),
        ),
        (
            "account",
            first.account.as_str(),
            rows.iter().all(|r| r.account == first.account),
        ),
    ] {
        if value.is_empty() || !common {
            continue;
        }
        query.push('&');
        query.push_str(name);
        query.push('=');
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                query.push(byte as char);
            } else {
                query.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    query
}

#[derive(Deserialize)]
struct PricePage {
    period: String,
    offset: usize,
    total: usize,
    rows: Vec<PricedRequest>,
}

#[derive(Clone, Deserialize, PartialEq)]
struct PricedRequest {
    t: String,
    route_id: Option<i64>,
    status: Option<u16>,
    #[serde(default)]
    rid: String,
    #[serde(default)]
    session: String,
    #[serde(default)]
    subagent: Option<String>,
    #[serde(default)]
    host: String,
    #[serde(default)]
    provider: String,
    #[serde(default, rename = "providerAccount")]
    account: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    source: String,
    #[serde(default, rename = "in")]
    input: u64,
    #[serde(default, rename = "out")]
    output: u64,
    #[serde(default)]
    cache_read: u64,
    priced: bool,
    cost: Option<f64>,
}

impl PricedRequest {
    fn identity(&self) -> Option<String> {
        let time = stamp(&self.t)?;
        Some(usage::request_identity(
            &self.route_id.map(|id| id.to_string()).unwrap_or_default(),
            time,
            if self.account.is_empty() {
                &self.host
            } else {
                &self.account
            },
            &self
                .status
                .map(|status| status.to_string())
                .unwrap_or_default(),
            &self.rid,
            usage::RequestScope {
                session: &self.session,
                subagent: self.subagent.as_deref().unwrap_or(""),
                provider: &self.provider,
            },
        ))
    }
    fn matches(&self, row: &usage::UsageDetailRow) -> bool {
        self.kind != "routing"
            && self.source.is_empty()
            && self.session == row.session
            && self.input == row.input
            && self.output == row.output
            && self.cache_read == row.cache_read
    }
}

fn match_request_costs<F>(
    rows: &[usage::UsageDetailRow],
    period: &str,
    mut fetch: F,
) -> (HashMap<String, Option<PricedRequest>>, Vec<String>, bool)
where
    F: FnMut(usize) -> Result<PricePage, String>,
{
    let wanted: HashMap<_, _> = rows
        .iter()
        .filter(|r| r.cost_matchable)
        .map(|r| (r.id.as_str(), r))
        .collect();
    if wanted.is_empty() {
        return (
            HashMap::new(),
            if rows.is_empty() {
                Vec::new()
            } else {
                vec![format!(
                    "逐请求费用匹配 0/{} 次；用量不完整，费用未知",
                    rows.len()
                )]
            },
            false,
        );
    }

    let mut without_child: HashMap<String, Option<&usage::UsageDetailRow>> = HashMap::new();
    for row in rows {
        if let Some(key) = usage::identity_without_subagent(&row.id) {
            without_child
                .entry(key)
                .and_modify(|candidate| *candidate = None)
                .or_insert(Some(row));
        }
    }
    let mut found: HashMap<String, Option<PricedRequest>> = HashMap::new();
    let mut warnings = Vec::new();
    let mut fetch_failed = false;
    let started = Instant::now();
    let mut offset = 0;
    let mut scan_limit = None;
    loop {
        if started.elapsed() > Duration::from_secs(90) {
            fetch_failed = true;
            warnings.push("逐请求费用读取超时，已匹配费用保留，其余未知".into());
            break;
        }
        let page = match fetch(offset) {
            Ok(page) => page,
            Err(_) => {
                fetch_failed = true;
                warnings.push("逐请求费用接口读取失败，已匹配费用保留，其余未知".into());
                break;
            }
        };
        if page.period != period || page.offset != offset || page.rows.len() > 500 {
            fetch_failed = true;
            warnings.push("逐请求费用分页范围不匹配，该页未采用".into());
            break;
        }

        let limit = *scan_limit.get_or_insert(page.total.saturating_add(500).min(250_000));
        let count = page.rows.len();
        for priced in page.rows {
            let Some(mut id) = priced.identity() else {
                continue;
            };
            if priced.subagent.is_none() {
                let Some(Some(row)) = without_child.get(&id) else {
                    continue;
                };
                id = row.id.clone();
            }
            let Some(row) = wanted.get(id.as_str()) else {
                continue;
            };
            if !priced.matches(row) {
                found.insert(id, None);
                continue;
            }
            match found.entry(id) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(Some(priced));
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    if !e
                        .get()
                        .as_ref()
                        .is_some_and(|old| old.priced == priced.priced && old.cost == priced.cost)
                    {
                        e.insert(None);
                    }
                }
            }
        }
        if found.len() == wanted.len() || count == 0 || offset + count >= page.total {
            break;
        }
        offset += count;
        if offset >= limit {
            fetch_failed = true;
            warnings.push("逐请求费用达到本次读取上限，其余请求保持未知".into());
            break;
        }
    }
    let matched = rows
        .iter()
        .filter(|row| found.get(&row.id).is_some_and(|p| p.is_some()))
        .count();
    if matched < rows.len() {
        warnings.push(format!(
            "逐请求费用匹配 {matched}/{} 次；未匹配或冲突请求费用未知",
            rows.len()
        ));
    }
    (found, warnings, fetch_failed)
}

fn request_costs<F>(
    rows: &[usage::UsageDetailRow],
    period: &str,
    fetch: F,
) -> (Vec<CostGroup>, Vec<String>)
where
    F: FnMut(usize) -> Result<PricePage, String>,
{
    let (found, warnings, _) = match_request_costs(rows, period, fetch);
    let costs = rows
        .iter()
        .filter_map(|row| {
            let priced = found.get(&row.id)?.as_ref()?;
            let cost = priced
                .cost
                .filter(|cost| cost.is_finite() && *cost >= 0.0 && priced.priced)?;
            Some(CostGroup {
                session: row.session.clone(),
                row_ids: vec![row.id.clone()],
                cost,
                priced: 1,
                unpriced: 0,
            })
        })
        .collect();
    (costs, warnings)
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelCostData {
    pub date: String,
    pub ledger_revision: u64,

    pub fetch_failed: bool,
    pub rows: Vec<ModelCostRow>,
    pub warnings: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelCostRow {
    pub model: String,
    pub effort: String,
    pub cost: Option<f64>,
    pub priced: u64,
    pub unpriced: u64,
    pub unmatched: u64,
}

pub fn model_costs(
    rows: Vec<usage::UsageDetailRow>,
    host: &str,
    date: &str,
    ledger_revision: u64,
) -> ModelCostData {
    model_costs_mode(rows, host, date, ledger_revision, false)
}

pub fn model_costs_mode(
    rows: Vec<usage::UsageDetailRow>,
    host: &str,
    date: &str,
    ledger_revision: u64,
    classify_http: bool,
) -> ModelCostData {
    model_costs_with_pricing(
        rows,
        &crate::agy::AgyPricing::default(),
        host,
        date,
        ledger_revision,
        classify_http,
    )
}

pub fn model_costs_with_pricing(
    rows: Vec<usage::UsageDetailRow>,
    pricing: &crate::agy::AgyPricing,
    host: &str,
    date: &str,
    ledger_revision: u64,
    classify_http: bool,
) -> ModelCostData {
    let (matched, warnings, fetch_failed) =
        fetch_cost_matches_with_pricing(&rows, pricing, host, date, classify_http);
    let mut result = summarize_model_costs(&rows, &matched, date, warnings);
    result.ledger_revision = ledger_revision;
    result.fetch_failed = fetch_failed;
    result
}

fn summarize_model_costs(
    rows: &[usage::UsageDetailRow],
    matched: &HashMap<String, Option<PricedRequest>>,
    date: &str,
    warnings: Vec<String>,
) -> ModelCostData {
    let mut grouped = BTreeMap::<(String, String), ModelCostRow>::new();
    for row in rows {
        let key = (row.model.clone(), row.effort.clone());
        let group = grouped.entry(key).or_insert_with(|| ModelCostRow {
            model: row.model.clone(),
            effort: row.effort.clone(),
            cost: None,
            priced: 0,
            unpriced: 0,
            unmatched: 0,
        });
        match matched.get(&row.id).and_then(|p| p.as_ref()) {
            None => group.unmatched += 1,
            Some(price) if !price.priced => group.unpriced += 1,
            Some(price) => match price.cost.filter(|cost| cost.is_finite() && *cost >= 0.0) {
                Some(cost) => {
                    group.priced += 1;
                    group.cost = Some(group.cost.unwrap_or(0.0) + cost);
                }
                None => group.unmatched += 1,
            },
        }
    }
    ModelCostData {
        date: date.into(),
        ledger_revision: 0,
        fetch_failed: false,
        rows: grouped.into_values().collect(),
        warnings,
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HourlyPrice {
    pub cost: Option<f64>,
    pub requests: u64,
    pub priced: u64,
    pub unpriced: u64,
    pub unmatched: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HourlyCostData {
    pub date: String,
    pub fetch_failed: bool,
    pub hours: Vec<HourlyPrice>,
    pub warnings: Vec<String>,
}

pub fn hourly_costs(rows: Vec<usage::UsageDetailRow>, host: &str, date: &str) -> HourlyCostData {
    hourly_costs_mode(rows, host, date, false)
}

pub fn hourly_costs_mode(
    rows: Vec<usage::UsageDetailRow>,
    host: &str,
    date: &str,
    classify_http: bool,
) -> HourlyCostData {
    hourly_costs_with_pricing(
        rows,
        &crate::agy::AgyPricing::default(),
        host,
        date,
        classify_http,
    )
}

pub fn hourly_costs_with_pricing(
    rows: Vec<usage::UsageDetailRow>,
    pricing: &crate::agy::AgyPricing,
    host: &str,
    date: &str,
    classify_http: bool,
) -> HourlyCostData {
    let (matched, warnings, fetch_failed) =
        fetch_cost_matches_with_pricing(&rows, pricing, host, date, classify_http);
    let hours = summarize_hourly_costs(&rows, &matched);
    HourlyCostData {
        date: date.into(),
        fetch_failed,
        hours,
        warnings,
    }
}

fn summarize_hourly_costs(
    rows: &[usage::UsageDetailRow],
    matched: &HashMap<String, Option<PricedRequest>>,
) -> Vec<HourlyPrice> {
    let mut hours = vec![
        HourlyPrice {
            cost: None,
            requests: 0,
            priced: 0,
            unpriced: 0,
            unmatched: 0
        };
        24
    ];
    for row in rows {
        let Some(hour) = hours.get_mut(row.hour) else {
            continue;
        };
        hour.requests += 1;
        match matched.get(&row.id).and_then(|price| price.as_ref()) {
            None => hour.unmatched += 1,
            Some(price) if !price.priced => hour.unpriced += 1,
            Some(price) => match price.cost.filter(|cost| cost.is_finite() && *cost >= 0.0) {
                Some(cost) => {
                    hour.cost = Some(hour.cost.unwrap_or(0.0) + cost);
                    hour.priced += 1;
                }
                None => hour.unmatched += 1,
            },
        }
    }
    for hour in &mut hours {
        if hour.requests == 0 {
            hour.cost = Some(0.0);
        }
    }
    hours
}

fn fetch_cost_matches_with_pricing(
    rows: &[usage::UsageDetailRow],
    pricing: &crate::agy::AgyPricing,
    host: &str,
    date: &str,
    classify_http: bool,
) -> (HashMap<String, Option<PricedRequest>>, Vec<String>, bool) {
    if rows.is_empty() {
        return (HashMap::new(), Vec::new(), false);
    }
    let mut found = HashMap::<String, Option<PricedRequest>>::new();
    let mut gateway_rows = Vec::new();
    for row in rows {
        if row.local_source {
            let cost = row
                .cost_matchable
                .then(|| pricing.price(&row.model, row.input, row.output, row.cache_read))
                .flatten()
                .or(row.local_cost);
            found.insert(
                row.id.clone(),
                Some(PricedRequest {
                    t: String::new(),
                    route_id: None,
                    status: None,
                    rid: String::new(),
                    session: row.session.clone(),
                    subagent: None,
                    host: String::new(),
                    provider: row.provider.clone(),
                    account: row.account.clone(),
                    kind: String::new(),
                    source: String::new(),
                    input: row.input,
                    output: row.output,
                    cache_read: row.cache_read,
                    priced: cost.is_some(),
                    cost,
                }),
            );
        } else {
            gateway_rows.push(row.clone());
        }
    }
    if gateway_rows.is_empty() {
        return (found, Vec::new(), false);
    }
    let Ok(base) = live::gateway_url(host) else {
        return (found, vec!["网关地址无效，逐请求费用未读取".into()], true);
    };
    let period = format!("{date}..{date}");
    let scope = pricing_scope(&gateway_rows);
    let client = live::client(Duration::from_secs(5));
    let (gateway_found, warnings, fetch_failed) = match_request_costs(
        &gateway_rows,
        &period,
        |offset| {
            read_price_page(&client, &format!("{base}/v1/magpie/usage/requests?period={period}&via=through&limit=500&offset={offset}{scope}"), classify_http)
        },
    );
    found.extend(gateway_found);
    (found, warnings, fetch_failed)
}

pub(crate) fn stamp(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|v| v.timestamp_millis())
}

fn read_cycles(path: &Path, has_local: bool) -> Result<(Vec<Cycle>, bool), String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if has_local {
                return Ok((Vec::new(), false));
            }
            return Err("未找到额度历史，暂时无法列出重置周期".into());
        }
        Err(_) => return Err("无法读取额度历史".into()),
    };
    if meta.len() > 32 * 1024 * 1024 {
        return Err("额度历史过大，未加载周期".into());
    }
    let bytes = std::fs::read(path).map_err(|_| "无法读取额度历史".to_string())?;
    parse_cycles(&bytes)
}

// 同一账号、窗口的读数按观测时间合并。重置时间轻微修正不另开周期。
pub(crate) fn merge_observation(windows: &mut Vec<Cycle>, next: Cycle) -> bool {
    if let Some(previous) = windows.last_mut() {
        if next.observed_at < previous.observed_at || *previous == next {
            return false;
        }
        let same = previous.start == next.start && previous.end == next.end;
        let overlap = next.start < previous.end && next.end > previous.start;
        let replenished = previous
            .remaining
            .zip(next.remaining)
            .is_some_and(|(before, after)| after > before + 1.0);
        let nearby = next.start.abs_diff(previous.start) <= 10 * 60 * 1000
            && next.end.abs_diff(previous.end) <= 10 * 60 * 1000;
        if same || overlap && !replenished && nearby {
            *previous = next;
            return true;
        }
        if next.start < previous.start {
            return false;
        }
    }
    windows.push(next);
    true
}

pub(crate) fn close_overlaps(windows: &mut [Cycle]) {
    for index in 1..windows.len() {
        windows[index - 1].end = windows[index - 1].end.min(windows[index].start);
    }
}

fn parse_cycles(bytes: &[u8]) -> Result<(Vec<Cycle>, bool), String> {
    let history: BTreeMap<String, BTreeMap<String, Vec<Observation>>> =
        serde_json::from_slice(bytes).map_err(|_| "额度历史格式无法识别".to_string())?;
    let mut cycles: BTreeMap<(String, String, String, i64, i64), Cycle> = BTreeMap::new();
    let mut missing = false;
    for (identity, windows) in history {
        let Some((provider, account)) = identity.split_once('|') else {
            missing = true;
            continue;
        };
        for (window, observations) in windows {
            let mut observations = observations;
            observations.sort_by_key(|o| stamp(&o.at));
            let mut windows: Vec<Cycle> = Vec::new();
            for o in observations {
                let times = o
                    .start
                    .as_deref()
                    .and_then(stamp)
                    .zip(o.resets_at.as_deref().and_then(stamp))
                    .zip(stamp(&o.at));
                let Some(((start, end), at)) = times else {
                    missing = true;
                    continue;
                };
                if start >= end || at < start || at > end {
                    missing = true;
                    continue;
                }
                let remaining = o.left.filter(|v| v.is_finite() && *v >= 0.0 && *v <= 100.0);
                merge_observation(
                    &mut windows,
                    Cycle {
                        provider: provider.into(),
                        account: account.into(),
                        window: window.clone(),
                        start,
                        end,
                        observed_at: at,
                        remaining,
                        ..Default::default()
                    },
                );
            }
            close_overlaps(&mut windows);
            for cycle in windows {
                cycles.insert(
                    (
                        cycle.provider.clone(),
                        cycle.account.clone(),
                        cycle.window.clone(),
                        cycle.start,
                        cycle.end,
                    ),
                    cycle,
                );
            }
        }
    }
    let mut result: Vec<_> = cycles.into_values().collect();
    result.sort_by_key(|cycle| std::cmp::Reverse(cycle.start));
    Ok((result, missing))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detail_filters_narrow_rows_before_cost_matching() {
        let row =
            |model: &str, provider: &str, account: &str, effort: &str| usage::UsageDetailRow {
                id: String::new(),
                timestamp: 0,
                date: String::new(),
                hour: 0,
                session: "s".into(),
                agent: String::new(),
                caller_key_id: String::new(),
                caller_key_name: String::new(),
                via: String::new(),
                source_key: r#"["Claude Code","key-a"]"#.into(),
                provider: provider.into(),
                account: account.into(),
                model: model.into(),
                effort: effort.into(),
                outcome: "success".into(),
                input: 0,
                output: 0,
                cache_read: 0,
                tokens: 0,
                generation_ms: None,
                cost_matchable: true,
                local_source: false,
                local_cost: None,
            };
        let account_key = serde_json::to_string(&["vendor", "account"]).unwrap();
        let key_for = |p: &str, a: &str| serde_json::to_string(&[p, a]).unwrap();
        let decoded: DetailFilters = serde_json::from_value(serde_json::json!({
            "accountKeys":[account_key.clone()],"sourceKeys":[r#"["Claude Code","key-a"]"#]
        }))
        .unwrap();
        assert!(!decoded.matches(
            &row("model-a", "vendor", "other", "high"),
            &key_for("vendor", "other")
        ));
        assert_eq!(decoded.source_keys.len(), 1);
        let filters = DetailFilters {
            models: vec!["model-a".into()],
            account_keys: vec![account_key.clone()],
            ..Default::default()
        };
        assert!(filters.matches(&row("model-a", "vendor", "account", "high"), &account_key));
        assert!(!filters.matches(&row("model-b", "vendor", "account", "high"), &account_key));
        assert!(!filters.matches(
            &row("model-a", "vendor", "other", "high"),
            &key_for("vendor", "other")
        ));
        assert!(DetailFilters::default().matches(&row("x", "y", "z", "w"), &account_key));
        let first = row("model-a", "vendor", "账号+a&b@example.com", "high");
        assert_eq!(
            pricing_scope(std::slice::from_ref(&first)),
            "&provider=vendor&account=%E8%B4%A6%E5%8F%B7%2Ba%26b%40example.com"
        );
        assert_eq!(
            pricing_scope(&[first.clone(), row("b", "vendor", "other", "high")]),
            "&provider=vendor"
        );
        assert_eq!(
            pricing_scope(&[first, row("b", "other", "different", "high")]),
            ""
        );
        assert_eq!(pricing_scope(&[]), "");
    }

    #[test]
    fn validates_range_before_scanning() {
        assert!(parse_range("2026-1-01", "2026-01-02").is_err());
        assert!(parse_range("2026-01-03", "2026-01-02").is_err());
        assert!(parse_range("2020-01-01", "2022-01-01").is_err());
        assert!(parse_range("2025-01-01", "2025-01-02").is_ok());
    }
    #[test]
    fn detail_rows_dedupe_and_cost_coverage_remain_exact() {
        let path =
            std::env::temp_dir().join(format!("hud-detail-test-{}.jsonl", std::process::id()));
        let line = serde_json::json!({"route_id":1,"t":"2025-01-02T10:00:00+08:00","session":"session-a",
            "agent":"claude-code","callerKeyId":"key-a","callerKeyName":"old","model":"model-a",
            "provider":"vendor","providerAccount":"account","effort":"high","status":200,
            "in":100,"out":200,"cache_read":300,"ms":3000,"ttft_ms":1000});
        let mut later = line.clone();
        later["route_id"] = 2.into();
        later["t"] = "2025-01-03T10:00:00+08:00".into();
        later["callerKeyName"] = "new".into();
        let mut routing = line.clone();
        routing["kind"] = "routing".into();
        std::fs::write(
            &path,
            format!("{line}\n{line}\n{routing}\n{later}\n{{\"unfinished\":"),
        )
        .unwrap();
        let rows = usage::scan_detail_rows(
            &path,
            NaiveDate::from_ymd_opt(2025, 1, 2).unwrap(),
            NaiveDate::from_ymd_opt(2025, 1, 2).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tokens, 600);
        assert_eq!(rows[0].generation_ms, Some(2000.0));
        assert_eq!(rows[0].caller_key_name, "new");
        assert_eq!(rows[0].source_key, r#"["Claude Code","key-a"]"#);
        let priced: PricedRequest =
            serde_json::from_value(serde_json::json!({"route_id":1,"t":"2025-01-02T02:00:00Z",
            "session":"session-a","provider":"vendor","providerAccount":"account","status":200,
            "in":100,"out":200,"cache_read":300,"cost":0.4,"priced":true}))
            .unwrap();
        let period = "2025-01-02..2025-01-02";
        let (costs, warnings) = request_costs(&rows, period, |offset| {
            Ok(PricePage {
                period: period.into(),
                offset,
                total: 1,
                rows: vec![priced.clone()],
            })
        });
        assert!(warnings.is_empty());
        assert_eq!(costs.len(), 1);
        assert_eq!(costs[0].cost, 0.4);

        let (costs, _) = request_costs(&rows, period, |offset| {
            Ok(PricePage {
                period: period.into(),
                offset,
                total: 2,
                rows: vec![priced.clone(), priced.clone()],
            })
        });
        assert_eq!(costs.len(), 1);
        let mut conflicting = priced.clone();
        conflicting.cost = Some(1.0);
        let (costs, warnings) = request_costs(&rows, period, |offset| {
            Ok(PricePage {
                period: period.into(),
                offset,
                total: 2,
                rows: vec![priced.clone(), conflicting.clone()],
            })
        });
        assert!(costs.is_empty());
        assert!(!warnings.is_empty());
        let mut unpriced = priced.clone();
        unpriced.priced = false;
        let (costs, _) = request_costs(&rows, period, |offset| {
            Ok(PricePage {
                period: period.into(),
                offset,
                total: 1,
                rows: vec![unpriced.clone()],
            })
        });
        assert!(costs.is_empty());
        let mut zero = priced.clone();
        zero.cost = Some(0.0);
        let (costs, _) = request_costs(&rows, period, |offset| {
            Ok(PricePage {
                period: period.into(),
                offset,
                total: 1,
                rows: vec![zero.clone()],
            })
        });
        assert_eq!(costs[0].cost, 0.0);
        let (costs, _) = request_costs(&rows, period, |offset| {
            Ok(PricePage {
                period: "wrong".into(),
                offset,
                total: 1,
                rows: vec![priced.clone()],
            })
        });
        assert!(costs.is_empty());
        let (_, _, fetch_failed) =
            match_request_costs(&rows, period, |_| Err("simulated disconnect".into()));
        assert!(fetch_failed, "费用接口失败不能被当成成功结果覆盖旧值");
        let mut second = priced.clone();
        second.route_id = Some(2);
        let mut second_row = rows[0].clone();
        second_row.id = second.identity().unwrap();
        let both = vec![rows[0].clone(), second_row];
        let mut reads = 0;
        let (costs, warnings) = request_costs(&both, period, |offset| {
            reads += 1;
            Ok(PricePage {
                period: period.into(),
                offset,
                total: 3,
                rows: if offset == 0 {
                    vec![priced.clone()]
                } else {
                    vec![priced.clone(), second.clone()]
                },
            })
        });
        assert_eq!(reads, 2);
        assert_eq!(costs.len(), 2);
        assert!(warnings.is_empty());
        let (costs, warnings) = request_costs(&both, period, |offset| {
            if offset > 0 {
                return Err("simulated disconnect".into());
            }
            Ok(PricePage {
                period: period.into(),
                offset,
                total: 2,
                rows: vec![priced.clone()],
            })
        });
        assert_eq!(costs.len(), 1);
        assert!(!warnings.is_empty());
    }

    fn concurrent_pricing_fixture() -> (
        Vec<serde_json::Value>,
        Vec<usage::UsageDetailRow>,
        NaiveDate,
    ) {
        let base = serde_json::json!({"route_id":1,"t":"2026-10-20T00:00:01Z","session":"parent-a",
            "subagent":"","provider":"vendor","providerAccount":"account@example.com","model":"example-model",
            "agent":"example-agent","status":200,"in":1,"out":2,"cache_read":3});
        let day = DateTime::parse_from_rfc3339(base["t"].as_str().unwrap())
            .unwrap()
            .with_timezone(&Local)
            .date_naive();
        let mut cases = vec![base.clone()];
        let mut other = base.clone();
        other["session"] = "parent-b".into();
        cases.push(other);
        for child in ["child-a", "child-b"] {
            let mut row = base.clone();
            row["subagent"] = child.into();
            cases.push(row);
        }
        for host in ["host-a.example.com", "host-b.example.com"] {
            let mut row = base.clone();
            row["providerAccount"] = "".into();
            row["host"] = host.into();
            cases.push(row);
        }
        let mut other = base;
        other["provider"] = "other-vendor".into();
        cases.push(other);
        let mut ledger = usage::UsageLedger::new(day);
        for (index, row) in cases.iter_mut().enumerate() {
            row["priced"] = true.into();
            row["cost"] = ((index + 1) as u64).into();
            ledger.ingest(row.to_string().as_bytes());
            ledger.ingest(row.to_string().as_bytes());
        }
        (
            cases,
            ledger.model_cost_rows(None, None, &HashMap::new()),
            day,
        )
    }

    #[test]
    fn concurrent_identities_preserve_history_details_and_exact_prices() {
        let (cases, rows, day) = concurrent_pricing_fixture();
        assert_eq!(rows.len(), 7);
        let prices: Vec<PricedRequest> = cases
            .iter()
            .cloned()
            .map(|row| serde_json::from_value(row).unwrap())
            .collect();
        let period = format!("{day}..{day}");
        let (costs, warnings) = request_costs(&rows, &period, |offset| {
            Ok(PricePage {
                period: period.clone(),
                offset,
                total: prices.len(),
                rows: prices.clone(),
            })
        });
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(costs.len(), 7);
        assert_eq!(costs.iter().map(|cost| cost.cost).sum::<f64>(), 28.0);
        for (index, row) in rows.iter().enumerate() {
            let cost = costs
                .iter()
                .find(|cost| cost.row_ids == vec![row.id.clone()])
                .unwrap();
            assert_eq!(
                cost.cost,
                (index + 1) as f64,
                "不能把同毫秒的另一条请求价格配过来"
            );
        }
        let path = std::env::temp_dir().join(format!(
            "hud-concurrent-identity-{}.jsonl",
            std::process::id()
        ));
        let log: String = cases.iter().map(|row| format!("{row}\n{row}\n")).collect();
        std::fs::write(&path, log).unwrap();
        let scanned = usage::scan_detail_rows(&path, day, day).unwrap();
        assert_eq!(scanned.len(), 7);
        assert_eq!(
            scanned
                .iter()
                .map(|row| &row.id)
                .collect::<std::collections::HashSet<_>>(),
            rows.iter().map(|row| &row.id).collect()
        );
        let scope = || crate::live::HistoryScope {
            family: ["parent-a".to_string(), "parent-b".to_string()]
                .into_iter()
                .collect(),
            routes: vec![],
            turns: HashMap::new(),
        };
        let roots = crate::history::query(&path, "parent-a", None, 50, scope(), day).unwrap();
        assert_eq!(roots.rows.len(), 5, "别名家族中的同毫秒根请求分别保留");
        for child in ["child-a", "child-b"] {
            let history =
                crate::history::query(&path, "parent-a", Some(child), 50, scope(), day).unwrap();
            assert_eq!(history.rows.len(), 1);
            assert_eq!(history.rows[0].subagent.as_deref(), Some(child));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn missing_pricing_subagent_requires_an_unambiguous_candidate() {
        let (cases, rows, day) = concurrent_pricing_fixture();
        let period = format!("{day}..{day}");
        let mut child: PricedRequest = serde_json::from_value(cases[2].clone()).unwrap();
        child.subagent = None;
        let fetch = |offset| {
            Ok(PricePage {
                period: period.clone(),
                offset,
                total: 1,
                rows: vec![child.clone()],
            })
        };
        let (unique, warnings) = request_costs(&[rows[2].clone()], &period, fetch);
        assert_eq!(unique.len(), 1, "接口缺省子身份时仍可匹配唯一的旧记录");
        assert!(warnings.is_empty());
        let ambiguous = vec![rows[0].clone(), rows[2].clone()];
        let (costs, warnings) = request_costs(&ambiguous, &period, fetch);
        assert!(costs.is_empty(), "根请求和子请求同身份时不能猜测费用归属");
        assert!(!warnings.is_empty());
        let mut incomplete = rows[2].clone();
        incomplete.cost_matchable = false;
        let (costs, _) = request_costs(&[rows[0].clone(), incomplete], &period, fetch);
        assert!(
            costs.is_empty(),
            "不完整用量的子请求仍参与歧义检查，不能把其费用算给根请求"
        );
        let explicit: PricedRequest = serde_json::from_value(cases[2].clone()).unwrap();
        let (costs, _) = request_costs(&ambiguous, &period, |offset| {
            Ok(PricePage {
                period: period.clone(),
                offset,
                total: 1,
                rows: vec![explicit.clone()],
            })
        });
        assert_eq!(costs[0].row_ids, vec![rows[2].id.clone()]);
        let (repeated, warnings) = request_costs(&[rows[2].clone()], &period, |offset| {
            Ok(PricePage {
                period: period.clone(),
                offset,
                total: 2,
                rows: vec![child.clone(), explicit.clone()],
            })
        });
        assert_eq!(repeated.len(), 1, "分页补齐子身份不应被视为价格冲突");
        assert!(warnings.is_empty());
    }

    #[test]
    fn model_cost_summary_distinguishes_zero_unpriced_and_unmatched() {
        let row = |id: &str, effort: &str| usage::UsageDetailRow {
            id: id.into(),
            timestamp: 0,
            date: String::new(),
            hour: 0,
            session: "s".into(),
            agent: String::new(),
            caller_key_id: String::new(),
            caller_key_name: String::new(),
            via: String::new(),
            source_key: String::new(),
            provider: String::new(),
            account: String::new(),
            model: "m".into(),
            effort: effort.into(),
            outcome: "success".into(),
            input: 0,
            output: 0,
            cache_read: 0,
            tokens: 0,
            generation_ms: None,
            cost_matchable: true,
            local_source: false,
            local_cost: None,
        };
        let rows = vec![
            row("zero", "high"),
            row("unpriced", "high"),
            row("missing", "high"),
            row("conflict", "none"),
        ];
        let priced: PricedRequest = serde_json::from_value(serde_json::json!({
            "t":"2026-10-27T00:00:00Z", "route_id":1, "status":200, "priced":true, "cost":0.0,
        }))
        .unwrap();
        let mut no_price = priced.clone();
        no_price.priced = false;
        let matched = HashMap::from([
            ("zero".to_string(), Some(priced)),
            ("unpriced".to_string(), Some(no_price)),
            ("conflict".to_string(), None),
        ]);
        let data = summarize_model_costs(&rows, &matched, "2026-10-27", vec![]);
        let high = data.rows.iter().find(|row| row.effort == "high").unwrap();
        assert_eq!(
            (high.cost, high.priced, high.unpriced, high.unmatched),
            (Some(0.0), 1, 1, 1)
        );
        let none = data.rows.iter().find(|row| row.effort == "none").unwrap();
        assert_eq!(
            (none.cost, none.priced, none.unpriced, none.unmatched),
            (None, 0, 0, 1)
        );
    }

    #[test]
    fn model_costs_match_simulated_pages_without_fabricating_prices() {
        let price = |route_id: i64, cost: Option<f64>, priced: bool| -> PricedRequest {
            serde_json::from_value(serde_json::json!({
                "route_id": route_id, "t": "2026-10-27T00:00:00Z", "status": 200,
                "session": "session-a", "provider": "vendor", "providerAccount": "account",
                "in": 10, "out": 20, "cache_read": 5, "priced": priced, "cost": cost,
            }))
            .unwrap()
        };
        let row = |price: &PricedRequest, matchable| usage::UsageDetailRow {
            id: price.identity().unwrap(),
            timestamp: stamp(&price.t).unwrap(),
            date: "2026-10-27".into(),
            hour: 0,
            session: "session-a".into(),
            agent: "Claude Desktop".into(),
            caller_key_id: "key".into(),
            caller_key_name: String::new(),
            via: String::new(),
            source_key: String::new(),
            provider: "vendor".into(),
            account: "account".into(),
            model: "model-a".into(),
            effort: "high".into(),
            outcome: "success".into(),
            input: 10,
            output: 20,
            cache_read: 5,
            tokens: 35,
            generation_ms: None,
            cost_matchable: matchable,
            local_source: false,
            local_cost: None,
        };
        let zero = price(1, Some(0.0), true);
        let unpriced = price(2, None, false);
        let missing = price(3, Some(1.5), true);
        let conflict = price(4, Some(1.0), true);
        let mut conflicting = conflict.clone();
        conflicting.cost = Some(2.0);
        let rows = vec![
            row(&zero, true),
            row(&unpriced, true),
            row(&missing, false),
            row(&conflict, true),
        ];
        let period = "2026-10-27..2026-10-27";
        let (matched, warnings, fetch_failed) = match_request_costs(&rows, period, |offset| {
            Ok(PricePage {
                period: period.into(),
                offset,
                total: 4,
                rows: vec![
                    zero.clone(),
                    unpriced.clone(),
                    conflict.clone(),
                    conflicting.clone(),
                ],
            })
        });
        assert!(!fetch_failed);
        let summary = summarize_model_costs(&rows, &matched, "2026-10-27", warnings);
        assert_eq!(summary.rows.len(), 1);
        let result = &summary.rows[0];
        assert_eq!(
            (
                result.cost,
                result.priced,
                result.unpriced,
                result.unmatched
            ),
            (Some(0.0), 1, 1, 2)
        );
        assert!(
            !summary.warnings.is_empty(),
            "缺失与冲突行必须提示覆盖不完整"
        );
    }

    #[test]
    fn cycles_merge_boundary_corrections_and_close_early_resets() {
        let bytes = br#"{"vendor|account":{"7 days":[
          {"at":"2025-01-01T00:00:00Z","left":100,"start":"2025-01-01T00:00:00Z","resetsAt":"2025-01-08T00:00:00Z"},
          {"at":"2025-01-01T01:00:00Z","left":100,"start":"2025-01-01T00:04:00Z","resetsAt":"2025-01-08T00:04:00Z"},
          {"at":"2025-01-02T00:00:00Z","left":0,"start":"2025-01-01T00:04:01Z","resetsAt":"2025-01-08T00:04:01Z"},
          {"at":"2025-01-02T00:01:00Z","left":100,"start":"2025-01-02T00:01:00Z","resetsAt":"2025-01-09T00:01:00Z"},
          {"at":"2025-01-02T01:00:00Z","left":90,"start":"2025-01-02T00:01:00Z","resetsAt":"2025-01-09T00:01:00Z"}
        ]}}"#;
        let (cycles, missing) = parse_cycles(bytes).unwrap();
        assert!(!missing);
        assert_eq!(cycles.len(), 2);
        assert_eq!(cycles[1].start, stamp("2025-01-01T00:04:01Z").unwrap());
        assert_eq!(cycles[1].end, cycles[0].start);
        assert_eq!(cycles[1].remaining, Some(0.0));
        assert_eq!(cycles[0].remaining, Some(90.0));
    }

    #[test]
    fn cycles_keep_nearby_resets_when_allowance_really_increases() {
        let bytes = br#"{"vendor|account":{"7 days":[
          {"at":"2025-01-01T00:03:00Z","left":0,"start":"2025-01-01T00:00:00Z","resetsAt":"2025-01-08T00:00:00Z"},
          {"at":"2025-01-01T00:04:00Z","left":100,"start":"2025-01-01T00:04:00Z","resetsAt":"2025-01-08T00:04:00Z"}
        ]}}"#;
        let (cycles, missing) = parse_cycles(bytes).unwrap();
        assert!(!missing);
        assert_eq!(cycles.len(), 2);
        assert_eq!(cycles[1].end, cycles[0].start);
    }

    #[test]
    fn cycles_use_explicit_boundaries_and_latest_observation() {
        let bytes = br#"{"vendor|account":{"Weekly":[
          {"at":"2025-01-02T00:00:00Z","left":70,"start":"2025-01-01T00:00:00Z","resetsAt":"2025-01-08T00:00:00Z"},
          {"at":"2025-01-03T00:00:00Z","left":40,"start":"2025-01-01T00:00:00Z","resetsAt":"2025-01-08T00:00:00Z"},
          {"at":"2025-01-04T00:00:00Z","left":20}
        ]}}"#;
        let (cycles, missing) = parse_cycles(bytes).unwrap();
        assert!(missing);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].remaining, Some(40.0));
    }
}
