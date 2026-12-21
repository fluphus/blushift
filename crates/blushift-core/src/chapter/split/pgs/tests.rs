use super::*;

fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut data = vec![kind];
    data.extend_from_slice(&(body.len() as u16).to_be_bytes());
    data.extend_from_slice(body);
    data
}

fn pcs(state: u8, object: Option<u16>) -> Vec<u8> {
    let mut body = vec![
        7,
        128,
        4,
        56,
        0x10,
        0,
        1,
        state,
        0,
        0,
        u8::from(object.is_some()),
    ];
    if let Some(id) = object {
        body.extend_from_slice(&id.to_be_bytes());
        // Forced, cropped, positioned at (12, 24).
        body.extend_from_slice(&[0, 0xc0, 0, 12, 0, 24, 0, 0, 0, 0, 0, 2, 0, 1]);
    }
    segment(PCS, &body)
}

fn windows() -> Vec<u8> {
    segment(WDS, &[1, 0, 0, 12, 0, 24, 0, 2, 0, 1])
}

fn palette() -> Vec<u8> {
    segment(PDS, &[0, 0, 0, 16, 128, 128, 0, 1, 235, 128, 128, 255])
}

fn object(id: u8) -> Vec<u8> {
    // Two pixels of color 1 and an end-of-line marker.
    segment(ODS, &[0, id, 0, 0xc0, 0, 0, 8, 0, 2, 0, 1, 1, 1, 0, 0])
}

fn packet(at: u64, parts: &[Vec<u8>]) -> Packet {
    let mut data = parts.concat();
    data.extend_from_slice(&[END, 0, 0]);
    Packet {
        start_ns: at,
        duration_ns: None,
        data,
    }
}

fn epoch(at: u64) -> Packet {
    packet(
        at,
        &[pcs(EPOCH_START, Some(1)), windows(), palette(), object(1)],
    )
}

fn clear(at: u64) -> Packet {
    packet(at, &[pcs(0, None), windows()])
}

fn cut(input: &[Packet], ranges: &[(u64, u64)]) -> Vec<Packet> {
    let out = clip(input, ranges, &AtomicBool::new(false)).unwrap();
    assert!(out.windows(2).all(|p| p[0].start_ns < p[1].start_ns));
    assert!(out.iter().all(|p| p.duration_ns != Some(0)));
    out
}

fn events(output: &[Packet]) -> Vec<(u64, bool)> {
    output
        .iter()
        .map(|p| (p.start_ns, p.data[13] != 0))
        .collect()
}

fn split_segments(input: &[Packet]) -> Vec<Packet> {
    let mut packets = Vec::new();
    for p in input {
        let mut bytes = &p.data[..];
        while !bytes.is_empty() {
            let (piece, rest) = bytes.split_at(3 + usize::from(be16(&bytes[1..])));
            packets.push(Packet {
                start_ns: p.start_ns,
                duration_ns: None,
                data: piece.to_vec(),
            });
            bytes = rest;
        }
    }
    packets
}

#[test]
fn native_groups_and_individually_packetized_segments_round_trip() {
    let input = [epoch(10), packet(12, &[pcs(0, Some(1))]), clear(20)];
    assert_eq!(cut(&input, &[(0, 22)]), input);
    assert_eq!(cut(&split_segments(&input), &[(0, 22)]), input);
    assert_eq!(cut(&input, &[(0, 12), (12, 20)]), input);
}

#[test]
fn episode_cut_replays_forced_cropped_image_and_ends_it_in_both_parts() {
    let input = [epoch(10), clear(20)];
    let left = cut(&input, &[(0, 15)]);
    let right = cut(&input, &[(15, 25)]);
    assert_eq!(events(&left), [(10, true), (15, false)]);
    assert_eq!(events(&right), [(0, true), (5, false)]);
    assert_eq!(left[0].data, input[0].data);
    assert_eq!(right[0].data, input[0].data);
    assert_eq!(right[1].data, input[1].data);
    assert!(cut(&input, &[(0, 10)]).is_empty());
    assert!(cut(&input, &[(20, 25)]).is_empty());
    assert_eq!(cut(&input, &[(10, 20)]), [epoch(0), clear(10)]);
}

#[test]
fn unclosed_display_spanning_many_ranges_is_written_only_once() {
    let ranges: Vec<_> = (0..64).map(|i| (i * 4 + 1, i * 4 + 3)).collect();
    let output = cut(&[epoch(0)], &ranges);
    assert_eq!(events(&output), [(0, true), (128, false)]);
    let mut marker = pcs(0, None);
    marker[9] = 2;
    assert_eq!(output[1], packet(128, &[marker, windows()]));
}

#[test]
fn data_after_the_cut_is_never_brought_back_by_a_late_clear() {
    let input = [
        epoch(1),
        epoch(8),
        packet(12, &[pcs(0, None), palette(), object(7)]),
    ];
    let out = cut(&input, &[(0, 4)]);
    assert_eq!(out, cut(&input[..1], &[(0, 4)]));
    let mut ending = epoch(4);
    ending.duration_ns = Some(0);
    assert_eq!(cut(&[ending], &[(4, 8)]), cut(&[epoch(4)], &[(4, 8)]));
}

#[test]
fn a_palette_update_after_a_removed_movement_is_a_full_composition() {
    let mut moved = pcs(0, Some(1));
    moved[19] = 13;
    let mut update = moved.clone();
    update[11] = 0x80;
    let input = [
        epoch(1),
        packet(3, std::slice::from_ref(&moved)),
        packet(5, &[update, palette()]),
        clear(8),
    ];
    let out = cut(&input, &[(0, 2), (5, 10)]);
    assert_eq!(out[1], packet(2, &[moved, windows(), palette()]));
    assert_eq!(cut(&input, &[(0, 10)]), input);
}

#[test]
fn removed_gap_does_not_leak_or_duplicate_a_clear_at_replacement() {
    let input = [epoch(1), clear(8), epoch(12), clear(21)];
    let blank = cut(&input, &[(2, 4), (10, 14)]);
    assert_eq!(
        events(&blank),
        [(0, true), (2, false), (4, true), (6, false)]
    );
    let replace = cut(&input, &[(2, 4), (12, 14)]);
    assert_eq!(events(&replace), [(0, true), (2, true), (4, false)]);
    let resumed = cut(&input, &[(2, 4), (15, 30)]);
    assert_eq!(events(&resumed), [(0, true), (2, true), (8, false)]);
    assert_eq!(cut(&input, &[(8, 12)]), []);
}

#[test]
fn a_shorter_block_duration_does_not_move_an_explicit_pgs_clear() {
    let mut image = epoch(1);
    image.duration_ns = Some(4500);
    let input = [image, clear(7751)];
    assert_eq!(cut(&input, &[(0, 9000)]), input);
    let clipped = cut(&input, &[(1835, 9000)]);
    assert_eq!(events(&clipped), [(0, true), (5916, false)]);
    assert_eq!(clipped[0].duration_ns, Some(2666));
    assert!(cut(&input, &[(4501, 9000)]).is_empty());
    let no_clear = cut(&input[..1], &[(0, 9000)]);
    assert_eq!(events(&no_clear), [(1, true), (4501, false)]);
}

#[test]
fn positive_block_duration_caps_lifetime_and_is_clipped_on_both_sides() {
    let mut image = epoch(1);
    image.duration_ns = Some(8);
    let input = [image, clear(14), epoch(17)];
    let output = cut(&input, &[(3, 6), (8, 11), (16, 21)]);
    assert_eq!(
        events(&output),
        [(0, true), (4, false), (7, true), (11, false)]
    );
    assert_eq!(output[0].duration_ns, Some(4));
    assert!(cut(&input, &[(9, 12)]).is_empty());
    let mut earlier = epoch(3);
    earlier.duration_ns = Some(100);
    let out = cut(&[earlier, clear(7)], &[(0, 10)]);
    assert_eq!(out[0].duration_ns, Some(4));
    assert_eq!(events(&out), [(3, true), (7, false)]);
}

#[test]
fn same_timestamp_replacement_uses_previous_definitions_without_flashing() {
    let mut grouped = epoch(4);
    grouped
        .data
        .extend_from_slice(&packet(4, &[pcs(0, Some(1))]).data);
    let input = [grouped, clear(9)];
    let result = cut(&input, &[(4, 10)]);
    assert_eq!(result, [epoch(0), clear(5)]);
    assert!(cut(&[epoch(4), clear(4)], &[(1, 6)]).is_empty());
    let change = packet(9, &[pcs(0, Some(1))]);
    assert_eq!(cut(&[epoch(1), clear(9), change], &[(9, 11)])[0], epoch(0));
}

#[test]
fn dropped_palette_updates_and_fragmented_objects_reappear_on_first_use() {
    let first = segment(ODS, &[0, 1, 1, 0x80, 0, 0, 8, 0, 2, 0, 1, 1]);
    let last = segment(ODS, &[0, 1, 1, 0x40, 1, 0, 0]);
    let update = segment(PDS, &[0, 1, 1, 80, 128, 128, 255]);
    let mut changed = pcs(0, Some(1));
    changed[11] = 0x80;
    let input = [
        epoch(1),
        packet(3, &[pcs(0, Some(1)), update, first.clone(), last.clone()]),
        packet(6, &[changed, segment(PDS, &[0, 2, 0, 30, 128, 128, 0])]),
        packet(8, &[pcs(0, Some(1))]),
        clear(10),
    ];
    let merged = segment(PDS, &[0, 2, 0, 30, 128, 128, 0, 1, 80, 128, 128, 255]);
    let out = cut(&split_segments(&input), &[(7, 11)]);
    let expected = packet(
        0,
        &[pcs(EPOCH_START, Some(1)), windows(), merged, first, last],
    );
    assert_eq!(out[0], expected);
    assert_eq!(out[1].data, input[3].data);
    assert_eq!(events(&out), [(0, true), (1, true), (3, false)]);
    let joined = cut(&input, &[(1, 2), (6, 10)]);
    assert_eq!(
        events(&joined),
        [(0, true), (1, true), (3, true), (5, false)]
    );
    let mut normal = expected.data;
    normal[10] = 0;
    assert_eq!(joined[1].data, normal);
}

#[test]
fn later_reference_to_a_different_cached_object_does_not_repeat_large_images() {
    let mut both = pcs(0, Some(2));
    both[13] = 2;
    both.extend_from_slice(&pcs(0, Some(1))[14..]);
    let length = (both.len() - 3) as u16;
    both[1..3].copy_from_slice(&length.to_be_bytes());
    let input = [
        packet(
            1,
            &[
                pcs(EPOCH_START, Some(1)),
                windows(),
                palette(),
                object(1),
                object(2),
            ],
        ),
        packet(2, &[pcs(0, Some(1))]),
        packet(3, std::slice::from_ref(&both)),
        packet(4, std::slice::from_ref(&both)),
        clear(5),
    ];
    let out = cut(&input, &[(2, 6)]);
    assert_eq!(out[0], epoch(0));
    assert_eq!(out[1], packet(1, &[both, windows(), object(2)]));
    assert_eq!(out[2].data, input[3].data);
    assert_eq!(cut(&out, &[(0, 4)]), out);
}

#[test]
fn separate_palette_ids_survive_clears_and_sparse_updates() {
    let second = segment(PDS, &[7, 5, 1, 120, 128, 128, 255, 255, 16, 128, 128, 0]);
    let mut use_second = pcs(0, Some(1));
    use_second[12] = 7;
    let input = [
        packet(
            1,
            &[
                pcs(EPOCH_START, Some(1)),
                windows(),
                palette(),
                second,
                object(1),
            ],
        ),
        clear(3),
        packet(
            6,
            &[
                use_second.clone(),
                segment(PDS, &[7, 6, 255, 32, 128, 128, 0]),
            ],
        ),
        packet(8, &[pcs(0, Some(1))]),
        clear(10),
    ];
    let out = cut(&input, &[(5, 11)]);
    use_second[10] = EPOCH_START;
    let merged = segment(PDS, &[7, 6, 1, 120, 128, 128, 255, 255, 32, 128, 128, 0]);
    assert_eq!(
        out[0],
        packet(1, &[use_second, windows(), merged, object(1)])
    );
    assert_eq!(out[1], packet(3, &[pcs(0, Some(1)), windows(), palette()]));
    assert_eq!(out[2], clear(5));
}

fn invalid(input: &[Packet]) {
    let error = clip(input, &[(0, 20)], &AtomicBool::new(false)).unwrap_err();
    assert!(!error.is_ascii());
}

#[test]
fn malformed_segments_and_dangling_references_fail_explicitly() {
    for data in [
        vec![],
        vec![PCS, 0],
        vec![PCS, 0, 2, 0],
        vec![END, 0, 0],
        vec![0x50, 0x47, 0, 0],
        pcs(0, None),
        [pcs(0, None), vec![END, 0, 1, 0]].concat(),
    ] {
        invalid(&[Packet {
            start_ns: 1,
            duration_ns: None,
            data,
        }]);
    }
    for bad in [
        segment(PCS, &[0; 10]),
        segment(WDS, &[2, 0]),
        segment(PDS, &[0, 0, 1]),
        segment(ODS, &[0, 1, 0, 0x40, 1]),
        segment(ODS, &[0, 1, 0, 0x80, 0, 0, 8, 0, 2, 0, 1, 1]),
        segment(ODS, &[0, 1, 0, 0xc0, 0, 0, 8, 0, 2, 0, 1, 1]),
        segment(0x99, &[]),
    ] {
        invalid(&[packet(1, &[pcs(0, None), bad])]);
    }
    let mut crop = pcs(0, Some(1));
    crop.pop();
    crop[2] -= 1;
    invalid(&[packet(1, &[crop])]);
    let mut bad_window = pcs(0, Some(1));
    bad_window[16] = 9;
    invalid(&[epoch(1), packet(2, &[bad_window])]);
    invalid(&[packet(1, &[pcs(0, Some(1)), object(1)])]);
    invalid(&[packet(1, &[pcs(0, Some(1)), palette()])]);
    for state in [0x40, EPOCH_START] {
        invalid(&[epoch(1), packet(2, &[pcs(state, Some(1))])]);
    }
}

#[test]
fn invalid_order_overflow_and_cancellation_are_reported() {
    invalid(&[epoch(5), clear(4)]);
    let mut huge = epoch(1);
    huge.duration_ns = Some(u64::MAX);
    invalid(&[huge]);
    let no = AtomicBool::new(false);
    assert!(clip(&[], &[(2, 2)], &no).is_err());
    assert!(clip(&[], &[(1, 3), (2, 5)], &no).is_err());
    assert!(clip(&[], &[], &AtomicBool::new(true))
        .unwrap_err()
        .contains("取消"));
    let near_end = cut(&[epoch(u64::MAX - 1)], &[(u64::MAX - 1, u64::MAX)]);
    assert_eq!(events(&near_end), [(0, true), (1, false)]);
}
