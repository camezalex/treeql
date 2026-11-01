use crate::page::{Page, PageError, PageId, PAGE_SIZE};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum PagerError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("page: {0}")]
    Page(#[from] PageError),
    #[error("page {0} not found")]
    NotFound(PageId),
}

pub struct FilePager {
    file: File,
    num_pages: PageId,
}

impl FilePager {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PagerError> {
        let file = OpenOptions::new().read(true).write(true).create(true).open(path)?;
        let len = file.metadata()?.len();
        let num_pages = len / PAGE_SIZE as u64;
        if len % PAGE_SIZE as u64 != 0 {
            // Обрезаем «хвост» от неполной записи при предыдущем краше.
            // Это допустимо: гарантия — только до последнего flush().
            file.set_len(num_pages * PAGE_SIZE as u64)?;
        }
        Ok(Self { file, num_pages })
    }

    pub fn num_pages(&self) -> PageId { self.num_pages }

    pub fn read_page(&mut self, id: PageId) -> Result<Page, PagerError> {
        if id >= self.num_pages { return Err(PagerError::NotFound(id)); }
        self.file.seek(SeekFrom::Start(id * PAGE_SIZE as u64))?;
        let mut buf = [0u8; PAGE_SIZE];
        self.file.read_exact(&mut buf)?;
        Ok(Page::from_bytes(id, buf)?)
    }

    pub fn write_page(&mut self, page: &Page) -> Result<(), PagerError> {
        if page.id() >= self.num_pages { return Err(PagerError::NotFound(page.id())); }
        self.file.seek(SeekFrom::Start(page.id() * PAGE_SIZE as u64))?;
        self.file.write_all(&page.to_bytes())?;
        Ok(())
    }

    pub fn allocate_page(&mut self) -> Result<PageId, PagerError> {
        let id = self.num_pages;
        let page = Page::new(id);
        self.file.seek(SeekFrom::Start(id * PAGE_SIZE as u64))?;
        self.file.write_all(&page.to_bytes())?;
        self.file.set_len((id + 1) * PAGE_SIZE as u64)?;
        self.num_pages += 1;
        Ok(id)
    }

    /// fsync — обязательная точка durability.
    pub fn flush(&mut self) -> Result<(), PagerError> {
        self.file.sync_data()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_read_after_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        {
            let mut p = FilePager::open(&path).unwrap();
            let id = p.allocate_page().unwrap();
            let mut page = p.read_page(id).unwrap();
            page.payload_mut()[..4].copy_from_slice(b"test");
            p.write_page(&page).unwrap();
            p.flush().unwrap();
        }
        let mut p = FilePager::open(&path).unwrap();
        assert_eq!(p.num_pages(), 1);
        let page = p.read_page(0).unwrap();
        assert_eq!(&page.payload()[..4], b"test");
    }

    #[test]
    fn crash_without_flush_loses_writes_but_stays_consistent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db");
        {
            let mut p = FilePager::open(&path).unwrap();
            let id = p.allocate_page().unwrap();
            let mut page = p.read_page(id).unwrap();
            page.payload_mut()[..4].copy_from_slice(b"GOOD");
            p.write_page(&page).unwrap();
            p.flush().unwrap();               // коммит

            page.payload_mut()[..4].copy_from_slice(b"LOST");
            p.write_page(&page).unwrap();
            // flush() не вызываем — эмулируем kill -9
        }
        let mut p = FilePager::open(&path).unwrap();
        let page = p.read_page(0).unwrap();
        // либо "GOOD" (write потерян), либо "LOST" (дошло до диска ОС) —
        // но НЕ порча. Checksum гарантирует целостность.
        let tag = &page.payload()[..4];
        assert!(tag == b"GOOD" || tag == b"LOST",
            "unexpected content after crash: {:?}", tag);
    }
}