use crate::usage::UsageLedger;
use chrono::{DateTime, Local, NaiveDate};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

const CHUNK_SIZE: usize = 64 * 1024;
const ANCHOR_SIZE: u64 = 256;

const INDEX_FAST_PATH_BYTES: u64 = 1024 * 1024;
const MAX_INDEXED_FILES: usize = 8;

#[derive(Deserialize)]
struct IndexProbe<'a> {
    #[serde(borrow)]
    t: Option<Cow<'a, str>>,
    #[serde(borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    session: Option<Cow<'a, str>>,
    #[serde(borrow, rename = "callerKeyId")]
    caller_key_id: Option<Cow<'a, str>>,
    #[serde(borrow, rename = "callerKeyName")]
    caller_key_name: Option<Cow<'a, str>>,
}

#[derive(Default)]
struct FileDayIndex {
    indexed_offset: u64,
    anchor: Vec<u8>,
    created: Option<SystemTime>,
    earliest_associated: Option<NaiveDate>,
    earliest_all: Option<NaiveDate>,

    day_ranges: BTreeMap<NaiveDate, (u64, u64)>,
    caller_key_names: HashMap<String, (i64, String)>,
}

struct DayIndexSnapshot {
    earliest: Option<NaiveDate>,
    caller_key_names: HashMap<String, (i64, String)>,
    byte_span: Option<(u64, u64)>,
}

impl FileDayIndex {
    fn reset(&mut self) {
        self.indexed_offset = 0;
        self.anchor.clear();
        self.created = None;
        self.earliest_associated = None;
        self.earliest_all = None;
        self.day_ranges.clear();
        self.caller_key_names.clear();
    }

    fn sync(
        &mut self,
        file: &mut File,
        length: u64,
        created: Option<SystemTime>,
    ) -> Result<(), String> {
        let mut replaced =
            self.indexed_offset > length || (self.indexed_offset > 0 && self.created != created);
        if self.indexed_offset > 0 && !replaced && !self.anchor.is_empty() {
            file.seek(SeekFrom::Start(
                self.indexed_offset - self.anchor.len() as u64,
            ))
            .map_err(|e| e.to_string())?;
            let mut anchor = vec![0u8; self.anchor.len()];
            replaced = file.read_exact(&mut anchor).is_err() || anchor != self.anchor;
        }
        if replaced {
            self.reset();
        }
        if self.indexed_offset < length {
            file.seek(SeekFrom::Start(self.indexed_offset))
                .map_err(|e| e.to_string())?;
            let mut remaining = length - self.indexed_offset;
            let mut pos = self.indexed_offset;
            let mut line_start = pos;
            let mut pending: Vec<u8> = Vec::new();
            let mut skipping_long = false;
            let mut buffer = vec![0u8; CHUNK_SIZE];
            while remaining > 0 {
                let amount = remaining.min(CHUNK_SIZE as u64) as usize;
                let count = file
                    .read(&mut buffer[..amount])
                    .map_err(|e| e.to_string())?;
                if count == 0 {
                    break;
                }
                remaining -= count as u64;
                for segment in buffer[..count].split_inclusive(|byte| *byte == b'\n') {
                    let complete = segment.last() == Some(&b'\n');
                    pos += segment.len() as u64;
                    if complete && !skipping_long && pending.is_empty() {
                        if segment.len() <= CHUNK_SIZE {
                            self.index_line(segment, line_start, pos);
                        }
                        self.indexed_offset = pos;
                        line_start = pos;
                        continue;
                    }
                    if !skipping_long {
                        if pending.len() + segment.len() > CHUNK_SIZE {
                            pending.clear();
                            skipping_long = true;
                        } else {
                            pending.extend_from_slice(segment);
                        }
                    }
                    if complete {
                        if !skipping_long {
                            self.index_line(&pending, line_start, pos);
                        }
                        self.indexed_offset = pos;
                        line_start = pos;
                        pending.clear();
                        skipping_long = false;
                    }
                }
            }
            let size = self.indexed_offset.min(ANCHOR_SIZE) as usize;
            if size > 0 {
                file.seek(SeekFrom::Start(self.indexed_offset - size as u64))
                    .map_err(|e| e.to_string())?;
                self.anchor.resize(size, 0);
                file.read_exact(&mut self.anchor)
                    .map_err(|e| e.to_string())?;
            } else {
                self.anchor.clear();
            }
        }
        self.created = created;
        Ok(())
    }

    fn index_line(&mut self, line: &[u8], start: u64, end: u64) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(probe) = serde_json::from_slice::<IndexProbe<'_>>(line) else {
            return;
        };
        if probe.kind.as_deref() == Some("routing") {
            return;
        }
        let Some(t) = probe.t.as_deref() else {
            return;
        };
        let Ok(timestamp) = DateTime::parse_from_rfc3339(t) else {
            return;
        };
        let (day, _, _) = crate::usage::local_date_time(&timestamp);
        let has_session = probe.session.as_deref().is_some_and(|s| !s.is_empty());
        self.earliest_all = Some(self.earliest_all.map_or(day, |current| current.min(day)));
        if has_session {
            self.earliest_associated = Some(
                self.earliest_associated
                    .map_or(day, |current| current.min(day)),
            );
        }
        if let (Some(id), Some(name)) = (
            probe.caller_key_id.as_deref().filter(|s| !s.is_empty()),
            probe.caller_key_name.as_deref().filter(|s| !s.is_empty()),
        ) {
            let ms = timestamp.timestamp_millis();
            let update = self
                .caller_key_names
                .get(id)
                .is_none_or(|(previous, _)| ms >= *previous);
            if update {
                self.caller_key_names
                    .insert(id.to_owned(), (ms, name.to_owned()));
            }
        }
        self.day_ranges
            .entry(day)
            .and_modify(|(min_start, max_end)| {
                *min_start = (*min_start).min(start);
                *max_end = (*max_end).max(end);
            })
            .or_insert((start, end));
    }

    fn snapshot_for(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        include_unassociated: bool,
    ) -> DayIndexSnapshot {
        let mut span: Option<(u64, u64)> = None;
        for (_, &(from, to)) in self.day_ranges.range(start..=end) {
            span = Some(match span {
                Some((min_start, max_end)) => (min_start.min(from), max_end.max(to)),
                None => (from, to),
            });
        }
        DayIndexSnapshot {
            earliest: if include_unassociated {
                self.earliest_all
            } else {
                self.earliest_associated
            },
            caller_key_names: self.caller_key_names.clone(),
            byte_span: span,
        }
    }
}

#[derive(Default)]
struct DayIndexCache {
    order: VecDeque<PathBuf>,
    files: HashMap<PathBuf, FileDayIndex>,
}

impl DayIndexCache {
    fn sync_and_query(
        &mut self,
        path: &Path,
        file: &mut File,
        length: u64,
        created: Option<SystemTime>,
        range: (NaiveDate, NaiveDate),
        include_unassociated: bool,
    ) -> Result<DayIndexSnapshot, String> {
        let (start, end) = range;
        let key = path.to_path_buf();
        if !self.files.contains_key(&key) {
            while self.files.len() >= MAX_INDEXED_FILES {
                if let Some(evicted) = self.order.pop_front() {
                    self.files.remove(&evicted);
                } else {
                    break;
                }
            }
            self.order.push_back(key.clone());
            self.files.insert(key.clone(), FileDayIndex::default());
        } else if let Some(pos) = self.order.iter().position(|entry| entry == &key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        let index = self.files.get_mut(&key).expect("刚插入的索引条目丢失");
        index.sync(file, length, created)?;
        Ok(index.snapshot_for(start, end, include_unassociated))
    }
}

fn query_day_index(
    path: &Path,
    file: &mut File,
    length: u64,
    created: Option<SystemTime>,
    range: (NaiveDate, NaiveDate),
    include_unassociated: bool,
) -> Result<DayIndexSnapshot, String> {
    static CACHE: OnceLock<Mutex<DayIndexCache>> = OnceLock::new();
    CACHE
        .get_or_init(|| Mutex::new(DayIndexCache::default()))
        .lock()
        .map_err(|_| "日志日期索引锁损坏".to_string())?
        .sync_and_query(path, file, length, created, range, include_unassociated)
}

pub fn scan_range_into(
    path: &Path,
    ledger: &mut UsageLedger,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<bool, String> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(format!("无法读取日志：{error}")),
    };
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    let length = metadata.len();
    let created = metadata.created().ok();
    let indexed = query_day_index(
        path,
        &mut file,
        length,
        created,
        (start, end),
        ledger.include_unassociated(),
    )?;
    ledger.seed_index_metadata(indexed.earliest, &indexed.caller_key_names);
    let Some((from, to)) = indexed.byte_span else {
        return Ok(false);
    };
    let end_pos = to.min(length);
    if from >= end_pos {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(from))
        .map_err(|e| e.to_string())?;
    let mut cursor = LogCursor::default();
    let mut remaining = end_pos - from;
    let mut buffer = vec![0u8; CHUNK_SIZE];
    while remaining > 0 {
        let amount = remaining.min(CHUNK_SIZE as u64) as usize;
        let count = file
            .read(&mut buffer[..amount])
            .map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        cursor.feed(&buffer[..count], ledger);
        remaining -= count as u64;
    }
    Ok(false)
}

#[derive(Default)]
pub struct LogCursor {
    offset: u64,
    pending: Vec<u8>,
    anchor: Vec<u8>,
    created: Option<std::time::SystemTime>,
    modified: Option<std::time::SystemTime>,
    skipping_long_line: bool,
    pub missing: bool,
    day: Option<NaiveDate>,
}

impl LogCursor {
    pub fn update(&mut self, path: &Path, ledger: &mut UsageLedger) -> Result<bool, String> {
        self.update_for_day(path, ledger, Local::now().date_naive())
    }

    pub fn update_for_day(
        &mut self,
        path: &Path,
        ledger: &mut UsageLedger,
        day: NaiveDate,
    ) -> Result<bool, String> {
        let day_changed = self.day != Some(day);
        if day_changed {
            ledger.change_day(day);
            self.offset = 0;
            self.pending.clear();
            self.anchor.clear();
            self.modified = None;
            self.skipping_long_line = false;
            self.day = Some(day);
        }
        if !day_changed && !self.missing && self.offset > 0 {
            if let Ok(meta) = std::fs::metadata(path) {
                let meta_created = meta.created().ok();
                let meta_modified = meta.modified().ok();
                if meta.len() == self.offset
                    && meta_created == self.created
                    && meta_modified == self.modified
                    && meta_modified.is_some_and(|m| {
                        m.elapsed()
                            .is_ok_and(|age| age > std::time::Duration::from_secs(2))
                    })
                {
                    return Ok(false);
                }
            }
        }
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let changed = !self.missing || day_changed;
                self.missing = true;
                self.modified = None;
                return Ok(changed);
            }
            Err(error) => return Err(format!("无法读取日志：{error}")),
        };
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        let created = metadata.created().ok();
        let modified = metadata.modified().ok();
        let length = metadata.len();
        let mut replaced = self.offset > length || (self.offset > 0 && self.created != created);
        if self.offset > 0 && !replaced && !self.anchor.is_empty() {
            file.seek(SeekFrom::Start(self.offset - self.anchor.len() as u64))
                .map_err(|e| e.to_string())?;
            let mut anchor = [0u8; ANCHOR_SIZE as usize];
            let slice = &mut anchor[..self.anchor.len()];
            replaced = file.read_exact(slice).is_err() || slice != self.anchor.as_slice();
        }
        if replaced {
            ledger.reset();
            self.offset = 0;
            self.pending.clear();
            self.anchor.clear();
            self.skipping_long_line = false;
        }
        let changed = replaced || day_changed || self.missing || length != self.offset;
        self.missing = false;
        self.created = created;
        self.modified = modified;
        if self.offset == 0 && length > INDEX_FAST_PATH_BYTES {
            if let Ok(indexed) = query_day_index(
                path,
                &mut file,
                length,
                created,
                (day, day),
                ledger.include_unassociated(),
            ) {
                ledger.seed_index_metadata(indexed.earliest, &indexed.caller_key_names);
                if let Some((from, _)) = indexed.byte_span {
                    self.offset = from.min(length);
                } else {
                    self.offset = length;
                }
            }
        }
        let mut remaining = length - self.offset;
        if remaining > 0 {
            file.seek(SeekFrom::Start(self.offset))
                .map_err(|e| e.to_string())?;
            let mut buffer = vec![0; CHUNK_SIZE];
            while remaining > 0 {
                let amount = remaining.min(CHUNK_SIZE as u64) as usize;
                let count = file
                    .read(&mut buffer[..amount])
                    .map_err(|e| e.to_string())?;
                if count == 0 {
                    break;
                }
                self.feed(&buffer[..count], ledger);
                self.offset += count as u64;
                remaining -= count as u64;
            }
            let size = self.offset.min(ANCHOR_SIZE) as usize;
            file.seek(SeekFrom::Start(self.offset - size as u64))
                .map_err(|e| e.to_string())?;
            self.anchor.resize(size, 0);
            file.read_exact(&mut self.anchor)
                .map_err(|e| e.to_string())?;
        } else if self.anchor.len() != self.offset.min(ANCHOR_SIZE) as usize {
            let size = self.offset.min(ANCHOR_SIZE) as usize;
            file.seek(SeekFrom::Start(self.offset - size as u64))
                .map_err(|e| e.to_string())?;
            self.anchor.resize(size, 0);
            file.read_exact(&mut self.anchor)
                .map_err(|e| e.to_string())?;
        }
        Ok(changed)
    }

    fn feed(&mut self, bytes: &[u8], ledger: &mut UsageLedger) {
        for segment in bytes.split_inclusive(|byte| *byte == b'\n') {
            let complete = segment.last() == Some(&b'\n');
            if complete && !self.skipping_long_line && self.pending.is_empty() {
                if segment.len() > CHUNK_SIZE {
                    ledger.ingest(b"invalid oversized jsonl record");
                } else {
                    ledger.ingest(segment);
                }
                continue;
            }
            if !self.skipping_long_line {
                if self.pending.len() + segment.len() > CHUNK_SIZE {
                    self.pending.clear();
                    self.skipping_long_line = true;
                    ledger.ingest(b"invalid oversized jsonl record");
                } else {
                    self.pending.extend_from_slice(segment);
                }
            }
            if complete {
                if !self.skipping_long_line {
                    ledger.ingest(&self.pending);
                }
                self.pending.clear();
                self.skipping_long_line = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn incrementally_reads_partial_and_replaced_files() {
        let directory =
            std::env::temp_dir().join(format!("magpie-hud-stream-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.jsonl");
        let line = json!({"route_id":1,"t":Local::now().to_rfc3339(),"session":"one","status":200,"in":10,"out":20,"cache_read":30}).to_string();
        let mut ledger = UsageLedger::new(Local::now().date_naive());
        let mut cursor = LogCursor::default();
        let half = line.len() / 2;
        std::fs::write(&path, &line[..half]).unwrap();
        cursor.update(&path, &mut ledger).unwrap();
        assert_eq!(ledger.snapshot("h", "ready", None).daily.requests, 0);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{}", &line[half..]).unwrap();
        drop(file);
        cursor.update(&path, &mut ledger).unwrap();
        assert_eq!(ledger.snapshot("h", "ready", None).daily.tokens, 60);
        assert!(!cursor.update(&path, &mut ledger).unwrap());
        std::fs::write(&path, b"").unwrap();
        cursor.update(&path, &mut ledger).unwrap();
        assert_eq!(ledger.snapshot("h", "ready", None).daily.requests, 0);
        std::fs::write(&path, format!("{line}\n")).unwrap();
        cursor.update(&path, &mut ledger).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(cursor.update(&path, &mut ledger).unwrap());
        assert!(cursor.missing);
        std::fs::write(&path, format!("{line}\n")).unwrap();
        cursor.update(&path, &mut ledger).unwrap();
        assert_eq!(ledger.snapshot("h", "ready", None).daily.requests, 1);
        std::fs::write(&path, format!("{{\"not\":\"json\"}}\n{line}\n")).unwrap();
        cursor.update(&path, &mut ledger).unwrap();
        assert_eq!(ledger.snapshot("h", "ready", None).daily.requests, 1);
        let oversized = format!(
            "{{\"route_id\":99,\"payload\":\"{}\"}}\n",
            "x".repeat(70_000)
        );
        std::fs::write(&path, oversized).unwrap();
        cursor.update(&path, &mut ledger).unwrap();
        assert_eq!(ledger.snapshot("h", "ready", None).daily.requests, 0);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn day_index_scans_target_range_and_invalidates_on_append_or_replace() {
        let directory = std::env::temp_dir().join(format!(
            "magpie-hud-day-index-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.jsonl");
        let tz = Local::now().format("%:z").to_string();
        let d1 = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
        let d3 = NaiveDate::from_ymd_opt(2026, 11, 2).unwrap();
        let row = |id: u64, day: NaiveDate, tokens_in: u64, key_name: &str| {
            json!({
                "route_id": id,
                "t": format!("{day}T12:00:00{tz}"),
                "session": "s1",
                "agent": "codex",
                "callerKeyId": "k1",
                "callerKeyName": key_name,
                "status": 200,
                "in": tokens_in,
                "out": 10
            })
            .to_string()
        };
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n",
                row(1, d1, 100, "旧名"),
                row(2, d2, 200, "中名"),
                row(3, d3, 300, "新名")
            ),
        )
        .unwrap();

        let (daily2, _, earliest2) = crate::usage::scan_day_stats(&path, d2).unwrap();
        assert_eq!(daily2.requests, 1);
        assert_eq!(daily2.tokens, 210);
        assert_eq!(earliest2, Some(d1));

        let rows_oct = crate::usage::scan_detail_rows(&path, d2, d2).unwrap();
        assert_eq!(rows_oct.len(), 1);
        assert_eq!(rows_oct[0].caller_key_name, "新名");

        let d4 = NaiveDate::from_ymd_opt(2026, 11, 3).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f, "{}", row(4, d4, 400, "更新名")).unwrap();
        drop(f);
        let (daily4, _, earliest4) = crate::usage::scan_day_stats(&path, d4).unwrap();
        assert_eq!(daily4.requests, 1);
        assert_eq!(daily4.tokens, 410);
        assert_eq!(earliest4, Some(d1));

        std::fs::write(&path, format!("{}\n", row(9, d3, 50, "重置名"))).unwrap();
        let (daily_after, _, earliest_after) = crate::usage::scan_day_stats(&path, d3).unwrap();
        assert_eq!(daily_after.tokens, 60);
        assert_eq!(earliest_after, Some(d3));

        std::fs::remove_dir_all(directory).unwrap();
    }
}
