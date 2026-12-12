//! 只保存明确窗口的最新读数。由 Service 的独立互斥锁串行化两个采集器的写入。
use crate::details::{close_overlaps, merge_observation, stamp, Cycle};
use crate::telemetry::{Quota, QuotaWindow};
use crate::{agy, codex};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

type Windows = BTreeMap<String, Vec<Cycle>>;

pub(crate) struct History {
    path: Option<PathBuf>,
    windows: Windows,
}

fn observation(provider: &str, at: i64, w: &QuotaWindow) -> Option<Cycle> {
    if w.unlimited {
        return None;
    }
    let (label, hours) = match w.name.trim().to_ascii_lowercase().as_str() {
        "5h" => ("5h", 5),
        "weekly" | "每周" | "7 days" | "7d" => ("7 days", 7 * 24),
        "daily" | "24h" | "1天" => ("24h", 24),
        _ => return None,
    };
    let end = stamp(w.resets_at.as_deref()?)?;
    let start = end - hours * 3_600_000;
    if !(start..end).contains(&at) {
        return None;
    }
    let (provider, account, window, model_pool) = match provider {
        "antigravity/account" => {
            let family = w.family.as_deref()?;
            let pool = match family {
                "Gemini" => "gemini",
                "Claude / GPT" => "claude-gpt",
                _ => return None,
            };
            (
                agy::PROVIDER,
                "Antigravity 本机",
                format!("{family} · {label}"),
                Some(pool.to_owned()),
            )
        }
        codex::PROVIDER => (codex::PROVIDER, "ChatGPT (本机)", label.to_owned(), None),
        _ => return None,
    };
    Some(Cycle {
        provider: provider.into(),
        account: account.into(),
        window,
        model_pool,
        local_source: true,
        start,
        end,
        observed_at: at,
        remaining: w
            .remaining
            .or_else(|| w.used.map(|v| 100.0 - v))
            .filter(|v| (0.0..=100.0).contains(v)),
    })
}

fn observe(windows: &mut Windows, quota: &Quota) -> bool {
    let Some(at) = quota
        .read_at
        .as_deref()
        .and_then(stamp)
        .or_else(|| quota.as_of.as_deref().and_then(stamp))
    else {
        return false;
    };
    let mut changed = false;
    for w in &quota.windows {
        if let Some(cycle) = observation(&quota.provider, at, w) {
            let key = format!("{}|{}", cycle.provider, cycle.window);
            changed |= merge_observation(windows.entry(key).or_default(), cycle);
        }
    }
    changed
}

impl History {
    pub fn load(dir: &Path) -> Self {
        let path = (!dir.as_os_str().is_empty()).then(|| dir.join("local-quota-cycles-v1.json"));
        let windows = path
            .as_ref()
            .and_then(|p| fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self { path, windows }
    }

    pub fn record(&mut self, quotas: &[Quota]) {
        let mut changed = false;
        for quota in quotas {
            changed |= observe(&mut self.windows, quota);
        }
        let Some(path) = &self.path else { return };
        if !changed {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let temp = path.with_extension(format!("{}.tmp", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec(&self.windows) {
            if fs::write(&temp, bytes)
                .and_then(|_| fs::rename(&temp, path))
                .is_err()
            {
                let _ = fs::remove_file(temp);
            }
        }
    }

    pub fn snapshot(&self, agy_enabled: bool, codex_enabled: bool, quotas: &[Quota]) -> Vec<Cycle> {
        let mut windows = self.windows.clone();
        for quota in quotas {
            observe(&mut windows, quota);
        }
        let mut cycles = Vec::new();
        for mut series in windows.into_values() {
            // 只在展示时截断重叠，保留原始重置时间供下次边界修正。
            close_overlaps(&mut series);
            cycles.extend(series.into_iter().filter(|c| {
                c.local_source
                    && c.start < c.end
                    && match c.provider.as_str() {
                        agy::PROVIDER => agy_enabled,
                        codex::PROVIDER => codex_enabled,
                        _ => false,
                    }
            }));
        }
        cycles
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(at: &str, reset: &str, used: f64) -> Quota {
        Quota {
            provider: codex::PROVIDER.into(),
            read_at: Some(format!("2026-11-06T{at}:00Z")),
            windows: vec![QuotaWindow {
                name: "5h".into(),
                resets_at: Some(format!("2026-11-06T{reset}:00Z")),
                used: Some(used),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn local_cycles_merge_corrections_and_persist_early_resets() {
        let dir = std::env::temp_dir().join(format!("hud-cycles-{}", std::process::id()));
        let mut history = History::load(&dir);
        let first = reading("00:02", "05:00", 20.0);
        history.record(&[
            first.clone(),
            first.clone(),
            reading("00:04", "05:03", 90.0),
        ]);
        let mut restored = History::load(&dir);
        let cycles = restored.snapshot(false, true, &[first]);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].remaining, Some(10.0));
        assert_eq!(cycles[0].start, stamp("2026-11-06T00:03:00Z").unwrap());
        restored.record(&[reading("00:06", "05:05", 1.0)]);
        let restored = History::load(&dir);
        let cycles = restored.snapshot(false, true, &[reading("00:08", "05:05", 5.0)]);
        assert_eq!(cycles.len(), 2);
        assert_eq!(cycles[0].end, cycles[1].start);
        assert_eq!(cycles[1].remaining, Some(95.0));
        assert_eq!(restored.snapshot(false, true, &[])[1].remaining, Some(99.0));
        assert!(restored.snapshot(true, false, &[]).is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_cycles_only_infer_known_windows_with_valid_resets() {
        let mut q = reading("01:00", "05:00", 20.0);
        let at = stamp(q.read_at.as_deref().unwrap()).unwrap();
        let w = &mut q.windows[0];
        for (name, hours) in [
            ("5h", 5),
            ("7d", 168),
            ("weekly", 168),
            ("每周", 168),
            ("7 days", 168),
            ("daily", 24),
            ("24h", 24),
            ("1天", 24),
        ] {
            w.name = name.to_owned();
            let cycle = observation(codex::PROVIDER, at, w).unwrap();
            assert_eq!(cycle.end - cycle.start, hours * 3_600_000);
            assert!(cycle.local_source);
            assert_eq!(cycle.model_pool, None);
        }
        w.name = "monthly".into();
        assert!(observation(codex::PROVIDER, at, w).is_none());
        w.name = "5h".into();
        assert!(observation("antigravity/account", at, w).is_none());
        w.family = Some("Claude / GPT".into());
        let cycle = observation("antigravity/account", at, w).unwrap();
        assert_eq!(cycle.window, "Claude / GPT · 5h");
        assert_eq!(cycle.model_pool.as_deref(), Some("claude-gpt"));
        assert!(observation(codex::PROVIDER, cycle.start - 1, w).is_none());
        assert!(observation(codex::PROVIDER, cycle.end, w).is_none());
        w.resets_at = None;
        assert!(observation(codex::PROVIDER, at, w).is_none());
    }
}
