//! Stores result rows in fixed-size chunks for paged reads.
//!
//! Rows arrive in an open chunk. When it fills, it is sealed: kept in memory
//! while the store-wide memory budget allows, otherwise encoded and appended
//! to the result's spill file. An index of sealed chunks makes locating any
//! row O(1). The store also keeps at most `max_results` results, evicting
//! the least recently used, and removes spill files with their results.
//!
//! Every method may block on file I/O. Async callers run them on the
//! blocking pool, which also gives the driver natural backpressure.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use dbcore_domain::{CellValue, ColumnMeta, ResultRow};

use crate::codec;
use crate::error::EngineError;
use crate::ids::{ResultId, SessionId};
use crate::spill::{SpillDir, SpillFile};

/// Rows per chunk. A page read touches at most two or three chunks.
pub const DEFAULT_CHUNK_ROWS: usize = 1024;
/// Default memory budget for sealed chunks across all results.
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;
/// Default number of results kept before the least recently used is evicted.
pub const DEFAULT_MAX_RESULTS: usize = 20;

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub chunk_rows: usize,
    /// Budget for sealed chunks held in memory, across every result.
    pub max_memory_bytes: usize,
    pub max_results: usize,
    /// Parent of this process's spill directory, created on first spill.
    pub spill_root: PathBuf,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            chunk_rows: DEFAULT_CHUNK_ROWS,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_results: DEFAULT_MAX_RESULTS,
            spill_root: std::env::temp_dir().join("quarry-spill"),
        }
    }
}

/// One page of rows.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub rows: Vec<ResultRow>,
    /// Rows stored so far.
    pub total_known: u64,
    /// No more rows will arrive.
    pub complete: bool,
    pub truncated: bool,
}

/// Where a result's chunks live, for diagnostics and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResultStats {
    pub rows: u64,
    pub memory_chunks: usize,
    pub disk_chunks: usize,
}

#[derive(Debug)]
pub struct ResultStore {
    config: StoreConfig,
    /// Bytes of sealed chunks held in memory, across all results.
    memory: Arc<AtomicUsize>,
    inner: Mutex<Inner>,
    spill_dir: Mutex<Option<Arc<SpillDir>>>,
}

#[derive(Debug, Default)]
struct Inner {
    results: HashMap<ResultId, Entry>,
    /// Logical clock for LRU ordering.
    clock: u64,
}

#[derive(Debug)]
struct Entry {
    result: Arc<RwLock<StoredResult>>,
    last_used: u64,
}

#[derive(Debug)]
struct StoredResult {
    session: SessionId,
    columns: Vec<ColumnMeta>,
    chunks: ChunkList,
    complete: bool,
    truncated: bool,
}

impl ResultStore {
    #[must_use]
    pub fn new(config: StoreConfig) -> Self {
        Self {
            config: StoreConfig {
                chunk_rows: config.chunk_rows.max(1),
                max_results: config.max_results.max(1),
                ..config
            },
            memory: Arc::new(AtomicUsize::new(0)),
            inner: Mutex::new(Inner::default()),
            spill_dir: Mutex::new(None),
        }
    }

    /// Registers a new, empty result. Evicts the least recently used results
    /// beyond `max_results`, preferring finished ones, and returns their IDs.
    pub fn create(
        &self,
        id: ResultId,
        session: SessionId,
        columns: Vec<ColumnMeta>,
    ) -> Vec<ResultId> {
        let stored = StoredResult {
            session,
            columns,
            chunks: ChunkList::new(self.config.chunk_rows, self.memory.clone()),
            complete: false,
            truncated: false,
        };
        let mut inner = self.inner();
        let last_used = inner.tick();
        inner.results.insert(
            id.clone(),
            Entry {
                result: Arc::new(RwLock::new(stored)),
                last_used,
            },
        );
        let mut evicted = Vec::new();
        while inner.results.len() > self.config.max_results {
            let victim = inner
                .results
                .iter()
                .filter(|(key, _)| **key != id)
                .min_by_key(|(_, entry)| (!read(&entry.result).complete, entry.last_used))
                .map(|(key, _)| key.clone());
            let Some(victim) = victim else { break };
            inner.results.remove(&victim);
            evicted.push(victim);
        }
        drop(inner);
        if !evicted.is_empty() {
            tracing::debug!(count = evicted.len(), "evicted least recently used results");
        }
        evicted
    }

    /// Appends rows, sealing full chunks into memory or the spill file.
    /// Silently ignores a result that was disposed meanwhile.
    pub fn append(&self, id: &ResultId, rows: Vec<ResultRow>) -> Result<(), EngineError> {
        let Some(result) = self.get(id, false) else {
            return Ok(());
        };
        let mut result = write(&result);
        for row in rows {
            if let Some((rows, bytes)) = result.chunks.push(row) {
                let spill = if result
                    .chunks
                    .should_spill(bytes, self.config.max_memory_bytes)
                {
                    Some(self.spill_dir(id)?)
                } else {
                    None
                };
                result.chunks.seal(rows, bytes, spill.as_deref())?;
            }
        }
        Ok(())
    }

    pub fn finish(&self, id: &ResultId, truncated: bool) {
        if let Some(result) = self.get(id, false) {
            let mut result = write(&result);
            result.complete = true;
            result.truncated = truncated;
        }
    }

    pub fn columns(&self, id: &ResultId) -> Result<Vec<ColumnMeta>, EngineError> {
        let result = self.require(id)?;
        let columns = read(&result).columns.clone();
        Ok(columns)
    }

    /// Reads up to `limit` rows starting at `offset`. The RPC boundary
    /// enforces the page-size limit; this layer serves whatever it is asked.
    pub fn fetch_rows(
        &self,
        id: &ResultId,
        offset: u64,
        limit: usize,
    ) -> Result<Page, EngineError> {
        let result = self.require(id)?;
        let result = read(&result);
        Ok(Page {
            rows: result.chunks.read(offset, limit)?,
            total_known: result.chunks.len(),
            complete: result.complete,
            truncated: result.truncated,
        })
    }

    /// Reads one full cell, for inspecting values the page payload cut.
    pub fn fetch_cell(
        &self,
        id: &ResultId,
        row: u64,
        column: usize,
    ) -> Result<CellValue, EngineError> {
        let result = self.require(id)?;
        let result = read(&result);
        let mut rows = result.chunks.read(row, 1)?;
        rows.pop()
            .and_then(|mut row| (column < row.len()).then(|| row.swap_remove(column)))
            .ok_or_else(|| EngineError::InvalidRequest("the cell is outside the result".into()))
    }

    /// Streams every stored row to `visit` in order, one chunk at a time, so
    /// exports never hold the whole result in memory.
    pub fn for_each_chunk(
        &self,
        id: &ResultId,
        mut visit: impl FnMut(&[ColumnMeta], &[ResultRow]) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        let result = self.require(id)?;
        let result = read(&result);
        let mut offset = 0;
        let total = result.chunks.len();
        while offset < total {
            let rows = result.chunks.read(offset, self.config.chunk_rows)?;
            if rows.is_empty() {
                break;
            }
            visit(&result.columns, &rows)?;
            offset += rows.len() as u64;
        }
        Ok(offset)
    }

    #[must_use]
    pub fn stats(&self, id: &ResultId) -> Option<ResultStats> {
        let result = self.get(id, false)?;
        let result = read(&result);
        Some(result.chunks.stats())
    }

    /// Bytes of sealed chunks currently held in memory.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        self.memory.load(Ordering::Relaxed)
    }

    /// Frees a result and its spill file. Returns `false` when it was
    /// already gone, which makes repeated disposal harmless.
    pub fn dispose(&self, id: &ResultId) -> bool {
        self.inner().results.remove(id).is_some()
    }

    /// Frees every result that belongs to `session`.
    pub fn dispose_session(&self, session: &SessionId) -> usize {
        let mut inner = self.inner();
        let before = inner.results.len();
        inner
            .results
            .retain(|_, entry| read(&entry.result).session != *session);
        before - inner.results.len()
    }

    /// Frees every result and removes this process's spill directory, for
    /// shutdown.
    pub fn clear(&self) {
        self.inner().results.clear();
        self.spill_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.inner().results.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// This process's spill directory, created on first use.
    fn spill_dir(&self, id: &ResultId) -> Result<Arc<SpillDir>, EngineError> {
        let mut dir = self
            .spill_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(dir) = dir.as_ref() {
            return Ok(dir.clone());
        }
        let created = Arc::new(SpillDir::create(&self.config.spill_root).map_err(|err| {
            EngineError::Storage(format!("cannot create the result spill directory: {err}"))
        })?);
        tracing::debug!(result_id = %id, "spilling results to disk");
        *dir = Some(created.clone());
        Ok(created)
    }

    fn get(&self, id: &ResultId, touch: bool) -> Option<Arc<RwLock<StoredResult>>> {
        let mut inner = self.inner();
        let now = if touch { inner.tick() } else { 0 };
        let entry = inner.results.get_mut(id)?;
        if touch {
            entry.last_used = now;
        }
        Some(entry.result.clone())
    }

    fn require(&self, id: &ResultId) -> Result<Arc<RwLock<StoredResult>>, EngineError> {
        self.get(id, true)
            .ok_or_else(|| EngineError::ResultNotFound(id.to_string()))
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock cannot leave the map half-updated:
        // every critical section is a single insert, remove, or retain.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Inner {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}

fn read(result: &RwLock<StoredResult>) -> std::sync::RwLockReadGuard<'_, StoredResult> {
    result.read().unwrap_or_else(PoisonError::into_inner)
}

fn write(result: &RwLock<StoredResult>) -> std::sync::RwLockWriteGuard<'_, StoredResult> {
    result.write().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
enum Sealed {
    Memory { rows: Vec<ResultRow>, bytes: usize },
    Disk { offset: u64 },
}

/// Rows split into sealed chunks of exactly `chunk_rows`, plus one open
/// chunk. Locating a row is O(1): `offset / chunk_rows`.
#[derive(Debug)]
struct ChunkList {
    chunk_rows: usize,
    sealed: Vec<Sealed>,
    open: Vec<ResultRow>,
    open_bytes: usize,
    len: u64,
    memory: Arc<AtomicUsize>,
    spill: Option<SpillFile>,
    /// The last chunk decoded from disk, so sequential page reads within one
    /// chunk decode it once.
    decoded: Mutex<Option<(usize, Arc<Vec<ResultRow>>)>>,
}

impl ChunkList {
    fn new(chunk_rows: usize, memory: Arc<AtomicUsize>) -> Self {
        Self {
            chunk_rows,
            sealed: Vec::new(),
            open: Vec::new(),
            open_bytes: 0,
            len: 0,
            memory,
            spill: None,
            decoded: Mutex::new(None),
        }
    }

    const fn len(&self) -> u64 {
        self.len
    }

    /// Whether a sealed chunk of `bytes` must go to disk. Once a result
    /// spills, later chunks spill too, so the in-memory prefix stays
    /// contiguous and the first pages (the ones users look at) stay fast.
    ///
    /// Concurrent results check the shared budget without a lock, so the
    /// budget can be overshot by at most one chunk per running query.
    fn should_spill(&self, bytes: usize, budget: usize) -> bool {
        self.spill.is_some() || self.memory.load(Ordering::Relaxed).saturating_add(bytes) > budget
    }

    /// Adds a row; returns the chunk to seal when the open chunk fills.
    fn push(&mut self, row: ResultRow) -> Option<(Vec<ResultRow>, usize)> {
        self.open_bytes += row.iter().map(CellValue::approx_size).sum::<usize>();
        self.open.push(row);
        self.len += 1;
        (self.open.len() >= self.chunk_rows).then(|| {
            let bytes = std::mem::take(&mut self.open_bytes);
            (std::mem::take(&mut self.open), bytes)
        })
    }

    /// Seals a full chunk into memory, or into the spill file under
    /// `spill_dir` when one is given.
    fn seal(
        &mut self,
        rows: Vec<ResultRow>,
        bytes: usize,
        spill_dir: Option<&SpillDir>,
    ) -> Result<(), EngineError> {
        let Some(dir) = spill_dir else {
            self.memory.fetch_add(bytes, Ordering::Relaxed);
            self.sealed.push(Sealed::Memory { rows, bytes });
            return Ok(());
        };
        let storage = |err: std::io::Error| {
            EngineError::Storage(format!("cannot write the result spill file: {err}"))
        };
        let file = match &mut self.spill {
            Some(file) => file,
            empty => {
                let name = format!("chunks-{}", uuid::Uuid::new_v4().simple());
                empty.insert(dir.create_file(&name).map_err(storage)?)
            }
        };
        let mut encoded = Vec::with_capacity(bytes);
        codec::encode_rows(&rows, &mut encoded);
        let offset = file.append(&encoded).map_err(storage)?;
        self.sealed.push(Sealed::Disk { offset });
        Ok(())
    }

    /// Decodes a spilled chunk, reusing the last one decoded.
    fn disk_chunk(&self, chunk_no: usize, offset: u64) -> Result<Arc<Vec<ResultRow>>, EngineError> {
        let mut cache = self.decoded.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((cached_no, rows)) = cache.as_ref()
            && *cached_no == chunk_no
        {
            return Ok(rows.clone());
        }
        let file = self
            .spill
            .as_ref()
            .ok_or_else(|| EngineError::Storage("the spill file is missing".into()))?;
        let bytes = file.read(offset).map_err(|err| {
            EngineError::Storage(format!("cannot read the result spill file: {err}"))
        })?;
        let rows = Arc::new(
            codec::decode_rows(&bytes).map_err(|err| EngineError::Storage(err.to_string()))?,
        );
        *cache = Some((chunk_no, rows.clone()));
        Ok(rows)
    }

    fn read(&self, offset: u64, limit: usize) -> Result<Vec<ResultRow>, EngineError> {
        let Ok(start) = usize::try_from(offset) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(limit.min(self.chunk_rows));
        let mut chunk_no = start / self.chunk_rows;
        let mut within = start % self.chunk_rows;
        while out.len() < limit {
            let want = limit - out.len();
            let taken = match self.sealed.get(chunk_no) {
                Some(Sealed::Memory { rows, .. }) => extend(&mut out, rows, within, want),
                Some(Sealed::Disk { offset }) => {
                    let rows = self.disk_chunk(chunk_no, *offset)?;
                    extend(&mut out, &rows, within, want)
                }
                None if chunk_no == self.sealed.len() => extend(&mut out, &self.open, within, want),
                None => 0,
            };
            if taken == 0 {
                break;
            }
            chunk_no += 1;
            within = 0;
        }
        Ok(out)
    }

    fn stats(&self) -> ResultStats {
        let disk_chunks = self
            .sealed
            .iter()
            .filter(|c| matches!(c, Sealed::Disk { .. }))
            .count();
        ResultStats {
            rows: self.len,
            memory_chunks: self.sealed.len() - disk_chunks,
            disk_chunks,
        }
    }
}

impl Drop for ChunkList {
    fn drop(&mut self) {
        let held: usize = self
            .sealed
            .iter()
            .map(|chunk| match chunk {
                Sealed::Memory { bytes, .. } => *bytes,
                Sealed::Disk { .. } => 0,
            })
            .sum();
        self.memory.fetch_sub(held, Ordering::Relaxed);
    }
}

/// Copies up to `want` rows from `rows[within..]` and returns how many.
fn extend(out: &mut Vec<ResultRow>, rows: &[ResultRow], within: usize, want: usize) -> usize {
    let Some(rest) = rows.get(within..) else {
        return 0;
    };
    let take = want.min(rest.len());
    out.extend_from_slice(&rest[..take]);
    take
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(range: std::ops::Range<i64>) -> Vec<ResultRow> {
        range.map(|i| vec![CellValue::Int(i)]).collect()
    }

    fn ints(rows: &[ResultRow]) -> Vec<i64> {
        rows.iter()
            .map(|r| match r[0] {
                CellValue::Int(i) => i,
                _ => unreachable!(),
            })
            .collect()
    }

    fn store(chunk_rows: usize, max_memory_bytes: usize, root: &std::path::Path) -> ResultStore {
        ResultStore::new(StoreConfig {
            chunk_rows,
            max_memory_bytes,
            max_results: DEFAULT_MAX_RESULTS,
            spill_root: root.to_owned(),
        })
    }

    #[test]
    fn pages_across_chunk_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let store = store(4, usize::MAX, root.path());
        let id = ResultId::generate();
        store.create(id.clone(), SessionId::generate(), Vec::new());
        store.append(&id, rows(0..3)).unwrap();
        store.append(&id, rows(3..10)).unwrap();

        let page = store.fetch_rows(&id, 2, 5).unwrap();
        assert_eq!(ints(&page.rows), [2, 3, 4, 5, 6]);
        assert_eq!(page.total_known, 10);
        assert!(!page.complete);

        store.finish(&id, false);
        let tail = store.fetch_rows(&id, 8, 100).unwrap();
        assert_eq!(ints(&tail.rows), [8, 9]);
        assert!(tail.complete);
        assert!(store.fetch_rows(&id, 10, 5).unwrap().rows.is_empty());
        assert!(store.fetch_rows(&id, u64::MAX, 5).unwrap().rows.is_empty());
        assert!(store.fetch_rows(&id, 0, 0).unwrap().rows.is_empty());
        assert_eq!(
            store.stats(&id),
            Some(ResultStats {
                rows: 10,
                memory_chunks: 2,
                disk_chunks: 0
            })
        );
        assert!(root.path().read_dir().unwrap().next().is_none(), "no spill");
    }

    #[test]
    fn spills_chunks_beyond_the_memory_budget_and_reads_them_back() {
        let root = tempfile::tempdir().unwrap();
        let row_bytes = CellValue::Int(0).approx_size();
        // Room for exactly two sealed chunks of four rows.
        let store = store(4, row_bytes * 8, root.path());
        let id = ResultId::generate();
        store.create(id.clone(), SessionId::generate(), Vec::new());
        store.append(&id, rows(0..30)).unwrap();
        store.finish(&id, false);

        let stats = store.stats(&id).unwrap();
        assert_eq!(stats.memory_chunks, 2);
        assert_eq!(stats.disk_chunks, 5);
        assert!(store.memory_bytes() <= row_bytes * 8);

        // Reads cross the memory/disk boundary and the open chunk.
        let page = store.fetch_rows(&id, 5, 25).unwrap();
        assert_eq!(ints(&page.rows), (5..30).collect::<Vec<_>>());
        assert_eq!(store.fetch_cell(&id, 13, 0).unwrap(), CellValue::Int(13));
        assert!(store.fetch_cell(&id, 13, 1).is_err());
        assert!(store.fetch_cell(&id, 99, 0).is_err());

        let mut exported = Vec::new();
        let written = store
            .for_each_chunk(&id, |_, rows| {
                exported.extend(ints(rows));
                Ok(())
            })
            .unwrap();
        assert_eq!(written, 30);
        assert_eq!(exported, (0..30).collect::<Vec<_>>());

        let spill_dir = root
            .path()
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let files = || {
            spill_dir
                .read_dir()
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name() != "lock")
                .count()
        };
        assert_eq!(files(), 1);
        assert!(store.dispose(&id));
        assert_eq!(files(), 0, "disposal removes the spill file");
        assert_eq!(store.memory_bytes(), 0, "disposal releases the budget");

        store.clear();
        assert!(!spill_dir.exists(), "clear removes the spill directory");
    }

    #[test]
    fn evicts_the_least_recently_used_finished_result() {
        let root = tempfile::tempdir().unwrap();
        let store = ResultStore::new(StoreConfig {
            chunk_rows: 4,
            max_memory_bytes: usize::MAX,
            max_results: 2,
            spill_root: root.path().to_owned(),
        });
        let session = SessionId::generate();
        let (a, b, c, d) = (
            ResultId::generate(),
            ResultId::generate(),
            ResultId::generate(),
            ResultId::generate(),
        );
        store.create(a.clone(), session.clone(), Vec::new());
        store.finish(&a, false);
        store.create(b.clone(), session.clone(), Vec::new());
        store.finish(&b, false);
        // Reading `a` makes `b` the least recently used.
        store.fetch_rows(&a, 0, 1).unwrap();
        assert_eq!(store.create(c.clone(), session.clone(), Vec::new()), [b]);

        // `c` is still running, so the finished `a` goes first even though
        // `c` is older.
        store.fetch_rows(&c, 0, 1).unwrap();
        assert_eq!(store.create(d.clone(), session, Vec::new()), [a]);
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn disposal_is_idempotent_and_scoped_to_sessions() {
        let root = tempfile::tempdir().unwrap();
        let store = store(DEFAULT_CHUNK_ROWS, usize::MAX, root.path());
        let (s1, s2) = (SessionId::generate(), SessionId::generate());
        let (a, b, c) = (
            ResultId::generate(),
            ResultId::generate(),
            ResultId::generate(),
        );
        store.create(a.clone(), s1.clone(), Vec::new());
        store.create(b.clone(), s1.clone(), Vec::new());
        store.create(c.clone(), s2, Vec::new());

        assert!(store.dispose(&a));
        assert!(!store.dispose(&a));
        assert!(matches!(
            store.fetch_rows(&a, 0, 1),
            Err(EngineError::ResultNotFound(_))
        ));
        assert_eq!(store.dispose_session(&s1), 1);
        assert_eq!(store.len(), 1);
        assert!(store.fetch_rows(&c, 0, 1).is_ok());
        // Appending to a disposed result is ignored rather than resurrecting it.
        store.append(&b, rows(0..1)).unwrap();
        assert_eq!(store.len(), 1);
    }
}
