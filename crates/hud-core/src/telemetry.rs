use crate::usage::{AgentStats, RouteSnapshot};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub name: String,
    pub used: Option<f64>,
    pub remaining: Option<f64>,
    pub resets_at: Option<String>,
    #[serde(default)]
    pub unlimited: bool,
    pub display: Option<String>,
    pub amount: Option<f64>,
    pub limit: Option<f64>,
    pub unit: Option<String>,
    pub family: Option<String>,
    pub pool: Option<String>,
    /// 有效观测点 (Unix 秒，已用百分比)，由 HUD 采集端生成。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub samples: Vec<(i64, f64)>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub provider: String,
    pub name: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    pub balance: Option<String>,
    pub error: Option<String>,
    pub read_at: Option<String>,
    pub as_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct Quotas {
    #[serde(default)]
    pub data: Vec<Quota>,
}

#[derive(Clone, Default, Deserialize, PartialEq)]
pub struct Usage {
    #[serde(default)]
    pub period: String,
    pub since: String,
    pub calls: u64,
    pub cost: f64,
    #[serde(default)]
    pub unpriced: u64,
    #[serde(default, rename = "series")]
    pub hourly: Vec<HourlyCost>,
    #[serde(default)]
    pub sessions: Vec<SessionCost>,
}

#[derive(Clone, Default, Deserialize, PartialEq)]
pub struct HourlyCost {
    pub time: String,
    pub cost: f64,
    #[serde(default)]
    pub unpriced: u64,
}

#[derive(Clone, Default, Deserialize, PartialEq)]
pub struct SessionCost {
    pub id: String,
    pub calls: u64,
    pub cost: f64,
    #[serde(default)]
    pub unpriced: u64,
}

#[derive(Default)]
pub struct Telemetry {
    pub quotas: Vec<Quota>,
    pub local_quotas: Vec<Quota>,
    pub codex_quota: Option<Quota>,
    pub quota_error: Option<String>,
    pub usage: Option<Usage>,
    pub cost_error: Option<String>,
    pub local_costs: crate::agy::LocalCostSummary,
    pub has_gateway_records: bool,
    hourly: crate::hourly::HourlyCosts,
}

impl Telemetry {
    pub fn bind_cache(&mut self, path: std::path::PathBuf) {
        self.hourly.bind_cache(path);
    }

    pub fn disable_persistence(&mut self) {
        self.hourly.disable_persistence();
    }

    pub fn update_usage(&mut self, usage: Usage, host: &str) -> bool {
        let hourly_changed = self.hourly.observe(&usage, chrono::Local::now(), host);
        let error_changed = self.cost_error != self.hourly.error;
        self.cost_error = self.hourly.error.clone();
        let usage_changed = self.usage.as_ref() != Some(&usage);
        self.usage = Some(usage);
        hourly_changed || error_changed || usage_changed
    }

    pub fn update_quotas(&mut self, mut next: Vec<Quota>) -> bool {
        for quota in &mut next {
            if quota.error.is_none() {
                continue;
            }
            let mut previous = self.quotas.iter().filter(|old| {
                old.provider == quota.provider
                    && old.user == quota.user
                    && old.kind == quota.kind
                    && old.name == quota.name
            });
            if let Some(old) = previous.next() {
                if previous.next().is_none() {
                    let error = quota.error.clone();
                    *quota = old.clone();
                    quota.error = error;
                }
            }
        }
        let changed = self.quotas != next || self.quota_error.is_some();
        self.quotas = next;
        self.quota_error = None;
        changed
    }

    pub fn update_local_quotas(&mut self, mut next: Vec<Quota>) -> bool {
        for quota in &mut next {
            if quota.error.is_none() {
                continue;
            }
            let mut previous = self.local_quotas.iter().filter(|old| {
                old.provider == quota.provider
                    && old.user == quota.user
                    && old.kind == quota.kind
                    && old.name == quota.name
            });
            if let Some(old) = previous.next() {
                if previous.next().is_none() {
                    let error = quota.error.clone();
                    *quota = old.clone();
                    quota.error = error;
                }
            }
        }
        let changed = self.local_quotas != next;
        self.local_quotas = next;
        changed
    }

    pub fn mark_local_quotas_error(&mut self, error: String) -> bool {
        if self.local_quotas.is_empty() {
            return false;
        }
        let mut changed = false;
        for quota in &mut self.local_quotas {
            if quota.error.as_deref() != Some(error.as_str()) {
                quota.error = Some(error.clone());
                changed = true;
            }
        }
        changed
    }

    pub fn apply(&self, view: &mut RouteSnapshot) {
        view.quotas = self.quotas.clone();
        for local in self.local_quotas.iter().chain(&self.codex_quota) {
            let duplicate = view.quotas.iter().any(|existing| {
                existing.provider.eq_ignore_ascii_case(&local.provider)
                    && existing.user == local.user
                    && existing.name == local.name
            });
            if !duplicate {
                view.quotas.push(local.clone());
            }
        }
        view.quota_error = self.quota_error.clone();
        view.cost_error = self.cost_error.clone();
        let mut gateway_applied = false;
        if let Some(usage) = &self.usage {
            let day = chrono::DateTime::parse_from_rfc3339(&usage.since)
                .ok()
                .map(|time| crate::usage::local_date_time(&time).0.to_string());
            if day.as_deref() != Some(&view.date) {
                view.cost_error = Some("等待 Magpie 当日费用刷新".into());
            } else {
                fill_cost(&mut view.daily, usage.calls, usage.cost, usage.unpriced);
                self.hourly.apply(view, usage);
                let session_index = unique_session_costs(&usage.sessions);
                for session in &mut view.sessions {
                    if let Some(Some(cost)) = session_index.get(session.id.as_str()) {
                        fill_cost(&mut session.daily, cost.calls, cost.cost, cost.unpriced);
                    }
                }
                apply_agent_usage_indexed(&mut view.agent_stats, &session_index);
                gateway_applied = true;
            }
        }
        if !self.local_costs.is_empty() {
            apply_local_snapshot_costs(
                view,
                &self.local_costs,
                gateway_applied,
                self.has_gateway_records,
            );
        }
    }
}

fn fill_cost(stats: &mut crate::usage::DailyStats, calls: u64, cost: f64, unpriced: u64) {
    if cost.is_finite() && cost >= 0.0 && unpriced <= calls {
        let priced = calls - unpriced;
        stats.cost = (calls == 0 || priced > 0).then_some(cost);
        stats.priced_requests = priced;
        stats.unpriced_requests = unpriced;

        stats.cost_per_call = (priced > 0).then_some(cost / priced as f64);
    }
}

fn unique_session_costs(
    sessions: &[SessionCost],
) -> std::collections::HashMap<&str, Option<&SessionCost>> {
    let mut index = std::collections::HashMap::with_capacity(sessions.len());
    for session in sessions {
        if session.id.is_empty() {
            continue;
        }
        index
            .entry(session.id.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(session));
    }
    index
}

pub fn apply_agent_usage(groups: &mut [AgentStats], usage: &Usage) {
    let session_index = unique_session_costs(&usage.sessions);
    apply_agent_usage_indexed(groups, &session_index);
}

fn apply_agent_usage_indexed(
    groups: &mut [AgentStats],
    session_index: &std::collections::HashMap<&str, Option<&SessionCost>>,
) {
    let mut owners = std::collections::HashMap::<String, usize>::new();
    for group in groups.iter() {
        for id in &group.cost_sessions {
            *owners.entry(id.clone()).or_default() += 1;
        }
    }
    for group in groups {
        if group.cost_sessions.is_empty()
            || group
                .cost_sessions
                .iter()
                .any(|id| owners.get(id) != Some(&1))
        {
            continue;
        }
        let mut calls = 0_u64;
        let mut cost = 0.0_f64;
        let mut unpriced = 0_u64;
        let mut covered = true;
        for session_id in &group.cost_sessions {
            match session_index.get(session_id.as_str()).copied().flatten() {
                Some(item)
                    if item.cost.is_finite()
                        && item.cost >= 0.0
                        && item.unpriced <= item.calls
                        && (item.calls > 0 || item.unpriced < item.calls) =>
                {
                    calls += item.calls;
                    cost += item.cost;
                    unpriced += item.unpriced;
                }
                _ => covered = false,
            }
        }
        if covered {
            fill_cost(&mut group.daily, calls, cost, unpriced);
        }
    }
}

pub fn apply_day_usage(
    stats: &mut crate::usage::DailyStats,
    day: chrono::NaiveDate,
    expected_period: &str,
    usage: &Usage,
) -> Result<(), String> {
    if usage.period != expected_period {
        return Err(format!(
            "Magpie 未返回所选日期费用（回显 {}）",
            usage.period
        ));
    }
    let since_day = chrono::DateTime::parse_from_rfc3339(&usage.since)
        .ok()
        .map(|time| time.with_timezone(&chrono::Local).date_naive());
    if since_day != Some(day) {
        return Err("Magpie 返回的费用起始日期与所选日期不一致".into());
    }
    if !usage.cost.is_finite() || usage.cost < 0.0 || usage.unpriced > usage.calls {
        return Err("Magpie 所选日期费用字段无效".into());
    }
    fill_cost(stats, usage.calls, usage.cost, usage.unpriced);
    crate::hourly::apply_gateway_series_for_day(stats, usage, day);
    Ok(())
}

pub fn apply_history_usage(
    daily: &mut crate::usage::DailyStats,
    groups: &mut [AgentStats],
    day: chrono::NaiveDate,
    expected_period: &str,
    usage: &Usage,
) -> Result<(), String> {
    apply_day_usage(daily, day, expected_period, usage)?;
    apply_agent_usage(groups, usage);
    Ok(())
}

fn merge_local_totals(
    stats: &mut crate::usage::DailyStats,
    cost: f64,
    priced: u64,
    unpriced: u64,
    base_present: bool,
) {
    if !cost.is_finite() || cost < 0.0 {
        return;
    }
    if base_present {
        let total_priced = stats.priced_requests.saturating_add(priced);
        let total_unpriced = stats.unpriced_requests.saturating_add(unpriced);
        let total_cost = stats.cost.unwrap_or(0.0) + cost;
        stats.priced_requests = total_priced;
        stats.unpriced_requests = total_unpriced;
        stats.cost = (total_priced > 0 || (total_unpriced == 0 && stats.cost.is_some()))
            .then_some(total_cost);
        stats.cost_per_call = (total_priced > 0).then_some(total_cost / total_priced as f64);
    } else {
        stats.priced_requests = priced;
        stats.unpriced_requests = unpriced;
        stats.cost = (priced > 0).then_some(cost);
        stats.cost_per_call = (priced > 0).then_some(cost / priced as f64);
    }
}

fn merge_local_hourly(
    stats: &mut crate::usage::DailyStats,
    h_calls: &[u64; 24],
    h_cost: &[f64; 24],
    h_priced: &[u64; 24],
    h_unpriced: &[u64; 24],
    base_present: bool,
) {
    for h in 0..24 {
        if h_calls[h] == 0 {
            continue;
        }
        let bucket = &mut stats.hourly[h];
        if h_priced[h] > 0 {
            let next = if base_present {
                bucket.cost.unwrap_or(0.0) + h_cost[h]
            } else {
                h_cost[h]
            };
            bucket.cost = Some(next);
            bucket.cost_partial |= h_unpriced[h] > 0;
        } else if h_unpriced[h] > 0 {
            bucket.cost_partial = true;
        }
    }
}

fn apply_local_snapshot_costs(
    view: &mut RouteSnapshot,
    local: &crate::agy::LocalCostSummary,
    gateway_applied: bool,
    has_gateway_records: bool,
) {
    for session in &mut view.sessions {
        if let Some(scope) = local.sessions.get(&session.id) {
            let base_present = session.daily.cost.is_some();
            merge_local_totals(
                &mut session.daily,
                scope.cost,
                scope.priced,
                scope.unpriced,
                base_present,
            );
            merge_local_hourly(
                &mut session.daily,
                &scope.hourly_calls,
                &scope.hourly_cost,
                &scope.hourly_priced,
                &scope.hourly_unpriced,
                base_present,
            );
        }
    }
    apply_local_agent_costs(&mut view.agent_stats, local);
    if gateway_applied {
        merge_local_totals(
            &mut view.daily,
            local.total_cost,
            local.total_priced,
            local.total_unpriced,
            true,
        );
        merge_local_hourly(
            &mut view.daily,
            &local.hourly_calls,
            &local.hourly_cost,
            &local.hourly_priced,
            &local.hourly_unpriced,
            true,
        );
    } else if !has_gateway_records {
        merge_local_totals(
            &mut view.daily,
            local.total_cost,
            local.total_priced,
            local.total_unpriced,
            false,
        );
        merge_local_hourly(
            &mut view.daily,
            &local.hourly_calls,
            &local.hourly_cost,
            &local.hourly_priced,
            &local.hourly_unpriced,
            false,
        );
        view.cost_error = None;
    }
}

fn apply_local_agent_costs(groups: &mut [AgentStats], local: &crate::agy::LocalCostSummary) {
    for group in groups {
        if !group.caller_key_id.is_empty() || !group.caller_key_name.is_empty() {
            continue;
        }
        if let Some(scope) = local.agents.get(&group.agent) {
            let base_present = group.daily.cost.is_some();
            merge_local_totals(
                &mut group.daily,
                scope.cost,
                scope.priced,
                scope.unpriced,
                base_present,
            );
            merge_local_hourly(
                &mut group.daily,
                &scope.hourly_calls,
                &scope.hourly_cost,
                &scope.hourly_priced,
                &scope.hourly_unpriced,
                base_present,
            );
        }
    }
}

/// 历史单日统计合并本地（AGY）定价费用。
pub fn apply_local_history_costs(
    daily: &mut crate::usage::DailyStats,
    groups: &mut [AgentStats],
    local: &crate::agy::LocalCostSummary,
    gateway_applied: bool,
    has_gateway_records: bool,
) -> bool {
    if local.is_empty() {
        return false;
    }
    apply_local_agent_costs(groups, local);
    if gateway_applied {
        merge_local_totals(
            daily,
            local.total_cost,
            local.total_priced,
            local.total_unpriced,
            true,
        );
        merge_local_hourly(
            daily,
            &local.hourly_calls,
            &local.hourly_cost,
            &local.hourly_priced,
            &local.hourly_unpriced,
            true,
        );
        false
    } else if !has_gateway_records {
        merge_local_totals(
            daily,
            local.total_cost,
            local.total_priced,
            local.total_unpriced,
            false,
        );
        merge_local_hourly(
            daily,
            &local.hourly_calls,
            &local.hourly_cost,
            &local.hourly_priced,
            &local.hourly_unpriced,
            false,
        );
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::UsageLedger;

    #[test]
    fn cost_keeps_gateway_scope_and_cannot_leak_across_days() {
        let now = chrono::Local::now();
        let mut telemetry = Telemetry {
            usage: Some(Usage {
                since: now.to_rfc3339(),
                calls: 5,
                cost: 1.25,
                unpriced: 2,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut view = UsageLedger::new(now.date_naive()).snapshot("h", "ready", None);
        telemetry.apply(&mut view);
        assert_eq!(view.daily.cost, Some(1.25));
        assert_eq!(view.daily.priced_requests, 3);
        assert_eq!(view.daily.cost_per_call, Some(1.25 / 3.0));
        assert_eq!(view.daily.requests, 0);
        view.date = (now.date_naive() + chrono::Duration::days(1)).to_string();
        view.daily.cost = None;
        view.daily.cost_per_call = None;
        telemetry.apply(&mut view);
        assert_eq!(view.daily.cost, None);
        assert_eq!(view.daily.cost_per_call, None);
        assert!(view.cost_error.is_some());
        telemetry.usage.as_mut().unwrap().unpriced = 5;
        view.date = now.date_naive().to_string();
        telemetry.apply(&mut view);
        assert_eq!(view.daily.cost, None);
        assert_eq!(view.daily.cost_per_call, None);
        telemetry.usage.as_mut().unwrap().unpriced = 9;
        telemetry.apply(&mut view);
        assert_eq!(view.daily.cost_per_call, None);
    }

    #[test]
    fn per_account_error_retains_only_exact_previous_reading() {
        let quota = Quota {
            provider: "codex".into(),
            name: "codex".into(),
            user: "KeyA".into(),
            windows: vec![QuotaWindow {
                name: "5 hours".into(),
                remaining: Some(62.0),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut telemetry = Telemetry {
            quotas: vec![quota.clone()],
            ..Default::default()
        };
        let failed = Quota {
            windows: vec![],
            error: Some("vendor unavailable".into()),
            ..quota.clone()
        };
        telemetry.update_quotas(vec![failed.clone()]);
        assert_eq!(telemetry.quotas[0].windows[0].remaining, Some(62.0));
        assert!(telemetry.quotas[0].error.is_some());
        telemetry.update_quotas(vec![Quota {
            user: "keya".into(),
            ..failed
        }]);
        assert!(telemetry.quotas[0].windows.is_empty());
    }

    #[test]
    fn quota_missing_percent_is_unknown_instead_of_zero() {
        let quotas: Quotas = serde_json::from_str(r#"{"object":"list","data":[{"provider":"codex","name":"codex","user":"test@example.com","kind":"subscription","windows":[{"name":"5 hours"}]}]}"#).unwrap();
        assert_eq!(quotas.data[0].windows[0].remaining, None);
    }

    #[test]
    fn historical_day_usage_validates_period_and_populates_hourly_costs() {
        use chrono::TimeZone;
        let target = chrono::Local
            .with_ymd_and_hms(2026, 10, 21, 9, 0, 0)
            .unwrap();
        let day = target.date_naive();
        let period = format!("{day}..{day}");
        let usage = Usage {
            period: period.clone(),
            since: target.to_rfc3339(),
            calls: 4,
            cost: 2.5,
            unpriced: 1,
            hourly: vec![HourlyCost {
                time: target.to_rfc3339(),
                cost: 1.25,
                unpriced: 1,
            }],
            sessions: vec![],
        };
        let mut stats = crate::usage::DailyStats::default();
        apply_day_usage(&mut stats, day, &period, &usage).unwrap();
        assert_eq!(stats.cost, Some(2.5));
        assert_eq!(stats.priced_requests, 3);
        assert_eq!(stats.unpriced_requests, 1);
        assert_eq!(stats.hourly[9].cost, Some(1.25));
        assert!(stats.hourly[9].cost_partial);

        let fallback = Usage {
            period: "30d".into(),
            ..usage
        };
        let mut rejected = crate::usage::DailyStats::default();
        assert!(apply_day_usage(&mut rejected, day, &period, &fallback).is_err());
        assert_eq!(rejected.cost, None);
    }

    #[test]
    fn telemetry_merges_gateway_usage_with_local_agy_costs() {
        let now = chrono::Local::now();
        let mut local = crate::agy::LocalCostSummary::default();
        local.record("agy-s1", crate::agy::AGENT_DESKTOP, 10, Some(3.0));
        local.record("agy-s2", crate::agy::AGENT_CLI, 10, None);
        let telemetry = Telemetry {
            usage: Some(Usage {
                since: now.to_rfc3339(),
                calls: 2,
                cost: 1.0,
                unpriced: 0,
                ..Default::default()
            }),
            local_costs: local,
            has_gateway_records: true,
            ..Default::default()
        };
        let mut view = UsageLedger::new(now.date_naive()).snapshot("h", "ready", None);
        telemetry.apply(&mut view);
        assert_eq!(view.daily.cost, Some(4.0));
        assert_eq!(view.daily.priced_requests, 3);
        assert_eq!(view.daily.unpriced_requests, 1);
        assert_eq!(view.daily.hourly[10].cost, Some(3.0));
        assert!(view.daily.hourly[10].cost_partial);
    }

    #[test]
    fn telemetry_merges_gateway_and_local_quotas_without_overwrite() {
        let mut telemetry = Telemetry::default();
        let gw = Quota {
            provider: "codex".into(),
            name: "codex".into(),
            user: "a@example.com".into(),
            kind: "subscription".into(),
            windows: vec![QuotaWindow {
                name: "5 hours".into(),
                remaining: Some(80.0),
                ..Default::default()
            }],
            ..Default::default()
        };
        let local = Quota {
            provider: "antigravity/gemini".into(),
            name: "Gemini 模型".into(),
            user: String::new(),
            kind: "plan".into(),
            windows: vec![QuotaWindow {
                name: "weekly".into(),
                used: Some(69.9),
                remaining: Some(30.1),
                ..Default::default()
            }],
            ..Default::default()
        };
        telemetry.codex_quota = Some(Quota {
            user: "ChatGPT".into(),
            name: "ChatGPT".into(),
            ..gw.clone()
        });
        assert!(telemetry.update_local_quotas(vec![local.clone()]));
        assert!(telemetry.update_quotas(vec![gw.clone()]));

        let now = chrono::Local::now();
        let mut view = UsageLedger::new(now.date_naive()).snapshot("h", "ready", None);
        telemetry.apply(&mut view);
        assert_eq!(view.quotas.len(), 3);
        assert!(view.quotas.contains(&gw));
        assert!(view
            .quotas
            .iter()
            .any(|q| q.provider == "antigravity/gemini" && q.error.is_none()));

        assert!(telemetry.mark_local_quotas_error("agy timeout".into()));
        let mut view_err = UsageLedger::new(now.date_naive()).snapshot("h", "ready", None);
        telemetry.apply(&mut view_err);
        assert!(view_err
            .quotas
            .iter()
            .any(|q| q.user == "ChatGPT" && q.error.is_none()));
        let agy_q = view_err
            .quotas
            .iter()
            .find(|q| q.provider == "antigravity/gemini")
            .unwrap();
        assert_eq!(agy_q.windows[0].remaining, Some(30.1));
        assert_eq!(agy_q.error.as_deref(), Some("agy timeout"));
    }
}
