use crate::{MemoryAdvice, MmapError, ReadOnlyMmap, Result};
use std::{
    fs::File,
    io,
    ops::{Deref, Range},
};

/// An open source for independent windows. Its initial length bounds every request.
///
/// [`new`](Self::new) maps files the OS proves immutable and copies ranges of
/// ordinary files into owned snapshots. A concurrent write can affect bytes
/// being read, but later writes cannot change an existing view.
/// [`new_stable`](Self::new_stable) always maps and relies on the caller.
pub struct ReadOnlyFile {
    file: File,
    len: u64,
    stability: Stability,
    max_snapshot: usize,
    #[cfg(windows)]
    reader: std::sync::OnceLock<Option<File>>,
}

/// How a source knows that its file cannot change under a mapping.
pub(crate) enum Stability {
    /// Map only when the OS proves immutability. Otherwise copy.
    Verified,
    /// The caller of an unsafe constructor promised a stable file.
    Trusted(crate::trusted::Stable),
}

/// A window which can outlive the source and the backing file.
pub struct FileView {
    bytes: ReadOnlyMmap,
    file_mapped: bool,
}

pub(crate) fn range_len(file_len: u64, offset: u64, length: Option<usize>) -> Result<usize> {
    if length == Some(0) {
        return Err(MmapError::EmptyMapping);
    }
    let invalid = || MmapError::InvalidRange {
        offset,
        len: length.unwrap_or(usize::MAX),
        file_len,
    };
    let remaining = file_len.checked_sub(offset).ok_or_else(invalid)?;
    let len = match length {
        Some(n) => n,
        None => usize::try_from(remaining).map_err(|_| invalid())?,
    };
    if len as u64 > remaining || len > isize::MAX as usize {
        return Err(invalid());
    }
    if len == 0 {
        return Err(MmapError::EmptyMapping);
    }
    Ok(len)
}

impl ReadOnlyFile {
    /// Captures the current length. The handle must support reading and seeking.
    /// On Windows, snapshots reopen the same file with an independent cursor.
    /// If sharing rules prevent reopening, coordinate external cursor users.
    /// The fallback restores the original position after each positional read.
    pub fn new(file: File) -> Result<Self> {
        Self::with_stability(file, Stability::Verified)
    }

    pub(crate) fn with_stability(file: File, stability: Stability) -> Result<Self> {
        let len = file.metadata()?.len();
        if len == 0 {
            return Err(MmapError::EmptyMapping);
        }
        Ok(Self {
            file,
            len,
            stability,
            max_snapshot: crate::DEFAULT_MAX_SNAPSHOT,
            #[cfg(windows)]
            reader: std::sync::OnceLock::new(),
        })
    }

    /// Sets the largest range a view may copy. The default is
    /// [`DEFAULT_MAX_SNAPSHOT`](crate::DEFAULT_MAX_SNAPSHOT). Larger copies
    /// return [`MmapError::SnapshotTooLarge`]. Direct mappings are not limited.
    #[must_use]
    pub fn max_snapshot(mut self, limit: usize) -> Self {
        self.max_snapshot = limit;
        self
    }

    pub(crate) fn window(&self, offset: u64, length: Option<usize>) -> Result<FileView> {
        let len = range_len(self.len, offset, length)?;
        if let Stability::Trusted(stable) = &self.stability {
            return Ok(FileView {
                bytes: crate::trusted::map(stable, &self.file, offset, len)?,
                file_mapped: true,
            });
        }
        match memmap2::MmapOptions::new()
            .offset(offset)
            .len(len)
            .map_if_safe(&self.file)
        {
            Ok(map) => {
                return Ok(FileView {
                    bytes: ReadOnlyMmap {
                        backing: crate::Backing::StableFile(std::sync::Arc::new(map)),
                    },
                    file_mapped: true,
                });
            }
            Err(e) if e.not_safe() || e.not_supported() => {}
            Err(e) => return Err(io::Error::from(e).into()),
        }
        self.check_copy_limit(len)?;
        let mut snapshot = memmap2::MmapMut::map_anon(len)?;
        self.read_exact(offset, &mut snapshot)?;
        Ok(FileView {
            bytes: ReadOnlyMmap::anonymous(snapshot.make_read_only()?),
            file_mapped: false,
        })
    }

    fn check_copy_limit(&self, len: usize) -> Result<()> {
        if len > self.max_snapshot {
            return Err(MmapError::SnapshotTooLarge {
                len,
                limit: self.max_snapshot,
            });
        }
        Ok(())
    }

    #[cfg(feature = "tokio")]
    pub(crate) fn snapshot_vec(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        range_len(self.len, offset, Some(len))?;
        self.check_copy_limit(len)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
        bytes.resize(len, 0);
        self.read_exact(offset, &mut bytes)?;
        Ok(bytes)
    }

    #[cfg(unix)]
    fn read_exact(&self, offset: u64, dst: &mut [u8]) -> Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.file, dst, offset)?;
        Ok(())
    }

    #[cfg(windows)]
    fn read_exact(&self, offset: u64, dst: &mut [u8]) -> Result<()> {
        use std::io::{Seek, SeekFrom};
        use std::os::windows::fs::FileExt;
        static RESTORE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        fn read_at(file: &File, mut pos: u64, mut out: &mut [u8]) -> io::Result<()> {
            while !out.is_empty() {
                match file.seek_read(out, pos) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => {
                        pos += n as u64; // The complete range was checked before reading.
                        out = &mut out[n..];
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }

        // Reopening by handle isolates the caller's cursor. Explicit offsets
        // also make concurrent reads on this same source independent.
        if let Some(file) = self
            .reader
            .get_or_init(|| crate::trusted::reopen_reader(&self.file).ok())
        {
            return Ok(read_at(file, offset, dst)?);
        }
        // Exclusive and delete-on-close files may forbid reopening. seek_read
        // still positions each read independently, but also moves the cursor.
        // Serialize save/restore across sources that might hold duplicate handles.
        let _guard = RESTORE
            .lock()
            .map_err(|_| io::Error::other("cursor lock poisoned"))?;
        let mut file = &self.file;
        let previous = file.stream_position()?;
        let result = read_at(file, offset, dst);
        let restored = file.seek(SeekFrom::Start(previous));
        result?;
        restored?;
        Ok(())
    }

    /// Returns exactly the requested bytes or an error on a short read.
    pub fn view(&self, offset: u64, len: usize) -> Result<FileView> {
        self.window(offset, Some(len))
    }

    /// Reads at most `max_len` bytes ending at the original end of file.
    pub fn with_suffix<T>(&self, max_len: usize, inspect: impl FnOnce(&[u8]) -> T) -> Result<T> {
        let len = self.len.min(max_len as u64) as usize;
        if len == 0 {
            return Ok(inspect(&[]));
        }
        Ok(inspect(&self.view(self.len - len as u64, len)?))
    }
}

impl FileView {
    /// True when the view maps the original file: either memmap2 verified its
    /// immutability, or the source came from [`ReadOnlyFile::new_stable`].
    pub fn is_file_mapped(&self) -> bool {
        self.file_mapped
    }

    /// Shares the same bytes without copying.
    pub fn into_read_only(self) -> ReadOnlyMmap {
        self.bytes
    }

    /// Passes an access hint to the mapping containing these bytes.
    /// Platforms without safe advice return an error.
    pub fn advise_range(&self, range: Range<usize>, advice: MemoryAdvice) -> Result<()> {
        let part = self.get(range.clone()).ok_or(MmapError::SliceOutOfBounds {
            len: self.len(),
            start: range.start,
            end: range.end,
        })?;
        if part.is_empty() || advice == MemoryAdvice::Normal {
            return Ok(());
        }
        #[cfg(unix)]
        if let crate::Backing::Memmap2(map)
        | crate::Backing::Anonymous(map)
        | crate::Backing::StableFile(map) = &self.bytes.backing
        {
            let hint = match advice {
                MemoryAdvice::Sequential => memmap2::Advice::Sequential,
                MemoryAdvice::Random => memmap2::Advice::Random,
                MemoryAdvice::WillNeed => memmap2::Advice::WillNeed,
                MemoryAdvice::Normal => return Ok(()),
            };
            return Ok(map.advise_range(hint, range.start, part.len())?);
        }
        Err(MmapError::UnsupportedPlatform)
    }
}
impl Deref for FileView {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}
impl AsRef<[u8]> for FileView {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl FileView {
    /// Release Linux page residency on a stable file view.
    pub fn release_pages(&self, range: Range<usize>) -> Result<()> {
        self.bytes.release_pages(range)
    }
    #[cfg(feature = "numa")]
    pub fn bind_to_node(&self, node: crate::NumaNode) -> Result<()> {
        self.bytes.bind_to_node(node)
    }
}
