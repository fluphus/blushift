use super::*;
use crate::chapter::split::{
    sidecar::{field, uint},
    PlannedSplitRange,
};
use crate::platform::test_support::temp_root;

const SECOND: u64 = 1_000_000_000;
const LEAD: u64 = 5_000_000;
const FRACTION: u64 = 333_333;

fn mark(uid: u64, from: u64, to: u64) -> Vec<u8> {
    field(
        0xb6,
        &[
            uint(0x73c4, uid),
            uint(0x91, from),
            uint(0x92, to),
            field(0x80, &field(0x85, format!("日本語 {uid}").as_bytes())),
        ]
        .concat(),
    )
}

fn video(marks: &[Vec<u8>]) -> Vec<u8> {
    let track = field(
        0xae,
        &[uint(0xd7, 1), uint(0x83, 1), field(0x86, b"V_VP8")].concat(),
    );
    let body = [
        field(0x1654ae6b, &track),
        field(0x1043a770, &field(0x45b9, &marks.concat())),
        field(0x1f43b675, b"media"),
        field(0x1c53bb6b, b"index"),
    ]
    .concat();
    [field(0x1a45dfa3, b""), field(0x18538067, &body)].concat()
}

fn run_case(source: Vec<u8>, left: Vec<u8>, right: Vec<u8>, cut: u64) -> (Vec<u8>, Vec<u8>) {
    run_with_video_start(source, left, right, cut, None)
}

fn run_with_video_start(
    source: Vec<u8>,
    left: Vec<u8>,
    right: Vec<u8>,
    cut: u64,
    aligned: Option<u64>,
) -> (Vec<u8>, Vec<u8>) {
    let root = temp_root("shared-chapter");
    let segment = |index, start_ns, end_ns| PlannedSplitSegment {
        index,
        file_name: String::new(),
        target_path: PathBuf::new(),
        ranges: vec![PlannedSplitRange { start_ns, end_ns }],
    };
    let plan = MkvSplitPlan {
        source_mkv: root.join("source.mkv"),
        output_dir: root.clone(),
        parts_spec: String::new(),
        total_duration_ns: None,
        source_duration_ns: None,
        true_hd_preroll: true,
        segments: vec![segment(0, 0, Some(cut)), segment(1, cut, None)],
    };
    let a = root.join("a.mkv");
    let b = root.join("b.mkv");
    fs::write(&plan.source_mkv, &source).unwrap();
    fs::write(&a, &left).unwrap();
    fs::write(&b, &right).unwrap();
    let staged = [
        (&plan.segments[0], a.clone(), left.len() as u64),
        (&plan.segments[1], b.clone(), right.len() as u64),
    ];
    for _ in 0..2 {
        clean(&plan, &staged, &AtomicBool::new(false), |i| {
            if i == 0 {
                (Some((0, aligned.unwrap_or(cut))), 0)
            } else {
                (aligned.map(|start| (start, 2 * SECOND)), LEAD)
            }
        })
        .unwrap();
    }
    assert_eq!(fs::read(&plan.source_mkv).unwrap(), source);
    let (x, y) = (fs::read(&a).unwrap(), fs::read(&b).unwrap());
    for (old, new) in [(&left, &x), (&right, &y)] {
        assert_eq!(new.len(), old.len());
        assert_eq!(new[new.len() - 20..], old[old.len() - 20..]);
    }
    fs::remove_dir_all(root).unwrap();
    (x, y)
}

#[test]
fn removes_only_an_equal_uid_sliver_and_keeps_the_common_lead() {
    let cut = SECOND + FRACTION;
    let source = video(&[mark(101, 0, cut), mark(102, cut, 2 * SECOND)]);
    // mkvmerge can reassign the UIDs when it creates the pair.
    let left = video(&[mark(1, 0, SECOND)]);
    let right = video(&[
        mark(1, LEAD, LEAD + FRACTION),
        mark(2, LEAD + FRACTION, LEAD + SECOND),
    ]);
    let (x, y) = run_case(source.clone(), left.clone(), right.clone(), cut);
    assert_eq!(x, left);
    assert_ne!(y, right);
    assert!(y
        .windows(mark(2, LEAD, LEAD + SECOND).len())
        .any(|bytes| bytes == mark(2, LEAD, LEAD + SECOND)));
    assert!(!y.windows(4).any(|s| s == [0x73, 0xc4, 0x81, 1]));
    // A manual cut or a short chapter with its own UID is not a duplicate.
    let other = video(&[mark(3, 0, SECOND)]);
    for (left, cut) in [(other, cut), (left, SECOND)] {
        let (x, y) = run_case(source.clone(), left.clone(), right.clone(), cut);
        assert_eq!((x, y), (left, right.clone()));
    }
}

#[test]
fn drops_zero_length_and_fractional_tails_but_preserves_real_short_chapters() {
    for gap in [0, FRACTION, 500_000] {
        let cut = SECOND - gap;
        let source = video(&[mark(1, 0, cut), mark(2, cut, 2 * SECOND)]);
        let left = video(&[mark(1, 0, cut), mark(2, cut, SECOND)]);
        let right = video(&[mark(2, LEAD, LEAD + SECOND)]);
        let (x, y) = run_case(source, left.clone(), right.clone(), cut);
        assert_eq!(y, right);
        assert_eq!(x == left, gap >= 500_000);
        let tiny = video(&[
            mark(1, 0, cut),
            mark(2, cut, cut + 1),
            mark(3, cut + 1, 2 * SECOND),
        ]);
        assert_eq!(run_case(tiny, left.clone(), right, cut).0, left);
    }
}

#[test]
fn open_ended_markers_follow_video_even_when_a_final_audio_packet_runs_longer() {
    let cut = SECOND - FRACTION;
    let source = video(&[mark(101, 0, cut), mark(102, cut, 2 * SECOND)]);
    let open = field(0xb6, &[uint(0x73c4, 2), uint(0x91, cut)].concat());
    let left = video(&[mark(1, 0, cut), open]);
    let right = video(&[mark(2, LEAD, LEAD + SECOND)]);
    for (start, remove) in [
        (Some(SECOND), true),
        (Some(SECOND + 23_000_000), false),
        (None, false),
    ] {
        let (x, y) = run_with_video_start(source.clone(), left.clone(), right.clone(), cut, start);
        assert_eq!(x != left, remove);
        assert_eq!(y, right);
    }
}

#[test]
fn a_matching_uid_alone_does_not_prove_a_rounding_artifact() {
    let cut = SECOND + FRACTION;
    let source = video(&[mark(101, 0, cut), mark(102, cut, 2 * SECOND)]);
    let left = video(&[mark(1, 0, SECOND)]);
    let right = video(&[
        mark(1, LEAD, LEAD + FRACTION - 1),
        mark(2, LEAD + FRACTION - 1, LEAD + SECOND),
    ]);
    let (x, y) = run_case(source, left.clone(), right.clone(), cut);
    assert_eq!((x, y), (left, right));

    let cut = SECOND - FRACTION;
    let source = video(&[mark(101, 0, cut), mark(102, cut, 2 * SECOND)]);
    let left = video(&[mark(1, 0, cut), mark(2, cut, SECOND - 1)]);
    let right = video(&[mark(2, LEAD, LEAD + SECOND)]);
    let (x, y) = run_case(source, left.clone(), right.clone(), cut);
    assert_eq!((x, y), (left, right));
}

#[test]
fn isolated_selection_removes_only_the_exact_video_rounding_at_both_ends() {
    let root = temp_root("isolated-chapter");
    let start = SECOND + FRACTION;
    let end = 2 * SECOND - FRACTION;
    let original = video(&[
        mark(101, 0, start),
        mark(102, start, end),
        mark(103, end, 3 * SECOND),
    ]);
    let mut plan = MkvSplitPlan {
        source_mkv: root.join("source.mkv"),
        output_dir: root.clone(),
        parts_spec: String::new(),
        total_duration_ns: None,
        source_duration_ns: None,
        true_hd_preroll: true,
        segments: vec![PlannedSplitSegment {
            index: 0,
            file_name: String::new(),
            target_path: PathBuf::new(),
            ranges: vec![PlannedSplitRange {
                start_ns: start,
                end_ns: Some(end),
            }],
        }],
    };
    fs::write(&plan.source_mkv, &original).unwrap();
    let path = root.join("excerpt.mkv");
    let run = |plan: &MkvSplitPlan, clock, lead, gap| {
        let local_end = lead + SECOND;
        let excerpt = video(&[
            mark(1, lead, lead + gap),
            mark(2, lead + gap, local_end - gap),
            mark(3, local_end - gap, local_end),
        ]);
        fs::write(&path, &excerpt).unwrap();
        let staged = [(&plan.segments[0], path.clone(), excerpt.len() as u64)];
        for _ in 0..2 {
            clean(plan, &staged, &AtomicBool::new(false), |_| (clock, lead)).unwrap();
        }
        let result = fs::read(&path).unwrap();
        assert_eq!(result.len(), excerpt.len());
        let marks = Table::read(&path).unwrap().marks;
        if marks.len() == 1 {
            assert_eq!(marks[0].uid, 2);
            assert_eq!(marks[0].start, lead);
        } else {
            assert_eq!(result, excerpt);
        }
        marks.len()
    };
    let aligned = Some((SECOND, 2 * SECOND));
    for lead in [0, LEAD] {
        assert_eq!(run(&plan, aligned, lead, FRACTION), 1);
        assert_eq!(run(&plan, aligned, lead, FRACTION - 1), 3);
        assert_eq!(run(&plan, None, lead, FRACTION), 3);
        assert_eq!(
            run(
                &plan,
                Some((SECOND + 1_000_000, 2 * SECOND + 1_000_000)),
                lead,
                FRACTION
            ),
            3
        );
    }
    plan.segments[0].ranges[0].start_ns += 1;
    plan.segments[0].ranges[0].end_ns = Some(end + 1);
    assert_eq!(run(&plan, aligned, LEAD, FRACTION), 3);
    assert_eq!(fs::read(&plan.source_mkv).unwrap(), original);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn complex_editions_and_stale_or_linked_files_are_never_patched() {
    let a = mark(1, 0, SECOND);
    for item in [
        uint(0x45dd, 1),
        field(0xbf, b"1234"),
        field(0xb6, &a),
        a.clone(),
    ] {
        assert!(parse(&field(0x45b9, &[a.clone(), item].concat())).is_none());
    }
    let root = temp_root("edge-guard");
    let path = root.join("part.mkv");
    let data = video(&[a, mark(2, SECOND, SECOND)]);
    fs::write(&path, &data).unwrap();
    let table = Table::read(&path).unwrap();
    let other = root.join("other.mkv");
    fs::hard_link(&path, &other).unwrap();
    let guard = File::open(&other).unwrap();
    assert!(table.repair(&path, false).is_err());
    assert_eq!(fs::read(&other).unwrap(), data);
    drop(guard);
    fs::remove_file(&other).unwrap();
    let mut changed = data;
    changed[table.offset as usize] ^= 1;
    fs::write(&path, &changed).unwrap();
    assert!(table.repair(&path, false).is_err());
    assert_eq!(fs::read(&path).unwrap(), changed);
    fs::remove_dir_all(root).unwrap();
}
