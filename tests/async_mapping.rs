#![cfg(all(feature = "tokio", any(unix, windows)))]
use rs_mmap::{MmapOptions, ReadOnlyFile};
use std::sync::Arc;

#[test]
fn pool_opens_copies_and_flushes() {
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().set_len(8).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let options = || MmapOptions::new().path(file.path());
            assert_eq!(options().open_async().await.unwrap().len(), 8);
            let before = options().map_readonly_async().await.unwrap();
            let mut writable = options().map_readwrite_async().await.unwrap();
            writable.as_mut_slice().copy_from_slice(b"snapshot");
            Arc::new(writable).flush_async().await.unwrap();
            assert_eq!(before.as_slice(), &[0; 8]);
            let source = Arc::new(ReadOnlyFile::new(file.reopen().unwrap()).unwrap());
            assert_eq!(source.clone().snapshot_async(1, 3).await.unwrap(), b"nap");
            assert!(source.snapshot_async(8, 1).await.is_err());
        });
}

#[test]
fn owned_snapshots_enforce_limits_even_on_verified_files() {
    fn check(file: std::fs::File, direct: bool) {
        let source = Arc::new(ReadOnlyFile::new(file).unwrap().max_snapshot(3));
        assert_eq!(source.view(1, 3).unwrap().is_file_mapped(), direct);
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                assert_eq!(source.clone().snapshot_async(1, 3).await.unwrap(), b"bcd");
                assert!(matches!(
                    source.snapshot_async(0, 4).await,
                    Err(rs_mmap::MmapError::SnapshotTooLarge { len: 4, limit: 3 })
                ));
            });
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), b"abcd").unwrap();
    check(file.reopen().unwrap(), false);
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        use std::io::Write;
        let mut file =
            std::fs::File::from(memfd_create("snapshot-limit", MemfdFlags::ALLOW_SEALING).unwrap());
        file.write_all(b"abcd").unwrap();
        fcntl_add_seals(&file, SealFlags::WRITE | SealFlags::SHRINK).unwrap();
        check(file, true);
    }
}
