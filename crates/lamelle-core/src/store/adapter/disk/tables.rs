//! Parsed tables kept beside the objects they were built from: a table is an object of the tier
//! of its own, whose key holds its name and the key of the object. So it counts in the budget, is
//! evicted, is recorded for the next process (`keep`) and is out of reach of a tier without the
//! directory's lock as any object is; another version of the object has other tables.
//!
//! A table is trusted less than an object's bytes: its size and a checksum of its bytes come
//! before them, and one that does not fit them is not given.

use std::{
    hash::{DefaultHasher, Hasher},
    sync::Arc,
};

use bytes::{BufMut, Bytes, BytesMut};

use super::mirror::{Mirror, read_lock};
use crate::core::cursor::wide;

/// The name of the store of the tables, in their keys: no back-end has it (`scheme://bucket`).
const TABLES: &str = "tables";

/// The size of a table's file, which is sparse: the longest table kept, with its header.
const TABLE_FILE: u64 = 4 << 20;

/// The length of a table and the checksum of its bytes, both little-endian.
const HEADER: u64 = 16;

/// The checksum of a table's bytes. A process built with another standard library may compute
/// another one: the table is then built again.
fn checksum(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

impl Mirror {
    /// The object of the tier that holds the table `name` of this one.
    fn table_mirror(&self, name: &str) -> Option<Arc<Mirror>> {
        let key = format!("{name} {}", self.key);
        self.disk.object(TABLES, &key, TABLE_FILE, "")
    }

    /// The table kept under `name`: whole and with its checksum, or none. It may wait for the
    /// disk.
    pub(super) fn table(&self, name: &str) -> Option<Bytes> {
        let m = self.table_mirror(name)?;
        let header = m.read_with(&(0..HEADER), false).ok().flatten()?;
        let (len, sum) = header.split_first_chunk::<8>()?;
        // the length is checked before anything of its size is allocated
        let end = HEADER.checked_add(u64::from_le_bytes(*len))?;
        if end > TABLE_FILE {
            return None;
        }
        let bytes = m.read(&(HEADER..end))?;
        (checksum(&bytes).to_le_bytes() == *sum).then_some(bytes)
    }

    /// Keeps the bytes `table` makes as the table `name`, in place of what is kept under it. One
    /// past the size of a table's file is not kept.
    pub(super) fn keep_table(&self, name: &str, table: &dyn Fn() -> Bytes) {
        let Some(m) = self.table_mirror(name) else {
            return;
        };
        let bytes = table();
        let len = wide(bytes.len());
        if len > TABLE_FILE - HEADER {
            return;
        }
        // bytes listed already are not written again: those of the table before go first
        if read_lock(&m.have).bytes() > 0 {
            m.clear();
        }
        let mut whole = BytesMut::with_capacity(bytes.len() + 16);
        whole.put_u64_le(len);
        whole.put_u64_le(checksum(&bytes));
        whole.put_slice(&bytes);
        m.write(0, &whole.freeze());
    }
}

#[cfg(test)]
mod tests;
