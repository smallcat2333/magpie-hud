use crate::{
    tail::LogCursor,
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
        let error = self.cursor.update(path, &mut self.ledger).err();
        let mut extra_present = false;
        for extra in extra_paths {
            let cursor = self.extra_cursors.entry(extra.clone()).or_default();
            let _ = cursor.update(extra, &mut self.ledger);
            if !cursor.missing {
                extra_present = true;
            }
        }
        self.finish_update(path, host, config_error, error, extra_present)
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
}
