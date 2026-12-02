use everything_mac_sdk::{EventFlag, EventType, ScanType};

#[test]
fn event_type_and_scan_type_cross_matrix() {
    // Each flag combination yields expected EventType and ScanType without panics.
    let cases = [
        (EventFlag::ItemIsFile, EventType::File),
        (EventFlag::ItemIsDir, EventType::Dir),
        (EventFlag::ItemIsSymlink, EventType::Symlink),
        (EventFlag::IsHardlink, EventType::Hardlink),
        (EventFlag::IsLastHardlink, EventType::Hardlink),
        (EventFlag::None, EventType::Unknown),
    ];

    for (flag, expected_type) in cases {
        assert!(matches!(flag.event_type(), t if t == expected_type));
    }

    // ScanType expectations: RootChanged => ReScan, HistoryDone => Nop, Dir bits => Folder, File bits => SingleNode.
    assert!(matches!(
        (EventFlag::RootChanged).scan_type(),
        ScanType::ReScan
    ));
    assert!(matches!(
        (EventFlag::HistoryDone).scan_type(),
        ScanType::Nop
    ));
    assert!(matches!(
        (EventFlag::ItemIsDir).scan_type(),
        ScanType::Folder
    ));
    assert!(matches!(
        (EventFlag::ItemIsFile).scan_type(),
        ScanType::SingleNode
    ));
}
