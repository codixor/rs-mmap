#![cfg(all(feature = "numa", any(unix, windows)))]
use rs_mmap::{Mmap, MmapError, NumaNode, ReadOnlyMmap, ReadWrite};

#[test]
fn placement_rejects_heap_storage_and_invalid_nodes() {
    let bytes = ReadOnlyMmap::from_vec(vec![1; 16]);
    assert!(matches!(
        bytes.bind_to_node(NumaNode(0)),
        Err(MmapError::UnsupportedPlatform)
    ));
    let map = Mmap::<ReadWrite>::anonymous(4096).unwrap();
    assert!(map.bind_to_node(NumaNode(u32::MAX)).is_err());
    #[cfg(not(target_os = "linux"))]
    assert!(matches!(
        map.bind_to_node(NumaNode(0)),
        Err(MmapError::UnsupportedPlatform)
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn placement_requests_a_real_node_or_reports_the_os_restriction() {
    let node = NumaNode::current().unwrap();
    let map = Mmap::<ReadWrite>::anonymous(4096).unwrap();
    match map.bind_to_node(node) {
        Ok(()) => (),
        Err(MmapError::Io(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
            ) =>
        {
            eprintln!("kernel denied placement: {e}");
        }
        Err(e) => panic!("node binding failed: {e}"),
    }
}

#[test]
fn unclassified_imports_do_not_claim_numa_support() {
    let raw = memmap2::MmapMut::map_anon(4096).unwrap();
    let map = Mmap::<ReadWrite>::from(raw);
    assert!(matches!(
        map.bind_to_node(NumaNode(0)),
        Err(MmapError::UnsupportedPlatform)
    ));
    let raw = memmap2::MmapMut::map_anon(4096)
        .unwrap()
        .make_read_only()
        .unwrap();
    assert!(matches!(
        ReadOnlyMmap::from(raw).bind_to_node(NumaNode(0)),
        Err(MmapError::UnsupportedPlatform)
    ));
}
