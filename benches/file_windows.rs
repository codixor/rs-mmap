//! Snapshot and positional reads, plus a verified stable file on Linux.
//! The trusted cross-platform comparison lives in the ignored library benchmark.
#[cfg(any(unix, windows))]
mod native {
    use rs_mmap::ReadOnlyFile;
    include!("support/windows.rs");

    pub fn run(c: &mut Criterion) {
        let (file, len) = fixture();
        #[cfg(target_os = "linux")]
        let stable = {
            use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
            use std::io::{Seek, SeekFrom};
            let mut sealed = File::from(
                memfd_create("bench", MemfdFlags::ALLOW_SEALING | MemfdFlags::CLOEXEC).unwrap(),
            );
            let mut input = &file;
            input.seek(SeekFrom::Start(0)).unwrap();
            std::io::copy(&mut input, &mut sealed).unwrap();
            fcntl_add_seals(
                &sealed,
                SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
            )
            .unwrap();
            let source = ReadOnlyFile::new(sealed).unwrap();
            assert!(source.view(0, 1).unwrap().is_file_mapped());
            Some(source)
        };
        #[cfg(not(target_os = "linux"))]
        let stable: Option<ReadOnlyFile> = None;
        measure(c, &file, len, stable.as_ref());
    }
}
#[cfg(any(unix, windows))]
criterion::criterion_group!(benches, native::run);
#[cfg(any(unix, windows))]
criterion::criterion_main!(benches);
#[cfg(not(any(unix, windows)))]
fn main() {}
