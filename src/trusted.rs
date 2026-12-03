//! The only module in this crate that contains `unsafe`.
//!
//! The read-only constructors map files whose stability the operating system has not
//! verified. The promise that the file stays unchanged comes from the caller
//! of an `unsafe` constructor and is carried by a [`Stable`] token, which can
//! only be created inside this module.
//!
//! On Unix each view is one memmap2 mapping. On Windows a stable source owns
//! one file-mapping object and every view is a `MapViewOfFile` of it, which
//! avoids creating and destroying a mapping object per view.
#![allow(unsafe_code)]

use crate::read_only_file::Stability;
use crate::{HasPath, Mmap, MmapOptions, ReadOnly, ReadOnlyFile, ReadOnlyMmap, Result};
use std::fs::File;

#[cfg(windows)]
pub(crate) fn reopen_reader(file: &File) -> std::io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::{
        Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile},
    };
    // SAFETY: file owns a live handle throughout the call. Reopening by handle
    // keeps file identity even if the path has changed.
    let handle = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned a fresh owned file handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub(crate) fn page_size() -> Result<usize> {
    #[cfg(unix)]
    // SAFETY: sysconf takes a supported selector and no pointers.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    #[cfg(windows)]
    let size = {
        use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
        let mut info = SYSTEM_INFO::default();
        // SAFETY: info is writable and lives through the call.
        unsafe { GetSystemInfo(&raw mut info) };
        info.dwPageSize
    };
    usize::try_from(size)
        .ok()
        .filter(|&n| n != 0)
        .ok_or_else(|| std::io::Error::other("invalid system page size").into())
}

#[cfg(target_os = "linux")]
fn request_pageout(base: *const u8, offset: usize, len: usize) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    let start = base.wrapping_add(offset);
    let delta = start.addr() % page_size()?;
    let size = len
        .checked_add(delta)
        .ok_or(crate::MmapError::UnsupportedPlatform)?;
    // SAFETY: both callers retain the live mapping and check the byte range.
    // Its first page includes the prefix added for madvise alignment. PAGEOUT
    // requests normal reclaim/writeback, preserving contents and access rights
    // even with outstanding references. Never fall back to DONTNEED here.
    let result = unsafe {
        libc::madvise(
            start.wrapping_sub(delta).cast_mut().cast(),
            size,
            libc::MADV_PAGEOUT,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Proof that a caller accepted the file-stability contract.
pub(crate) struct Stable {
    #[cfg(windows)]
    section: section::Section,
}

impl Stable {
    /// # Safety
    ///
    /// `file` must stay unmodified and untruncated while any mapping made
    /// through the returned token is alive.
    unsafe fn new(file: &File) -> Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self {
                section: section::Section::new(file)?,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = file;
            Ok(Self {})
        }
    }
}

/// Maps a checked, nonempty range of a file covered by a stability promise.
#[cfg(not(windows))]
pub(crate) fn map(_: &Stable, file: &File, offset: u64, len: usize) -> Result<ReadOnlyMmap> {
    // SAFETY: a `Stable` token exists only when the caller of `new_stable` or
    // `map_stable` promised that the file is neither modified nor truncated
    // while the source or any mapping derived from it is alive. The range was
    // checked against the file length by `range_len`.
    let map = unsafe {
        memmap2::MmapOptions::new()
            .offset(offset)
            .len(len)
            .map(file)?
    };
    Ok(ReadOnlyMmap {
        backing: crate::Backing::StableFile(std::sync::Arc::new(map)),
    })
}

/// Maps a checked, nonempty range through the source's shared mapping object.
#[cfg(windows)]
pub(crate) fn map(stable: &Stable, _: &File, offset: u64, len: usize) -> Result<ReadOnlyMmap> {
    let view = stable.section.view(offset, len)?;
    Ok(ReadOnlyMmap {
        backing: crate::Backing::Section(std::sync::Arc::new(view)),
    })
}

impl ReadOnlyFile {
    /// Prepares a file whose views always map the original pages. No bytes
    /// are copied and the snapshot limit does not apply. On Windows all views
    /// share one file-mapping object created here.
    ///
    /// Use this for closed log segments, static assets and other files that
    /// are complete and will not be rewritten.
    ///
    /// # Safety
    ///
    /// The file must not be modified or truncated, through any handle or by
    /// any process, until this source and every view created from it have
    /// been dropped. Otherwise views can observe changing bytes, and access
    /// beyond a truncated end terminates the process.
    pub unsafe fn new_stable(file: File) -> Result<Self> {
        // SAFETY: the caller's contract is the one `Stable::new` requires.
        let stable = unsafe { Stable::new(&file)? };
        Self::with_stability(file, Stability::Trusted(stable))
    }
}

impl MmapOptions<HasPath> {
    /// Maps the selected range of a stable file without copying it.
    ///
    /// # Safety
    ///
    /// The file must not be modified or truncated, through any handle or by
    /// any process, until the returned mapping and everything sharing its
    /// bytes have been dropped.
    pub unsafe fn map_stable(self) -> Result<Mmap<ReadOnly>> {
        self.map_with(|file| {
            // SAFETY: the caller's contract is the one `Stable::new` requires.
            Ok(Stability::Trusted(unsafe { Stable::new(file)? }))
        })
    }
}

#[cfg(windows)]
pub(crate) use section::SectionView;

#[cfg(windows)]
mod section {
    use crate::{MmapError, Result};
    use std::{
        ffi::c_void,
        fs::File,
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        sync::{Arc, OnceLock},
    };
    use windows_sys::Win32::System::{
        Memory::{
            CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
            PAGE_READONLY, UnmapViewOfFile,
        },
        SystemInformation::{GetSystemInfo, SYSTEM_INFO},
    };

    /// File offsets of views must be multiples of this value.
    fn granularity() -> u64 {
        static GRANULARITY: OnceLock<u64> = OnceLock::new();
        *GRANULARITY.get_or_init(|| {
            let mut info = SYSTEM_INFO::default();
            // SAFETY: GetSystemInfo only writes the provided structure.
            unsafe { GetSystemInfo(&mut info) };
            u64::from(info.dwAllocationGranularity).max(1)
        })
    }

    /// A read-only mapping object covering a whole stable file.
    pub(super) struct Section {
        handle: OwnedHandle,
        // Views keep the file open, including delete-on-close files.
        file: Arc<File>,
    }

    impl Section {
        pub(super) fn new(file: &File) -> Result<Self> {
            if file.metadata()?.len() == 0 {
                return Err(MmapError::EmptyMapping);
            }
            let file = Arc::new(file.try_clone()?);
            // SAFETY: the handle is a valid open file. A zero maximum size
            // makes the object cover the current length of the file.
            let handle = unsafe {
                CreateFileMappingW(
                    file.as_raw_handle(),
                    std::ptr::null(),
                    PAGE_READONLY,
                    0,
                    0,
                    std::ptr::null(),
                )
            };
            if handle.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            // SAFETY: the successful call returned a handle that this
            // process owns and must close exactly once.
            let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            Ok(Self { handle, file })
        }

        /// Maps `len` bytes at `offset`. The caller has checked that the
        /// range is nonempty and lies inside the file.
        pub(super) fn view(&self, offset: u64, len: usize) -> Result<SectionView> {
            let delta = offset % granularity();
            let aligned = offset - delta;
            // The remainder is smaller than the 32-bit granularity.
            let delta = delta as usize;
            let map_len = len.checked_add(delta).ok_or_else(|| {
                MmapError::InvalidConfiguration("mapping length overflowed".into())
            })?;
            // SAFETY: the handle is a live read-only mapping object, the
            // offset is aligned to the allocation granularity, and the range
            // lies inside the file the object covers.
            let base = unsafe {
                MapViewOfFile(
                    self.handle.as_raw_handle(),
                    FILE_MAP_READ,
                    (aligned >> 32) as u32,
                    (aligned & 0xFFFF_FFFF) as u32,
                    map_len,
                )
            };
            if base.Value.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            Ok(SectionView {
                base: base.Value,
                delta,
                len,
                _file: self.file.clone(),
            })
        }
    }

    /// One mapped view. It stays valid after its section handle is closed.
    pub(crate) struct SectionView {
        base: *mut c_void,
        delta: usize,
        len: usize,
        _file: Arc<File>,
    }

    impl SectionView {
        pub(crate) fn as_slice(&self) -> &[u8] {
            // SAFETY: `base` is a live view of `delta + len` readable bytes
            // that is unmapped only when this value is dropped. The stability
            // contract keeps the bytes unchanged, and `len` was checked
            // against `isize::MAX`.
            unsafe { std::slice::from_raw_parts(self.base.cast::<u8>().add(self.delta), self.len) }
        }
    }

    impl Drop for SectionView {
        fn drop(&mut self) {
            // SAFETY: `base` came from MapViewOfFile and is unmapped once.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.base });
            }
        }
    }

    // SAFETY: the view is immutable memory owned by this value. Reading it
    // from, or dropping it on, another thread is sound.
    unsafe impl Send for SectionView {}
    // SAFETY: shared access only reads immutable bytes.
    unsafe impl Sync for SectionView {}
}

#[cfg(test)]
mod stable_tests {
    use crate::{DEFAULT_MAX_SNAPSHOT, MmapError, MmapOptions, ReadOnlyFile};
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i ^ (i >> 8)).to_le_bytes()[0]).collect()
    }

    #[test]
    fn stable_views_map_the_file_and_outlive_their_source() {
        let data = pattern(150_000);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        // SAFETY: this test owns the only handle and has finished writing.
        let source = unsafe { ReadOnlyFile::new_stable(file) }.unwrap();
        let left = source.view(65_533, 9).unwrap();
        let right = source.view(65_535, 15).unwrap();
        assert!(left.is_file_mapped() && right.is_file_mapped());
        assert!(matches!(source.view(0, 0), Err(MmapError::EmptyMapping)));
        assert!(matches!(
            source.view(149_999, 2),
            Err(MmapError::InvalidRange { .. })
        ));
        assert!(matches!(
            source.view(u64::MAX, 2),
            Err(MmapError::InvalidRange { .. })
        ));
        source
            .with_suffix(7, |tail| assert_eq!(tail, &data[149_993..]))
            .unwrap();
        drop(source);
        assert_eq!(&*left, &data[65_533..65_542]);
        drop(left);
        assert_eq!(&*right, &data[65_535..65_550]);
    }

    #[test]
    fn many_stable_views_coexist_across_alignment_boundaries_and_threads() {
        // Offsets straddle 4 KiB pages and the 64 KiB Windows allocation
        // granularity. On Windows every view comes from one mapping object.
        let data = pattern(400_000);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        // SAFETY: this test owns the only handle and has finished writing.
        let source = unsafe { ReadOnlyFile::new_stable(file) }.unwrap();
        let ranges: Vec<(usize, usize)> = (0..200)
            .map(|i| (i * 1_999 % 399_000, 1 + i * 37 % 1_000))
            .chain([(0, 400_000), (65_535, 2), (65_536, 65_536), (399_999, 1)])
            .collect();
        let views: Vec<_> = ranges
            .iter()
            .map(|&(start, len)| source.view(start as u64, len).unwrap())
            .collect();
        drop(source);
        std::thread::scope(|scope| {
            for (chunk, expected) in views.chunks(51).zip(ranges.chunks(51)) {
                let data = &data;
                scope.spawn(move || {
                    for (view, &(start, len)) in chunk.iter().zip(expected) {
                        assert!(view.is_file_mapped());
                        assert_eq!(&**view, &data[start..start + len]);
                    }
                });
            }
        });
        let shared = views.into_iter().next_back().unwrap().into_read_only();
        let clone = shared.clone();
        let reader = std::thread::spawn(move || clone[0]);
        assert_eq!(reader.join().unwrap(), data[399_999]);
        assert_eq!(&*shared, &data[399_999..]);
    }

    #[test]
    fn stable_sources_reject_empty_files() {
        let file = tempfile::tempfile().unwrap();
        // SAFETY: this test owns the only handle and never writes to the file.
        let source = unsafe { ReadOnlyFile::new_stable(file) };
        assert!(matches!(source, Err(MmapError::EmptyMapping)));
        let empty = NamedTempFile::new().unwrap();
        // SAFETY: this test never writes to the file.
        let mapped = unsafe { MmapOptions::new().path(empty.path()).map_stable() };
        assert!(matches!(mapped, Err(MmapError::EmptyMapping)));
    }

    #[test]
    fn stable_sources_ignore_the_snapshot_limit() {
        let data = pattern(4096);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        // SAFETY: this test owns the only handle and has finished writing.
        let source = unsafe { ReadOnlyFile::new_stable(file) }
            .unwrap()
            .max_snapshot(1);
        assert_eq!(&*source.view(0, 4096).unwrap(), &data[..]);
    }

    #[test]
    fn snapshot_limit_bounds_copied_windows() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"0123456789").unwrap();
        let source = ReadOnlyFile::new(file).unwrap().max_snapshot(4);
        let window = source.view(3, 4).unwrap();
        assert!(!window.is_file_mapped());
        assert_eq!(&*window, b"3456");
        assert!(matches!(
            source.view(3, 5),
            Err(MmapError::SnapshotTooLarge { len: 5, limit: 4 })
        ));
        assert!(matches!(
            source.with_suffix(5, |_| ()),
            Err(MmapError::SnapshotTooLarge { len: 5, limit: 4 })
        ));
        assert_eq!(source.with_suffix(4, <[u8]>::to_vec).unwrap(), b"6789");
    }

    #[test]
    fn builder_applies_the_snapshot_limit_to_every_copy() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"0123456789").unwrap();
        let options = || MmapOptions::new().path(file.path()).max_snapshot(9);
        let too_large = |r: Option<MmapError>| {
            assert!(matches!(
                r,
                Some(MmapError::SnapshotTooLarge { len: 10, limit: 9 })
            ));
        };
        too_large(options().open().err());
        too_large(options().map_readonly().err());
        too_large(options().map_readwrite().err());
        too_large(options().map_copy().err());
        assert_eq!(&*options().offset(1).open().unwrap(), b"123456789");
        assert_eq!(&*options().len(9).map_readwrite().unwrap(), b"012345678");
        // SAFETY: the file is complete and only read for the rest of this test.
        let mapped = unsafe { options().max_snapshot(0).offset(2).len(5).map_stable() }.unwrap();
        assert_eq!(&*mapped, b"23456");
        assert_eq!(DEFAULT_MAX_SNAPSHOT, 64 << 20);
    }

    #[test]
    fn stable_mapping_shares_bytes_with_read_only_handles() {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"shared bytes").unwrap();
        // SAFETY: the file is complete and only read for the rest of this test.
        let mapped = unsafe { MmapOptions::new().path(file.path()).map_stable() }.unwrap();
        let address = mapped.as_ptr();
        let shared = mapped.into_read_only();
        let second = shared.clone();
        drop(shared);
        assert_eq!(second.as_ptr(), address);
        assert_eq!(&*second, b"shared bytes");
    }

    #[cfg(unix)]
    #[test]
    fn stable_views_accept_view_relative_advice() {
        use crate::MemoryAdvice;
        let data = pattern(150_000);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        // SAFETY: this test owns the only handle and has finished writing.
        let view = unsafe { ReadOnlyFile::new_stable(file) }
            .unwrap()
            .view(17, 130_001)
            .unwrap();
        view.advise_range(13..view.len(), MemoryAdvice::Sequential)
            .unwrap();
        view.advise_range(0..1, MemoryAdvice::WillNeed).unwrap();
        view.advise_range(5..9, MemoryAdvice::Random).unwrap();
        assert_eq!(&*view, &data[17..130_018]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_mappings_are_not_limited() {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        let mut file =
            std::fs::File::from(memfd_create("rs-mmap-limit", MemfdFlags::ALLOW_SEALING).unwrap());
        file.write_all(b"sealed data").unwrap();
        fcntl_add_seals(&file, SealFlags::WRITE | SealFlags::SHRINK).unwrap();
        let window = ReadOnlyFile::new(file)
            .unwrap()
            .max_snapshot(1)
            .view(0, 11)
            .unwrap();
        assert!(window.is_file_mapped());
        assert_eq!(&*window, b"sealed data");
    }
}

#[cfg(all(feature = "shared", target_has_atomic = "64"))]
pub(crate) use live::Region;

#[cfg(all(feature = "shared", target_has_atomic = "64"))]
mod live {
    use super::{File, HasPath, MmapOptions, Result};
    use crate::{MmapError, SharedMmap, shared::invalid};
    use std::{ops::Range, sync::atomic::AtomicU64};

    // Only this module can establish the file lifetime invariant. The raw
    // mapping never becomes a byte slice, even during initialization.
    pub(crate) struct Region {
        raw: memmap2::MmapRaw,
        file: File,
        offset: u64,
        delta: usize,
        len: usize,
    }
    fn extent(offset: u64, len: usize) -> Result<u64> {
        if len == 0 {
            return Err(MmapError::EmptyMapping);
        }
        offset
            .checked_add(len as u64)
            .and_then(|end| end.checked_next_multiple_of(8))
            .filter(|end| i64::try_from(*end).is_ok())
            .ok_or_else(|| invalid("shared range overflow"))
    }
    impl Region {
        // Caller has either verified permanent size seals or accepted the
        // lifetime contract for this file and subsequent growth.
        fn map(file: File, offset: u64, len: usize) -> Result<SharedMmap> {
            let end = extent(offset, len)?;
            let start = offset & !7;
            let size =
                usize::try_from(end - start).map_err(|_| invalid("shared mapping too large"))?;
            crate::read_only_file::range_len(file.metadata()?.len(), start, Some(size))?;
            let raw = memmap2::MmapOptions::new()
                .offset(start)
                .len(size)
                .map_raw(&file)?;
            if !raw.as_ptr().addr().is_multiple_of(8) {
                return Err(invalid("unaligned native mapping"));
            }
            Ok(SharedMmap(Self {
                raw,
                file,
                offset,
                delta: (offset - start) as usize,
                len,
            }))
        }
        pub(crate) fn address(&self) -> usize {
            self.raw.as_ptr().addr() + self.delta
        }
        pub(crate) fn len(&self) -> usize {
            self.len
        }
        pub(crate) fn word(&self, offset: usize) -> &AtomicU64 {
            assert!(offset < self.len);
            let start = (offset + self.delta) & !7;
            // SAFETY: the entire aligned word is in the writable raw mapping.
            // Its lifetime is tied to self. All library accesses, even single
            // bytes, use this exact atomic width. No byte references escape.
            unsafe { AtomicU64::from_ptr(self.raw.as_mut_ptr().add(start).cast()) }
        }
    }
    impl MmapOptions<HasPath> {
        /// Open a live read-write mapping. The physical mapping covers complete
        /// eight-byte words, including padding around a partial first or last word.
        ///
        /// # Safety
        /// Keep the file at least as long as the mapped range for its lifetime,
        /// including the rounded end and any successful growth. Coordinate
        /// every alias over the complete physical words, including prefix and
        /// suffix padding and any future extension. For conflicting concurrent
        /// accesses all participants must use the same aligned native-endian
        /// 64-bit atomics. Exclude ordinary writes and mixed-width accesses
        /// that would race with these operations. Never create incompatible
        /// live references to this storage. A multiword copy also needs an
        /// application protocol if readers require a consistent record.
        pub unsafe fn map_shared(self) -> Result<SharedMmap> {
            let (file, offset, len) = self.shared_parts()?;
            Region::map(file, offset, len)
        }
    }
    impl SharedMmap {
        /// Request writeback and sync file data. Visibility does not require this.
        pub fn flush(&self) -> Result<()> {
            self.0.raw.flush()?;
            Ok(self.0.file.sync_data()?)
        }
        /// Consume the mapping and reopen a strictly larger window on the same
        /// file. Never shrink a file, even if another process grew it first.
        /// Coordinate the entire expanded word range with peers before growth.
        /// Newly visible bytes may already contain data. Initialize new fields
        /// under exclusive coordination before publishing them to readers.
        /// Failure consumes this view and can leave a physical extension.
        pub fn grow(self, new_len: usize) -> Result<Self> {
            let Region {
                raw,
                file,
                offset,
                len,
                ..
            } = self.0;
            if new_len <= len {
                return Err(invalid("growth requires a larger length"));
            }
            let end = extent(offset, new_len)?;
            if end - (offset & !7) > isize::MAX as u64 {
                return Err(invalid("shared mapping too large"));
            }
            drop(raw);
            if file.metadata()?.len() < end {
                extend(&file, end)?;
            }
            Region::map(file, offset, new_len)
        }
        /// Request best-effort page reclaim on Linux 5.4+. Live views stay valid.
        /// Success does not guarantee eviction or durability.
        pub fn release_pages(&self, range: Range<usize>) -> Result<()> {
            super::check_pages(&range, self.len())?;
            #[cfg(target_os = "linux")]
            {
                super::request_pageout(self.0.raw.as_ptr(), self.0.delta + range.start, range.len())
            }
            #[cfg(not(target_os = "linux"))]
            Err(MmapError::UnsupportedPlatform)
        }
        #[cfg(feature = "numa")]
        /// Request policy for future faults on Linux shared memory (tmpfs,
        /// including ordinary memfd storage). Existing pages are not migrated.
        /// Regular disk file mappings do not honor a per-range policy.
        pub fn bind_to_node(&self, node: crate::NumaNode) -> Result<()> {
            #[cfg(target_os = "linux")]
            {
                let fs = rustix::fs::fstatfs(&self.0.file).map_err(std::io::Error::from)?;
                if i128::from(fs.f_type) != i128::from(libc::TMPFS_MAGIC) {
                    return Err(MmapError::UnsupportedPlatform);
                }
            }
            super::bind_native(self.0.raw.as_ptr(), self.0.raw.len(), node)
        }
    }

    #[cfg(target_os = "linux")]
    fn extend(file: &File, end: u64) -> Result<()> {
        // fallocate extends only if necessary, unlike a racing set_len.
        rustix::fs::fallocate(file, rustix::fs::FallocateFlags::empty(), end - 1, 1)
            .map_err(std::io::Error::from)?;
        Ok(())
    }
    #[cfg(windows)]
    fn extend(file: &File, end: u64) -> Result<()> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, PAGE_READWRITE};
        // SAFETY: the borrowed handle lives through the call. An unnamed
        // writable section extends a short file without truncating a longer one.
        let handle = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READWRITE,
                (end >> 32) as u32,
                end as u32,
                std::ptr::null(),
            )
        };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: this is the newly owned non-null section handle.
        drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    fn extend(_: &File, _: u64) -> Result<()> {
        Err(MmapError::UnsupportedPlatform)
    }

    #[cfg(target_os = "linux")]
    mod sealed {
        use super::{File, Region, Result, SharedMmap, extent, invalid};
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, fcntl_get_seals, memfd_create};
        use std::{
            io,
            os::fd::{AsFd, BorrowedFd},
        };

        impl SharedMmap {
            /// Create zeroed shared storage with permanent size seals. The
            /// descriptor length is rounded up to a whole atomic word.
            /// Pass the logical length separately to peers. Size seals do
            /// not serialize writers or make multiword updates atomic.
            pub fn sealed(len: usize) -> Result<Self> {
                let end = extent(0, len)?;
                let file = File::from(
                    memfd_create("rs-mmap", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)
                        .map_err(io::Error::from)?,
                );
                file.set_len(end)?;
                fcntl_add_seals(&file, SealFlags::SHRINK | SealFlags::GROW)
                    .map_err(io::Error::from)?;
                Region::map(file, 0, len)
            }
            /// Map the entire descriptor, including any padding. Check permanent
            /// seals before reading the length, and retain the same open file.
            /// Seals enforce length only. Coordinate all aliases using the
            /// shared word protocol, including padding, even after export.
            pub fn from_sealed_fd(fd: impl AsFd) -> Result<Self> {
                let file = File::from(fd.as_fd().try_clone_to_owned()?);
                let seals = fcntl_get_seals(&file).map_err(io::Error::from)?;
                if !seals.contains(SealFlags::SHRINK | SealFlags::GROW) {
                    return Err(invalid("both shrink and grow seals are required"));
                }
                let len = usize::try_from(file.metadata()?.len())
                    .map_err(|_| invalid("shared mapping too large"))?;
                Region::map(file, 0, len)
            }
        }
        /// Borrow the backing descriptor. It covers the entire file, including
        /// any padding. Coordinate all users of the descriptor with live views.
        impl AsFd for SharedMmap {
            fn as_fd(&self) -> BorrowedFd<'_> {
                self.0.file.as_fd()
            }
        }
    }
}

fn check_pages(range: &std::ops::Range<usize>, len: usize) -> Result<()> {
    if range.start > range.end || range.end > len {
        return Err(crate::MmapError::SliceOutOfBounds {
            start: range.start,
            end: range.end,
            len,
        });
    }
    Ok(())
}

impl ReadOnlyMmap {
    /// Request best-effort reclaim on Linux 5.4+ for verified or trusted stable files.
    /// Existing slices remain valid. The kernel may keep pages resident.
    /// Imported maps may contain private changes, so they are excluded.
    pub fn release_pages(&self, range: std::ops::Range<usize>) -> Result<()> {
        check_pages(&range, self.len())?;
        #[cfg(target_os = "linux")]
        if let crate::Backing::StableFile(map) = &self.backing {
            return request_pageout(map.as_ptr(), range.start, range.len());
        }
        Err(crate::MmapError::UnsupportedPlatform)
    }
}

impl Mmap<ReadOnly> {
    pub fn release_pages(&self, range: std::ops::Range<usize>) -> Result<()> {
        self.0.0.release_pages(range)
    }
}

#[cfg(feature = "numa")]
pub(crate) fn bind_native(ptr: *const u8, len: usize, node: crate::NumaNode) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::raw::c_ulong;
        const MPOL_BIND: libc::c_int = 2;
        if node.0 >= 65536 || len == 0 {
            return Err(crate::MmapError::InvalidConfiguration(
                "invalid node or empty mapping".into(),
            ));
        }
        let bits = c_ulong::BITS;
        // Linux get_nodes decrements maxnode before copying the bitmap.
        // Include the highest requested bit even at a machine-word boundary.
        let maxnode = node.0 + 2;
        let mut mask = vec![c_ulong::default(); maxnode.div_ceil(bits) as usize];
        mask[(node.0 / bits) as usize] = 1 << (node.0 % bits);
        let page = rustix::param::page_size();
        let delta = ptr.addr() % page;
        // SAFETY: the kernel changes allocation policy, never reads or writes
        // Rust values. Callers pass live, dedicated mappings. The mask covers
        // maxnode bits and remains allocated until the synchronous call returns.
        let result = unsafe {
            libc::syscall(
                libc::SYS_mbind,
                ptr.wrapping_sub(delta),
                len + delta,
                MPOL_BIND,
                mask.as_ptr(),
                c_ulong::from(maxnode),
                c_ulong::default(),
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (ptr, len, node);
        Err(crate::MmapError::UnsupportedPlatform)
    }
}

#[cfg(all(test, not(miri)))]
mod window_benchmark {
    use crate::ReadOnlyFile;
    include!("../benches/support/windows.rs");

    #[test]
    #[ignore = "explicit performance run only"]
    fn trusted_file_windows() {
        let (file, len) = fixture();
        // SAFETY: all writes to this private fixture finish before mapping.
        // Neither the benchmark nor its reader handles mutate it thereafter.
        let stable = unsafe { ReadOnlyFile::new_stable(file.try_clone().unwrap()) }.unwrap();
        let mut c = Criterion::default();
        measure(&mut c, &file, len, Some(&stable));
        c.final_summary();
    }
}

#[cfg(all(test, feature = "shared", target_has_atomic = "64", not(miri)))]
mod shared_tests {
    use crate::{MmapOptions, SharedMmap};
    use std::{path::Path, process::Command, sync::atomic::Ordering};

    fn open(path: &Path, offset: u64, len: usize) -> SharedMmap {
        // SAFETY: each test retains its private file until all mappings and
        // child processes finish. No operation reduces its size.
        unsafe {
            MmapOptions::new()
                .path(path)
                .offset(offset)
                .len(len)
                .map_shared()
        }
        .unwrap()
    }

    #[test]
    fn overlapping_windows_preserve_adjacent_fields_in_one_word() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(16).unwrap();
        let left = open(file.path(), 1, 7);
        let right = open(file.path(), 0, 8);
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let count = left.atomic_u32(3).unwrap();
                start.wait();
                for _ in 0..4096 {
                    count.fetch_add(1, Ordering::AcqRel);
                }
            });
            start.wait();
            for n in 0..4096u32 {
                right.write_from(1, &[n.to_le_bytes()[0], 12, 23]).unwrap();
            }
        });
        assert_eq!(right.atomic_u32(4).unwrap().load(Ordering::Acquire), 4096);
        let mut bytes = [0; 4];
        right.read_into(0, &mut bytes).unwrap();
        assert_eq!(bytes, [0, 255, 12, 23]);
    }

    #[cfg(all(feature = "numa", target_os = "linux"))]
    #[test]
    fn ordinary_shared_disk_mappings_reject_placement() {
        let file = tempfile::NamedTempFile::new().unwrap();
        if i128::from(rustix::fs::fstatfs(file.as_file()).unwrap().f_type)
            == i128::from(libc::TMPFS_MAGIC)
        {
            return; // tmpfs supports a shared policy.
        }
        file.as_file().set_len(16).unwrap();
        let map = open(file.path(), 0, 16);
        assert!(matches!(
            map.bind_to_node(crate::NumaNode(0)),
            Err(crate::MmapError::UnsupportedPlatform)
        ));
    }

    #[test]
    fn peer() {
        let Some(path) = std::env::var_os("RS_MMAP_TEST_PEER_PATH") else {
            return;
        };
        let map = open(Path::new(&path), 0, 64);
        assert_eq!(map.atomic_u32(8).unwrap().load(Ordering::Acquire), 42);
        let mut message = [0; 12];
        map.read_into(15, &mut message).unwrap();
        assert_eq!(&message, b"hello reader");
        map.write_from(15, b"hello writer").unwrap();
        map.atomic_u8(12).unwrap().store(7, Ordering::Release);
        for _ in 0..1000 {
            map.atomic_u64(0).unwrap().fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn two_processes_exchange_bytes_and_atomic_updates_without_flush() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(64).unwrap();
        let map = open(file.path(), 0, 64);
        map.write_from(15, b"hello reader").unwrap();
        map.atomic_u32(8).unwrap().store(42, Ordering::Release);
        let mut peer = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "trusted::shared_tests::peer"])
            .env("RS_MMAP_TEST_PEER_PATH", file.path())
            .spawn()
            .unwrap();
        let words = map.atomic_u64_slice(0, 2).unwrap();
        assert!(words.get(2).is_none());
        let count = words.get(0).unwrap();
        for _ in 0..1000 {
            count.fetch_add(1, Ordering::AcqRel);
        }
        assert!(peer.wait().unwrap().success());
        assert_eq!(count.load(Ordering::Acquire), 2000);
        assert_eq!(map.atomic_u8(12).unwrap().load(Ordering::Acquire), 7);
        let mut message = [0; 12];
        map.read_into(15, &mut message).unwrap();
        assert_eq!(&message, b"hello writer");
    }

    #[test]
    fn unaligned_window_checks_physical_alignment_and_whole_ranges() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(32).unwrap();
        let map = open(file.path(), 1, 17);
        assert!(map.atomic_u32(0).is_err());
        assert!(map.atomic_u64_slice(7, usize::MAX).is_err());
        assert!(map.atomic_u64(usize::MAX).is_err());
        map.atomic_u32(3).unwrap().store(17, Ordering::Relaxed);
        map.atomic_u64(7).unwrap().store(19, Ordering::Relaxed);
        assert!(map.write_from(16, &[1, 2]).is_err());
        assert_eq!(map.atomic_u8(16).unwrap().load(Ordering::Relaxed), 0);
        assert!(map.read_into(17, &mut []).is_ok());
        assert!(map.read_into(18, &mut []).is_err());
        assert!(map.release_pages(0..18).is_err());
        let larger = map.grow(24).unwrap();
        assert_eq!(larger.atomic_u64(7).unwrap().load(Ordering::Relaxed), 19);
        assert_eq!(file.as_file().metadata().unwrap().len(), 32);
        assert!(larger.grow(24).is_err());
        assert!(open(file.path(), 0, 16).grow(8).is_err());
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn growth_extends_the_same_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(8).unwrap();
        let map = open(file.path(), 0, 8);
        map.write_from(0, b"original").unwrap();
        let larger = map.grow(24).unwrap();
        // Windows filesystems need not zero an extension. Initialize it
        // explicitly while this fixture has a single writer.
        larger.write_from(8, b"new data").unwrap();
        larger.write_from(16, b"extended").unwrap();
        larger.flush().unwrap();
        drop(larger);
        assert_eq!(
            std::fs::read(file.path()).unwrap(),
            b"originalnew dataextended"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn seals_are_required_before_mapping_and_release_preserves_shared_data() {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        let file = std::fs::File::from(memfd_create("test", MemfdFlags::ALLOW_SEALING).unwrap());
        file.set_len(16).unwrap();
        assert!(SharedMmap::from_sealed_fd(&file).is_err());
        fcntl_add_seals(&file, SealFlags::SHRINK).unwrap();
        assert!(SharedMmap::from_sealed_fd(&file).is_err());
        fcntl_add_seals(&file, SealFlags::GROW).unwrap();
        let mapped = SharedMmap::from_sealed_fd(&file).unwrap();
        assert!(file.set_len(8).is_err());
        assert!(mapped.grow(32).is_err());
        assert!(SharedMmap::sealed(0).is_err());
        let map = SharedMmap::sealed(13).unwrap();
        assert_eq!(map.len(), 13);
        let peer = SharedMmap::from_sealed_fd(&map).unwrap();
        map.write_from(7, b"shared").unwrap();
        let live = map.atomic_u8(7).unwrap();
        map.release_pages(1..13).unwrap();
        assert_eq!(live.load(Ordering::Acquire), b's');
        let mut out = [0; 6];
        peer.read_into(7, &mut out).unwrap();
        assert_eq!(&out, b"shared");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_stable_read_only_views_can_release_pages() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(16).unwrap();
        let options = || MmapOptions::new().path(file.path());
        assert!(
            options()
                .map_readonly()
                .unwrap()
                .release_pages(0..8)
                .is_err()
        );
        // SAFETY: the fixture is immutable until both maps drop.
        let stable = unsafe { options().map_stable() }.unwrap();
        let owner = stable.into_read_only();
        let stable = owner.clone();
        let borrowed = &owner[1..8];
        stable.release_pages(1..8).unwrap();
        assert_eq!(borrowed, &[0; 7]);
        assert_eq!(stable[1], 0);
        assert!(stable.release_pages(0..17).is_err());
        let private = memmap2::MmapMut::map_anon(16)
            .unwrap()
            .make_read_only()
            .unwrap();
        assert!(
            crate::ReadOnlyMmap::from(private)
                .release_pages(0..8)
                .is_err()
        );
    }
}

#[cfg(all(test, not(miri)))]
mod stable_regressions {
    use crate::ReadOnlyFile;

    #[test]
    fn stable_source_survives_gaps_and_views_outlive_source() {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), b"abcdefgh").unwrap();
        // SAFETY: this private file remains unchanged until source and views drop.
        let source = unsafe { ReadOnlyFile::new_stable(f.reopen().unwrap()) }
            .unwrap()
            .max_snapshot(1);
        assert_eq!(&*source.view(0, 2).unwrap(), b"ab");
        let view = source.view(6, 2).unwrap();
        #[cfg(feature = "numa")]
        assert!(matches!(
            view.bind_to_node(crate::NumaNode(0)),
            Err(crate::MmapError::UnsupportedPlatform)
        ));
        #[cfg(feature = "tokio")]
        {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            assert!(matches!(
                runtime.block_on(std::sync::Arc::new(source).snapshot_async(0, 2)),
                Err(crate::MmapError::SnapshotTooLarge { len: 2, limit: 1 })
            ));
        }
        #[cfg(not(feature = "tokio"))]
        drop(source);
        assert_eq!(&*view, b"gh");
    }
}
