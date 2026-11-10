//! Buffer pool с интеграцией WAL.
//!
//! Правило WAL-first: перед тем как грязная страница попадёт на диск,
//! соответствующая WAL-запись должна быть уже durable (fsync).
//!
//! Транзакции пинят страницы, которые изменяют. Пока транзакция активна,
//! её страницы не могут быть выгружены на диск — это гарантирует, что
//! незакоммиченные изменения не окажутся в data-файле.

use crate::page::{Page, PageId, HEADER_SIZE, PAGE_SIZE};
use crate::pager::{FilePager, PagerError};
use crate::wal::{RecordKind, TxnId, Wal, WalError, WalRecord};
use std::collections::HashMap;
use std::path::Path;

pub type FrameId = usize;
pub const DEFAULT_POOL_SIZE: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum BufferPoolError {
    #[error("pager: {0}")]
    Pager(#[from] PagerError),
    #[error("wal: {0}")]
    Wal(#[from] WalError),
    #[error("transaction {0} not active")]
    TxnNotActive(TxnId),
    #[error("transaction {0} already active")]
    TxnAlreadyActive(TxnId),
    #[error("offset {offset} + len {len} exceeds page payload size")]
    OutOfRange { offset: usize, len: usize },
    #[error("buffer pool exhausted: all frames pinned")]
    Exhausted,
}

struct Frame {
    page: Page,
    pin_count: u32,
    dirty: bool,
    last_used: u64,
}

struct TxnState {
    /// Снимок payload до первого изменения страницы в этой транзакции
    before_images: HashMap<PageId, Vec<u8>>,
    /// Кадры, которые эта транзакция запинила (для отпускания при commit/abort)
    pinned: Vec<FrameId>,
}

pub struct BufferPool {
    pager: FilePager,
    wal: Wal,
    frames: Vec<Option<Frame>>,
    page_map: HashMap<PageId, FrameId>,
    tick: u64,
    active_txns: HashMap<TxnId, TxnState>,
}

impl BufferPool {
    /// Открыть пул с автоматическим recovery.
    pub fn open(
        data_path: impl AsRef<Path>,
        wal_path: impl AsRef<Path>,
        max_frames: usize,
    ) -> Result<Self, BufferPoolError> {
        let mut pager = FilePager::open(data_path)?;
        let mut wal = Wal::open(wal_path)?;
        crate::wal::recover(&mut pager, &mut wal)?;
        Ok(Self {
            pager,
            wal,
            frames: (0..max_frames).map(|_| None).collect(),
            page_map: HashMap::new(),
            tick: 0,
            active_txns: HashMap::new(),
        })
    }
    pub fn num_pages(&self) -> PageId {
        self.pager.num_pages()
    }

    pub fn max_txn_id(&self) -> u64 {
        self.wal.max_txn_id
    }

    pub fn committed_txns(&self) -> &std::collections::HashSet<TxnId> {
        &self.wal.committed
    }

    /// Выделить новую страницу. Durable к моменту возврата.
    pub fn allocate_page(&mut self) -> Result<PageId, BufferPoolError> {
        let id = self.pager.allocate_page()?;
        self.pager.flush()?;
        Ok(id)
    }

    // ---------- Буферизация ----------

    pub fn fetch(&mut self, id: PageId) -> Result<FrameId, BufferPoolError> {
        if let Some(&fid) = self.page_map.get(&id) {
            self.tick += 1;
            let f = self.frames[fid].as_mut().unwrap();
            f.pin_count += 1;
            f.last_used = self.tick;
            return Ok(fid);
        }
        let fid = self.evict_one()?;
        let page = self.pager.read_page(id)?;
        self.tick += 1;
        self.frames[fid] = Some(Frame {
            page,
            pin_count: 1,
            dirty: false,
            last_used: self.tick,
        });
        self.page_map.insert(id, fid);
        Ok(fid)
    }

    pub fn release(&mut self, fid: FrameId, dirty: bool) {
        let f = self.frames[fid].as_mut().unwrap();
        assert!(f.pin_count > 0);
        f.pin_count -= 1;
        if dirty {
            f.dirty = true;
        }
    }

    pub fn frame(&self, fid: FrameId) -> &Page {
        &self.frames[fid].as_ref().unwrap().page
    }

    pub fn frame_mut(&mut self, fid: FrameId) -> &mut Page {
        &mut self.frames[fid].as_mut().unwrap().page
    }

    // ---------- Транзакции ----------

    pub fn begin_txn(&mut self, txn_id: TxnId) -> Result<(), BufferPoolError> {
        if self.active_txns.contains_key(&txn_id) {
            return Err(BufferPoolError::TxnAlreadyActive(txn_id));
        }
        let mut rec = WalRecord {
            lsn: 0,
            txn_id,
            kind: RecordKind::Begin,
            page_id: 0,
            offset: 0,
            data: Vec::new(),
        };
        self.wal.append(&mut rec)?;
        self.active_txns.insert(
            txn_id,
            TxnState {
                before_images: HashMap::new(),
                pinned: Vec::new(),
            },
        );
        Ok(())
    }

    /// Записать `data` в payload страницы `page_id` по смещению `offset`.
    /// Сначала WAL, потом память — правило WAL-first.
    pub fn update(
        &mut self,
        txn_id: TxnId,
        page_id: PageId,
        offset: u16,
        data: &[u8],
    ) -> Result<(), BufferPoolError> {
        // 1) Валидация размера — до любых побочных эффектов
        let end = offset as usize + data.len();
        if end > PAGE_SIZE - HEADER_SIZE {
            return Err(BufferPoolError::OutOfRange {
                offset: offset as usize,
                len: data.len(),
            });
        }
        if !self.active_txns.contains_key(&txn_id) {
            return Err(BufferPoolError::TxnNotActive(txn_id));
        }

        // 2) Пин страницы
        let fid = self.fetch(page_id)?;

        // 3) Before-image (только при первом изменении страницы этой транзакцией)
        let before = self.frames[fid].as_ref().unwrap().page.payload().to_vec();
        {
            let txn = self.active_txns.get_mut(&txn_id).unwrap();
            txn.before_images.entry(page_id).or_insert(before);
            txn.pinned.push(fid);
        }

        // 4) WAL-запись
        let mut rec = WalRecord {
            lsn: 0,
            txn_id,
            kind: RecordKind::Update,
            page_id,
            offset,
            data: data.to_vec(),
        };
        self.wal.append(&mut rec)?;

        // 5) Модификация страницы в памяти
        let frame = self.frames[fid].as_mut().unwrap();
        let payload = frame.page.payload_mut();
        payload[offset as usize..end].copy_from_slice(data);
        frame.page.set_lsn(rec.lsn);
        frame.dirty = true;

        Ok(())
    }

    /// Точка durability: WAL с fsync, затем отпускаем пины.
    pub fn commit_txn(&mut self, txn_id: TxnId) -> Result<(), BufferPoolError> {
        if !self.active_txns.contains_key(&txn_id) {
            return Err(BufferPoolError::TxnNotActive(txn_id));
        }
        let mut rec = WalRecord {
            lsn: 0,
            txn_id,
            kind: RecordKind::Commit,
            page_id: 0,
            offset: 0,
            data: Vec::new(),
        };
        self.wal.append(&mut rec)?;
        self.wal.flush()?; // ← ГЛАВНАЯ ГАРАНТИЯ

        let txn = self.active_txns.remove(&txn_id).unwrap();
        for fid in txn.pinned {
            let frame = self.frames[fid].as_mut().unwrap();
            assert!(frame.pin_count > 0);
            frame.pin_count -= 1;
        }
        Ok(())
    }

    /// Откат: восстановить before-images в памяти, затем WAL Abort.
    pub fn abort_txn(&mut self, txn_id: TxnId) -> Result<(), BufferPoolError> {
        if !self.active_txns.contains_key(&txn_id) {
            return Err(BufferPoolError::TxnNotActive(txn_id));
        }
        let mut rec = WalRecord {
            lsn: 0,
            txn_id,
            kind: RecordKind::Abort,
            page_id: 0,
            offset: 0,
            data: Vec::new(),
        };
        self.wal.append(&mut rec)?;

        let txn = self.active_txns.remove(&txn_id).unwrap();

        for (page_id, before) in &txn.before_images {
            if let Some(&fid) = self.page_map.get(page_id) {
                let frame = self.frames[fid].as_mut().unwrap();
                let payload = frame.page.payload_mut();
                if before.len() == payload.len() {
                    payload.copy_from_slice(before);
                    frame.dirty = true; // консервативно: перезапишем на диск
                }
            }
        }

        for fid in txn.pinned {
            let frame = self.frames[fid].as_mut().unwrap();
            assert!(frame.pin_count > 0);
            frame.pin_count -= 1;
        }
        Ok(())
    }

    // ---------- Сброс на диск ----------

    /// WAL-first: сначала fsync журнала, потом (только!) страницы незапиненных кадров.
    /// Страницы активных транзакций НЕ выгружаются.
    pub fn flush_all(&mut self) -> Result<(), BufferPoolError> {
        self.wal.flush()?;
        for i in 0..self.frames.len() {
            let should_flush = self.frames[i]
                .as_ref()
                .map(|f| f.dirty && f.pin_count == 0)
                .unwrap_or(false);
            if !should_flush {
                continue;
            }
            let page = self.frames[i].as_ref().unwrap().page.clone();
            self.pager.write_page(&page)?;
            self.frames[i].as_mut().unwrap().dirty = false;
        }
        self.pager.flush()?;
        Ok(())
    }

    fn evict_one(&mut self) -> Result<FrameId, BufferPoolError> {
        if let Some(fid) = self.frames.iter().position(|f| f.is_none()) {
            return Ok(fid);
        }
        let victim = self
            .frames
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                let f = f.as_ref()?;
                (f.pin_count == 0).then_some((i, f.last_used))
            })
            .min_by_key(|&(_, t)| t)
            .map(|(i, _)| i)
            .ok_or(BufferPoolError::Exhausted)?;

        let frame = self.frames[victim].as_ref().unwrap();
        if frame.dirty {
            self.pager.write_page(&frame.page)?;
        }
        self.page_map.remove(&frame.page.id());
        self.frames[victim] = None;
        Ok(victim)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn paths(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        (dir.join("data.db"), dir.join("wal.log"))
    }

    #[test]
    fn commit_is_durable_without_flush_all() {
        // Самая важная гарантия: commit_txn вернулся → данные не потеряются
        let dir = tempdir().unwrap();
        let (data, wal) = paths(dir.path());

        let pid = {
            let mut bp = BufferPool::open(&data, &wal, 16).unwrap();
            let pid = bp.allocate_page().unwrap();
            bp.begin_txn(1).unwrap();
            bp.update(1, pid, 0, b"HELLO").unwrap();
            bp.commit_txn(1).unwrap();
            // drop БЕЗ flush_all — имитация краха
            pid
        };

        let mut bp = BufferPool::open(&data, &wal, 16).unwrap();
        let fid = bp.fetch(pid).unwrap();
        assert_eq!(&bp.frame(fid).payload()[..5], b"HELLO");
    }

    #[test]
    fn uncommitted_is_lost_on_crash() {
        let dir = tempdir().unwrap();
        let (data, wal) = paths(dir.path());

        let pid = {
            let mut bp = BufferPool::open(&data, &wal, 16).unwrap();
            let pid = bp.allocate_page().unwrap();
            bp.begin_txn(1).unwrap();
            bp.update(1, pid, 0, b"LOST!").unwrap();
            // нет commit — drop
            pid
        };

        let mut bp = BufferPool::open(&data, &wal, 16).unwrap();
        let fid = bp.fetch(pid).unwrap();
        assert_eq!(&bp.frame(fid).payload()[..5], &[0u8; 5]);
    }

    #[test]
    fn abort_rolls_back_in_memory() {
        let dir = tempdir().unwrap();
        let (data, wal) = paths(dir.path());

        let mut bp = BufferPool::open(&data, &wal, 16).unwrap();
        let pid = bp.allocate_page().unwrap();
        bp.begin_txn(1).unwrap();
        bp.update(1, pid, 0, b"ABORTED").unwrap();
        bp.abort_txn(1).unwrap();

        let fid = bp.fetch(pid).unwrap();
        assert_eq!(&bp.frame(fid).payload()[..7], &[0u8; 7]);
    }

    #[test]
    fn flush_all_does_not_write_active_txn_pages() {
        // Ключевой инвариант WAL-first: незакоммиченные страницы не попадают на диск
        let dir = tempdir().unwrap();
        let (data, wal) = paths(dir.path());

        let pid = {
            let mut bp = BufferPool::open(&data, &wal, 16).unwrap();
            let pid = bp.allocate_page().unwrap();
            bp.begin_txn(1).unwrap();
            bp.update(1, pid, 0, b"PENDING").unwrap();
            bp.flush_all().unwrap(); // не должен выгрузить страницу — она запинена
            pid
            // drop без commit
        };

        let mut bp = BufferPool::open(&data, &wal, 16).unwrap();
        let fid = bp.fetch(pid).unwrap();
        // На диске страница должна быть пустой
        assert_eq!(&bp.frame(fid).payload()[..7], &[0u8; 7]);
    }
}