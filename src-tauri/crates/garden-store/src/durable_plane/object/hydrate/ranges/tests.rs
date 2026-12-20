use super::*;
use crate::durable_plane::object::manifest::{Encoding, FileClass, PackSlice};
use std::collections::BTreeSet;

fn record() -> PackRecord {
    PackRecord {
        b3: "test".into(),
        size: 4 * MIB,
        class: FileClass::Hot,
    }
}

fn file(index: usize, offset: u64, size: u64) -> FileEntry {
    FileEntry {
        path: format!("graph/file{index}"),
        size,
        b3: String::new(),
        mtime_ns: 0,
        class: FileClass::Hot,
        loc: Location::Pack(PackSlice {
            pack: "test".into(),
            offset,
            size,
            encoding: Encoding::Raw,
        }),
    }
}

#[test]
fn no_gap_reads_even_for_overlaps_reused_members_and_scrambled_paths() {
    let files: Vec<_> = [
        (0, 2),
        (3, 1),
        (5, 3),
        (4, 3),
        (1, 2),
        (5, 3),
        (6, 1),
        (9, 1),
        (12, 1),
        (13, 2),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (start, len))| file(i, start, len))
    .collect();
    for mask in 0..1_usize << files.len() {
        let selected: Vec<_> = files
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(i, f)| (mask & (1 << i) != 0).then_some(f))
            .collect();
        let mut want: Vec<_> = selected.iter().map(|f| &f.path).collect();
        want.sort();
        let mut bytes = BTreeSet::new();
        let mut individual = 0;
        for file in &selected {
            let Location::Pack(s) = &file.loc else {
                unreachable!()
            };
            bytes.extend(s.offset..s.offset + s.size);
            individual += s.size;
        }
        let plan = group(&record(), selected).unwrap();
        let mut got = Vec::new();
        let mut requests = BTreeSet::new();
        let mut transferred = 0;
        for span in &plan {
            let end = span.range.offset + span.range.len;
            transferred += span.range.len;
            requests.extend(span.range.offset..end);
            assert!(!span.members.is_empty());
            for file in &span.members {
                let Location::Pack(s) = &file.loc else {
                    unreachable!()
                };
                assert!(s.offset >= span.range.offset && s.offset + s.size <= end);
                got.push(&file.path);
            }
        }
        got.sort();
        assert_eq!(got, want);
        assert_eq!(bytes, requests);
        assert!(transferred <= individual && plan.len() <= want.len());
        // The test pack fits in the cap, so no two reads even touch.
        assert!(plan
            .windows(2)
            .all(|w| w[0].range.offset + w[0].range.len < w[1].range.offset));
    }
}

#[test]
fn caps_and_bad_slices() {
    let files = [
        file(0, 7, MIB - 2),
        file(1, MIB + 5, 2),
        file(2, MIB + 7, 1),
        file(3, MIB + 8, MIB + 7),
    ];
    let spans = group(&record(), files.iter().collect()).unwrap();
    assert_eq!(
        spans.iter().map(|g| g.range.len).collect::<Vec<_>>(),
        [MIB, 1, MIB + 7]
    );
    for (offset, len) in [(1, 0), (4 * MIB, 1), (u64::MAX, 2), (10, u64::MAX)] {
        assert!(group(&record(), vec![&file(0, offset, len)]).is_err());
    }
    assert!(group(
        &PackRecord {
            b3: "different".into(),
            ..record()
        },
        vec![&files[0]]
    )
    .is_err());
}
