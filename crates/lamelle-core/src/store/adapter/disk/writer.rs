//! The disk writer: one thread per disk tier writing the bytes fetches hand it, in order, so a
//! fetch never waits for the disk. When the disk is behind by more than [`MAX_UNWRITTEN`], the
//! bytes fetched are not kept.

use std::{
    sync::{
        Arc, Mutex,
        atomic::Ordering,
        mpsc::{Sender, channel},
    },
    thread::JoinHandle,
};

use bytes::Bytes;

use super::mirror::{Mirror, write_lock};
#[cfg(test)]
use super::tier::Ending;
use crate::core::sync::lock;

/// Most bytes waiting for the disk: past it, the bytes fetched are not kept.
pub(super) const MAX_UNWRITTEN: u64 = 256 << 20;

/// What a write waiting for the disk takes besides its bytes, more or less: counted with them, so
/// that many small writes are bounded as a few large ones are.
pub(super) const WRITE_COST: u64 = 256;

/// Bytes for the disk: (object, offset, number of the write in the object, bytes).
pub(super) type Write = (Arc<Mirror>, u64, u64, Bytes);

/// Starts the disk writer. It ends once its sender is dropped and the writes queued are done;
/// `None` when the thread cannot start (every write is then made by its fetch). The thread holds
/// `writing` from a write until it dropped the mirror written, which may be the last reference to
/// the tier. A test gives the thread an [`Ending`] to hold.
pub(super) fn spawn(
    writing: Arc<Mutex<()>>,
    #[cfg(test)] ending: Ending,
) -> Option<(Sender<Write>, JoinHandle<()>)> {
    let (tx, rx) = channel::<Write>();
    let handle = std::thread::Builder::new()
        .name("lamelle-disk-write".into())
        .spawn(move || {
            #[cfg(test)]
            let _ending = ending;
            for (m, offset, seq, data) in rx {
                let _writing = lock(&writing);
                #[cfg(test)]
                if m.disk.faults.writer_dead.load(Ordering::Relaxed) {
                    // killed: the bytes never reach the disk, and nothing else happens
                    continue;
                }
                m.write_out(offset, seq, &data);
                drop(m);
            }
        })
        .ok()?;
    Some((tx, handle))
}

impl Mirror {
    /// On the disk writer: writes bytes handed to it, then lets reads take them from disk.
    pub(super) fn write_out(&self, offset: u64, seq: u64, data: &Bytes) {
        // No `file_io` here. A fetch must not wait for this pwrite, and an eviction of one
        // object must not stall the writer for every other object (this thread is the only
        // writer). Bytes written after an eviction are unlisted: `write` cannot add a span
        // while `clear` holds `file_io`, and a span listed earlier was cleared with the rest.
        #[cfg(test)]
        if let Some(hook) = lock(&self.disk.faults.during_pwrite).take() {
            hook();
        }
        let wrote = self.write_file(data, offset);
        if wrote.is_err() {
            // unlisted: the bytes are fetched again
            let mut have = write_lock(&self.have);
            // `write` cut the bytes to end inside the object: no overflow
            let hole = offset..offset + data.len() as u64;
            let left = have.without(std::slice::from_ref(&hole));
            self.disk
                .total
                .fetch_sub(have.bytes() - left.bytes(), Ordering::Relaxed);
            *have = left;
            // with its span: a write of these bytes in between would take this run for one still
            // to be written
            self.forget(offset, seq);
        }
        #[cfg(test)]
        if let Some(hook) = lock(&self.disk.faults.after_pwrite).take() {
            hook(self);
        }
        self.forget(offset, seq);
        self.disk
            .unwritten
            .fetch_sub(data.len() as u64 + WRITE_COST, Ordering::Relaxed);
        if let Err(e) = wrote {
            self.disk.write_failed(&e);
        }
    }

    /// Drops the bytes write `seq` kept in memory for the reads. Only that write's: a run listed
    /// at the offset since (after an eviction) is not on disk yet, even when it holds the same
    /// bytes, at the same address.
    fn forget(&self, offset: u64, seq: u64) {
        let mut unwritten = lock(&self.unwritten);
        if unwritten.get(&offset).is_some_and(|&(s, _)| s == seq) {
            unwritten.remove(&offset);
        }
    }
}
