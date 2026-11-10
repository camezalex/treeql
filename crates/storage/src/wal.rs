//! Write-Ahead Log: журнал операций для восстановления после краха.
//!
//! Формат записи (все числа little-endian):
//!   Header (32 байта):
//!     [0..4]   magic: u32 = 0x57414C31 ("WAL1")
//!     [4]      kind: u8  (1=Begin, 2=Update, 3=Commit, 4=Abort)
//!     [5..8]   pad
//!     [8..16]  lsn: u64            — уникальный монотонный номер записи
//!     [16..24] txn_id: u64
//!     [24..28] payload_len: u32
//!     [28..32] pad
//!   Payload (только для Update):
//!     [0..8]   page_id: u64
//!     [8..10]  offset: u16
//!     [10..]   data: bytes (длина = payload_len - 10)
//!   CRC32 (4 байта) — от header + payload
//!
//! Recovery на старте:
//!   - прочитать все записи
//!   - определить committed-транзакции
//!   - для каждой Update-записи committed-транзакции: применить к странице

use crate::pager::{FilePager, PagerError};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub type Lsn = u64;
pub type TxnId = u64;

const WAL_MAGIC: u32 = 0x57414C31; // "WAL1"
const HEADER_SIZE: usize = 32;
const CRC_SIZE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    Begin = 1,
    Update = 2,
    Commit = 3,
    Abort = 4,
}

impl RecordKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Begin),
            2 => Some(Self::Update),
            3 => Some(Self::Commit),
            4 => Some(Self::Abort),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WalRecord {
    pub lsn: Lsn,
    pub txn_id: TxnId,
    pub kind: RecordKind,
    /// Осмысленно только для Update
    pub page_id: u64,
    /// Осмысленно только для Update
    pub offset: u16,
    /// Осмысленно только для Update
    pub data: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum WalError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("pager: {0}")]
    Pager(#[from] PagerError),
    #[error("bad magic: 0x{0:08X}")]
    BadMagic(u32),
    #[error("unknown record kind: {0}")]
    BadKind(u8),
    #[error("crc mismatch at lsn={lsn}")]
    CrcMismatch { lsn: Lsn },
    #[error("truncated record at offset {0}")]
    Truncated(u64),
    #[error("update past page boundary (page={page_id}, offset={offset}, len={len})")]
    OutOfBounds { page_id: u64, offset: u16, len: usize },
}

pub struct Wal {
    file: File,
    next_lsn: Lsn,
    pub committed: HashSet<TxnId>,
    pub aborted: HashSet<TxnId>,
    pub max_txn_id: TxnId,   // ← НОВОЕ
}   

impl Wal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WalError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)?;
        let mut wal = Self {
            file,
            next_lsn: 1,
            committed: HashSet::new(),
            aborted: HashSet::new(),
            max_txn_id: 0,
        };
        wal.scan()?;
        Ok(wal)
    }

    /// Прочитать существующий журнал (если он есть) и восстановить состояние.
    /// Обрезает «хвост» от неполной записи при предыдущем крахе.
    fn scan(&mut self) -> Result<(), WalError> {
        self.file.seek(SeekFrom::Start(0))?;
        let mut cursor = 0u64;
        let mut last_good_end = 0u64;
        loop {
            match self.read_at(cursor) {
                Ok(Some(rec)) => {
                    self.next_lsn = self.next_lsn.max(rec.lsn + 1);
                    self.max_txn_id = self.max_txn_id.max(rec.txn_id);
                    match rec.kind {
                        RecordKind::Commit => { self.committed.insert(rec.txn_id); }
                        RecordKind::Abort  => { self.aborted.insert(rec.txn_id); }
                        _ => {}
                    }
                    cursor += record_size(&rec) as u64;
                    last_good_end = cursor;
                }
                Ok(None) | Err(WalError::Truncated(_)) => {
                    // Чистый конец или недописанная запись — обрезаем хвост.
                    let file_len = self.file.metadata()?.len();
                    if last_good_end < file_len {
                        self.file.set_len(last_good_end)?;
                    }
                    cursor = last_good_end;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        self.file.seek(SeekFrom::Start(cursor))?;
        Ok(())
    }

    /// Добавить запись в журнал. LSN присваивается автоматически.
    /// ВНИМАНИЕ: без вызова `flush()` запись может быть потеряна при крахе.
    pub fn append(&mut self, rec: &mut WalRecord) -> Result<(), WalError> {
        rec.lsn = self.next_lsn;
        self.next_lsn += 1;
        self.max_txn_id = self.max_txn_id.max(rec.txn_id);
        let bytes = encode_record(rec);
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(&bytes)?;
        // Обновляем in-memory состояние — иначе при MVCC snapshot не увидит
        // транзакции, закоммиченные в этой сессии.
        match rec.kind {
            RecordKind::Commit => { self.committed.insert(rec.txn_id); }
            RecordKind::Abort  => { self.aborted.insert(rec.txn_id); }
            _ => {}
        }
        Ok(())
    }

    /// Точка durability: fsync журнала.
    pub fn flush(&mut self) -> Result<(), WalError> {
        self.file.sync_data()?;
        Ok(())
    }

    /// Прочитать все записи (используется в recovery и тестах).
    pub fn read_all(&mut self) -> Result<Vec<WalRecord>, WalError> {
        self.file.seek(SeekFrom::Start(0))?;
        let mut out = Vec::new();
        let mut cursor = 0u64;
        loop {
            match self.read_at(cursor) {
                Ok(Some(rec)) => {
                    cursor += record_size(&rec) as u64;
                    out.push(rec);
                }
                Ok(None) | Err(WalError::Truncated(_)) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    fn read_at(&mut self, offset: u64) -> Result<Option<WalRecord>, WalError> {
        self.file.seek(SeekFrom::Start(offset))?;
        let mut header = [0u8; HEADER_SIZE];
        match self.file.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let magic = u32::from_le_bytes(header[0..4].try_into().unwrap());
        if magic != WAL_MAGIC { return Err(WalError::BadMagic(magic)); }
        let kind_raw = header[4];
        let kind = RecordKind::from_u8(kind_raw).ok_or(WalError::BadKind(kind_raw))?;
        let lsn = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let txn_id = u64::from_le_bytes(header[16..24].try_into().unwrap());
        let payload_len = u32::from_le_bytes(header[24..28].try_into().unwrap()) as usize;

        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            match self.file.read_exact(&mut payload) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                    return Err(WalError::Truncated(offset)),
                Err(e) => return Err(e.into()),
            }
        }

        let mut crc_buf = [0u8; CRC_SIZE];
        match self.file.read_exact(&mut crc_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                return Err(WalError::Truncated(offset)),
            Err(e) => return Err(e.into()),
        }
        let stored_crc = u32::from_le_bytes(crc_buf);
        let mut check = Vec::with_capacity(HEADER_SIZE + payload_len);
        check.extend_from_slice(&header);
        check.extend_from_slice(&payload);
        if crc32fast::hash(&check) != stored_crc {
            return Err(WalError::CrcMismatch { lsn });
        }

        let (page_id, offset16, data) = if kind == RecordKind::Update {
            if payload.len() < 10 { return Err(WalError::Truncated(offset)); }
            let pid = u64::from_le_bytes(payload[0..8].try_into().unwrap());
            let off = u16::from_le_bytes(payload[8..10].try_into().unwrap());
            (pid, off, payload[10..].to_vec())
        } else {
            (0, 0, Vec::new())
        };

        Ok(Some(WalRecord { lsn, txn_id, kind, page_id, offset: offset16, data }))
    }
}

fn payload_len(rec: &WalRecord) -> usize {
    match rec.kind {
        RecordKind::Update => 10 + rec.data.len(),
        _ => 0,
    }
}

fn record_size(rec: &WalRecord) -> usize {
    HEADER_SIZE + payload_len(rec) + CRC_SIZE
}

fn encode_record(rec: &WalRecord) -> Vec<u8> {
    let plen = payload_len(rec);
    let mut buf = Vec::with_capacity(HEADER_SIZE + plen + CRC_SIZE);

    buf.extend_from_slice(&WAL_MAGIC.to_le_bytes());
    buf.push(rec.kind as u8);
    buf.extend_from_slice(&[0u8; 3]);
    buf.extend_from_slice(&rec.lsn.to_le_bytes());
    buf.extend_from_slice(&rec.txn_id.to_le_bytes());
    buf.extend_from_slice(&(plen as u32).to_le_bytes());
    buf.extend_from_slice(&[0u8; 4]);
    debug_assert_eq!(buf.len(), HEADER_SIZE);

    if rec.kind == RecordKind::Update {
        buf.extend_from_slice(&rec.page_id.to_le_bytes());
        buf.extend_from_slice(&rec.offset.to_le_bytes());
        buf.extend_from_slice(&rec.data);
    }

    let crc = crc32fast::hash(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());
    buf
}

/// Восстанавливает состояние данных по журналу.
///
/// Применяет только те Update-записи, чья транзакция закоммичена.
/// Если страница уже имеет LSN >= LSN записи, запись пропускается
/// (значит, изменения уже на диске — replay идемпотентен).
pub fn recover(pager: &mut FilePager, wal: &mut Wal) -> Result<(), WalError> {
    let records = wal.read_all()?;

    for rec in records {
        if rec.kind != RecordKind::Update { continue; }
        if !wal.committed.contains(&rec.txn_id) { continue; }
        if wal.aborted.contains(&rec.txn_id) { continue; }

        let mut page = pager.read_page(rec.page_id)?;
        if page.lsn() >= rec.lsn {
            // Уже на диске — redo не нужен
            continue;
        }
        let payload = page.payload_mut();
        let start = rec.offset as usize;
        let end = start + rec.data.len();
        if end > payload.len() {
            return Err(WalError::OutOfBounds {
                page_id: rec.page_id,
                offset: rec.offset,
                len: rec.data.len(),
            });
        }
        payload[start..end].copy_from_slice(&rec.data);
        page.set_lsn(rec.lsn);
        pager.write_page(&page)?;
    }

    pager.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_rec(txn: TxnId, kind: RecordKind) -> WalRecord {
        WalRecord { lsn: 0, txn_id: txn, kind, page_id: 0, offset: 0, data: Vec::new() }
    }

    #[test]
    fn roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");

        {
            let mut wal = Wal::open(&path).unwrap();
            wal.append(&mut make_rec(1, RecordKind::Begin)).unwrap();
            let mut upd = WalRecord {
                lsn: 0, txn_id: 1, kind: RecordKind::Update,
                page_id: 42, offset: 100, data: b"hello".to_vec(),
            };
            wal.append(&mut upd).unwrap();
            wal.append(&mut make_rec(1, RecordKind::Commit)).unwrap();
            wal.flush().unwrap();
        }

        let mut wal = Wal::open(&path).unwrap();
        let all = wal.read_all().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].kind, RecordKind::Begin);
        assert_eq!(all[1].kind, RecordKind::Update);
        assert_eq!(all[1].page_id, 42);
        assert_eq!(all[1].offset, 100);
        assert_eq!(all[1].data, b"hello");
        assert_eq!(all[2].kind, RecordKind::Commit);
        assert!(wal.committed.contains(&1));
    }

    #[test]
    fn torn_write_at_end_is_truncated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");

        {
            let mut wal = Wal::open(&path).unwrap();
            wal.append(&mut make_rec(1, RecordKind::Commit)).unwrap();
            wal.flush().unwrap();
        }
        // Имитируем недописанный хвост
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x11, 0x22, 0x33, 0x44]).unwrap();
            f.sync_data().unwrap();
        }

        let mut wal = Wal::open(&path).unwrap();
        let all = wal.read_all().unwrap();
        assert_eq!(all.len(), 1);

        // После обрезки можем спокойно писать дальше
        wal.append(&mut make_rec(2, RecordKind::Begin)).unwrap();
        wal.flush().unwrap();
    }

    #[test]
    fn recovery_applies_only_committed() {
        let dir = tempdir().unwrap();
        let data_path = dir.path().join("data.db");
        let wal_path = dir.path().join("wal.log");

        // «Сессия 1»: страница выделена, но изменения НЕ записаны на диск.
        // В журнале: txn 1 committed, txn 2 aborted.
        {
            let mut pager = FilePager::open(&data_path).unwrap();
            let _page0 = pager.allocate_page().unwrap();
            // pager.flush() НЕ вызываем — имитация «страница пустая на диске»

            let mut wal = Wal::open(&wal_path).unwrap();

            wal.append(&mut make_rec(1, RecordKind::Begin)).unwrap();
            let mut u1 = WalRecord {
                lsn: 0, txn_id: 1, kind: RecordKind::Update,
                page_id: 0, offset: 0, data: b"GOOD".to_vec(),
            };
            wal.append(&mut u1).unwrap();
            wal.append(&mut make_rec(1, RecordKind::Commit)).unwrap();

            wal.append(&mut make_rec(2, RecordKind::Begin)).unwrap();
            let mut u2 = WalRecord {
                lsn: 0, txn_id: 2, kind: RecordKind::Update,
                page_id: 0, offset: 4, data: b"BAD!".to_vec(),
            };
            wal.append(&mut u2).unwrap();
            wal.append(&mut make_rec(2, RecordKind::Abort)).unwrap();

            wal.flush().unwrap();
        }
        // «Крах»: data-файл пуст, WAL содержит всё.

        // «Рестарт»: recovery
        {
            let mut pager = FilePager::open(&data_path).unwrap();
            let mut wal = Wal::open(&wal_path).unwrap();
            recover(&mut pager, &mut wal).unwrap();
        }

        // Проверяем: GOOD применено, BAD! — нет
        {
            let mut pager = FilePager::open(&data_path).unwrap();
            let page = pager.read_page(0).unwrap();
            assert_eq!(&page.payload()[0..4], b"GOOD");
            assert_eq!(&page.payload()[4..8], &[0, 0, 0, 0]);
            assert!(page.lsn() > 0);
        }
    }
}