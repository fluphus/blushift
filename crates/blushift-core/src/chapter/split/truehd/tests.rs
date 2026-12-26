use super::*;
use crate::chapter::split::sidecar::{field, uint};
use crate::platform::test_support::temp_root;
use std::fs;

fn frame(len: usize, number: u16, sync: bool) -> Vec<u8> {
    let mut bytes = vec![0; len];
    bytes[..2].copy_from_slice(&(0x9000 | len as u16 / 2).to_be_bytes());
    bytes[2..4].copy_from_slice(&number.to_be_bytes());
    if sync {
        bytes[4..8].copy_from_slice(&[0xf8, 0x72, 0x6f, 0xba]);
    }
    bytes
}

fn block(start: u64, offset: u64, len: usize, lacing: u8, frames: u16) -> Block {
    Block {
        start,
        offset,
        len: len as u32,
        lacing,
        frames,
    }
}

#[test]
fn restart_signature_must_be_at_the_unit_boundary_and_not_mlp() {
    let mut bytes = frame(60, 1, true);
    assert_eq!(unit_ns(&bytes).unwrap(), 833333);
    assert!(!major(&bytes[..20]));
    for code in [0, 1, 2, 8, 9, 10] {
        bytes[8] = code << 4;
        assert_eq!(
            unit_ns(&bytes).unwrap(),
            if code < 8 { 833333 } else { 907029 }
        );
    }
    bytes[8] = 0xf0;
    assert!(unit_ns(&bytes).is_err());
    bytes[7] = 0xbb;
    bytes[12..16].copy_from_slice(&[0xf8, 0x72, 0x6f, 0xba]);
    assert!(!major(&bytes));
    let table = [(7, b"A_MLP".as_slice()), (4, b"A_TRUEHD"), (9, b"A_TRUEHD")]
        .map(|(num, codec)| {
            field(
                0xae,
                &[uint(0xd7, num), uint(0x83, 2), field(0x86, codec)].concat(),
            )
        })
        .concat();
    assert_eq!(
        super::super::SplitTracks::from_table(&table).map(|ids| ids.true_hd),
        Some(vec![1, 2])
    );
}

#[test]
fn each_lacing_kind_preserves_actual_bytes_including_ten_byte_final_au() {
    for (kind, head, sizes) in [
        (0, vec![], vec![32]),
        (2, vec![255, 5, 12], vec![260, 12, 10]),
        (4, vec![], vec![32, 32, 32]),
        (6, vec![0xa0, 0xb5, 0xc1], vec![32, 22, 24, 10]),
    ] {
        let units: Vec<_> = sizes
            .into_iter()
            .enumerate()
            .map(|(n, len)| frame(len, n as u16, n == 0))
            .collect();
        let data = [head, units.concat()].concat();
        let mut actual = vec![];
        block(0, 0, data.len(), kind, units.len() as u16)
            .each(&data, |i, au| {
                assert_eq!(actual.len(), i);
                actual.push(au.to_owned());
                Ok(())
            })
            .unwrap();
        assert_eq!(actual, units);
    }
}

#[test]
fn rejects_truncated_oversized_and_inconsistent_laces() {
    let mut forged = frame(12, 1, false);
    forged[1] = 10;
    for (kind, count, bytes) in [
        (0, 1, forged),
        (0, 2, vec![0; 30]),
        (0, 1, vec![]),
        (2, 2, vec![255; 64]),
        (4, 2, vec![0; 19]),
        (6, 3, vec![0xa0, 0x80]),
        (6, 2, vec![0]),
        (6, 2, vec![1, 2]),
        (6, 3, vec![0x88, 0x01, 0, 0, 0, 0, 0, 0, 0]),
        (2, 1, vec![10; 24]),
        (4, 257, vec![]),
        (
            2,
            2,
            [vec![10], frame(12, 1, false), frame(8, 2, false)].concat(),
        ),
    ] {
        assert!(block(0, 0, bytes.len(), kind, count)
            .each(&bytes, |_, _| Ok(()))
            .is_err());
    }
}

fn sample(path: &Path) -> Source {
    Source {
        path: path.to_owned(),
        video: true,
        cuts: VecDeque::from([MS, 4 * MS]),
        windows: vec![Windows::default()],
        budget: MAX_REFS,
        leads: vec![0; 2],
    }
}

#[test]
fn matches_inside_laced_block_after_keyframe_alignment_and_before_a_later_sync() {
    let root = temp_root("truehd-window");
    let path = root.join("sample");
    let mut source = sample(&path);
    let units: Vec<_> = (0..12)
        .map(|n| frame(32, n, n == 0 || n == 2 || n == 9))
        .collect();
    fs::write(&path, units.concat()).unwrap();
    source.block(0, block(0, 0, 192, 4, 6)).unwrap();
    source.keyframe(5 * MS).unwrap();
    source.block(0, block(5 * MS, 192, 192, 4, 6)).unwrap();
    let track = Track::default();
    let cancel = AtomicBool::new(false);
    assert_eq!(source.windows[0].selected.len(), 2); // overlapping windows
    assert_eq!(
        source.prefix(&track, 5 * MS, &units[6], &cancel).unwrap(),
        units[2..6]
    );
    assert!(source
        .prefix(&track, 5 * MS, &units[9], &cancel)
        .unwrap()
        .is_empty());
    assert!(source
        .prefix(&track, 5 * MS, &frame(32, 99, false), &cancel)
        .is_err());
    assert!(source
        .prefix(&track, 1000 * MS, &units[6], &cancel)
        .is_err());
    let error = source
        .prefix(&track, 5 * MS, &units[6], &AtomicBool::new(true))
        .unwrap_err();
    assert!(error.contains("MKV_SPLIT_CANCELLED"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn never_cross_a_clock_gap_or_expand_an_unbounded_restart_window() {
    let root = temp_root("truehd-gap");
    let path = root.join("sample");
    let units: Vec<_> = (0..131).map(|i| frame(32, i, i == 0)).collect();
    fs::write(&path, units.concat()).unwrap();
    let track = Track::default();
    let cancel = AtomicBool::new(false);
    let mut source = sample(&path);
    source.block(0, block(0, 0, 32, 0, 1)).unwrap();
    source.keyframe(9 * MS).unwrap();
    source.block(0, block(9 * MS, 32, 32, 0, 1)).unwrap();
    assert!(source.prefix(&track, 9 * MS, &units[1], &cancel).is_err());
    assert!(source.block(0, block(MS, 64, 32, 0, 1)).is_err());
    let mut source = sample(&path);
    source.block(0, block(0, 0, 32 * 131, 4, 131)).unwrap();
    source.keyframe(109 * MS).unwrap();
    assert!(source
        .prefix(&track, 109 * MS, &units[130], &cancel)
        .is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bounds_index_and_accepts_only_unambiguous_access_units() {
    let mut w = Windows::default();
    let mut budget = 2;
    for i in 0..3000 {
        w.push(block(i * MS, i * 32, 32, 0, 1), &mut budget)
            .unwrap();
    }
    assert_eq!(w.recent.len(), 2048);
    assert!(w.mark(3000 * MS, &mut budget).is_err());
    let root = temp_root("truehd-identical");
    let path = root.join("sample");
    let units = [
        frame(32, 0, true),
        frame(32, 1, false),
        frame(32, 0, true),
        frame(32, 1, false),
    ];
    for middle in [&units[2], &frame(32, 2, false)] {
        let payload = [&units[0], &units[1], middle, &units[3]];
        fs::write(&path, payload.map(Vec::as_slice).concat()).unwrap();
        let mut source = sample(&path);
        source.block(0, block(0, 0, 128, 4, 4)).unwrap();
        source.keyframe(2 * MS).unwrap();
        let error = source
            .prefix(
                &Track::default(),
                2 * MS,
                &units[1],
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(error.contains("MKV_SPLIT_TRUEHD_FAILED"));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn verifies_each_discarded_unit_separately_from_the_audible_lace() {
    let mut h = Header::default();
    h.tracks.push(Track::default());
    let units: Vec<_> = (0..4).map(|i| frame(32, i, i == 0)).collect();
    let leads = vec![Lead {
        id: 0,
        step: 833333,
        units: units[..2].to_vec(),
        path: PathBuf::new(),
    }];
    let mut audit = Audit::new(&h, &leads);
    for (i, au) in units[..2].iter().enumerate() {
        audit
            .block(0, block(i as u64 * MS, 0, 32, 0, 1), au, 833334)
            .unwrap();
    }
    audit
        .block(0, block(2 * MS, 0, 64, 4, 2), &units[2..].concat(), 0)
        .unwrap();
    assert_eq!(
        audit.body[0].hash.clone().finalize(),
        Sha256::digest(units[2..].concat())
    );
    assert_eq!(audit.body[0].first_ns, Some(2 * MS));
    let mut bad = units[0].clone();
    bad[12] ^= 1;
    assert!(Audit::new(&h, &leads)
        .block(0, block(0, 0, 32, 0, 1), &bad, 833334)
        .unwrap_err()
        .contains("MKV_SPLIT_VERIFY_FAILED"));
    for padding in [0, -833334, 833333, 833335] {
        assert!(Audit::new(&h, &leads)
            .block(0, block(0, 0, 32, 0, 1), &units[0], padding)
            .is_err());
    }
    assert!(Audit::new(&h, &leads)
        .block(0, block(0, 0, 128, 4, 4), &units.concat(), 833334)
        .is_err());
    assert!(audit
        .block(0, block(3 * MS, 0, 32, 0, 1), &units[3], 833334)
        .is_err());
}

#[test]
fn discard_count_and_common_epoch_cover_all_truehd_sample_clocks() {
    for (step, rate) in [(833333u64, 48000u64), (907029, 44100)] {
        for multiplier in [1, 2, 4] {
            let product = discard_ns(step) as u64 * rate * multiplier;
            assert_eq!(product / 1_000_000_000, 40 * multiplier);
            assert_eq!((product + 500_000_000) / 1_000_000_000, 40 * multiplier);
        }
        for n in 1..=MAX_UNITS {
            let exact = (n as u64 * 40 * 1_000_000_000).div_ceil(rate);
            assert_eq!(span_ns(n, step), exact.div_ceil(MS) * MS);
        }
    }
}
