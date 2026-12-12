use crate::usage::UsageLedger;
use chrono::{DateTime, Local, NaiveDate};
use serde::{Deserialize, Serialize};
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
const DAY_INDEX_CACHE_FILE: &str = "day-index-v1.json";
const DAY_INDEX_CACHE_VERSION: u32 = 1;
const DAY_INDEX_PERSIST_MIN_DELTA: u64 = 65_536;

static DAY_INDEX_CACHE_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

pub fn set_day_index_cache_dir(dir: PathBuf) {
    let dir = (!dir.as_os_str().is_empty()).then_some(dir);
    let lock = DAY_INDEX_CACHE_DIR.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = dir;
    }
}

fn day_index_cache_dir() -> Option<PathBuf> {
    let lock = DAY_INDEX_CACHE_DIR.get()?;
    lock.lock().ok().and_then(|guard| guard.clone())
}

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
    persisted_offset: u64,
    anchor: Vec<u8>,
    created: Option<SystemTime>,
    earliest_associated: Option<NaiveDate>,
    earliest_all: Option<NaiveDate>,

    day_ranges: BTreeMap<NaiveDate, (u64, u64)>,
    caller_key_names: HashMap<String, (i64, String)>,
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedDayIndexFile {
    version: u32,
    files: HashMap<String, PersistedFileDayIndex>,
}

#[derive(Serialize, Deserialize)]
struct PersistedFileDayIndex {
    indexed_offset: u64,
    anchor: Vec<u8>,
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
    fn from_persisted(persisted: PersistedFileDayIndex) -> Self {
        Self {
            indexed_offset: persisted.indexed_offset,
            persisted_offset: persisted.indexed_offset,
            anchor: persisted.anchor,
            created: None,
            earliest_associated: persisted.earliest_associated,
            earliest_all: persisted.earliest_all,
            day_ranges: persisted.day_ranges,
            caller_key_names: persisted.caller_key_names,
        }
    }

    fn to_persisted(&self) -> PersistedFileDayIndex {
        PersistedFileDayIndex {
            indexed_offset: self.indexed_offset,
            anchor: self.anchor.clone(),
            earliest_associated: self.earliest_associated,
            earliest_all: self.earliest_all,
            day_ranges: self.day_ranges.clone(),
            caller_key_names: self.caller_key_names.clone(),
        }
    }

    fn reset(&mut self) {
        self.indexed_offset = 0;
        self.persisted_offset = 0;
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
    ) -> Result<bool, String> {
        let mut replaced = self.indexed_offset > length
            || (self.indexed_offset > 0 && self.created.is_some() && self.created != created);
        if self.indexed_offset > 0 && !replaced {
            let anchor_len = self.anchor.len() as u64;
            if anchor_len == 0 || anchor_len > self.indexed_offset {
                replaced = true;
            } else {
                file.seek(SeekFrom::Start(self.indexed_offset - anchor_len))
                    .map_err(|e| e.to_string())?;
                let mut anchor = vec![0u8; self.anchor.len()];
                replaced = file.read_exact(&mut anchor).is_err() || anchor != self.anchor;
            }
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
        Ok(replaced)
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

fn load_persisted_day_index(dir: &Path) -> Option<PersistedDayIndexFile> {
    let bytes = std::fs::read(dir.join(DAY_INDEX_CACHE_FILE)).ok()?;
    let parsed: PersistedDayIndexFile = serde_json::from_slice(&bytes).ok()?;
    (parsed.version == DAY_INDEX_CACHE_VERSION).then_some(parsed)
}

fn save_persisted_day_index(dir: &Path, files: &HashMap<PathBuf, FileDayIndex>) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut persisted = load_persisted_day_index(dir).unwrap_or(PersistedDayIndexFile {
        version: DAY_INDEX_CACHE_VERSION,
        files: HashMap::new(),
    });
    persisted.version = DAY_INDEX_CACHE_VERSION;
    for (path, index) in files {
        let key = path.to_string_lossy().into_owned();
        if index.indexed_offset > 0 {
            persisted.files.insert(key, index.to_persisted());
        } else {
            persisted.files.remove(&key);
        }
    }
    let Ok(json) = serde_json::to_vec(&persisted) else {
        return;
    };
    let target = dir.join(DAY_INDEX_CACHE_FILE);
    let tmp = dir.join(format!("{DAY_INDEX_CACHE_FILE}.tmp"));
    if std::fs::write(&tmp, &json).is_ok() && std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[derive(Default)]
struct DayIndexCache {
    order: VecDeque<PathBuf>,
    files: HashMap<PathBuf, FileDayIndex>,
}

struct IndexQuery<'a> {
    path: &'a Path,
    length: u64,
    created: Option<SystemTime>,
    range: (NaiveDate, NaiveDate),
    include_unassociated: bool,
    cache_dir: Option<&'a Path>,
}

impl DayIndexCache {
    fn sync_and_query(
        &mut self,
        file: &mut File,
        query: IndexQuery<'_>,
    ) -> Result<DayIndexSnapshot, String> {
        let IndexQuery {
            path,
            length,
            created,
            range: (start, end),
            include_unassociated,
            cache_dir,
        } = query;
        let key = path.to_path_buf();
        let mut newly_indexed = false;
        if !self.files.contains_key(&key) {
            while self.files.len() >= MAX_INDEXED_FILES {
                if let Some(evicted) = self.order.pop_front() {
                    self.files.remove(&evicted);
                } else {
                    break;
                }
            }
            let restored =
                cache_dir
                    .and_then(load_persisted_day_index)
                    .and_then(|mut persisted| {
                        persisted
                            .files
                            .remove(&key.to_string_lossy().into_owned())
                            .map(FileDayIndex::from_persisted)
                    });
            newly_indexed = restored.is_none();
            self.order.push_back(key.clone());
            self.files.insert(key.clone(), restored.unwrap_or_default());
        } else if let Some(pos) = self.order.iter().position(|entry| entry == &key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        let (replaced, should_save, snapshot) = {
            let index = self.files.get_mut(&key).expect("刚插入的索引条目丢失");
            let replaced = index.sync(file, length, created)?;
            let should_save = index.indexed_offset > 0
                && (newly_indexed
                    || replaced
                    || index.indexed_offset.saturating_sub(index.persisted_offset)
                        >= DAY_INDEX_PERSIST_MIN_DELTA);
            if should_save && cache_dir.is_some() {
                index.persisted_offset = index.indexed_offset;
            }
            (
                replaced,
                should_save,
                index.snapshot_for(start, end, include_unassociated),
            )
        };
        let _ = replaced;
        if should_save {
            if let Some(dir) = cache_dir {
                save_persisted_day_index(dir, &self.files);
            }
        }
        Ok(snapshot)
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
    let cache_dir = day_index_cache_dir();
    CACHE
        .get_or_init(|| Mutex::new(DayIndexCache::default()))
        .lock()
        .map_err(|_| "日志日期索引锁损坏".to_string())?
        .sync_and_query(
            file,
            IndexQuery {
                path,
                length,
                created,
                range,
                include_unassociated,
                cache_dir: cache_dir.as_deref(),
            },
        )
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

pub(crate) enum CursorUpdate {
    Read { changed: bool },
    Replaced,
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
        loop {
            match self.read_for_day(path, ledger, day)? {
                CursorUpdate::Read { changed } => return Ok(changed),
                CursorUpdate::Replaced => {
                    ledger.reset();
                    *self = Self::default();
                }
            }
        }
    }

    // 账本可能由多个游标共享，文件被替换时由调用方一并重置它们。
    pub(crate) fn read_for_day(
        &mut self,
        path: &Path,
        ledger: &mut UsageLedger,
        day: NaiveDate,
    ) -> Result<CursorUpdate, String> {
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
                    return Ok(CursorUpdate::Read { changed: false });
                }
            }
        }
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let changed = !self.missing || day_changed;
                self.missing = true;
                self.modified = None;
                return Ok(CursorUpdate::Read { changed });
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
            return Ok(CursorUpdate::Replaced);
        }
        let changed = day_changed || self.missing || length != self.offset;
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
        Ok(CursorUpdate::Read { changed })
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

    #[test]
    fn day_index_checkpoint_persists_validates_anchor_and_falls_back_on_corruption() {
        let directory = std::env::temp_dir().join(format!(
            "magpie-hud-day-index-ckpt-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let cache_dir = directory.join("cache");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("usage.jsonl");
        let tz = Local::now().format("%:z").to_string();
        let d1 = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 10, 2).unwrap();
        let row = |id: u64, day: NaiveDate, key_name: &str| {
            json!({
                "route_id": id,
                "t": format!("{day}T12:00:00{tz}"),
                "session": "s1",
                "agent": "codex",
                "callerKeyId": "k1",
                "callerKeyName": key_name,
                "status": 200,
                "in": 100,
                "out": 10
            })
            .to_string()
        };
        let initial = format!("{}\n{}\n", row(1, d1, "名A"), row(2, d2, "名B"));
        std::fs::write(&path, &initial).unwrap();

        // 1) 首次扫描并落盘检查点
        let mut cache1 = DayIndexCache::default();
        let mut file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let snap1 = cache1
            .sync_and_query(
                &mut file,
                IndexQuery {
                    path: &path,
                    length: meta.len(),
                    created: meta.created().ok(),
                    range: (d2, d2),
                    include_unassociated: false,
                    cache_dir: Some(&cache_dir),
                },
            )
            .unwrap();
        assert_eq!(snap1.earliest, Some(d1));
        assert!(snap1.byte_span.is_some());
        assert!(cache_dir.join(DAY_INDEX_CACHE_FILE).exists());

        // 2) 全新缓存实例（冷启动）直接加载检查点，验证 anchor 通过且结果一致
        let mut cache2 = DayIndexCache::default();
        let mut file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let snap2 = cache2
            .sync_and_query(
                &mut file,
                IndexQuery {
                    path: &path,
                    length: meta.len(),
                    created: meta.created().ok(),
                    range: (d2, d2),
                    include_unassociated: false,
                    cache_dir: Some(&cache_dir),
                },
            )
            .unwrap();
        assert_eq!(snap2.earliest, snap1.earliest);
        assert_eq!(snap2.byte_span, snap1.byte_span);
        assert_eq!(
            snap2.caller_key_names.get("k1").map(|(_, n)| n.as_str()),
            Some("名B")
        );
        // 检查恢复后索引偏移准确等于文件长度（无需全量重扫）
        assert_eq!(cache2.files[&path].indexed_offset, meta.len());

        // 3) 相同长度但内容被替换 -> 256 字节 anchor 校验失败并回退全量重扫
        let replacement = format!("{}\n{}\n", row(3, d2, "名X"), row(4, d2, "名Y"));
        assert_eq!(replacement.len(), initial.len());
        std::fs::write(&path, &replacement).unwrap();
        let mut cache3 = DayIndexCache::default();
        let mut file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let snap3 = cache3
            .sync_and_query(
                &mut file,
                IndexQuery {
                    path: &path,
                    length: meta.len(),
                    created: meta.created().ok(),
                    range: (d2, d2),
                    include_unassociated: false,
                    cache_dir: Some(&cache_dir),
                },
            )
            .unwrap();
        assert_eq!(snap3.earliest, Some(d2));
        assert_eq!(
            snap3.caller_key_names.get("k1").map(|(_, n)| n.as_str()),
            Some("名Y")
        );

        // 4) 缓存文件损坏时静默回退全量扫描并自动修复缓存
        std::fs::write(cache_dir.join(DAY_INDEX_CACHE_FILE), b"{corrupt json").unwrap();
        let mut cache4 = DayIndexCache::default();
        let mut file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let snap4 = cache4
            .sync_and_query(
                &mut file,
                IndexQuery {
                    path: &path,
                    length: meta.len(),
                    created: meta.created().ok(),
                    range: (d2, d2),
                    include_unassociated: false,
                    cache_dir: Some(&cache_dir),
                },
            )
            .unwrap();
        assert_eq!(snap4.earliest, Some(d2));
        assert!(load_persisted_day_index(&cache_dir).is_some());

        std::fs::remove_dir_all(directory).unwrap();
    }
}
