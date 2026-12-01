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
    session: SessionId,
    complete: bool,
    result: Arc<RwLock<StoredResult>>,
    last_used: u64,
}

#[derive(Debug)]
struct StoredResult {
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

    /// Registers a new, empty result. Evicts the least recently used finished
    /// results beyond `max_results`, returning their IDs. Actively streaming
    /// results are never silently evicted while still receiving rows.
    pub fn create(
        &self,
        id: ResultId,
        session: SessionId,
        columns: Vec<ColumnMeta>,
    ) -> Vec<ResultId> {
        let stored = StoredResult {
            columns,
            chunks: ChunkList::new(self.config.chunk_rows, self.memory.clone()),
            complete: false,
            truncated: false,
        };
        let (evicted, dropped) = {
            let mut inner = self.inner();
            let last_used = inner.tick();
            inner.results.insert(
                id.clone(),
                Entry {
                    session,
                    complete: false,
                    result: Arc::new(RwLock::new(stored)),
                    last_used,
                },
            );
            evict_finished(&mut inner, self.config.max_results, Some(&id))
        };
        // Drop evicted results (and any spill files) outside `self.inner`.
        drop(dropped);
        if !evicted.is_empty() {
            tracing::debug!(count = evicted.len(), "evicted least recently used results");
        }
        evicted
    }

    /// Appends rows, sealing chunks into memory or the spill file when either
    /// the row count or the open-chunk byte threshold is reached.
    /// Silently ignores a result that was disposed meanwhile.
    pub fn append(&self, id: &ResultId, rows: Vec<ResultRow>) -> Result<(), EngineError> {
        let Some(result) = self.get(id, false) else {
            return Ok(());
        };
        let byte_limit = open_chunk_byte_limit(self.config.max_memory_bytes);
        let mut result = write(&result);
        for row in rows {
            result.chunks.push(row);
            if result.chunks.should_seal_open(byte_limit) {
                let spill = if result.chunks.should_spill(self.config.max_memory_bytes) {
                    Some(self.spill_dir(id)?)
                } else {
                    None
                };
                result.chunks.seal_open(spill.as_ref())?;
            }
        }
        Ok(())
    }

    pub fn finish(&self, id: &ResultId, truncated: bool) {
        if let Some(result) = self.get(id, false) {
            let mut result = write(&result);
            if !result.chunks.open.is_empty()
                && result.chunks.should_spill(self.config.max_memory_bytes)
            {
                match self.spill_dir(id) {
                    Ok(dir) => {
                        if let Err(err) = result.chunks.seal_open(Some(&dir)) {
                            tracing::warn!(
                                result_id = %id,
                                error = %err,
                                "could not spill final result chunk; keeping it in memory"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            result_id = %id,
                            error = %err,
                            "could not open spill directory for final chunk; keeping it in memory"
                        );
                    }
                }
            }
            result.complete = true;
            result.truncated = truncated;
        }
        let (evicted, dropped) = {
            let mut inner = self.inner();
            if let Some(entry) = inner.results.get_mut(id) {
                entry.complete = true;
            }
            evict_finished(&mut inner, self.config.max_results, Some(id))
        };
        drop(dropped);
        if !evicted.is_empty() {
            tracing::debug!(count = evicted.len(), "evicted least recently used results");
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
        result
            .chunks
            .read_cell(row, column)?
            .ok_or_else(|| EngineError::InvalidRequest("the cell is outside the result".into()))
    }

    /// Streams every stored row to `visit` in order, one chunk at a time,
    /// releasing the result lock between chunks so exports never stall
    /// concurrent reads or hold the whole result in memory.
    pub fn for_each_chunk(
        &self,
        id: &ResultId,
        mut visit: impl FnMut(&[ColumnMeta], &[ResultRow]) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        let result = self.require(id)?;
        let columns = read(&result).columns.clone();
        let mut chunk_no = 0;
        let mut written = 0;
        loop {
            let chunk = {
                let guard = read(&result);
                guard.chunks.chunk_at(chunk_no)?
            };
            let Some(rows) = chunk else {
                break;
            };
            if rows.is_empty() {
                break;
            }
            visit(&columns, &rows)?;
            written += rows.len() as u64;
            chunk_no += 1;
        }
        Ok(written)
    }

    #[must_use]
    pub fn stats(&self, id: &ResultId) -> Option<ResultStats> {
        let result = self.get(id, false)?;
        let result = read(&result);
        Some(result.chunks.stats())
    }

    /// Bytes of result rows currently held in memory across all results.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        self.memory.load(Ordering::Relaxed)
    }

    /// Frees a result and its spill file. Returns `false` when it was
    /// already gone, which makes repeated disposal harmless.
    pub fn dispose(&self, id: &ResultId) -> bool {
        let removed = self.inner().results.remove(id);
        let existed = removed.is_some();
        drop(removed);
        existed
    }

    /// Frees every result that belongs to `session`.
    pub fn dispose_session(&self, session: &SessionId) -> usize {
        let removed: Vec<_> = {
            let mut inner = self.inner();
            let ids: Vec<_> = inner
                .results
                .iter()
                .filter(|(_, entry)| entry.session == *session)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| inner.results.remove(&id))
                .collect()
        };
        let count = removed.len();
        drop(removed);
        count
    }

    /// Frees every result and removes this process's spill directory, for
    /// shutdown.
    pub fn clear(&self) {
        let removed: Vec<_> = self.inner().results.drain().collect();
        drop(removed);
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
        let created = SpillDir::create(&self.config.spill_root).map_err(|err| {
            EngineError::Storage(format!("cannot create the result spill directory: {err}"))
        })?;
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

fn evict_finished(
    inner: &mut Inner,
    max_results: usize,
    keep: Option<&ResultId>,
) -> (Vec<ResultId>, Vec<Entry>) {
    let mut evicted = Vec::new();
    let mut dropped = Vec::new();
    while inner.results.len() > max_results {
        let victim = inner
            .results
            .iter()
            .filter(|(key, entry)| entry.complete && keep != Some(*key))
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone());
        let Some(victim) = victim else { break };
        if let Some(entry) = inner.results.remove(&victim) {
            evicted.push(victim);
            dropped.push(entry);
        }
    }
    (evicted, dropped)
}

fn open_chunk_byte_limit(max_memory_bytes: usize) -> usize {
    if max_memory_bytes >= 4 * 1024 * 1024 {
        max_memory_bytes / 4
    } else {
        max_memory_bytes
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
    Memory {
        rows: Arc<Vec<ResultRow>>,
        bytes: usize,
    },
    Disk {
        offset: u64,
    },
}

/// Rows split into sealed chunks plus one open chunk. Each sealed chunk's
/// starting row index is kept in `chunk_starts`, so locating any row is
/// O(log chunks) (~10 comparisons for 1M rows) even when wide rows seal early.
#[derive(Debug)]
struct ChunkList {
    chunk_rows: usize,
    sealed: Vec<Sealed>,
    /// Cumulative starting row offset of each entry in `sealed`.
    chunk_starts: Vec<u64>,
    sealed_rows: u64,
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
            chunk_starts: Vec::new(),
            sealed_rows: 0,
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

    /// Whether the open chunk has reached either its row count or byte cap.
    fn should_seal_open(&self, byte_limit: usize) -> bool {
        self.open.len() >= self.chunk_rows
            || (!self.open.is_empty() && self.open_bytes >= byte_limit)
    }

    /// Whether a chunk must go to disk. Once a result spills, later chunks
    /// spill too, so the in-memory prefix stays contiguous and the first pages
    /// (the ones users look at) stay fast.
    ///
    /// Because `open_bytes` is already accounted in `self.memory`, checking
    /// `self.memory > budget` decides directly whether keeping the open chunk
    /// in RAM would exceed the budget.
    fn should_spill(&self, budget: usize) -> bool {
        self.spill.is_some() || self.memory.load(Ordering::Relaxed) > budget
    }

    /// Adds a row to the open chunk and accounts its bytes immediately.
    fn push(&mut self, row: ResultRow) {
        let bytes = size_of::<ResultRow>() + row.iter().map(CellValue::approx_size).sum::<usize>();
        self.open_bytes += bytes;
        self.memory.fetch_add(bytes, Ordering::Relaxed);
        self.open.push(row);
        self.len += 1;
    }

    /// Seals the current open chunk into memory or into the spill file under
    /// `spill_dir`. Leaves `open` and `len` untouched if disk spill fails.
    fn seal_open(&mut self, spill_dir: Option<&Arc<SpillDir>>) -> Result<(), EngineError> {
        if self.open.is_empty() {
            return Ok(());
        }
        let start_row = self.sealed_rows;
        let row_count = self.open.len() as u64;
        let Some(dir) = spill_dir else {
            let rows = Arc::new(std::mem::take(&mut self.open));
            let bytes = std::mem::take(&mut self.open_bytes);
            self.chunk_starts.push(start_row);
            self.sealed.push(Sealed::Memory { rows, bytes });
            self.sealed_rows += row_count;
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
        let mut encoded = Vec::with_capacity(self.open_bytes.min(1024 * 1024));
        codec::encode_rows(&self.open, &mut encoded);
        let offset = file.append(&encoded).map_err(storage)?;
        self.open.clear();
        let bytes = std::mem::take(&mut self.open_bytes);
        self.memory.fetch_sub(bytes, Ordering::Relaxed);
        self.chunk_starts.push(start_row);
        self.sealed.push(Sealed::Disk { offset });
        self.sealed_rows += row_count;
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

    /// Returns chunk `chunk_no` without deep-cloning sealed in-memory chunks.
    fn chunk_at(&self, chunk_no: usize) -> Result<Option<Arc<Vec<ResultRow>>>, EngineError> {
        match self.sealed.get(chunk_no) {
            Some(Sealed::Memory { rows, .. }) => Ok(Some(Arc::clone(rows))),
            Some(Sealed::Disk { offset }) => Ok(Some(self.disk_chunk(chunk_no, *offset)?)),
            None if chunk_no == self.sealed.len() && !self.open.is_empty() => {
                Ok(Some(Arc::new(self.open.clone())))
            }
            None => Ok(None),
        }
    }

    /// Finds `(chunk_no, offset_within_chunk)` for `row`.
    fn locate(&self, row: u64) -> Option<(usize, usize)> {
        if row >= self.len {
            return None;
        }
        if row >= self.sealed_rows {
            let within = usize::try_from(row - self.sealed_rows).ok()?;
            return Some((self.sealed.len(), within));
        }
        let chunk_no = self.chunk_starts.partition_point(|&start| start <= row) - 1;
        let within = usize::try_from(row - self.chunk_starts[chunk_no]).ok()?;
        Some((chunk_no, within))
    }

    fn read_cell(&self, row: u64, column: usize) -> Result<Option<CellValue>, EngineError> {
        let Some((chunk_no, within)) = self.locate(row) else {
            return Ok(None);
        };
        let cell = match self.sealed.get(chunk_no) {
            Some(Sealed::Memory { rows, .. }) => {
                rows.get(within).and_then(|r| r.get(column)).cloned()
            }
            Some(Sealed::Disk { offset }) => {
                let rows = self.disk_chunk(chunk_no, *offset)?;
                rows.get(within).and_then(|r| r.get(column)).cloned()
            }
            None => self.open.get(within).and_then(|r| r.get(column)).cloned(),
        };
        Ok(cell)
    }

    fn read(&self, offset: u64, limit: usize) -> Result<Vec<ResultRow>, EngineError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some((mut chunk_no, mut within)) = self.locate(offset) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(limit.min(self.chunk_rows));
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
        self.memory
            .fetch_sub(held + self.open_bytes, Ordering::Relaxed);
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
        let row_bytes = size_of::<ResultRow>() + CellValue::Int(0).approx_size();
        // Room for exactly two sealed chunks of four rows.
        let store = store(4, row_bytes * 8, root.path());
        let id = ResultId::generate();
        store.create(id.clone(), SessionId::generate(), Vec::new());
        store.append(&id, rows(0..30)).unwrap();
        store.finish(&id, false);

        let stats = store.stats(&id).unwrap();
        assert_eq!(stats.memory_chunks, 2);
        assert_eq!(stats.disk_chunks, 6);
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

    #[test]
    fn wide_rows_below_chunk_rows_still_respect_memory_budget() {
        let root = tempfile::tempdir().unwrap();
        let big = "x".repeat(4096);
        let row_bytes = size_of::<ResultRow>() + CellValue::Text(big.clone()).approx_size();
        // chunk_rows is huge (1024), but max_memory_bytes fits only ~2 wide rows.
        let store = store(1024, row_bytes * 2, root.path());
        let id = ResultId::generate();
        store.create(id.clone(), SessionId::generate(), Vec::new());
        let wide_rows: Vec<ResultRow> = (0..10)
            .map(|i| vec![CellValue::Text(format!("{i}:{big}"))])
            .collect();
        store.append(&id, wide_rows).unwrap();
        store.finish(&id, false);

        let stats = store.stats(&id).unwrap();
        assert!(stats.disk_chunks > 0, "wide rows should spill to disk");
        assert!(
            store.memory_bytes() <= row_bytes * 2,
            "memory {} exceeded budget {}",
            store.memory_bytes(),
            row_bytes * 2
        );
        let page = store.fetch_rows(&id, 0, 10).unwrap();
        assert_eq!(page.rows.len(), 10);
        assert_eq!(
            store.fetch_cell(&id, 7, 0).unwrap(),
            CellValue::Text(format!("7:{big}"))
        );
    }

    #[test]
    fn active_streaming_results_are_not_evicted_until_finished() {
        let root = tempfile::tempdir().unwrap();
        let store = ResultStore::new(StoreConfig {
            chunk_rows: 4,
            max_memory_bytes: usize::MAX,
            max_results: 2,
            spill_root: root.path().to_owned(),
        });
        let session = SessionId::generate();
        let (a, b, c) = (
            ResultId::generate(),
            ResultId::generate(),
            ResultId::generate(),
        );
        store.create(a.clone(), session.clone(), Vec::new());
        store.create(b.clone(), session.clone(), Vec::new());
        // All results are active; creating `c` must not drop `a` or `b`.
        assert!(store.create(c.clone(), session, Vec::new()).is_empty());
        assert_eq!(store.len(), 3);
        // Finishing `a` keeps it because it was just finished and `b`/`c` are still active.
        store.finish(&a, false);
        assert_eq!(store.len(), 3);
        // Finishing `b` evicts the LRU finished result `a`, restoring `max_results`.
        store.finish(&b, false);
        assert_eq!(store.len(), 2);
        assert!(store.fetch_rows(&a, 0, 1).is_err());
        assert!(store.fetch_rows(&b, 0, 1).is_ok());
        assert!(store.fetch_rows(&c, 0, 1).is_ok());
    }
}
