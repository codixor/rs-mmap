use crate::{Mmap, MmapError, ReadWrite, Result, ZeroCopyView};
use std::{
    fs::File,
    io::Write,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
};

/// A file containing exactly one plain-data value in its native byte layout.
/// Use an explicit stable layout and byte order for records shared across applications.
/// Changes become durable after a successful flush. Coordinate concurrent writers.
///
/// [`flush`](Self::flush) overwrites the record in place, so a crash during it
/// can leave a mixture of old and new bytes. [`flush_atomic`](Self::flush_atomic)
/// replaces the file as a whole.
pub struct MmapStruct<T: ZeroCopyView> {
    map: Mmap<ReadWrite>,
    path: PathBuf,
    record: PhantomData<T>,
}
impl<T: ZeroCopyView> MmapStruct<T> {
    /// Creates a new file containing `initial`. An existing path is never overwritten.
    pub fn create(path: impl AsRef<Path>, initial: T) -> Result<Self> {
        Self::size()?;
        let path = std::path::absolute(path)?;
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(bytemuck::bytes_of(&initial))?;
        Self::from_file(file, path)
    }
    /// Opens an existing record for explicit write-back.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = std::path::absolute(path)?;
        Self::from_file(File::options().read(true).write(true).open(&path)?, path)
    }
    fn size() -> Result<usize> {
        let size = size_of::<T>();
        if size == 0 {
            return Err(MmapError::InvalidConfiguration(
                "zero-sized records are unsupported".into(),
            ));
        }
        Ok(size)
    }
    fn from_file(file: File, path: PathBuf) -> Result<Self> {
        let size = Self::size()?;
        let len = file.metadata()?.len();
        if len != size as u64 {
            return Err(MmapError::InvalidViewSize {
                len: usize::try_from(len).unwrap_or(usize::MAX),
                element_size: size,
            });
        }
        let map = Mmap::snapshot(file, 0, Some(size), true, usize::MAX)?;
        map.view::<T>()?;
        Ok(Self {
            map,
            path,
            record: PhantomData,
        })
    }
    /// Writes the record back in place and synchronizes its file.
    pub fn flush(&self) -> Result<()> {
        self.map.flush()
    }

    /// Replaces the record's file as a whole: the record is written to a
    /// temporary file in the same directory, synced, and renamed over the
    /// original. A directory sync error can occur after replacement.
    ///
    /// The destination is the absolute path resolved once at create/open.
    /// Changing the working directory cannot redirect a flush. Coordinate
    /// external renames, symlink changes and writers: this operation replaces
    /// the current directory entry even if its identity changed. Existing
    /// handles, locks and hard links continue to refer to the previous file.
    pub fn flush_atomic(&self) -> Result<()> {
        self.map.replace_file(&self.path)
    }
}
impl<T: ZeroCopyView> Deref for MmapStruct<T> {
    type Target = T;
    fn deref(&self) -> &T {
        bytemuck::from_bytes(&self.map)
    }
}
impl<T: ZeroCopyView> DerefMut for MmapStruct<T> {
    fn deref_mut(&mut self) -> &mut T {
        bytemuck::from_bytes_mut(&mut self.map)
    }
}
