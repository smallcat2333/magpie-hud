//! 按真实读数时间记录额度。缓存只含窗口标识的散列、重置时间和用量。
use crate::telemetry::Quota;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct History {
    series: HashMap<u64, Series>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Series {
    reset: i64,
    points: Vec<(i64, f64)>,
}

fn seconds(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|t| t.timestamp())
}

fn bucket(name: &str) -> i64 {
    match name.trim().to_ascii_lowercase().as_str() {
        "monthly" | "month" | "月" | "每月" | "1 month" => 3600,
        "weekly" | "week" | "周" | "每周" | "7 days" | "7d" => 600,
        "daily" | "day" | "日" | "每天" | "24h" => 180,
        _ => 60,
    }
}

impl Series {
    // 文件扫描顺序和请求抵达顺序不一定是时间顺序。同一时间桶保留最后一条，
    // 另保留首个读数作为起点。绝不向前补零。
    fn insert(&mut self, at: i64, used: f64, step: i64) -> bool {
        let points = &mut self.points;
        let index = points.partition_point(|p| p.0 < at);
        if let Some(point) = points.get_mut(index) {
            if point.0 == at {
                if point.1 == used {
                    return false;
                }
                point.1 = used;
                return true;
            }
            if index > 0 && point.0 / step == at / step {
                return false;
            }
        }
        if index > 1 && points[index - 1].0 / step == at / step {
            points[index - 1] = (at, used);
        } else {
            points.insert(index, (at, used));
            if index == 0 && points.len() > 2 && points[1].0 / step == points[2].0 / step {
                points.remove(1);
            }
        }
        if points.len() > 1024 {
            points.remove(0);
        }
        true
    }
}

impl History {
    pub fn load(dir: &Path, name: &str) -> Self {
        if dir.as_os_str().is_empty() {
            return Self::default();
        }
        let path = dir.join(name);
        let mut history = std::fs::metadata(&path)
            .ok()
            .filter(|m| m.len() <= 8 * 1024 * 1024)
            .and_then(|_| std::fs::read(&path).ok())
            .and_then(|data| serde_json::from_slice::<Self>(&data).ok())
            .unwrap_or_default();
        history.path = Some(path);
        history
    }

    pub fn prune(&mut self, now: i64) {
        self.series.retain(|_, s| s.reset > now);
    }

    pub fn update(&mut self, source: &str, quotas: &mut [Quota]) {
        let now = chrono::Utc::now().timestamp();
        self.prune(now);
        let mut changed = false;
        for q in quotas {
            changed |= self.record(source, q, now, true);
        }
        if changed {
            if let Some(path) = &self.path {
                let temp = path.with_extension(format!("{}.tmp", std::process::id()));
                if let Ok(bytes) = serde_json::to_vec(self) {
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if std::fs::write(&temp, bytes).is_ok() && std::fs::rename(&temp, path).is_err()
                    {
                        let _ = std::fs::remove_file(temp);
                    }
                }
            }
        }
    }

    // Codex 扫描时可只收集样本，扫描完毕才为最终快照复制一次历史。
    pub fn record(&mut self, source: &str, quota: &mut Quota, now: i64, attach: bool) -> bool {
        let at = quota
            .read_at
            .as_deref()
            .and_then(seconds)
            .or_else(|| quota.as_of.as_deref().and_then(seconds));
        let mut changed = false;
        for window in &mut quota.windows {
            window.samples.clear();
            if window.unlimited || quota.error.is_some() {
                continue;
            }
            let Some(reset) = window.resets_at.as_deref().and_then(seconds) else {
                continue;
            };
            // 全量扫描期间日志仍会追加，时间戳可能晚于本轮轮询的开始时间。
            let Some(at) = at.filter(|t| *t <= now + 60 && *t < reset && reset > now) else {
                continue;
            };
            let Some(used) = window
                .used
                .or_else(|| window.remaining.map(|r| 100.0 - r))
                .filter(|v| (0.0..=100.0).contains(v))
            else {
                continue;
            };
            let mut hash = DefaultHasher::new();
            (
                source,
                &quota.provider,
                &quota.user,
                &quota.kind,
                &quota.name,
                &quota.plan,
                &window.name,
                &window.family,
                &window.pool,
                reset,
            )
                .hash(&mut hash);
            let series = self.series.entry(hash.finish()).or_insert_with(|| Series {
                reset,
                points: Vec::new(),
            });
            changed |= series.insert(at, used, bucket(&window.name));
            if attach {
                let end = series.points.partition_point(|p| p.0 <= at);
                window.samples.extend_from_slice(&series.points[..end]);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::QuotaWindow;

    fn reading(time: i64, reset: i64, used: f64) -> Quota {
        let stamp = |t| DateTime::from_timestamp(t, 0).unwrap().to_rfc3339();
        Quota {
            provider: "test".into(),
            user: "user@example.com".into(),
            read_at: Some(stamp(time)),
            windows: vec![QuotaWindow {
                name: "5h".into(),
                remaining: Some(100.0 - used),
                resets_at: Some(stamp(reset)),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn keeps_order_and_gaps_without_synthesizing_samples() {
        let mut history = History::default();
        for at in [900, 20, 30, 15, 150, 170, 170, 19] {
            history.record("host", &mut reading(at, 5000, 1.0), 1000, false);
        }
        let mut q = reading(900, 5000, 1.0);
        history.record("host", &mut q, 1000, true);
        assert_eq!(
            q.windows[0].samples,
            vec![(15, 1.0), (30, 1.0), (170, 1.0), (900, 1.0)]
        );
        history.prune(5000);
        assert!(history.series.is_empty());
    }

    #[test]
    fn separates_scopes_and_ignores_errors_and_undated_readings() {
        let mut history = History::default();
        let mut q = reading(50, 5000, 5.0);
        history.record("host", &mut q, 1000, true);
        for (host, mut next) in [
            ("other", reading(100, 5000, 9.0)),
            ("host", reading(100, 6000, 9.0)),
            (
                "host",
                Quota {
                    user: "other".into(),
                    ..reading(100, 5000, 9.0)
                },
            ),
            ("host", {
                let mut r = reading(100, 5000, 9.0);
                r.windows[0].family = Some("gemini".into());
                r
            }),
        ] {
            history.record(host, &mut next, 1000, true);
            assert_eq!(next.windows[0].samples, vec![(100, 9.0)]);
        }
        let mut invalid = reading(120, 5000, 12.0);
        invalid.error = Some("stale".into());
        history.record("host", &mut invalid, 1000, true);
        invalid.error = None;
        invalid.read_at = None;
        history.record("host", &mut invalid, 1000, true);
        let mut next = reading(180, 5000, 20.0);
        history.record("host", &mut next, 1000, true);
        assert_eq!(next.windows[0].samples, vec![(50, 5.0), (180, 20.0)]);
    }

    #[test]
    fn resumes_from_cache_without_storing_account_text() {
        let dir = std::env::temp_dir().join(format!("hud-quota-series-{}", std::process::id()));
        let now = chrono::Utc::now().timestamp();
        let mut first = reading(now - 120, now + 1800, 7.0);
        History::load(&dir, "history.json").update("test", std::slice::from_mut(&mut first));
        let path = dir.join("history.json");
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("user@example.com"));
        let mut next = reading(now, now + 1800, 12.0);
        History::load(&dir, "history.json").update("test", std::slice::from_mut(&mut next));
        assert_eq!(next.windows[0].samples, vec![(now - 120, 7.0), (now, 12.0)]);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
