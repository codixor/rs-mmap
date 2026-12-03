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
