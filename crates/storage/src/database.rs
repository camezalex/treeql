//! Высокоуровневый API: Database (superblock + каталог), Table (метаданные).
//!
//! Layout файла data.db:
//!   page 0     — SUPERBLOCK (catalog_root, next_table_id, magic)
//!   pages 1..  — каталог B-tree (id → TableMeta) и деревья данных таблиц

use crate::btree::{BTree, BTreeError};
use crate::buffer_pool::{BufferPool, BufferPoolError};
use crate::page::PageId;
use crate::wal::TxnId;
use std::path::Path;

// ---------- MVCC: версии строк ----------

const VALUE_MAGIC: u32 = 0x4D56_4331; // "MVC1"
const VALUE_HEADER: usize = 6;         // magic(4) + num_versions(2)
const VERSION_HEADER: usize = 20;      // created(8) + deleted(8) + data_len(4)

/// Одна версия строки. `deleted_txn == 0` — версия «жива».
#[derive(Clone, Debug, PartialEq)]
pub struct Version {
    pub created_txn: TxnId,
    pub deleted_txn: TxnId,
    pub data: Vec<u8>,
}

pub type Snapshot = std::collections::HashSet<TxnId>;

/// Версия видна снапшоту, если создана до/во время снапшота
/// и не удалена до снапшота.
fn visible_version<'a>(versions: &'a [Version], snapshot: &Snapshot) -> Option<&'a Version> {
    versions
        .iter()
        .filter(|v| {
            let created_ok = v.created_txn == 0 || snapshot.contains(&v.created_txn);
            let not_deleted = v.deleted_txn == 0 || !snapshot.contains(&v.deleted_txn);
            created_ok && not_deleted
        })
        .max_by_key(|v| v.created_txn)
}

fn encode_value(versions: &[Version]) -> Vec<u8> {
    let total_data: usize = versions.iter().map(|v| v.data.len()).sum();
    let mut out = Vec::with_capacity(VALUE_HEADER + versions.len() * VERSION_HEADER + total_data);
    out.extend_from_slice(&VALUE_MAGIC.to_le_bytes());
    out.extend_from_slice(&(versions.len() as u16).to_le_bytes());
    for v in versions {
        out.extend_from_slice(&v.created_txn.to_le_bytes());
        out.extend_from_slice(&v.deleted_txn.to_le_bytes());
        out.extend_from_slice(&(v.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&v.data);
    }
    out
}

/// Разбирает значение в цепочку версий. Если magic не совпал —
/// это legacy-данные (без версий), оборачиваем в одну версию (created=0, deleted=0).
fn decode_value(bytes: &[u8]) -> Vec<Version> {
    if bytes.len() < VALUE_HEADER
        || u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != VALUE_MAGIC
    {
        return vec![Version { created_txn: 0, deleted_txn: 0, data: bytes.to_vec() }];
    }
    let num = u16::from_le_bytes(bytes[4..6].try_into().unwrap()) as usize;
    let mut pos = VALUE_HEADER;
    let mut versions = Vec::with_capacity(num);
    for _ in 0..num {
        if pos + VERSION_HEADER > bytes.len() { break; }
        let created = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
        let deleted = u64::from_le_bytes(bytes[pos + 8..pos + 16].try_into().unwrap());
        let len = u32::from_le_bytes(bytes[pos + 16..pos + 20].try_into().unwrap()) as usize;
        pos += VERSION_HEADER;
        if pos + len > bytes.len() { break; }
        versions.push(Version {
            created_txn: created,
            deleted_txn: deleted,
            data: bytes[pos..pos + len].to_vec(),
        });
        pos += len;
    }
    versions
}

/// Возвращает «текущую» версию из цепочки (пока без snapshot —
/// просто самую новую, у которой deleted == 0).
fn current_version(versions: &[Version]) -> Option<&Version> {
    versions
        .iter()
        .filter(|v| v.deleted_txn == 0)
        .max_by_key(|v| v.created_txn)
}

pub const SUPERBLOCK_PAGE: PageId = 0;
pub const SYSTEM_TXN: TxnId = 0;
const SB_MAGIC: u64 = 0x5355504552424C4B; // "SUPERBLK"
const SB_SIZE: usize = 24; // catalog_root(8) + next_table_id(8) + magic(8)

#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    #[error("buffer pool: {0}")]
    Pool(#[from] BufferPoolError),
    #[error("btree: {0}")]
    Btree(#[from] BTreeError),
    #[error("corrupt superblock")]
    CorruptSuperblock,
    #[error("corrupt catalog entry for table id {0}")]
    CorruptCatalog(u64),
    #[error("table '{0}' already exists")]
    TableExists(String),
    #[error("table '{0}' not found")]
    TableNotFound(String),
    #[error("table metadata too large")]
    MetaTooLarge,
    #[error("transaction {0} is not active (no snapshot)")]
    TxnNotActive(TxnId),
    #[error("write-write conflict on {table}.row_id={row_id} (retry the transaction)")]
    WriteConflict { table: String, row_id: u64 },
}

// ---------- Column / TableMeta ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnType {
    U64 = 1,
    I64 = 2,
    Text = 3,
}

impl ColumnType {
    fn from_u8(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::U64),
            2 => Some(Self::I64),
            3 => Some(Self::Text),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub kind: ColumnType,
    pub auto_increment: bool,                          // ← NEW
}

impl Column {
    pub fn new(name: impl Into<String>, kind: ColumnType) -> Self {
        Self { name: name.into(), kind, auto_increment: false }
    }

    /// Явный конструктор для AUTOINCREMENT (используется SQL-слоем).
    pub fn new_with_auto(
        name: impl Into<String>,
        kind: ColumnType,
        auto_increment: bool,
    ) -> Self {
        Self { name: name.into(), kind, auto_increment }
    }
}

#[derive(Clone, Debug)]
pub struct IndexMeta {
    pub name: String,
    pub column: String,
    pub root: PageId,
    pub unique: bool,
}

#[derive(Clone, Debug)]
pub struct TableMeta {
    pub id: u64,
    pub name: String,
    pub root: PageId,
    pub next_row_id: u64,
    pub columns: Vec<Column>,
    pub indexes: Vec<IndexMeta>,
}

impl TableMeta {
    fn encode(&self) -> Result<Vec<u8>, DatabaseError> {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&self.id.to_le_bytes());
        buf.extend_from_slice(&self.next_row_id.to_le_bytes());
        buf.extend_from_slice(&self.root.to_le_bytes());
        let nb = self.name.as_bytes();
        buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        buf.extend_from_slice(nb);
        buf.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        for c in &self.columns {
            let cb = c.name.as_bytes();
            buf.extend_from_slice(&(cb.len() as u16).to_le_bytes());
            buf.extend_from_slice(cb);
            buf.push(c.kind as u8);
        }
        // Индексы (формат v2 — совместим сзади)
        buf.extend_from_slice(&(self.indexes.len() as u16).to_le_bytes());
        for idx in &self.indexes {
            let nb = idx.name.as_bytes();
            buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            buf.extend_from_slice(nb);
            let cb = idx.column.as_bytes();
            buf.extend_from_slice(&(cb.len() as u16).to_le_bytes());
            buf.extend_from_slice(cb);
            buf.extend_from_slice(&idx.root.to_le_bytes());
            buf.push(if idx.unique { 1 } else { 0 });
        }
        // NEW: битовая секция auto_increment-флагов (по 1 биту на колонку).
        // Пишется только в новом формате; старые .db-файлы её не содержат.
        if !self.columns.is_empty() {
            let nbytes = (self.columns.len() + 7) / 8;
            let mut bits = vec![0u8; nbytes];
            for (i, c) in self.columns.iter().enumerate() {
                if c.auto_increment {
                    bits[i / 8] |= 1 << (i % 8);
                }
            }
            buf.extend_from_slice(&bits);
        }        
        if buf.len() > 2000 {
            return Err(DatabaseError::MetaTooLarge);
        }
        Ok(buf)
    }

    fn decode(id_key: u64, bytes: &[u8]) -> Result<Self, DatabaseError> {
        let mut p = 0;
        let read_u64 = |b: &[u8], p: &mut usize| -> u64 {
            let v = u64::from_le_bytes(b[*p..*p + 8].try_into().unwrap());
            *p += 8;
            v
        };
        let read_u16 = |b: &[u8], p: &mut usize| -> u16 {
            let v = u16::from_le_bytes(b[*p..*p + 2].try_into().unwrap());
            *p += 2;
            v
        };
        let _id = read_u64(bytes, &mut p);
        let next_row_id = read_u64(bytes, &mut p);
        let root = read_u64(bytes, &mut p);
        let name_len = read_u16(bytes, &mut p) as usize;
        let name = String::from_utf8(bytes[p..p + name_len].to_vec())
            .map_err(|_| DatabaseError::CorruptCatalog(id_key))?;
        p += name_len;
        let ncols = read_u16(bytes, &mut p) as usize;
        let mut columns = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            let nl = read_u16(bytes, &mut p) as usize;
            let cn = String::from_utf8(bytes[p..p + nl].to_vec())
                .map_err(|_| DatabaseError::CorruptCatalog(id_key))?;
            p += nl;
            let kind = ColumnType::from_u8(bytes[p])
                .ok_or(DatabaseError::CorruptCatalog(id_key))?;
            p += 1;
            columns.push(Column::new(cn, kind));
        }
        // Индексы — опционально (обратная совместимость)
        let mut indexes = Vec::new();
        if p + 2 <= bytes.len() {
            let nidx = read_u16(bytes, &mut p) as usize;
            for _ in 0..nidx {
                if p + 2 > bytes.len() {
                    return Err(DatabaseError::CorruptCatalog(id_key));
                }
                let nl = read_u16(bytes, &mut p) as usize;
                if p + nl > bytes.len() {
                    return Err(DatabaseError::CorruptCatalog(id_key));
                }
                let iname = String::from_utf8(bytes[p..p + nl].to_vec())
                    .map_err(|_| DatabaseError::CorruptCatalog(id_key))?;
                p += nl;
                if p + 2 > bytes.len() {
                    return Err(DatabaseError::CorruptCatalog(id_key));
                }
                let cl = read_u16(bytes, &mut p) as usize;
                if p + cl + 8 > bytes.len() {
                    return Err(DatabaseError::CorruptCatalog(id_key));
                }
                let cname = String::from_utf8(bytes[p..p + cl].to_vec())
                    .map_err(|_| DatabaseError::CorruptCatalog(id_key))?;
                p += cl;
                let iroot = read_u64(bytes, &mut p);
                if p >= bytes.len() {
                    return Err(DatabaseError::CorruptCatalog(id_key));
                }
                let unique = bytes[p] != 0;
                p += 1;
                indexes.push(IndexMeta { name: iname, column: cname, root: iroot, unique });
            }
        }
        if ncols > 0 {
            let expected = (ncols + 7) / 8;
            if bytes.len() >= p + expected && bytes.len() - p == expected {
                for i in 0..ncols {
                    let byte = bytes[p + i / 8];
                    columns[i].auto_increment = (byte >> (i % 8)) & 1 == 1;
                }
                p += expected;
                let _ = p; // используется — предупреждение не появится
            }
        }
        Ok(TableMeta { id: id_key, name, root, next_row_id, columns, indexes })
    }
}

// ---------- Superblock ----------

#[derive(Debug, Clone)]
pub struct Superblock {
    pub catalog_root: PageId,
    pub next_table_id: u64,
}

fn write_superblock(
    pool: &mut BufferPool,
    txn: TxnId,
    sb: &Superblock,
) -> Result<(), DatabaseError> {
    let mut buf = [0u8; SB_SIZE];
    buf[0..8].copy_from_slice(&sb.catalog_root.to_le_bytes());
    buf[8..16].copy_from_slice(&sb.next_table_id.to_le_bytes());
    buf[16..24].copy_from_slice(&SB_MAGIC.to_le_bytes());
    pool.update(txn, SUPERBLOCK_PAGE, 0, &buf)?;
    Ok(())
}

fn read_superblock(pool: &mut BufferPool) -> Result<Superblock, DatabaseError> {
    let fid = pool.fetch(SUPERBLOCK_PAGE)?;
    let payload = pool.frame(fid).payload().to_vec();
    pool.release(fid, false);

    let catalog_root = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let next_table_id = u64::from_le_bytes(payload[8..16].try_into().unwrap());
    let magic = u64::from_le_bytes(payload[16..24].try_into().unwrap());
    if magic != SB_MAGIC || next_table_id == 0 {
        return Err(DatabaseError::CorruptSuperblock);
    }
    Ok(Superblock { catalog_root, next_table_id })
}

// ---------- Database ----------

pub struct Database {
    pool: BufferPool,
    superblock: Superblock,
    next_txn_id: u64,
    active_snapshots: std::collections::HashMap<TxnId, Snapshot>,
}

impl Database {
    pub fn open(
        data_path: impl AsRef<Path>,
        wal_path: impl AsRef<Path>,
    ) -> Result<Self, DatabaseError> {
        let mut pool = BufferPool::open(data_path, wal_path, 1024)?;

        let superblock = if pool.num_pages() == 0 {
            init_fresh(&mut pool)?
        } else {
            read_superblock(&mut pool)?
        };

        let next_txn_id = pool.max_txn_id() + 1;
        Ok(Self {
            pool,
            superblock,
            next_txn_id,
            active_snapshots: std::collections::HashMap::new(),
        })
    }

    pub fn begin(&mut self) -> Result<TxnId, DatabaseError> {
        let id = self.next_txn_id;
        self.next_txn_id += 1;
        self.pool.begin_txn(id)?;
        let mut snapshot = self.pool.committed_txns().clone();
        snapshot.insert(id);   // видим свои собственные изменения
        self.active_snapshots.insert(id, snapshot);
        Ok(id)
    }

    pub fn commit(&mut self, txn: TxnId) -> Result<(), DatabaseError> {
        self.pool.commit_txn(txn)?;
        self.active_snapshots.remove(&txn);
        Ok(())
    }

    pub fn abort(&mut self, txn: TxnId) -> Result<(), DatabaseError> {
        self.pool.abort_txn(txn)?;
        self.active_snapshots.remove(&txn);
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), DatabaseError> {
        self.pool.flush_all()?;
        Ok(())
    }

    // ---------- Каталог ----------

    pub fn create_table(
        &mut self,
        txn: TxnId,
        name: &str,
        columns: &[Column],
    ) -> Result<TableMeta, DatabaseError> {
        // Проверка уникальности имени (линейный scan — таблиц мало)
        for t in self.list_tables()? {
            if t.name == name {
                return Err(DatabaseError::TableExists(name.into()));
            }
        }

        let id = self.superblock.next_table_id;
        let table = BTree::create(&mut self.pool, txn)?;
        let meta = TableMeta {
            id,
            name: name.to_string(),
            root: table.root(),
            next_row_id: 1,
            columns: columns.to_vec(),
            indexes: Vec::new(),
        };

        // Вставляем в каталог
        let mut catalog = BTree::open(self.superblock.catalog_root);
        catalog.insert(&mut self.pool, txn, id, &meta.encode()?)?;

        // Обновляем superblock
        self.superblock.next_table_id = id + 1;
        write_superblock(&mut self.pool, txn, &self.superblock)?;

        Ok(meta)
    }

    pub fn get_table(&mut self, name: &str) -> Result<Option<TableMeta>, DatabaseError> {
        Ok(self.list_tables()?.into_iter().find(|t| t.name == name))
    }

    pub fn list_tables(&mut self) -> Result<Vec<TableMeta>, DatabaseError> {
        let catalog = BTree::open(self.superblock.catalog_root);
        let entries = catalog.scan(&mut self.pool)?;
        let mut out = Vec::with_capacity(entries.len());
        for (id, bytes) in entries {
            out.push(TableMeta::decode(id, &bytes)?);
        }
        Ok(out)
    }

    pub fn drop_table(&mut self, txn: TxnId, name: &str) -> Result<bool, DatabaseError> {
        let meta = match self.get_table(name)? {
            Some(t) => t,
            None => return Ok(false),
        };
        let mut catalog = BTree::open(self.superblock.catalog_root);
        catalog.delete(&mut self.pool, txn, meta.id)?;
        // TODO: освободить страницы meta.root — пока просто «утекают»
        Ok(true)
    }

    // ---------- Строки ----------

    pub fn insert_row(
        &mut self,
        txn: TxnId,
        table_name: &str,
        data: &[u8],
    ) -> Result<u64, DatabaseError> {
        let mut meta = self
            .get_table(table_name)?
            .ok_or_else(|| DatabaseError::TableNotFound(table_name.into()))?;

        let row_id = meta.next_row_id;
        meta.next_row_id += 1;

        let versions = vec![Version {
            created_txn: txn,
            deleted_txn: 0,
            data: data.to_vec(),
        }];
        let encoded = encode_value(&versions);

        let mut tree = BTree::open(meta.root);
        tree.insert(&mut self.pool, txn, row_id, &encoded)?;
        meta.root = tree.root();

        let mut catalog = BTree::open(self.superblock.catalog_root);
        catalog.insert(&mut self.pool, txn, meta.id, &meta.encode()?)?;
        self.superblock.catalog_root = catalog.root();

        Ok(row_id)
    }

    pub fn update_row(
        &mut self,
        txn: TxnId,
        table_name: &str,
        row_id: u64,
        data: &[u8],
    ) -> Result<bool, DatabaseError> {
        let mut meta = self
            .get_table(table_name)?
            .ok_or_else(|| DatabaseError::TableNotFound(table_name.into()))?;
        let mut tree = BTree::open(meta.root);
        let raw = match tree.get(&mut self.pool, row_id)? {
            Some(b) => b,
            None => return Ok(false),
        };
        let mut versions = decode_value(&raw);

        let snapshot = self
            .active_snapshots
            .get(&txn)
            .cloned()
            .ok_or(DatabaseError::TxnNotActive(txn))?;

        // Найти версию, которую T1 видит
        let visible_idx = versions
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                let created_ok = v.created_txn == 0 || snapshot.contains(&v.created_txn);
                let not_deleted = v.deleted_txn == 0 || !snapshot.contains(&v.deleted_txn);
                created_ok && not_deleted
            })
            .max_by_key(|(_, v)| v.created_txn)
            .map(|(i, _)| i);
        let Some(visible_idx) = visible_idx else {
            return Ok(false);
        };


        // Write-write conflict: версия «убита» кем-то, кого T1 не видит
        if versions[visible_idx].deleted_txn != 0
            && !snapshot.contains(&versions[visible_idx].deleted_txn)
        {
            return Err(DatabaseError::WriteConflict {
                table: table_name.into(),
                row_id,
            });
        }

        // Пометить ТОЛЬКО видимую версию как удалённую (не все живые!)
        versions[visible_idx].deleted_txn = txn;
        versions.push(Version {
            created_txn: txn,
            deleted_txn: 0,
            data: data.to_vec(),
        });

        let encoded = encode_value(&versions);
        tree.insert(&mut self.pool, txn, row_id, &encoded)?;

        if tree.root() != meta.root {
            meta.root = tree.root();
            let mut catalog = BTree::open(self.superblock.catalog_root);
            catalog.insert(&mut self.pool, txn, meta.id, &meta.encode()?)?;
            self.superblock.catalog_root = catalog.root();
        }
        Ok(true)
    }

    pub fn get_row(
        &mut self,
        table_name: &str,
        row_id: u64,
    ) -> Result<Option<Vec<u8>>, DatabaseError> {
        let meta = self
            .get_table(table_name)?
            .ok_or_else(|| DatabaseError::TableNotFound(table_name.into()))?;
        let tree = BTree::open(meta.root);
        let raw = match tree.get(&mut self.pool, row_id)? {
            Some(b) => b,
            None => return Ok(None),
        };
        let versions = decode_value(&raw);
        Ok(current_version(&versions).map(|v| v.data.clone()))
    }

    pub fn get_row_at(
        &mut self,
        txn: TxnId,
        table_name: &str,
        row_id: u64,
    ) -> Result<Option<Vec<u8>>, DatabaseError> {
        let snapshot = self
            .active_snapshots
            .get(&txn)
            .cloned()
            .ok_or(DatabaseError::TxnNotActive(txn))?;
        let meta = self
            .get_table(table_name)?
            .ok_or_else(|| DatabaseError::TableNotFound(table_name.into()))?;
        let tree = BTree::open(meta.root);
        let raw = match tree.get(&mut self.pool, row_id)? {
            Some(b) => b,
            None => return Ok(None),
        };
        let versions = decode_value(&raw);
        Ok(visible_version(&versions, &snapshot).map(|v| v.data.clone()))
    }

    pub fn scan_rows(
        &mut self,
        table_name: &str,
    ) -> Result<Vec<(u64, Vec<u8>)>, DatabaseError> {
        let meta = self
            .get_table(table_name)?
            .ok_or_else(|| DatabaseError::TableNotFound(table_name.into()))?;
        let tree = BTree::open(meta.root);
        let raw = tree.scan(&mut self.pool)?;
        let mut out = Vec::with_capacity(raw.len());
        for (rid, bytes) in raw {
            let versions = decode_value(&bytes);
            if let Some(v) = current_version(&versions) {
                out.push((rid, v.data.clone()));
            }
        }
        Ok(out)
    }

    pub fn scan_rows_at(
        &mut self,
        txn: TxnId,
        table_name: &str,
    ) -> Result<Vec<(u64, Vec<u8>)>, DatabaseError> {
        let snapshot = self
            .active_snapshots
            .get(&txn)
            .cloned()
            .ok_or(DatabaseError::TxnNotActive(txn))?;

        let meta = self
            .get_table(table_name)?
            .ok_or_else(|| DatabaseError::TableNotFound(table_name.into()))?;
        let tree = BTree::open(meta.root);
        let raw = tree.scan(&mut self.pool)?;

        let mut out = Vec::with_capacity(raw.len());
        for (rid, bytes) in raw {
            let versions = decode_value(&bytes);
            let vis = visible_version(&versions, &snapshot);
            if let Some(v) = vis {
                out.push((rid, v.data.clone()));
            }
        }
        Ok(out)
    }

    /// Удалить «мёртвые» версии — те, что невидимы ни одной активной транзакции.
    /// Возвращает количество удалённых версий.
    pub fn vacuum(&mut self, txn: TxnId) -> Result<usize, DatabaseError> {
        // Самая старая активная транзакция: всё с deleted_txn < неё невидимо всем
        let oldest_active = self
            .active_snapshots
            .keys()
            .copied()
            .min()
            .unwrap_or(u64::MAX);   // нет активных — удаляем всё «мёртвое»

        let committed = self.pool.committed_txns().clone();
        let mut tables = self.list_tables()?;
        let mut removed_total = 0;

        for meta in tables.iter_mut() {
            let mut tree = BTree::open(meta.root);
            let all_rows = tree.scan(&mut self.pool)?;
            let mut root_changed = false;

            for (row_id, bytes) in all_rows {
                let versions = decode_value(&bytes);
                let before = versions.len();

                let kept: Vec<Version> = versions
                    .into_iter()
                    .filter(|v| {
                        if v.deleted_txn == 0 { return true; }        // жива — оставить
                        if !committed.contains(&v.deleted_txn) {
                            return true;                              // не закоммичена — оставить (abort)
                        }
                        v.deleted_txn >= oldest_active                // может быть видна кому-то
                    })
                    .collect();

                let removed = before - kept.len();
                if removed == 0 {
                    continue;
                }
                removed_total += removed;

                if kept.is_empty() {
                    // Вся строка мертва — удалить row_id
                    tree.delete(&mut self.pool, txn, row_id)?;
                    root_changed = true;
                } else {
                    let encoded = encode_value(&kept);
                    tree.insert(&mut self.pool, txn, row_id, &encoded)?;
                    if tree.root() != meta.root {
                        root_changed = true;
                    }
                }
            }

            if root_changed {
                meta.root = tree.root();
                let mut catalog = BTree::open(self.superblock.catalog_root);
                catalog.insert(&mut self.pool, txn, meta.id, &meta.encode()?)?;
                self.superblock.catalog_root = catalog.root();
            }
        }

        Ok(removed_total)
    }

    pub fn delete_row(
        &mut self,
        txn: TxnId,
        table_name: &str,
        row_id: u64,
    ) -> Result<bool, DatabaseError> {
        let mut meta = self
            .get_table(table_name)?
            .ok_or_else(|| DatabaseError::TableNotFound(table_name.into()))?;
        let mut tree = BTree::open(meta.root);
        let raw = match tree.get(&mut self.pool, row_id)? {
            Some(b) => b,
            None => return Ok(false),
        };
        let mut versions = decode_value(&raw);

        let snapshot = self
            .active_snapshots
            .get(&txn)
            .cloned()
            .ok_or(DatabaseError::TxnNotActive(txn))?;

        let visible_idx = versions
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                let created_ok = v.created_txn == 0 || snapshot.contains(&v.created_txn);
                let not_deleted = v.deleted_txn == 0 || !snapshot.contains(&v.deleted_txn);
                created_ok && not_deleted
            })
            .max_by_key(|(_, v)| v.created_txn)
            .map(|(i, _)| i);
        let Some(visible_idx) = visible_idx else {
            return Ok(false);
        };

        if versions[visible_idx].deleted_txn != 0
            && !snapshot.contains(&versions[visible_idx].deleted_txn)
        {
            return Err(DatabaseError::WriteConflict {
                table: table_name.into(),
                row_id,
            });
        }

        versions[visible_idx].deleted_txn = txn;

        let encoded = encode_value(&versions);
        tree.insert(&mut self.pool, txn, row_id, &encoded)?;

        if tree.root() != meta.root {
            meta.root = tree.root();
            let mut catalog = BTree::open(self.superblock.catalog_root);
            catalog.insert(&mut self.pool, txn, meta.id, &meta.encode()?)?;
            self.superblock.catalog_root = catalog.root();
        }
        Ok(true)
    }

    pub fn create_index_btree(&mut self, txn: TxnId) -> Result<PageId, DatabaseError> {
        let tree = BTree::create(&mut self.pool, txn)?;
        Ok(tree.root())
    }

    /// Вставить пару (key, value) в B-tree с указанным корнем.
    /// Публичная обёртка, чтобы SQL-слой не лез в приватный pool.
    /// Вставить пару в B-tree. Возвращает **актуальный** root — он может
    /// отличаться от `root`, если при вставке произошёл split корня.
    pub fn insert_into_btree(
        &mut self,
        txn: TxnId,
        root: PageId,
        key: u64,
        value: &[u8],
    ) -> Result<PageId, DatabaseError> {
        let mut tree = BTree::open(root);
        tree.insert(&mut self.pool, txn, key, value)?;
        Ok(tree.root())
    }

        /// Вставить много пар в B-tree за **одно** открытие.
    /// Возвращает финальный root.
    pub fn bulk_insert_btree(
        &mut self,
        txn: TxnId,
        root: PageId,
        pairs: Vec<(u64, Vec<u8>)>,
    ) -> Result<PageId, DatabaseError> {
        let mut tree = BTree::open(root);
        for (k, v) in pairs {
            tree.insert(&mut self.pool, txn, k, &v)?;
        }
        Ok(tree.root())
    }

    /// Прочитать значение по ключу из B-tree с указанным корнем.
    pub fn get_from_btree(
        &mut self,
        root: PageId,
        key: u64,
    ) -> Result<Option<Vec<u8>>, DatabaseError> {
        let tree = BTree::open(root);
        Ok(tree.get(&mut self.pool, key)?)
    }

    /// Обход B-tree в диапазоне ключей (включительно). Публичная обёртка
    /// для SQL-слоя — используется для диапазонного IndexScan.
    pub fn scan_range_btree(
        &mut self,
        root: PageId,
        start: u64,
        end: Option<u64>,
    ) -> Result<Vec<(u64, Vec<u8>)>, DatabaseError> {
        let tree = BTree::open(root);
        Ok(tree.scan_range(&mut self.pool, start, end)?)
    }

    /// Удалить ключ из B-tree с указанным корнем.
    pub fn delete_from_btree(
        &mut self,
        txn: TxnId,
        root: PageId,
        key: u64,
    ) -> Result<bool, DatabaseError> {
        let mut tree = BTree::open(root);
        Ok(tree.delete(&mut self.pool, txn, key)?)
    }

    /// Добавить индекс в метаданные таблицы.
    pub fn add_index_meta(
        &mut self,
        txn: TxnId,
        table_id: u64,
        idx: IndexMeta,
    ) -> Result<(), DatabaseError> {
        let mut meta = self
            .list_tables()?
            .into_iter()
            .find(|t| t.id == table_id)
            .ok_or_else(|| DatabaseError::CorruptCatalog(table_id))?;
        meta.indexes.push(idx);
        let mut catalog = BTree::open(self.superblock.catalog_root);
        catalog.insert(&mut self.pool, txn, meta.id, &meta.encode()?)?;
        Ok(())
    }

    /// Заменить метаданные таблицы целиком.
    pub fn replace_table_meta(
        &mut self,
        txn: TxnId,
        meta: &TableMeta,
    ) -> Result<(), DatabaseError> {
        let mut catalog = BTree::open(self.superblock.catalog_root);
        catalog.insert(&mut self.pool, txn, meta.id, &meta.encode()?)?;
        Ok(())
    }
}

fn init_fresh(pool: &mut BufferPool) -> Result<Superblock, DatabaseError> {
    let txn = SYSTEM_TXN;
    pool.begin_txn(txn)?;

    let page0 = pool.allocate_page()?;
    debug_assert_eq!(page0, SUPERBLOCK_PAGE);

    let catalog = BTree::create(pool, txn)?;
    let sb = Superblock { catalog_root: catalog.root(), next_table_id: 1 };
    write_superblock(pool, txn, &sb)?;

    pool.commit_txn(txn)?;
    pool.flush_all()?;
    Ok(sb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data.db");
        let wal = dir.path().join("wal.log");
        (dir, data, wal)
    }

    #[test]
    fn fresh_db_initializes() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        assert!(db.list_tables().unwrap().is_empty());
        let txn = db.begin().unwrap();
        db.commit(txn).unwrap();
    }

    #[test]
    fn create_and_get_table() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(
            txn,
            "users",
            &[Column::new("id", ColumnType::U64), Column::new("name", ColumnType::Text)],
        )
        .unwrap();
        db.commit(txn).unwrap();

        let t = db.get_table("users").unwrap().unwrap();
        assert_eq!(t.name, "users");
        assert_eq!(t.columns.len(), 2);
        assert_eq!(t.columns[0].name, "id");
        assert_eq!(t.columns[1].kind, ColumnType::Text);
    }

    #[test]
    fn duplicate_name_fails() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "users", &[]).unwrap();
        let r = db.create_table(txn, "users", &[]);
        assert!(matches!(r, Err(DatabaseError::TableExists(_))));
        db.abort(txn).unwrap();
    }

    #[test]
    fn list_tables_returns_all() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "a", &[]).unwrap();
        db.create_table(txn, "b", &[]).unwrap();
        db.create_table(txn, "c", &[]).unwrap();
        db.commit(txn).unwrap();

        let names: Vec<String> = db.list_tables().unwrap().into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
    }

    #[test]
    fn tables_persist_across_reopen() {
        let (_dir, data, wal) = setup();
        {
            let mut db = Database::open(&data, &wal).unwrap();
            let txn = db.begin().unwrap();
            db.create_table(txn, "users", &[Column::new("id", ColumnType::U64)]).unwrap();
            db.commit(txn).unwrap();
            db.flush().unwrap();
        }
        {
            let mut db = Database::open(&data, &wal).unwrap();
            let t = db.get_table("users").unwrap().unwrap();
            assert_eq!(t.columns[0].name, "id");
        }
    }

    #[test]
    fn insert_and_get_row() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "users", &[]).unwrap();
        let rid = db.insert_row(txn, "users", b"alice").unwrap();
        let rid2 = db.insert_row(txn, "users", b"bob").unwrap();
        db.commit(txn).unwrap();
        assert_eq!(rid, 1);
        assert_eq!(rid2, 2);

        assert_eq!(db.get_row("users", rid).unwrap(), Some(b"alice".to_vec()));
        assert_eq!(db.get_row("users", rid2).unwrap(), Some(b"bob".to_vec()));
        assert_eq!(db.get_row("users", 999).unwrap(), None);
    }

    #[test]
    fn rows_persist_across_reopen() {
        let (_dir, data, wal) = setup();
        {
            let mut db = Database::open(&data, &wal).unwrap();
            let txn = db.begin().unwrap();
            db.create_table(txn, "t", &[]).unwrap();
            for i in 0..50u64 {
                db.insert_row(txn, "t", format!("row{}", i).as_bytes()).unwrap();
            }
            db.commit(txn).unwrap();
            db.flush().unwrap();
        }
        {
            let mut db = Database::open(&data, &wal).unwrap();
            for i in 1..=50u64 {
                let got = db.get_row("t", i).unwrap();
                assert_eq!(got, Some(format!("row{}", i - 1).into_bytes()));
            }
        }
    }

    #[test]
    fn scan_returns_all_rows() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        db.insert_row(txn, "t", b"one").unwrap();
        db.insert_row(txn, "t", b"two").unwrap();
        db.commit(txn).unwrap();

        let rows = db.scan_rows("t").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, b"one");
        assert_eq!(rows[1].1, b"two");
    }

    #[test]
    fn delete_row_works() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        let r1 = db.insert_row(txn, "t", b"a").unwrap();
        let r2 = db.insert_row(txn, "t", b"b").unwrap();
        db.commit(txn).unwrap();

        let txn = db.begin().unwrap();
        assert!(db.delete_row(txn, "t", r1).unwrap());
        db.commit(txn).unwrap();

        assert_eq!(db.get_row("t", r1).unwrap(), None);
        assert_eq!(db.get_row("t", r2).unwrap(), Some(b"b".to_vec()));
    }
    #[test]
    fn update_row_works() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        let rid = db.insert_row(txn, "t", b"old").unwrap();
        db.commit(txn).unwrap();

        let txn = db.begin().unwrap();
        assert!(db.update_row(txn, "t", rid, b"new").unwrap());
        assert!(!db.update_row(txn, "t", 999, b"ghost").unwrap());
        db.commit(txn).unwrap();

        assert_eq!(db.get_row("t", rid).unwrap(), Some(b"new".to_vec()));
        assert_eq!(db.get_row("t", 999).unwrap(), None);
    }


    #[test]
    fn many_rows_survive_root_split() {
        // Регрессионный тест: при ~195-й вставке корень B-tree расщепляется.
        // Если новый root не сохранить в каталог — половина строк «исчезает»
        // (scan идёт по старому корню, правые листья недоступны).
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();

        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        db.commit(txn).unwrap();

        let txn = db.begin().unwrap();
        for i in 0..1000u64 {
            db.insert_row(txn, "t", format!("row{}", i).as_bytes()).unwrap();
        }
        db.commit(txn).unwrap();

        let rows = db.scan_rows("t").unwrap();
        assert_eq!(
            rows.len(),
            1000,
            "root split lost data: expected 1000, got {}",
            rows.len()
        );
        // Проверим, что доступны и первая, и последняя строки
        assert_eq!(rows[0].1, b"row0");
        assert_eq!(rows[999].1, b"row999");
    }

    #[test]
    fn many_updates_survive_root_split() {
        // Тот же баг, но через UPDATE: update_row тоже открывает BTree заново.
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();

        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        for i in 0..300u64 {
            db.insert_row(txn, "t", format!("v{}", i).as_bytes()).unwrap();
        }
        db.commit(txn).unwrap();

        // Обновим все строки — если root теряется, часть данных пропадёт
        let txn = db.begin().unwrap();
        for i in 1..=300u64 {
            assert!(db.update_row(txn, "t", i, format!("u{}", i).as_bytes()).unwrap());
        }
        db.commit(txn).unwrap();

        let rows = db.scan_rows("t").unwrap();
        assert_eq!(rows.len(), 300);
        for (i, (_, v)) in rows.iter().enumerate() {
            assert_eq!(v, format!("u{}", i + 1).as_bytes());
        }
    }

    #[test]
    fn scan_range_btree_works() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        let meta_root = db.create_index_btree(txn).unwrap();
        for k in [10u64, 20, 30, 40, 50] {
            db.insert_into_btree(txn, meta_root, k, format!("v{}", k).as_bytes()).unwrap();
        }
        db.commit(txn).unwrap();

        let mut db2 = Database::open(&data, &wal).unwrap();
        let r = db2.scan_range_btree(meta_root, 15, Some(45)).unwrap();
        let keys: Vec<u64> = r.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![20, 30, 40]);
    }

    #[test]
    fn legacy_value_wraps_as_single_version() {
        // Данные без magic — старый формат. decode_value оборачивает.
        let legacy = b"hello legacy";
        let versions = decode_value(legacy);
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].created_txn, 0);
        assert_eq!(versions[0].deleted_txn, 0);
        assert_eq!(versions[0].data, legacy.to_vec());
    }

    #[test]
    fn encode_decode_roundtrip() {
        let versions = vec![
            Version { created_txn: 1, deleted_txn: 2, data: b"A".to_vec() },
            Version { created_txn: 2, deleted_txn: 0, data: b"B".to_vec() },
        ];
        let encoded = encode_value(&versions);
        let decoded = decode_value(&encoded);
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0], versions[0]);
        assert_eq!(decoded[1], versions[1]);
    }

    #[test]
    fn insert_then_update_builds_version_chain() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        let rid = db.insert_row(txn, "t", b"v1").unwrap();
        db.commit(txn).unwrap();

        let txn = db.begin().unwrap();
        db.update_row(txn, "t", rid, b"v2").unwrap();
        db.commit(txn).unwrap();

        // Видим только "v2"
        assert_eq!(db.get_row("t", rid).unwrap(), Some(b"v2".to_vec()));

        // Внутри — цепочка из двух версий
        let meta = db.get_table("t").unwrap().unwrap();
        let tree = BTree::open(meta.root);
        let raw = tree.get(&mut db.pool, rid).unwrap().unwrap();
        let versions = decode_value(&raw);
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].data, b"v1");
        assert_ne!(versions[0].deleted_txn, 0);   // v1 помечена удалённой
        assert_eq!(versions[1].data, b"v2");
        assert_eq!(versions[1].deleted_txn, 0);   // v2 жива
    }

    #[test]
    fn delete_marks_version_not_removes() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        let rid = db.insert_row(txn, "t", b"data").unwrap();
        db.commit(txn).unwrap();

        let txn = db.begin().unwrap();
        db.delete_row(txn, "t", rid).unwrap();
        db.commit(txn).unwrap();

        // Не видим (deleted != 0)
        assert_eq!(db.get_row("t", rid).unwrap(), None);

        // Но в B-tree данные остались
        let meta = db.get_table("t").unwrap().unwrap();
        let tree = BTree::open(meta.root);
        let raw = tree.get(&mut db.pool, rid).unwrap().unwrap();
        let versions = decode_value(&raw);
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].data, b"data");
        assert_ne!(versions[0].deleted_txn, 0);
    }

    #[test]
    fn visible_version_respects_snapshot() {
        let versions = vec![
            Version { created_txn: 0, deleted_txn: 5, data: b"v0".to_vec() },
            Version { created_txn: 5, deleted_txn: 0, data: b"v5".to_vec() },
        ];

        let mut snap_before = std::collections::HashSet::new();
        snap_before.insert(0);
        snap_before.insert(1);
        assert_eq!(visible_version(&versions, &snap_before).unwrap().data, b"v0");

        let mut snap_after = std::collections::HashSet::new();
        snap_after.insert(0);
        snap_after.insert(5);
        assert_eq!(visible_version(&versions, &snap_after).unwrap().data, b"v5");
    }

    #[test]
    fn snapshot_isolation_between_txns() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();

        let t1 = db.begin().unwrap();
        db.create_table(t1, "t", &[]).unwrap();
        db.insert_row(t1, "t", b"base").unwrap();
        db.commit(t1).unwrap();

        // Два «параллельных» клиента
        let t_read = db.begin().unwrap();
        let t_write = db.begin().unwrap();

        db.update_row(t_write, "t", 1, b"modified").unwrap();

        // Reader видит старое (снимок на begin), writer — своё новое
        assert_eq!(db.get_row_at(t_read, "t", 1).unwrap(), Some(b"base".to_vec()));
        assert_eq!(db.get_row_at(t_write, "t", 1).unwrap(), Some(b"modified".to_vec()));

        db.commit(t_write).unwrap();

        // Reader всё ещё видит старое (snapshot фиксирован)
        assert_eq!(db.get_row_at(t_read, "t", 1).unwrap(), Some(b"base".to_vec()));

        // Новый txn видит новое
        let t_new = db.begin().unwrap();
        assert_eq!(db.get_row_at(t_new, "t", 1).unwrap(), Some(b"modified".to_vec()));

        db.commit(t_read).unwrap();
        db.commit(t_new).unwrap();
    }

    #[test]
    fn txn_sees_its_own_uncommitted_writes() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();

        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        db.insert_row(txn, "t", b"draft").unwrap();

        // Своё изменение видно до commit
        assert_eq!(db.get_row_at(txn, "t", 1).unwrap(), Some(b"draft".to_vec()));

        // А другой txn — не видит
        let other = db.begin().unwrap();
        assert_eq!(db.get_row_at(other, "t", 1).unwrap(), None);

        db.commit(txn).unwrap();
        db.commit(other).unwrap();
    }

    #[test]
    fn unknown_txn_errors() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        db.commit(txn).unwrap();

        let result = db.get_row_at(999, "t", 1);
        assert!(matches!(result, Err(DatabaseError::TxnNotActive(999))));
    }

    #[test]
    fn write_write_conflict_on_update() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        db.insert_row(txn, "t", b"base").unwrap();
        db.commit(txn).unwrap();

        let t1 = db.begin().unwrap();
        let t2 = db.begin().unwrap();

        // T2 обновляет и коммитит
        db.update_row(t2, "t", 1, b"from_t2").unwrap();
        db.commit(t2).unwrap();

        // T1 пытается обновить ту же строку — должен получить WriteConflict
        let result = db.update_row(t1, "t", 1, b"from_t1");
        assert!(
            matches!(result, Err(DatabaseError::WriteConflict { .. })),
            "expected WriteConflict, got {:?}", result
        );
        db.abort(t1).unwrap();

        // Данные — от T2
        assert_eq!(db.get_row("t", 1).unwrap(), Some(b"from_t2".to_vec()));
    }

    #[test]
    fn write_write_conflict_on_delete() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        db.insert_row(txn, "t", b"data").unwrap();
        db.commit(txn).unwrap();

        let t1 = db.begin().unwrap();
        let t2 = db.begin().unwrap();
        db.update_row(t2, "t", 1, b"modified").unwrap();
        db.commit(t2).unwrap();

        let result = db.delete_row(t1, "t", 1);
        assert!(matches!(result, Err(DatabaseError::WriteConflict { .. })));
        db.abort(t1).unwrap();
    }

    #[test]
    fn no_conflict_sequential() {
        // Последовательные транзакции не конфликтуют
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        db.insert_row(txn, "t", b"v0").unwrap();
        db.commit(txn).unwrap();

        let t1 = db.begin().unwrap();
        db.update_row(t1, "t", 1, b"v1").unwrap();
        db.commit(t1).unwrap();

        let t2 = db.begin().unwrap();
        db.update_row(t2, "t", 1, b"v2").unwrap();
        db.commit(t2).unwrap();

        assert_eq!(db.get_row("t", 1).unwrap(), Some(b"v2".to_vec()));
    }

    #[test]
    fn same_txn_multiple_updates_no_conflict() {
        // Одна и та же транзакция может обновлять многократно
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(txn, "t", &[]).unwrap();
        db.insert_row(txn, "t", b"v0").unwrap();
        db.update_row(txn, "t", 1, b"v1").unwrap();
        db.update_row(txn, "t", 1, b"v2").unwrap();
        db.update_row(txn, "t", 1, b"v3").unwrap();
        db.commit(txn).unwrap();
        assert_eq!(db.get_row("t", 1).unwrap(), Some(b"v3".to_vec()));
    }

    #[test]
    fn column_auto_increment_roundtrip() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(
            txn,
            "users",
            &[
                Column::new_with_auto("id", ColumnType::U64, true),
                Column::new("name", ColumnType::Text),
            ],
        )
        .unwrap();
        db.commit(txn).unwrap();

        let t = db.get_table("users").unwrap().unwrap();
        assert!(t.columns[0].auto_increment);
        assert!(!t.columns[1].auto_increment);
    }

    #[test]
    fn auto_increment_persists_across_reopen() {
        let (_dir, data, wal) = setup();
        {
            let mut db = Database::open(&data, &wal).unwrap();
            let txn = db.begin().unwrap();
            db.create_table(
                txn,
                "t",
                &[Column::new_with_auto("id", ColumnType::U64, true)],
            )
            .unwrap();
            db.commit(txn).unwrap();
            db.flush().unwrap();
        }
        let mut db = Database::open(&data, &wal).unwrap();
        let t = db.get_table("t").unwrap().unwrap();
        assert!(t.columns[0].auto_increment);
    }

    #[test]
    fn legacy_table_meta_decodes_without_auto_section() {
        // Эмулируем СТАРЫЙ формат: encode без auto-секции, обрезав хвост.
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let txn = db.begin().unwrap();
        db.create_table(
            txn,
            "old",
            &[Column::new("a", ColumnType::U64), Column::new("b", ColumnType::Text)],
        )
        .unwrap();
        db.commit(txn).unwrap();
        let meta = db.get_table("old").unwrap().unwrap();

        let full = meta.encode().unwrap();
        // Старый формат = без (ncols+7)/8 байт в конце
        let trim = (meta.columns.len() + 7) / 8;
        let legacy = &full[..full.len() - trim];
        let decoded = TableMeta::decode(meta.id, legacy).unwrap();
        assert_eq!(decoded.columns.len(), 2);
        assert!(!decoded.columns[0].auto_increment);
        assert!(!decoded.columns[1].auto_increment);
    }

}