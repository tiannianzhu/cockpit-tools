// Parser checkpoints and events commit in the same transaction. Offsets refer to
// decoded bytes so representation switches preserve the logical rollout.
static LEDGER_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const PARSER_CHECKPOINT_VERSION: u32 = 5;
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParserCheckpoint {
    version: u32,
    ledger: String,
    byte_offset: u64,
    line_offset: i64,
    root_meta_seen: bool,
    root_timestamp: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<RolloutUsageProject>,
    parent: ParentResolution,
    parent_id: Option<String>,
    deferred_reason: Option<String>,
    is_guardian: bool,
    guardian_model: Option<String>,
    guardian_prefix_end: Option<u32>,
    guardian_repair_complete: bool,
    boundary_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_token_totals: Option<(u64, u64, u64)>,
    #[serde(default)]
    plans: PlanMatcher,
    state: TokenParseState,
    has_billable_tokens: bool,
    replay_matched: usize,
    replay_segment: usize,
    replay_closed: bool,
    anchor: String,
    complete: bool,
}
impl Default for ParserCheckpoint {
    fn default() -> Self {
        Self {
            version: PARSER_CHECKPOINT_VERSION,
            ledger: format!(
                "{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
                LEDGER_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            byte_offset: 0,
            line_offset: 0,
            root_meta_seen: false,
            root_timestamp: None,
            project: None,
            parent: ParentResolution::None,
            parent_id: None,
            deferred_reason: None,
            is_guardian: false,
            guardian_model: None,
            guardian_prefix_end: None,
            guardian_repair_complete: false,
            boundary_pending: true,
            latest_token_totals: None,
            plans: PlanMatcher::default(),
            state: TokenParseState::default(),
            has_billable_tokens: false,
            replay_matched: 0,
            replay_segment: 0,
            replay_closed: false,
            anchor: String::new(),
            complete: false,
        }
    }
}
fn ensure_checkpoint_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS session_response_ids(ledger TEXT NOT NULL,response_id TEXT NOT NULL,PRIMARY KEY(ledger,response_id));
        CREATE TABLE IF NOT EXISTS session_parser_checkpoints(file_path TEXT PRIMARY KEY,state TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS session_parent_sync(file_path TEXT PRIMARY KEY,state TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS session_parent_signatures(file_path TEXT NOT NULL,generation INTEGER NOT NULL,line INTEGER NOT NULL,timestamp INTEGER NOT NULL,signature TEXT NOT NULL,PRIMARY KEY(file_path,generation,line));
        CREATE INDEX IF NOT EXISTS idx_session_checkpoint_ledger ON session_parser_checkpoints(json_extract(state,'$.ledger'));
        CREATE INDEX IF NOT EXISTS idx_session_parent_ledger ON session_parent_sync(json_extract(state,'$.parser.ledger'));
        CREATE INDEX IF NOT EXISTS idx_session_parent_match ON session_parent_signatures(file_path,generation,signature,line);")
        .map_err(|e|e.to_string())?;
    ensure_checkpoint_index(conn)
}
#[derive(Clone, PartialEq, Eq)]
struct ReaderStamp {
    modified: i64,
    size: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}
impl ReaderStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            modified: metadata_modified_nanos(metadata),
            size: metadata.len(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        }
    }
    fn same_file(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            self.device == other.device && self.inode == other.inode
        }
        #[cfg(not(unix))]
        {
            self.modified == other.modified && self.size == other.size
        }
    }
}
struct CheckpointReader {
    reader: Box<dyn BufRead + Send>,
    handle: File,
    stamp: ReaderStamp,
    physical: PathBuf,
}
impl std::ops::Deref for CheckpointReader {
    type Target = dyn BufRead + Send;
    fn deref(&self) -> &Self::Target {
        &*self.reader
    }
}
impl std::ops::DerefMut for CheckpointReader {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut *self.reader
    }
}
struct CachedDecodedReader {
    offset: u64,
    opened: CheckpointReader,
}
static DECODED_READERS: OnceLock<Mutex<HashMap<PathBuf, CachedDecodedReader>>> = OnceLock::new();
fn decoded_readers() -> &'static Mutex<HashMap<PathBuf, CachedDecodedReader>> {
    DECODED_READERS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn cache_checkpoint_reader(_path: &Path, offset: u64, opened: CheckpointReader) {
    if !rollout::is_compressed(&opened.physical) {
        return;
    }
    if let Ok(mut cache) = decoded_readers().lock() {
        if cache.len() >= 8 {
            cache.clear();
        }
        cache.insert(
            opened.physical.clone(),
            CachedDecodedReader { offset, opened },
        );
    }
}
fn open_checkpoint_reader(path: &Path, offset: u64) -> Result<CheckpointReader, String> {
    let physical = rollout::resolve_path(path).map_err(|e| e.to_string())?;
    if let Ok(mut cache) = decoded_readers().lock() {
        if let Some(cached) = cache.remove(&physical) {
            let current = fs::metadata(&physical).map_err(|e| e.to_string())?;
            if cached.offset == offset
                && cached.opened.stamp == ReaderStamp::from_metadata(&current)
            {
                return Ok(cached.opened);
            }
        }
    }
    let mut file = File::open(&physical).map_err(|e| e.to_string())?;
    let stamp = ReaderStamp::from_metadata(&file.metadata().map_err(|e| e.to_string())?);
    let handle = file.try_clone().map_err(|e| e.to_string())?;
    let reader: Box<dyn BufRead + Send> = if rollout::is_compressed(&physical) {
        let mut decoded =
            BufReader::new(rollout::open_decoder(file).map_err(|error| error.to_string())?);
        let copied = std::io::copy(&mut decoded.by_ref().take(offset), &mut std::io::sink())
            .map_err(|e| e.to_string())?;
        if copied != offset {
            return Err("checkpoint exceeds decoded rollout size".into());
        }
        Box::new(decoded)
    } else {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        Box::new(BufReader::new(file))
    };
    Ok(CheckpointReader {
        reader,
        handle,
        stamp,
        physical,
    })
}
// Anchor descriptors are opened independently and identity checked before use.
// Never seek on the retained identity handle shared with an active decoder.
fn handle_anchor(file: &mut File, offset: u64, compressed: bool) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let original = file.stream_position().map_err(|e| e.to_string())?;
    let result = (|| {
        let offset = if compressed {
            file.metadata().map_err(|e| e.to_string())?.len()
        } else {
            offset
        };
        let len = offset.min(1024) as usize;
        let mut bytes = [0u8; 1024];
        let mut hash = Sha256::new();
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        file.read_exact(&mut bytes[..len])
            .map_err(|e| e.to_string())?;
        hash.update(&bytes[..len]);
        file.seek(SeekFrom::Start(offset - len as u64))
            .map_err(|e| e.to_string())?;
        file.read_exact(&mut bytes[..len])
            .map_err(|e| e.to_string())?;
        hash.update(&bytes[..len]);
        Ok(format!(
            "{}{:x}",
            if compressed { "zst:" } else { "" },
            hash.finalize()
        ))
    })();
    file.seek(SeekFrom::Start(original))
        .map_err(|e| e.to_string())?;
    result
}
fn checkpoint_anchor(path: &Path, offset: u64) -> Result<String, String> {
    let physical = rollout::resolve_path(path).map_err(|e| e.to_string())?;
    let mut file = File::open(&physical).map_err(|e| e.to_string())?;
    handle_anchor(&mut file, offset, rollout::is_compressed(&physical))
}
fn finish_checkpoint_reader(
    path: &Path,
    offset: u64,
    reader: &mut CheckpointReader,
) -> Result<String, String> {
    let current = rollout::resolve_path(path).map_err(|e| e.to_string())?;
    let stamp = ReaderStamp::from_metadata(&fs::metadata(&current).map_err(|e| e.to_string())?);
    let compressed = rollout::is_compressed(&reader.physical);
    if current != reader.physical
        || !reader.stamp.same_file(&stamp)
        || (compressed && stamp != reader.stamp)
        || stamp.size < reader.stamp.size
    {
        return Err("rollout changed while parsing batch".into());
    }
    let mut probe = File::open(&reader.physical).map_err(|e| e.to_string())?;
    let probe_stamp = ReaderStamp::from_metadata(&probe.metadata().map_err(|e| e.to_string())?);
    let opened_stamp =
        ReaderStamp::from_metadata(&reader.handle.metadata().map_err(|e| e.to_string())?);
    if !reader.stamp.same_file(&probe_stamp) || !reader.stamp.same_file(&opened_stamp) {
        return Err("rollout changed while opening anchor descriptor".into());
    }
    let anchor = handle_anchor(&mut probe, offset, compressed)?;
    if checkpoint_anchor(path, offset)? != anchor {
        return Err("rollout anchor changed while parsing batch".into());
    }
    Ok(anchor)
}
fn load_parser_checkpoint(
    conn: &Connection,
    path: &Path,
    size: u64,
    previous_size: i64,
) -> Result<Option<ParserCheckpoint>, String> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT state FROM session_parser_checkpoints WHERE file_path=?1",
            [rollout::logical_path(path).to_string_lossy().as_ref()],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let compressed = rollout::is_compressed(path);
    let previous_size = previous_size.max(0) as u64;
    Ok(raw
        .and_then(|v| serde_json::from_str::<ParserCheckpoint>(&v).ok())
        .filter(|c| {
            let size_matches = if compressed {
                size == previous_size
            } else {
                c.byte_offset <= size && size >= previous_size
            };
            c.version == PARSER_CHECKPOINT_VERSION
                && size_matches
                && checkpoint_anchor(path, c.byte_offset).is_ok_and(|a| a == c.anchor)
        }))
}
fn save_parser_checkpoint(
    conn: &Connection,
    path: &Path,
    state: &ParserCheckpoint,
) -> Result<(), String> {
    let persisted = persist_response_ids(conn, state)?;
    let json = serde_json::to_string(&persisted).map_err(|e| e.to_string())?;
    conn.execute("INSERT INTO session_parser_checkpoints VALUES(?1,?2) ON CONFLICT(file_path) DO UPDATE SET state=excluded.state",params![rollout::logical_path(path).to_string_lossy().as_ref(),json]).map_err(|e|e.to_string())?;
    save_checkpoint_fields(conn, rollout::logical_path(path).to_string_lossy().as_ref(), &persisted)
}
// A complete JSON record is the atomic parsing unit. Byte/time limits are
// soft scheduling budgets checked between records, never record-size limits.
fn read_usage_line(reader: &mut dyn BufRead) -> Result<Option<(String, u64, bool)>, String> {
    let mut bytes = Vec::new();
    let count = reader
        .read_until(b'\n', &mut bytes)
        .map_err(|e| e.to_string())?;
    if count == 0 {
        return Ok(None);
    }
    let terminated = bytes.last() == Some(&b'\n');
    Ok(Some((
        String::from_utf8(bytes).map_err(|e| e.to_string())?,
        count as u64,
        terminated,
    )))
}

mod signature_map {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        value: &HashMap<Option<String>, TokenUsageSignature>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.iter().collect::<Vec<_>>().serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<HashMap<Option<String>, TokenUsageSignature>, D::Error> {
        Ok(
            Vec::<(Option<String>, TokenUsageSignature)>::deserialize(deserializer)?
                .into_iter()
                .collect(),
        )
    }
}

fn persist_response_ids(
    conn: &Connection,
    state: &ParserCheckpoint,
) -> Result<ParserCheckpoint, String> {
    for id in &state.state.usage_record_ids {
        conn.execute(
            "INSERT OR IGNORE INTO session_response_ids VALUES(?1,?2)",
            params![state.ledger, id],
        )
        .map_err(|e| e.to_string())?;
    }
    let mut persisted = state.clone();
    persisted.state.usage_record_ids.clear();
    Ok(persisted)
}

fn cleanup_response_ids_batch(conn: &Connection) -> Result<bool, String> {
    let cursor = get_meta_i64(conn, "response_gc_cursor").unwrap_or(0);
    let next:Option<i64>=conn.query_row("SELECT MAX(id) FROM (SELECT rowid AS id FROM session_response_ids WHERE rowid>?1 ORDER BY rowid LIMIT 32)",[cursor],|r|r.get(0)).map_err(|e|e.to_string())?;
    let Some(next) = next else {
        set_meta(conn, "response_gc_cursor", "0")?;
        return Ok(true);
    };
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM session_response_ids WHERE rowid>?1 AND rowid<=?2 AND NOT EXISTS(SELECT 1 FROM session_parser_checkpoints c WHERE json_extract(c.state,'$.ledger')=session_response_ids.ledger) AND NOT EXISTS(SELECT 1 FROM session_parent_sync p WHERE json_extract(p.state,'$.parser.ledger')=session_response_ids.ledger) AND NOT EXISTS(SELECT 1 FROM session_group_sync g WHERE json_extract(g.state,'$.parser.ledger')=session_response_ids.ledger)",params![cursor,next]).map_err(|e|e.to_string())?;
    set_meta(&tx, "response_gc_cursor", &next.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(false)
}

// Bound the checkpoint to two adjacent requests and one early snapshot.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct PlanMatcher {
    current: Option<PlanSnapshot>,
    previous: Option<PlanSnapshot>,
    pending: Option<PlanSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlanSnapshot {
    signature: TokenUsageSignature,
    // None is missing evidence. Some("") is a conflict and stays unknown.
    plan: Option<String>,
    // Keep the original request counters intact when only last usage matches.
    provisional: Option<TokenUsageSignature>,
}

impl PlanSnapshot {
    fn new(signature: TokenUsageSignature, plan: Option<String>) -> Self {
        Self {
            signature,
            plan,
            provisional: None,
        }
    }

    fn observe(&mut self, plan: String) {
        match &mut self.plan {
            Some(current) if *current != plan => current.clear(),
            Some(_) => {}
            None => self.plan = Some(plan),
        }
    }
}

impl PlanMatcher {
    fn plan(&self) -> String {
        self.current
            .as_ref()
            .and_then(|s| s.plan.clone())
            .unwrap_or_default()
    }

    fn snapshot(
        &mut self,
        index: u32,
        signature: &TokenUsageSignature,
        plan: String,
        official: bool,
        repeated: bool,
    ) -> Option<RequestUpdate> {
        // An exact match takes precedence over any tentative assignment.
        for (offset, candidate) in [&mut self.current, &mut self.previous]
            .into_iter()
            .enumerate()
        {
            let Some(record) = candidate else { continue };
            if offset > 0 && signature.total.is_none() {
                continue;
            }
            if record.signature.same_request(signature) {
                if let Some(displaced) = record.provisional.take() {
                    let old_plan = record.plan.take();
                    if offset == 0 && self.pending.is_none() {
                        self.pending = Some(PlanSnapshot::new(displaced, old_plan));
                    }
                }
            } else if record.provisional.as_ref() != Some(signature) {
                continue;
            }
            record.observe(plan);
            return Some(RequestUpdate::plan(
                index - offset as u32,
                record.plan.clone().unwrap_or_default(),
            ));
        }

        if !official || repeated {
            return None;
        }
        if let Some(record) = self
            .current
            .as_mut()
            .filter(|r| r.plan.is_none() && r.signature.same_last_usage(signature))
        {
            record.provisional = Some(signature.clone());
            record.plan = Some(plan.clone());
            return Some(RequestUpdate::plan(index, plan));
        }
        match &mut self.pending {
            Some(next) if next.signature == *signature => next.observe(plan),
            _ => self.pending = Some(PlanSnapshot::new(signature.clone(), Some(plan))),
        }
        None
    }

    fn record(
        &mut self,
        index: u32,
        signature: &TokenUsageSignature,
        plan: Option<String>,
    ) -> Option<RequestUpdate> {
        let mut next = PlanSnapshot::new(signature.clone(), plan);
        let mut correction = None;
        self.previous = self.current.take();
        // If the tentative snapshot came before its own formal record,
        // reassign it and clear the preceding request in the same transaction.
        if let Some(prior) = self.previous.as_mut().filter(|r| {
            signature.total.is_some()
                && r.provisional
                    .as_ref()
                    .is_some_and(|s| s.same_request(signature))
        }) {
            prior.provisional = None;
            next.plan = prior.plan.take();
            correction = Some(RequestUpdate::plan(index - 1, String::new()));
        }
        if let Some(early) = self.pending.take() {
            if early.signature.same_request(signature) {
                if let Some(plan) = early.plan {
                    next.observe(plan);
                }
            } else if next.plan.is_none()
                && early.signature.same_last_usage(signature)
                && !self
                    .previous
                    .as_ref()
                    .is_some_and(|r| r.signature.same_last_usage(signature))
            {
                next.provisional = Some(early.signature);
                next.plan = early.plan;
            }
        }
        self.current = Some(next);
        correction
    }
}

impl TokenUsageSignature {
    fn same_request(&self, other: &Self) -> bool {
        // Legacy snapshots may only contain the cumulative counters.
        self == other
            || (self.total.is_some()
                && self.total == other.total
                && (self.last.is_none() || other.last.is_none()))
    }

    fn same_last_usage(&self, other: &Self) -> bool {
        // UI totals can exclude compaction or inherited usage.
        self.last.is_some() && self.last == other.last
    }
}

// Late snapshots may correct either of the two most recent persisted requests.
#[derive(Debug)]
struct RequestUpdate {
    index: u32,
    plan: String,
    model: Option<String>,
    timestamp: Option<DateTime<Utc>>,
}

impl RequestUpdate {
    fn plan(index: u32, plan: String) -> Self {
        Self {
            index,
            plan,
            model: None,
            timestamp: None,
        }
    }

    fn apply(self, events: &mut [ParsedTokenEvent], previous: &mut Vec<Self>) {
        if let Some(event) = events
            .iter_mut()
            .rev()
            .find(|e| e.event_index == Some(self.index))
        {
            event.usage_plan = self.plan;
            if let Some(model) = self.model {
                event.model = model;
            }
            if self.timestamp.is_some() {
                event.timestamp = self.timestamp;
            }
        } else if let Some(prior) = previous.iter_mut().find(|prior| prior.index == self.index) {
            prior.plan = self.plan;
            if self.model.is_some() {
                prior.model = self.model;
            }
            prior.timestamp = self.timestamp.or(prior.timestamp);
        } else {
            previous.push(self);
        }
    }
}

fn apply_request_updates(
    conn: &Connection,
    table: &str,
    path: &str,
    request_prefix: &str,
    updates: Vec<RequestUpdate>,
) -> Result<(), String> {
    for change in updates {
        // Replayed prefixes have no row in this rollout.
        conn.execute(
            &format!(
                "UPDATE {table} SET usage_plan=?1, model=COALESCE(?2,model),
                      timestamp=COALESCE(?3,timestamp) WHERE request_id=?4 AND file_path=?5
                      AND (usage_plan!=?1 OR model!=?2 OR timestamp!=?3)"
            ),
            params![
                change.plan,
                change.model,
                change.timestamp.map(|t| t.timestamp()),
                format!("{request_prefix}{}", change.index),
                path
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn backfill_guardian_batch(
    conn: &Connection,
    table: &str,
    path: &str,
    prefix: &str,
    state: &mut ParserCheckpoint,
) -> Result<bool, String> {
    let Some((model, end)) = state.guardian_model.as_ref().zip(state.guardian_prefix_end) else {
        return Ok(false);
    };
    if !state.is_guardian || state.guardian_repair_complete {
        return Ok(false);
    }
    let condition="file_path=?1 AND model='unknown' AND substr(request_id,1,length(?2))=?2 AND CAST(substr(request_id,length(?2)+1) AS INTEGER)<=?3";
    conn.execute(&format!("UPDATE {table} SET model=?4 WHERE rowid IN(SELECT rowid FROM {table} WHERE {condition} LIMIT 32)"),params![path,prefix,end,model]).map_err(|e|e.to_string())?;
    let pending: bool = conn
        .query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {condition})"),
            params![path, prefix, end],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    state.guardian_repair_complete = !pending;
    Ok(pending)
}
