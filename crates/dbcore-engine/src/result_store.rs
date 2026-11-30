//! Stores result rows in fixed-size chunks for paged reads.
//!
//! Phase 0 keeps every chunk in memory. Callers only see `create`, `append`,
//! `finish`, `fetch_rows`, and `dispose`, so Phase 1 can move cold chunks to
//! disk inside [`ChunkList`] without changing them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use dbcore_domain::{ColumnMeta, Row};

use crate::error::EngineError;
use crate::ids::{ResultId, SessionId};

/// Rows per chunk. A page read touches at most two or three chunks.
pub const DEFAULT_CHUNK_ROWS: usize = 1024;

/// One page of rows.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub rows: Vec<Row>,
    /// Rows stored so far.
    pub total_known: u64,
    /// No more rows will arrive.
    pub complete: bool,
    pub truncated: bool,
}

#[derive(Debug)]
pub struct ResultStore {
    chunk_rows: usize,
    results: Mutex<HashMap<ResultId, Arc<RwLock<StoredResult>>>>,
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
    pub fn new(chunk_rows: usize) -> Self {
        Self {
            chunk_rows: chunk_rows.max(1),
            results: Mutex::new(HashMap::new()),
        }
    }

    pub fn create(&self, id: ResultId, session: SessionId, columns: Vec<ColumnMeta>) {
        let stored = StoredResult {
            session,
            columns,
            chunks: ChunkList::new(self.chunk_rows),
            complete: false,
            truncated: false,
        };
        self.map().insert(id, Arc::new(RwLock::new(stored)));
    }

    /// Appends rows. Silently ignores a result that was disposed meanwhile.
    pub fn append(&self, id: &ResultId, rows: Vec<Row>) {
        if let Some(result) = self.get(id) {
            write(&result).chunks.push(rows);
        }
    }

    pub fn finish(&self, id: &ResultId, truncated: bool) {
        if let Some(result) = self.get(id) {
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
            rows: result.chunks.read(offset, limit),
            total_known: result.chunks.len(),
            complete: result.complete,
            truncated: result.truncated,
        })
    }

    /// Frees a result. Returns `false` when it was already gone, which makes
    /// repeated disposal harmless.
    pub fn dispose(&self, id: &ResultId) -> bool {
        self.map().remove(id).is_some()
    }

    /// Frees every result that belongs to `session`.
    pub fn dispose_session(&self, session: &SessionId) -> usize {
        let mut map = self.map();
        let before = map.len();
        map.retain(|_, result| read(result).session != *session);
        before - map.len()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.map().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, id: &ResultId) -> Option<Arc<RwLock<StoredResult>>> {
        self.map().get(id).cloned()
    }

    fn require(&self, id: &ResultId) -> Result<Arc<RwLock<StoredResult>>, EngineError> {
        self.get(id)
            .ok_or_else(|| EngineError::ResultNotFound(id.to_string()))
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<ResultId, Arc<RwLock<StoredResult>>>> {
        // A panic while holding the lock cannot leave the map half-updated:
        // every critical section is a single insert, remove, or retain.
        self.results.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn read(result: &RwLock<StoredResult>) -> std::sync::RwLockReadGuard<'_, StoredResult> {
    result.read().unwrap_or_else(PoisonError::into_inner)
}

fn write(result: &RwLock<StoredResult>) -> std::sync::RwLockWriteGuard<'_, StoredResult> {
    result.write().unwrap_or_else(PoisonError::into_inner)
}

/// Rows split into chunks of exactly `chunk_rows`, except the last one.
/// Locating a row is O(1): `offset / chunk_rows`.
#[derive(Debug)]
struct ChunkList {
    chunk_rows: usize,
    chunks: Vec<Vec<Row>>,
    len: u64,
}

impl ChunkList {
    const fn new(chunk_rows: usize) -> Self {
        Self {
            chunk_rows,
            chunks: Vec::new(),
            len: 0,
        }
    }

    const fn len(&self) -> u64 {
        self.len
    }

    fn push(&mut self, rows: Vec<Row>) {
        for row in rows {
            match self.chunks.last_mut() {
                Some(last) if last.len() < self.chunk_rows => last.push(row),
                _ => {
                    let mut chunk = Vec::with_capacity(self.chunk_rows);
                    chunk.push(row);
                    self.chunks.push(chunk);
                }
            }
            self.len += 1;
        }
    }

    fn read(&self, offset: u64, limit: usize) -> Vec<Row> {
        let Ok(start) = usize::try_from(offset) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(limit.min(self.chunk_rows));
        let mut chunk_no = start / self.chunk_rows;
        let mut within = start % self.chunk_rows;
        while out.len() < limit {
            let Some(chunk) = self.chunks.get(chunk_no) else {
                break;
            };
            let Some(rest) = chunk.get(within..) else {
                break;
            };
            let take = (limit - out.len()).min(rest.len());
            out.extend_from_slice(&rest[..take]);
            chunk_no += 1;
            within = 0;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use dbcore_domain::Value;

    use super::*;

    fn rows(range: std::ops::Range<i64>) -> Vec<Row> {
        range.map(|i| vec![Value::Int(i)]).collect()
    }

    fn ints(page: &Page) -> Vec<i64> {
        page.rows
            .iter()
            .map(|r| match r[0] {
                Value::Int(i) => i,
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn pages_across_chunk_boundaries() {
        let store = ResultStore::new(4);
        let id = ResultId::generate();
        let session = SessionId::generate();
        store.create(id.clone(), session, Vec::new());
        store.append(&id, rows(0..3));
        store.append(&id, rows(3..10));

        let page = store.fetch_rows(&id, 2, 5).unwrap();
        assert_eq!(ints(&page), [2, 3, 4, 5, 6]);
        assert_eq!(page.total_known, 10);
        assert!(!page.complete);

        store.finish(&id, false);
        let tail = store.fetch_rows(&id, 8, 100).unwrap();
        assert_eq!(ints(&tail), [8, 9]);
        assert!(tail.complete);
        assert!(store.fetch_rows(&id, 10, 5).unwrap().rows.is_empty());
        assert!(store.fetch_rows(&id, u64::MAX, 5).unwrap().rows.is_empty());
        assert!(store.fetch_rows(&id, 0, 0).unwrap().rows.is_empty());
    }

    #[test]
    fn disposal_is_idempotent_and_scoped_to_sessions() {
        let store = ResultStore::new(DEFAULT_CHUNK_ROWS);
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
        store.append(&b, rows(0..1));
        assert_eq!(store.len(), 1);
    }
}
