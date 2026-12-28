use crate::{
    tail::{CursorUpdate, LogCursor},
    usage::{RouteSnapshot, UsageLedger},
};
use chrono::NaiveDate;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(PartialEq, Eq)]
struct SnapshotKey {
    ledger: (u64, Option<NaiveDate>),
    missing: bool,
    path: std::path::PathBuf,
    host: String,
    config_error: Option<String>,
}

pub struct ReadUpdate {
    pub base: Arc<RouteSnapshot>,
    pub error: Option<String>,

    pub missing: bool,
}

pub struct LogReader {
    pub ledger: UsageLedger,
    cursor: LogCursor,
    extra_cursors: HashMap<PathBuf, LogCursor>,
    cached: Option<(SnapshotKey, Arc<RouteSnapshot>)>,
}

impl LogReader {
    pub fn new(day: NaiveDate) -> Self {
        Self {
            ledger: UsageLedger::new(day),
            cursor: LogCursor::default(),
            extra_cursors: HashMap::new(),
            cached: None,
        }
    }

    pub fn date(&self) -> &str {
        &self.cached.as_ref().expect("日志 reader 尚未初始化").1.date
    }

    pub fn update(&mut self, path: &Path, host: &str, config_error: Option<String>) -> ReadUpdate {
        self.update_with_extras(path, &[], host, config_error)
    }

    pub fn update_with_extra(
        &mut self,
        path: &Path,
        extra_path: Option<&Path>,
        host: &str,
        config_error: Option<String>,
    ) -> ReadUpdate {
        let extras: Vec<PathBuf> = extra_path.into_iter().map(Path::to_path_buf).collect();
        self.update_with_extras(path, &extras, host, config_error)
    }

    pub fn update_with_extras(
        &mut self,
        path: &Path,
        extra_paths: &[PathBuf],
        host: &str,
        config_error: Option<String>,
    ) -> ReadUpdate {
        let day = chrono::Local::now().date_naive();
        loop {
            let primary = self.cursor.read_for_day(path, &mut self.ledger, day);
            let mut extra_present = false;
            let mut replaced = matches!(primary, Ok(CursorUpdate::Replaced));
            for extra in extra_paths {
                if replaced {
                    break;
                }
                let cursor = self.extra_cursors.entry(extra.clone()).or_default();
                replaced = matches!(
                    cursor.read_for_day(extra, &mut self.ledger, day),
                    Ok(CursorUpdate::Replaced)
                );
                extra_present |= !cursor.missing;
            }
            if !replaced {
                return self.finish_update(path, host, config_error, primary.err(), extra_present);
            }
            // 任一来源轮转或回填时，共享账本和全部读取位置必须同步重建。
            // 新游标的偏移为 0，重读不会再次触发替换检测。
            self.ledger.reset();
            self.cursor = LogCursor::default();
            self.extra_cursors.clear();
        }
    }

    #[cfg(test)]
    fn update_for_day(
        &mut self,
        path: &Path,
        host: &str,
        config_error: Option<String>,
        day: NaiveDate,
    ) -> ReadUpdate {
        let error = self
            .cursor
            .update_for_day(path, &mut self.ledger, day)
            .err();
        self.finish_update(path, host, config_error, error, false)
    }

    fn finish_update(
        &mut self,
        path: &Path,
        host: &str,
        config_error: Option<String>,
        error: Option<String>,
        extra_present: bool,
    ) -> ReadUpdate {
        let effective_missing = self.cursor.missing && !extra_present;
        let key = SnapshotKey {
            ledger: self.ledger.snapshot_key(),
            missing: effective_missing,
            path: path.into(),
            host: host.into(),
            config_error,
        };
        if self
            .cached
            .as_ref()
            .is_none_or(|(previous, _)| previous != &key)
        {
            let mut snapshot = self.ledger.snapshot(
                host,
                if key.missing { "missing" } else { "ready" },
                key.config_error.clone(),
            );
            if snapshot.sessions.is_empty() {
                snapshot.notes[1].text = path.display().to_string();
            }
            self.cached = Some((key, Arc::new(snapshot)));
        }
        ReadUpdate {
            base: Arc::clone(&self.cached.as_ref().unwrap().1),
            error,
            missing: effective_missing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn rewriting_one_source_reloads_all_sources_without_losing_or_duplicating_usage() {
        let dir = std::env::temp_dir().join(format!("hud-reader-extras-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.jsonl");
        let extras = [dir.join("agy-usage.jsonl"), dir.join("codex-usage.jsonl")];
        let now = chrono::Local::now();
        let row = |id: &str, model: &str, first: u64| {
            let value = json!({
                "rid":id, "t":now.to_rfc3339(), "session":model, "model":model, "turn":1,
                "status":200, "in":100, "out":60, "ms":2000, "ttft_ms":first,
                "ttft_exact":first > 0
            });
            format!("{value}\n")
        };
        std::fs::write(&path, row("gw", "gateway", 500)).unwrap();
        std::fs::write(&extras[0], row("agy:a:1", "gemini", 700)).unwrap();
        std::fs::write(&extras[1], row("codex:b", "gpt", 0)).unwrap();
        let mut reader = LogReader::new(now.date_naive());
        let mut read = || reader.update_with_extras(&path, &extras, "h", None).base;
        assert_eq!(read().daily.requests, 3);

        // TTFT 回填改写最后一个文件，前面的来源没有任何新增字节。
        std::fs::write(&extras[1], row("codex:b", "gpt", 300)).unwrap();
        let updated = read();
        assert_eq!(updated.daily.requests, 3);
        assert_eq!(updated.daily.ttft_samples, 3);
        let gemini = updated
            .model_usage
            .iter()
            .find(|m| m.model == "gemini")
            .unwrap();
        assert_eq!(gemini.tokens, 160);
        assert_eq!(gemini.speed_samples, 1);
        assert_eq!(gemini.task_duration_samples, 1);
        assert!(Arc::ptr_eq(&updated, &read()));

        // 多个文件同时轮转时要移除旧行，并继续支持增量追加。
        std::fs::write(&path, "").unwrap();
        std::fs::write(&extras[0], row("agy:a:2", "gemini", 900)).unwrap();
        let rotated = read();
        assert_eq!(rotated.daily.requests, 2);
        assert_eq!(rotated.daily.ttft_total_ms, 1200.0);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&extras[1])
            .unwrap();
        write!(file, "{}", row("codex:c", "gpt", 100)).unwrap();
        drop(file);
        let appended = read();
        assert_eq!(appended.daily.requests, 3);
        assert_eq!(appended.daily.ttft_total_ms, 1300.0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cache_tracks_metadata_errors_rollover_and_replacements() {
        let directory = std::env::temp_dir().join(format!("hud-reader-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.jsonl");
        let day = NaiveDate::from_ymd_opt(2026, 11, 6).unwrap();
        let row = json!({"route_id":1,"t":"2026-11-06T12:00:00","session":"sample","status":200,"in":10,"out":20});

        let mut row = row;
        row["t"] = json!(format!(
            "2026-11-06T12:00:00{}",
            chrono::Local::now().format("%:z")
        ));
        let mut reader = LogReader::new(day);
        std::fs::write(&path, format!("{row}\n")).unwrap();
        let first = reader.update_for_day(&path, "h", None, day).base;
        assert_eq!(first.daily.requests, 1);
        let cached = reader.update_for_day(&path, "h", None, day).base;
        assert!(Arc::ptr_eq(&first, &cached));

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{row}").unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &reader.update_for_day(&path, "h", None, day).base
        ));
        write!(file, "invalid").unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &reader.update_for_day(&path, "h", None, day).base
        ));
        writeln!(file).unwrap();
        let bad = reader.update_for_day(&path, "h", None, day).base;
        assert_eq!(bad.state, "warning");

        let mut old = row.clone();
        old["t"] = json!(format!(
            "2026-11-01T12:00:00{}",
            chrono::Local::now().format("%:z")
        ));
        writeln!(file, "{old}").unwrap();
        let older = reader.update_for_day(&path, "h", None, day).base;
        assert_eq!(older.earliest_date, "2026-11-01");
        assert_eq!(older.daily.requests, 1);
        let configured = reader
            .update_for_day(&path, "other", Some("config test".into()), day)
            .base;
        assert_eq!(configured.magpie_host, "other");
        assert_eq!(configured.error.as_deref(), Some("config test"));
        drop(file);
        std::fs::remove_file(&path).unwrap();
        let missing = reader.update_for_day(&path, "h", None, day).base;
        assert_eq!(missing.notes[0].kind, "文件");
        assert_eq!(missing.daily.requests, 1);
        std::fs::write(&path, "").unwrap();
        let reset = reader.update_for_day(&path, "h", None, day).base;
        assert_eq!(reset.daily.requests, 0);
        assert_eq!(reset.state, "waiting");
        std::fs::write(&path, format!("{row}\n")).unwrap();
        let recovered = reader.update_for_day(&path, "h", None, day).base;
        assert_eq!(recovered.daily.requests, 1);
        let tomorrow = reader
            .update_for_day(&path, "h", None, day.succ_opt().unwrap())
            .base;
        assert_eq!(tomorrow.date, "2026-11-07");
        assert_eq!(tomorrow.daily.requests, 0);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn multi_ledger_reload_keeps_recent_sessions_ahead_of_older_last_loaded_source() {
        let dir = std::env::temp_dir().join(format!("hud-reader-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gw_path = dir.join("usage.jsonl");
        let agy_path = dir.join("agy-usage.jsonl");
        let pi_path = dir.join("pi-usage.jsonl");
        let extras = [agy_path.clone(), pi_path.clone()];

        let now = chrono::Local::now();
        let today = now.date_naive();
        let offset = now.offset().to_owned();
        let ts = |hour: u32, min: u32| {
            today
                .and_hms_opt(hour, min, 0)
                .unwrap()
                .and_local_timezone(offset)
                .single()
                .unwrap()
                .to_rfc3339()
        };

        let gw_row = json!({
            "route_id": 1, "t": ts(21, 40), "session": "gw-2140",
            "agent": "Claude Desktop", "model": "claude-opus-5-6",
            "status": 200, "in": 100, "out": 50, "ms": 2000
        });
        let agy_row = json!({
            "rid": "agy:agy-2145:1", "t": ts(21, 45), "session": "agy-2145",
            "agent": "Antigravity CLI", "model": "gemini-4-neon",
            "status": 200, "in": 100, "out": 50, "ms": 2000, "local_source": true
        });
        let pi_row = json!({
            "rid": "pi:pi-1400:1", "t": ts(14, 0), "session": "pi-1400",
            "agent": "Pi", "model": "muse-ember-1.1",
            "status": 200, "in": 200, "out": 80, "ms": 3000, "local_source": true
        });
        std::fs::write(&gw_path, format!("{gw_row}\n")).unwrap();
        std::fs::write(&agy_path, format!("{agy_row}\n")).unwrap();
        std::fs::write(&pi_path, format!("{pi_row}\n")).unwrap();

        let mut reader = LogReader::new(today);
        let snap = reader
            .update_with_extras(&gw_path, &extras, "h", None)
            .base;
        let ids: Vec<&str> = snap.sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["agy-2145", "gw-2140", "pi-1400"]);

        // 模拟 AGY 账本 TTFT 回填重写触发 CursorUpdate::Replaced 全量重建，
        // 最后读入的 pi-usage.jsonl 中的 14:00 会话仍不应顶到最上面。
        let mut agy_backfilled = agy_row.clone();
        agy_backfilled["ttft_ms"] = json!(650);
        agy_backfilled["ttft_exact"] = json!(true);
        std::fs::write(&agy_path, format!("{agy_backfilled}\n")).unwrap();

        let reloaded = reader
            .update_with_extras(&gw_path, &extras, "h", None)
            .base;
        let reloaded_ids: Vec<&str> = reloaded.sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(reloaded_ids, vec!["agy-2145", "gw-2140", "pi-1400"]);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
