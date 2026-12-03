use crate::{
    CopyOnWrite, MemoryAdvice, Mmap, MmapError, ReadOnly, ReadOnlyMmap, ReadWrite, Result,
};
use std::{
    marker::PhantomData,
    path::{Path, PathBuf},
};

/// Default limit for copied snapshots: 64 MiB.
pub const DEFAULT_MAX_SNAPSHOT: usize = 64 << 20;

#[cfg(feature = "serde-support")]
const fn default_max_snapshot() -> usize {
    DEFAULT_MAX_SNAPSHOT
}

/// Builder without a selected source.
#[cfg_attr(
    feature = "serde-support",
    derive(serde::Serialize, serde::Deserialize)
)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPath;
/// Builder with a file or anonymous source.
#[cfg_attr(
    feature = "serde-support",
    derive(serde::Serialize, serde::Deserialize)
)]
#[derive(Debug, Clone, Copy, Default)]
pub struct HasPath;

/// Selects a byte range and its access mode.
// Deserialization only builds options. The stability contract of `map_stable`
// is accepted by its caller when the mapping is created.
#[cfg_attr(feature = "serde-support", allow(clippy::unsafe_derive_deserialize))]
#[cfg_attr(
    feature = "serde-support",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[derive(Debug, Clone)]
pub struct MmapOptions<State = NoPath> {
    path: Option<PathBuf>,
    offset: u64,
    len: Option<usize>,
    advice: MemoryAdvice,
    prefault: bool,
    #[cfg_attr(feature = "serde-support", serde(default = "default_max_snapshot"))]
    max_snapshot: usize,
    #[cfg(feature = "huge-pages")]
    huge_pages: Option<crate::HugePageSize>,
    #[cfg_attr(feature = "serde-support", serde(skip))]
    state: PhantomData<State>,
}
impl Default for MmapOptions<NoPath> {
    fn default() -> Self {
        Self::new()
    }
}
impl MmapOptions<NoPath> {
    pub fn new() -> Self {
        Self {
            path: None,
            offset: 0,
            len: None,
            advice: MemoryAdvice::Normal,
            prefault: false,
            max_snapshot: DEFAULT_MAX_SNAPSHOT,
            #[cfg(feature = "huge-pages")]
            huge_pages: None,
            state: PhantomData,
        }
    }
    pub fn path(self, path: impl AsRef<Path>) -> MmapOptions<HasPath> {
        MmapOptions {
            path: Some(path.as_ref().to_owned()),
            ..self.select()
        }
    }
    fn select(self) -> MmapOptions<HasPath> {
        MmapOptions {
            path: self.path,
            offset: self.offset,
            len: self.len,
            advice: self.advice,
            prefault: self.prefault,
            max_snapshot: self.max_snapshot,
            #[cfg(feature = "huge-pages")]
            huge_pages: self.huge_pages,
            state: PhantomData,
        }
    }
    pub fn new_anonymous(size: usize) -> MmapOptions<HasPath> {
        Self::new().select().len(size)
    }
}
impl MmapOptions<HasPath> {
    #[must_use]
    pub fn offset(mut self, offset: u64) -> Self {
        self.offset = offset;
        self
    }
    #[must_use]
    pub fn len(mut self, len: usize) -> Self {
        self.len = Some(len);
        self
    }
    #[must_use]
    pub fn advice(mut self, advice: MemoryAdvice) -> Self {
        self.advice = advice;
        self
    }
    #[must_use]
    pub fn prefault(mut self, enable: bool) -> Self {
        self.prefault = enable;
        self
    }
    /// Sets the largest file range that may be copied into memory. The default
    /// is [`DEFAULT_MAX_SNAPSHOT`]. A larger copy returns
    /// [`MmapError::SnapshotTooLarge`]. Direct mappings and anonymous
    /// allocations are not limited.
    #[must_use]
    pub fn max_snapshot(mut self, limit: usize) -> Self {
        self.max_snapshot = limit;
        self
    }
    #[must_use]
    pub fn populate(self) -> Self {
        self.prefault(true)
    }
    /// Requires anonymous Linux huge pages of this size. An unavailable pool is an error.
    #[cfg(feature = "huge-pages")]
    #[must_use]
    pub fn huge_pages(mut self, size: crate::HugePageSize) -> Self {
        self.huge_pages = Some(size);
        self
    }

    pub fn open(self) -> Result<ReadOnlyMmap> {
        self.map_readonly().map(Mmap::into_read_only)
    }

    /// Opens read-only bytes. Files the OS proves immutable are mapped.
    /// Ordinary files are copied, up to the snapshot limit.
    pub fn map_readonly(self) -> Result<Mmap<ReadOnly>> {
        #[cfg(any(unix, windows))]
        {
            self.map_with(|_| Ok(crate::read_only_file::Stability::Verified))
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(MmapError::UnsupportedPlatform)
        }
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn map_with(
        self,
        stability: impl FnOnce(&std::fs::File) -> Result<crate::read_only_file::Stability>,
    ) -> Result<Mmap<ReadOnly>> {
        {
            let bytes = if let Some(path) = &self.path {
                self.check_file_options()?;
                let file = std::fs::File::open(path)?;
                let stability = stability(&file)?;
                let source = crate::ReadOnlyFile::with_stability(file, stability)?
                    .max_snapshot(self.max_snapshot);
                let view = source.window(self.offset, self.len)?;
                view.advise_range(0..view.len(), self.advice)?;
                view.into_read_only()
            } else {
                crate::ReadOnlyMmap::anonymous(self.allocate()?.make_read_only()?)
            };
            self.touch(&bytes)?;
            Ok(Mmap(ReadOnly(bytes)))
        }
    }

    /// Opens a writable snapshot. Call `flush` to persist changes.
    pub fn map_readwrite(self) -> Result<Mmap<ReadWrite>> {
        self.writable(true)
    }
    /// Creates a private writable copy. The original file only needs read access.
    pub fn map_copy(self) -> Result<Mmap<CopyOnWrite>> {
        self.writable(false).map(|m| Mmap(CopyOnWrite(m.0)))
    }
    fn writable(self, write_back: bool) -> Result<Mmap<ReadWrite>> {
        #[cfg(any(unix, windows))]
        {
            if self.advice != MemoryAdvice::Normal {
                return Err(MmapError::UnsupportedPlatform);
            }
            let map = if let Some(path) = &self.path {
                self.check_file_options()?;
                let file = std::fs::File::options()
                    .read(true)
                    .write(write_back)
                    .open(path)?;
                Mmap::snapshot(file, self.offset, self.len, write_back, self.max_snapshot)?
            } else {
                Mmap::from_anonymous(self.allocate()?)
            };
            self.touch(&map)?;
            Ok(map)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = write_back;
            Err(MmapError::UnsupportedPlatform)
        }
    }
    #[cfg(any(unix, windows))]
    fn check_file_options(&self) -> Result<()> {
        #[cfg(feature = "huge-pages")]
        if self.huge_pages.is_some() {
            return Err(MmapError::UnsupportedPlatform);
        }
        Ok(())
    }
    #[cfg(any(unix, windows))]
    fn touch(&self, bytes: &[u8]) -> Result<()> {
        if self.prefault {
            for i in page_offsets(
                bytes.as_ptr().addr(),
                bytes.len(),
                crate::trusted::page_size()?,
            ) {
                std::hint::black_box(bytes[i]);
            }
        }
        Ok(())
    }
    #[cfg(any(unix, windows))]
    fn allocate(&self) -> Result<memmap2::MmapMut> {
        if self.offset != 0 || self.advice != MemoryAdvice::Normal {
            return Err(MmapError::InvalidConfiguration(
                "anonymous mappings require offset zero and normal advice".into(),
            ));
        }
        let len = self.len.unwrap_or(0);
        if len == 0 {
            return Err(MmapError::EmptyMapping);
        }
        if len > isize::MAX as usize {
            return Err(MmapError::InvalidConfiguration(
                "mapping exceeds the maximum slice length".into(),
            ));
        }
        let mut opts = memmap2::MmapOptions::new();
        opts.len(len);
        #[cfg(feature = "huge-pages")]
        if let Some(size) = self.huge_pages {
            #[cfg(target_os = "linux")]
            {
                if !len.is_multiple_of(size.size_bytes()) {
                    return Err(MmapError::InvalidConfiguration(
                        "length must be a multiple of the requested huge page size".into(),
                    ));
                }
                opts.huge(Some(size.size_bytes().trailing_zeros() as u8));
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = size;
                return Err(MmapError::UnsupportedPlatform);
            }
        }
        Ok(opts.map_anon()?)
    }
}

#[cfg(all(feature = "shared", any(unix, windows), target_has_atomic = "64"))]
impl MmapOptions<HasPath> {
    pub(crate) fn shared_parts(self) -> Result<(std::fs::File, u64, usize)> {
        self.check_file_options()?;
        if !matches!(self.advice, MemoryAdvice::Normal) || self.prefault {
            return Err(MmapError::InvalidConfiguration(
                "shared mappings require normal advice and no prefault".into(),
            ));
        }
        let path = self.path.ok_or_else(|| {
            MmapError::InvalidConfiguration("shared mappings require a file".into())
        })?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        let len = crate::read_only_file::range_len(file.metadata()?.len(), self.offset, self.len)?;
        Ok((file, self.offset, len))
    }
}

#[cfg(any(unix, windows))]
fn page_offsets(base: usize, len: usize, page: usize) -> impl Iterator<Item = usize> {
    let next = page - base % page;
    (0..len.min(1)).chain((next..len).step_by(page))
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn prefault_visits_each_intersecting_page_once() {
    let offsets = |base, len, page| page_offsets(base, len, page).collect::<Vec<_>>();
    assert_eq!(offsets(4095, 2, 4096), [0, 1]);
    assert_eq!(offsets(0, 8192, 4096), [0, 4096]);
    assert_eq!(offsets(1, 32768, 16384), [0, 16383, 32767]);
    assert_eq!(offsets(1, 0, 4096), Vec::<usize>::new());
}
