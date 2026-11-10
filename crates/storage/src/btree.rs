//! B+ tree: ключ u64 → значение Vec<u8>, поверх BufferPool.
//!
//! Layout страницы (payload 4064 байта):
//!   [0]      kind: 0=leaf, 1=internal
//!   [2..4]   num_keys: u16
//!   [4..12]  next: u64  (leaf: следующий лист или NIL; internal: rightmost child)
//!   [12..]   entries
//!
//! Leaf entry:     key:u64, val_len:u16, value:bytes  (10 + len)
//! Internal entry: key:u64, child:u64                 (16)
//!
//! Инвариант internal: entries[i] = (k_i, c_i) означает
//!   c_i содержит ключи в [k_{i-1}, k_i),  next содержит ключи >= k_{n-1}.

use crate::buffer_pool::{BufferPool, BufferPoolError};
use crate::page::{PageId, HEADER_SIZE, PAGE_SIZE};
use crate::wal::TxnId;

const PAYLOAD_SIZE: usize = PAGE_SIZE - HEADER_SIZE;
const NODE_HEADER: usize = 12;
const LEAF: u8 = 0;
const INTERNAL: u8 = 1;
const NIL: u64 = u64::MAX;

pub const MAX_VALUE_SIZE: usize = 2000;

#[derive(Debug, thiserror::Error)]
pub enum BTreeError {
    #[error("buffer pool: {0}")]
    Pool(#[from] BufferPoolError),
    #[error("value too large: {0} > {1}")]
    ValueTooLarge(usize, usize),
    #[error("corrupt node at page {0}")]
    CorruptNode(PageId),
}

#[derive(Clone)]
struct LeafEntry {
    key: u64,
    value: Vec<u8>,
}

#[derive(Clone)]
struct InternalEntry {
    key: u64,
    child: u64,
}

#[derive(Clone)]
enum Node {
    Leaf { entries: Vec<LeafEntry>, next: Option<u64> },
    Internal { entries: Vec<InternalEntry>, next: u64 },
}

fn node_size(node: &Node) -> usize {
    match node {
        Node::Leaf { entries, .. } => {
            NODE_HEADER + entries.iter().map(|e| 10 + e.value.len()).sum::<usize>()
        }
        Node::Internal { entries, .. } => NODE_HEADER + entries.len() * 16,
    }
}

fn write_node(
    pool: &mut BufferPool,
    txn: TxnId,
    page_id: PageId,
    node: &Node,
) -> Result<(), BTreeError> {
    let mut buf = [0u8; PAYLOAD_SIZE];
    let mut pos = NODE_HEADER;
    match node {
        Node::Leaf { entries, next } => {
            buf[0] = LEAF;
            buf[2..4].copy_from_slice(&(entries.len() as u16).to_le_bytes());
            buf[4..12].copy_from_slice(&next.unwrap_or(NIL).to_le_bytes());
            for e in entries {
                buf[pos..pos + 8].copy_from_slice(&e.key.to_le_bytes());
                buf[pos + 8..pos + 10].copy_from_slice(&(e.value.len() as u16).to_le_bytes());
                buf[pos + 10..pos + 10 + e.value.len()].copy_from_slice(&e.value);
                pos += 10 + e.value.len();
            }
        }
        Node::Internal { entries, next } => {
            buf[0] = INTERNAL;
            buf[2..4].copy_from_slice(&(entries.len() as u16).to_le_bytes());
            buf[4..12].copy_from_slice(&next.to_le_bytes());
            for e in entries {
                buf[pos..pos + 8].copy_from_slice(&e.key.to_le_bytes());
                buf[pos + 8..pos + 16].copy_from_slice(&e.child.to_le_bytes());
                pos += 16;
            }
        }
    }
    pool.update(txn, page_id, 0, &buf)?;
    Ok(())
}

fn read_node(pool: &mut BufferPool, page_id: PageId) -> Result<Node, BTreeError> {
    let fid = pool.fetch(page_id)?;
    let payload = pool.frame(fid).payload().to_vec();
    pool.release(fid, false);

    let kind = payload[0];
    let num_keys = u16::from_le_bytes(payload[2..4].try_into().unwrap()) as usize;
    let next_raw = u64::from_le_bytes(payload[4..12].try_into().unwrap());
    let mut pos = NODE_HEADER;

    match kind {
        LEAF => {
            let mut entries = Vec::with_capacity(num_keys);
            for _ in 0..num_keys {
                if pos + 10 > payload.len() {
                    return Err(BTreeError::CorruptNode(page_id));
                }
                let key = u64::from_le_bytes(payload[pos..pos + 8].try_into().unwrap());
                let vlen = u16::from_le_bytes(payload[pos + 8..pos + 10].try_into().unwrap()) as usize;
                if pos + 10 + vlen > payload.len() {
                    return Err(BTreeError::CorruptNode(page_id));
                }
                let value = payload[pos + 10..pos + 10 + vlen].to_vec();
                entries.push(LeafEntry { key, value });
                pos += 10 + vlen;
            }
            let next = if next_raw == NIL { None } else { Some(next_raw) };
            Ok(Node::Leaf { entries, next })
        }
        INTERNAL => {
            let mut entries = Vec::with_capacity(num_keys);
            for _ in 0..num_keys {
                if pos + 16 > payload.len() {
                    return Err(BTreeError::CorruptNode(page_id));
                }
                let key = u64::from_le_bytes(payload[pos..pos + 8].try_into().unwrap());
                let child = u64::from_le_bytes(payload[pos + 8..pos + 16].try_into().unwrap());
                entries.push(InternalEntry { key, child });
                pos += 16;
            }
            Ok(Node::Internal { entries, next: next_raw })
        }
        _ => Err(BTreeError::CorruptNode(page_id)),
    }
}

pub struct BTree {
    root: PageId,
}

impl BTree {
    pub fn create(pool: &mut BufferPool, txn: TxnId) -> Result<Self, BTreeError> {
        let root = pool.allocate_page()?;
        write_node(pool, txn, root, &Node::Leaf { entries: vec![], next: None })?;
        Ok(Self { root })
    }

    pub fn open(root: PageId) -> Self {
        Self { root }
    }

    pub fn root(&self) -> PageId {
        self.root
    }

    pub fn insert(
        &mut self,
        pool: &mut BufferPool,
        txn: TxnId,
        key: u64,
        value: &[u8],
    ) -> Result<(), BTreeError> {
        if value.len() > MAX_VALUE_SIZE {
            return Err(BTreeError::ValueTooLarge(value.len(), MAX_VALUE_SIZE));
        }
        if let Some((sep, right_id)) = self.insert_rec(pool, txn, self.root, key, value)? {
            let new_root = pool.allocate_page()?;
            let node = Node::Internal {
                entries: vec![InternalEntry { key: sep, child: self.root }],
                next: right_id,
            };
            write_node(pool, txn, new_root, &node)?;
            self.root = new_root;
        }
        Ok(())
    }

    fn insert_rec(
        &self,
        pool: &mut BufferPool,
        txn: TxnId,
        node_id: PageId,
        key: u64,
        value: &[u8],
    ) -> Result<Option<(u64, PageId)>, BTreeError> {
        let node = read_node(pool, node_id)?;
        match node {
            Node::Leaf { mut entries, next } => {
                match entries.binary_search_by_key(&key, |e| e.key) {
                    Ok(i) => entries[i].value = value.to_vec(),
                    Err(i) => entries.insert(i, LeafEntry { key, value: value.to_vec() }),
                }
                let node = Node::Leaf { entries, next };
                if node_size(&node) > PAYLOAD_SIZE {
                    let right_id = pool.allocate_page()?;
                    let (left, sep, right) = split_leaf(node, right_id);
                    write_node(pool, txn, node_id, &left)?;
                    write_node(pool, txn, right_id, &right)?;
                    Ok(Some((sep, right_id)))
                } else {
                    write_node(pool, txn, node_id, &node)?;
                    Ok(None)
                }
            }
            Node::Internal { mut entries, next } => {
                let child_idx = entries.iter().position(|e| key < e.key).unwrap_or(entries.len());
                let child_id = if child_idx < entries.len() {
                    entries[child_idx].child
                } else {
                    next
                };

                let split = self.insert_rec(pool, txn, child_id, key, value)?;
                let (sep, right_id) = match split {
                    None => return Ok(None),
                    Some(s) => s,
                };

                let mut new_next = next;
                if child_idx < entries.len() {
                    let old_key = entries[child_idx].key;
                    entries[child_idx].key = sep;
                    entries.insert(child_idx + 1, InternalEntry { key: old_key, child: right_id });
                } else {
                    entries.push(InternalEntry { key: sep, child: child_id });
                    new_next = right_id;
                }

                let node = Node::Internal { entries, next: new_next };
                if node_size(&node) > PAYLOAD_SIZE {
                    let right_id2 = pool.allocate_page()?;
                    let (left, mid_key, right) = split_internal(node);
                    write_node(pool, txn, node_id, &left)?;
                    write_node(pool, txn, right_id2, &right)?;
                    Ok(Some((mid_key, right_id2)))
                } else {
                    write_node(pool, txn, node_id, &node)?;
                    Ok(None)
                }
            }
        }
    }

    pub fn get(&self, pool: &mut BufferPool, key: u64) -> Result<Option<Vec<u8>>, BTreeError> {
        let mut current = self.root;
        loop {
            match read_node(pool, current)? {
                Node::Leaf { entries, .. } => {
                    return Ok(entries.into_iter().find(|e| e.key == key).map(|e| e.value));
                }
                Node::Internal { entries, next } => {
                    current = match entries.iter().find(|e| key < e.key) {
                        Some(e) => e.child,
                        None => next,
                    };
                }
            }
        }
    }

    pub fn scan(&self, pool: &mut BufferPool) -> Result<Vec<(u64, Vec<u8>)>, BTreeError> {
        let mut current = self.root;
        loop {
            match read_node(pool, current)? {
                Node::Leaf { .. } => break,
                Node::Internal { entries, next } => {
                    current = match entries.first() {
                        Some(e) => e.child,
                        None => next,
                    };
                }
            }
        }
        let mut out = Vec::new();
        loop {
            match read_node(pool, current)? {
                Node::Leaf { entries, next } => {
                    for e in entries {
                        out.push((e.key, e.value));
                    }
                    match next {
                        Some(n) => current = n,
                        None => break,
                    }
                }
                Node::Internal { .. } => return Err(BTreeError::CorruptNode(current)),
            }
        }
        Ok(out)
    }

    /// Обход листьев в диапазоне [start, end] включительно.
    /// `end = None` — до конца дерева.
    pub fn scan_range(
        &self,
        pool: &mut BufferPool,
        start: u64,
        end: Option<u64>,
    ) -> Result<Vec<(u64, Vec<u8>)>, BTreeError> {
        if let Some(e) = end {
            if start > e {
                return Ok(Vec::new());
            }
        }

        // 1. Найти стартовый лист: самый левый, где может быть start
        let mut current = self.root;
        loop {
            match read_node(pool, current)? {
                Node::Leaf { .. } => break,
                Node::Internal { entries, next } => {
                    current = match entries.iter().find(|e| start < e.key) {
                        Some(e) => e.child,
                        None => next,
                    };
                }
            }
        }

        // 2. Идти по next, собирая ключи в диапазоне
        let mut out = Vec::new();
        loop {
            match read_node(pool, current)? {
                Node::Leaf { entries, next } => {
                    for e in entries {
                        if e.key < start {
                            continue;
                        }
                        if let Some(hi) = end {
                            if e.key > hi {
                                return Ok(out);   // вышли за верхнюю границу
                            }
                        }
                        out.push((e.key, e.value));
                    }
                    match next {
                        Some(n) => current = n,
                        None => return Ok(out),
                    }
                }
                Node::Internal { .. } => return Err(BTreeError::CorruptNode(current)),
            }
        }
    }

    pub fn delete(
        &mut self,
        pool: &mut BufferPool,
        txn: TxnId,
        key: u64,
    ) -> Result<bool, BTreeError> {
        self.delete_rec(pool, txn, self.root, key)
    }

    fn delete_rec(
        &self,
        pool: &mut BufferPool,
        txn: TxnId,
        node_id: PageId,
        key: u64,
    ) -> Result<bool, BTreeError> {
        let node = read_node(pool, node_id)?;
        match node {
            Node::Leaf { mut entries, next } => {
                match entries.binary_search_by_key(&key, |e| e.key) {
                    Ok(i) => {
                        entries.remove(i);
                        // TODO: rebalance — сейчас лист может оставаться полупустым.
                        // Поиск и scan работают корректно, но дерево со временем
                        // деградирует. Полная балансировка — отдельная задача.
                        let node = Node::Leaf { entries, next };
                        write_node(pool, txn, node_id, &node)?;
                        Ok(true)
                    }
                    Err(_) => Ok(false),
                }
            }
            Node::Internal { entries, next } => {
                let child_id = match entries.iter().find(|e| key < e.key) {
                    Some(e) => e.child,
                    None => next,
                };
                self.delete_rec(pool, txn, child_id, key)
            }
        }
    }
}

fn split_leaf(node: Node, right_id: PageId) -> (Node, u64, Node) {
    let Node::Leaf { entries, next } = node else { unreachable!() };
    let mid = entries.len() / 2;
    let left_entries: Vec<_> = entries[..mid].to_vec();
    let right_entries: Vec<_> = entries[mid..].to_vec();
    let sep = right_entries[0].key;
    let left = Node::Leaf { entries: left_entries, next: Some(right_id) };
    let right = Node::Leaf { entries: right_entries, next };
    (left, sep, right)
}

fn split_internal(node: Node) -> (Node, u64, Node) {
    let Node::Internal { entries, next } = node else { unreachable!() };
    let mid = entries.len() / 2;
    let mid_entry = entries[mid].clone();
    let left_entries: Vec<_> = entries[..mid].to_vec();
    let right_entries: Vec<_> = entries[mid + 1..].to_vec();
    let left = Node::Internal { entries: left_entries, next: mid_entry.child };
    let right = Node::Internal { entries: right_entries, next };
    (left, mid_entry.key, right)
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
    fn insert_and_get() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        tree.insert(&mut pool, 1, 42, b"hello").unwrap();
        tree.insert(&mut pool, 1, 7, b"seven").unwrap();
        pool.commit_txn(1).unwrap();

        pool.begin_txn(2).unwrap();
        assert_eq!(tree.get(&mut pool, 42).unwrap(), Some(b"hello".to_vec()));
        assert_eq!(tree.get(&mut pool, 7).unwrap(), Some(b"seven".to_vec()));
        assert_eq!(tree.get(&mut pool, 99).unwrap(), None);
        pool.commit_txn(2).unwrap();
    }

    #[test]
    fn update_existing_key() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        tree.insert(&mut pool, 1, 42, b"old").unwrap();
        tree.insert(&mut pool, 1, 42, b"new").unwrap();
        pool.commit_txn(1).unwrap();

        pool.begin_txn(2).unwrap();
        assert_eq!(tree.get(&mut pool, 42).unwrap(), Some(b"new".to_vec()));
        pool.commit_txn(2).unwrap();
    }

    #[test]
    fn overflow_causes_split() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        let big = vec![0xAB; 1000];
        for i in 0..10 {
            tree.insert(&mut pool, 1, i, &big).unwrap();
        }
        pool.commit_txn(1).unwrap();

        pool.begin_txn(2).unwrap();
        for i in 0..10 {
            let got = tree.get(&mut pool, i).unwrap();
            assert_eq!(got.unwrap().len(), 1000);
        }
        pool.commit_txn(2).unwrap();
    }

    #[test]
    fn scan_returns_sorted() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        for i in [5u64, 3, 8, 1, 9, 2] {
            tree.insert(&mut pool, 1, i, format!("v{}", i).as_bytes()).unwrap();
        }
        pool.commit_txn(1).unwrap();

        pool.begin_txn(2).unwrap();
        let all = tree.scan(&mut pool).unwrap();
        let keys: Vec<u64> = all.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![1, 2, 3, 5, 8, 9]);
        pool.commit_txn(2).unwrap();
    }

    #[test]
    fn persists_across_reopen() {
        let (_dir, data, wal) = setup();
        let root;
        {
            let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
            pool.begin_txn(1).unwrap();
            let mut tree = BTree::create(&mut pool, 1).unwrap();
            root = tree.root();
            for i in 0..100u64 {
                tree.insert(&mut pool, 1, i, format!("val{}", i).as_bytes()).unwrap();
            }
            pool.commit_txn(1).unwrap();
            pool.flush_all().unwrap();
        }
        {
            let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
            let tree = BTree::open(root);
            pool.begin_txn(2).unwrap();
            for i in 0..100u64 {
                let got = tree.get(&mut pool, i).unwrap();
                assert_eq!(got, Some(format!("val{}", i).into_bytes()));
            }
            pool.commit_txn(2).unwrap();
        }
    }
        #[test]
    fn delete_existing_returns_true() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        tree.insert(&mut pool, 1, 42, b"hello").unwrap();
        assert!(tree.delete(&mut pool, 1, 42).unwrap());
        assert_eq!(tree.get(&mut pool, 42).unwrap(), None);
        pool.commit_txn(1).unwrap();
    }

    #[test]
    fn delete_missing_returns_false() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        tree.insert(&mut pool, 1, 42, b"hello").unwrap();
        assert!(!tree.delete(&mut pool, 1, 999).unwrap());
        assert_eq!(tree.get(&mut pool, 42).unwrap(), Some(b"hello".to_vec()));
        pool.commit_txn(1).unwrap();
    }

    #[test]
    fn delete_keeps_others() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        for k in [3u64, 7, 11, 15] {
            tree.insert(&mut pool, 1, k, b"x").unwrap();
        }
        assert!(tree.delete(&mut pool, 1, 7).unwrap());
        assert!(tree.delete(&mut pool, 1, 15).unwrap());

        let keys: Vec<u64> = tree.scan(&mut pool).unwrap().iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![3, 11]);
        pool.commit_txn(1).unwrap();
    }

    #[test]
    fn delete_all_leaves_empty() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        for k in 0..50u64 {
            tree.insert(&mut pool, 1, k, b"v").unwrap();
        }
        for k in 0..50u64 {
            assert!(tree.delete(&mut pool, 1, k).unwrap());
        }
        assert!(tree.scan(&mut pool).unwrap().is_empty());
        pool.commit_txn(1).unwrap();
    }

    #[test]
    fn delete_persists_across_reopen() {
        let (_dir, data, wal) = setup();
        let root;
        {
            let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
            pool.begin_txn(1).unwrap();
            let mut tree = BTree::create(&mut pool, 1).unwrap();
            root = tree.root();
            for k in 0..10u64 {
                tree.insert(&mut pool, 1, k, b"v").unwrap();
            }
            tree.delete(&mut pool, 1, 5).unwrap();
            pool.commit_txn(1).unwrap();
            pool.flush_all().unwrap();
        }
        {
            let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
            let tree = BTree::open(root);
            pool.begin_txn(2).unwrap();
            assert_eq!(tree.get(&mut pool, 5).unwrap(), None);
            assert_eq!(tree.get(&mut pool, 4).unwrap(), Some(b"v".to_vec()));
            pool.commit_txn(2).unwrap();
        }
    }

    #[test]
    fn scan_range_inclusive() {
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        for k in [1u64, 3, 5, 7, 9, 11, 13, 15] {
            tree.insert(&mut pool, 1, k, format!("v{}", k).as_bytes()).unwrap();
        }
        pool.commit_txn(1).unwrap();

        pool.begin_txn(2).unwrap();
        let r = tree.scan_range(&mut pool, 5, Some(11)).unwrap();
        let keys: Vec<u64> = r.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![5, 7, 9, 11]);

        let r = tree.scan_range(&mut pool, 5, None).unwrap();
        let keys: Vec<u64> = r.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![5, 7, 9, 11, 13, 15]);

        let r = tree.scan_range(&mut pool, 0, Some(3)).unwrap();
        let keys: Vec<u64> = r.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![1, 3]);

        // Пустой диапазон
        let r = tree.scan_range(&mut pool, 100, Some(200)).unwrap();
        assert!(r.is_empty());

        let r = tree.scan_range(&mut pool, 10, Some(5)).unwrap();
        assert!(r.is_empty());

        pool.commit_txn(2).unwrap();
    }

    #[test]
    fn scan_range_across_leaves() {
        // Проверка, что scan_range пересекает несколько листьев
        let (_dir, data, wal) = setup();
        let mut pool = BufferPool::open(&data, &wal, 1024).unwrap();
        pool.begin_txn(1).unwrap();
        let mut tree = BTree::create(&mut pool, 1).unwrap();
        let big = vec![0xAB; 1000];   // большой value → много листьев
        for k in 0..50u64 {
            tree.insert(&mut pool, 1, k, &big).unwrap();
        }
        pool.commit_txn(1).unwrap();

        pool.begin_txn(2).unwrap();
        let r = tree.scan_range(&mut pool, 20, Some(30)).unwrap();
        let keys: Vec<u64> = r.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, (20..=30).collect::<Vec<u64>>());

        let r = tree.scan_range(&mut pool, 45, None).unwrap();
        assert_eq!(r.len(), 5);

        pool.commit_txn(2).unwrap();
    }
}