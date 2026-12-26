//! The disk tier as the store logic sees it ([`DiskTier`], [`DiskObject`]): reads of bytes only
//! on disk run on the blocking threads of the store's runtime, so that the request threads never
//! wait for the disk.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use tokio::runtime::Handle;

use super::{mirror::Mirror, tier::Disk};
use crate::{
    core::io::{BoxFut, Version},
    store::{Claimed, DiskObject, DiskStats, DiskTier, OnDisk},
};

/// A disk tier and the runtime its blocking reads run on.
pub(crate) struct OnRuntime {
    disk: Arc<Disk>,
    rt: Handle,
}

impl OnRuntime {
    pub(crate) fn new(disk: Arc<Disk>, rt: Handle) -> OnRuntime {
        OnRuntime { disk, rt }
    }
}

/// The engine and its slides are gone: what they read is recorded (`keep`) before the drop
/// returns.
impl Drop for OnRuntime {
    fn drop(&mut self) {
        self.disk.finish();
    }
}

/// One object's copy, and the runtime its blocking reads run on.
struct Object {
    mirror: Arc<Mirror>,
    rt: Handle,
}

impl DiskTier for OnRuntime {
    fn object(
        &self,
        backend: &str,
        key: &str,
        len: u64,
        version: &Version,
    ) -> Option<Arc<dyn DiskObject>> {
        // an object is named by its version's entity tag: another size or tag is
        // another object
        let Version::Object { etag, .. } = version else {
            return None;
        };
        let mirror = self.disk.object(backend, key, len, etag)?;
        Some(Arc::new(Object {
            mirror,
            rt: self.rt.clone(),
        }))
    }

    fn stats(&self) -> DiskStats {
        self.disk.stats()
    }
}

impl DiskObject for Object {
    fn has(&self, r: &Range<u64>) -> Option<bool> {
        self.mirror.has(r)
    }

    fn read_nowait(&self, ranges: &[Range<u64>]) -> Vec<Result<Option<Bytes>, OnDisk>> {
        self.mirror.read_nowait(ranges)
    }

    fn read_parts_nowait(&self, parts: &[Range<u64>]) -> Result<Option<Vec<Bytes>>, OnDisk> {
        self.mirror.read_parts(parts, true)
    }

    fn read_parts(&self, parts: Vec<Range<u64>>) -> BoxFut<'static, Option<Vec<Bytes>>> {
        let m = Arc::clone(&self.mirror);
        let task = self
            .rt
            .spawn_blocking(move || m.read_parts(&parts, false).ok().flatten());
        Box::pin(async move { task.await.ok().flatten() })
    }

    fn claim(&self, r: &Range<u64>, bridge: u64) -> Claimed {
        let (gaps, claim, waits) = self.mirror.claim(r, bridge);
        Claimed {
            gaps,
            guard: claim.map(|c| -> Box<dyn crate::core::io::MaybeSend> { Box::new(c) }),
            waits: waits
                .into_iter()
                .map(|w| -> BoxFut<'static, ()> { Box::pin(w) })
                .collect(),
        }
    }

    fn write(&self, offset: u64, data: &Bytes) {
        self.mirror.write(offset, data);
    }

    fn table(&self, name: &str) -> Option<Bytes> {
        self.mirror.table(name)
    }

    fn keep_table(&self, name: &str, table: &dyn Fn() -> Bytes) {
        self.mirror.keep_table(name, table);
    }
}
