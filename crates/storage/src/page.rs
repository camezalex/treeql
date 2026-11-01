use crc32fast::hash as crc32;

pub const PAGE_SIZE: usize = 4096;
pub const HEADER_SIZE: usize = 32;
pub type PageId = u64;

const MAGIC: u32 = 0xDBA5_E000;
const VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error("bad magic: 0x{0:08X}")]
    BadMagic(u32),
    #[error("unsupported page version: {0}")]
    BadVersion(u32),
    #[error("page id mismatch: header={header}, expected={expected}")]
    IdMismatch { header: PageId, expected: PageId },
    #[error("checksum mismatch: stored=0x{stored:08X}, computed=0x{computed:08X}")]
    ChecksumMismatch { stored: u32, computed: u32 },
}

#[derive(Clone)]
pub struct Page {
    id: PageId,
    buf: [u8; PAGE_SIZE],
}

impl Page {
    pub fn new(id: PageId) -> Self {
        let mut buf = [0u8; PAGE_SIZE];
        buf[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        buf[4..8].copy_from_slice(&VERSION.to_le_bytes());
        buf[8..16].copy_from_slice(&id.to_le_bytes());
        // lsn = 0, checksum заполнится при сериализации
        Self { id, buf }
    }

    pub fn id(&self) -> PageId { self.id }
    pub fn lsn(&self) -> u64 { u64::from_le_bytes(self.buf[16..24].try_into().unwrap()) }
    pub fn set_lsn(&mut self, lsn: u64) { self.buf[16..24].copy_from_slice(&lsn.to_le_bytes()); }

    pub fn payload(&self) -> &[u8] { &self.buf[HEADER_SIZE..] }
    pub fn payload_mut(&mut self) -> &mut [u8] { &mut self.buf[HEADER_SIZE..] }

    /// Сериализует страницу с пересчётом checksum.
    pub fn to_bytes(&self) -> [u8; PAGE_SIZE] {
        let mut out = self.buf;
        out[24..28].fill(0);                      // обнуляем перед хешем
        let sum = crc32(&out);
        out[24..28].copy_from_slice(&sum.to_le_bytes());
        out
    }

    /// Десериализует с полной валидацией.
    pub fn from_bytes(expected_id: PageId, bytes: [u8; PAGE_SIZE]) -> Result<Self, PageError> {
        let magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        if magic != MAGIC { return Err(PageError::BadMagic(magic)); }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if version != VERSION { return Err(PageError::BadVersion(version)); }
        let stored_id = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        if stored_id != expected_id {
            return Err(PageError::IdMismatch { header: stored_id, expected: expected_id });
        }
        let stored = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let mut check = bytes;
        check[24..28].fill(0);
        let computed = crc32(&check);
        if stored != computed {
            return Err(PageError::ChecksumMismatch { stored, computed });
        }
        Ok(Self { id: expected_id, buf: bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut p = Page::new(7);
        p.payload_mut()[..5].copy_from_slice(b"hello");
        let bytes = p.to_bytes();
        let q = Page::from_bytes(7, bytes).unwrap();
        assert_eq!(&q.payload()[..5], b"hello");
    }

    #[test]
    fn detects_bitflip() {
        let p = Page::new(1);
        let mut bytes = p.to_bytes();
        bytes[100] ^= 0xFF;                       // имитируем битый сектор
        assert!(matches!(
            Page::from_bytes(1, bytes),
            Err(PageError::ChecksumMismatch { .. })
        ));
    }
}