//! Blocking filesystem work runs on Tokio's blocking pool.
use crate::{HasPath, Mmap, MmapOptions, ReadOnly, ReadOnlyMmap, ReadWrite, Result};
use std::sync::Arc;

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(std::io::Error::other)?
}

impl MmapOptions<HasPath> {
    /// Open read-only bytes on the blocking pool.
    pub async fn open_async(self) -> Result<ReadOnlyMmap> {
        blocking(move || self.open()).await
    }
    /// Build a read-only view on the blocking pool.
    pub async fn map_readonly_async(self) -> Result<Mmap<ReadOnly>> {
        blocking(move || self.map_readonly()).await
    }
    /// Capture a writable snapshot on the blocking pool.
    pub async fn map_readwrite_async(self) -> Result<Mmap<ReadWrite>> {
        blocking(move || self.map_readwrite()).await
    }
}
impl Mmap<ReadWrite> {
    /// Flush on the blocking pool. Keep another Arc to retain the mapping on error.
    pub async fn flush_async(self: Arc<Self>) -> Result<()> {
        blocking(move || self.flush()).await
    }
}
#[cfg(any(unix, windows))]
impl crate::ReadOnlyFile {
    /// Copy into one owned buffer on the blocking pool. The snapshot limit
    /// applies even when this source can provide a direct view.
    pub async fn snapshot_async(self: Arc<Self>, offset: u64, len: usize) -> Result<Vec<u8>> {
        blocking(move || self.snapshot_vec(offset, len)).await
    }
}
