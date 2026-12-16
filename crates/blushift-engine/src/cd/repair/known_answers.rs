use super::*;

const STRIDE: u32 = 10;
const CTDB_ID: u32 = 0xf4a9_489e;
const TRACK_CRCS: [u32; 2] = [0x8977_21b3, 0xf6fd_aa13];

// Fixture generated with an independent Python implementation.
// Two 2352-byte sectors, 10 symbols per stride, 233 protected blocks. For row i
// and stream s, XOR the products of words 10+s through 2330+s (step 10) with
// 2^(i*232) through 2^0, using carry-less multiplication reduced by 0x1100B.
// Python zlib.crc32 gives the disc and track CRCs of the LE bytes in symbol
// ranges [10, 2340), [10, 1176), and [1176, 2340), respectively.
#[rustfmt::skip]
const SYNDROME_ROWS: [[u16; 10]; 16] = [
    [0x7869, 0xc01b, 0xe06f, 0xd5cd, 0x652d, 0xbb27, 0xac7b, 0x6d69, 0x2611, 0x7143],
    [0x3175, 0xc386, 0x2f2b, 0x38c9, 0xa330, 0x0228, 0x8049, 0x33ca, 0xe7da, 0xb03b],
    [0xc83a, 0xbfef, 0x0192, 0xdd85, 0x26ac, 0xefdf, 0xffb9, 0xcbad, 0x2e8f, 0xca9c],
    [0xeba5, 0xf454, 0x49c9, 0x5ec8, 0x74a9, 0xea34, 0x1d05, 0xfbe0, 0xcb39, 0xf39a],
    [0x47f1, 0xad62, 0x0ff1, 0x0beb, 0x3e51, 0xdcf5, 0xf1cf, 0x48c5, 0x4390, 0x13e9],
    [0xbc57, 0x9edc, 0x3f92, 0xb190, 0x75f7, 0x056e, 0x2536, 0xa3fd, 0x7991, 0x9c8a],
    [0x9a34, 0xd633, 0x1286, 0x0a85, 0x73a4, 0x9f71, 0x06a8, 0x5e94, 0x704c, 0x10a2],
    [0x2e61, 0xa4ac, 0x154f, 0x2987, 0x1e26, 0x4a08, 0xe939, 0xdb89, 0x5f22, 0xb7bc],
    [0x4b1f, 0xe97d, 0x2b82, 0x393b, 0x4a8d, 0xace3, 0x5b2c, 0xbe2f, 0x0c69, 0x3b9f],
    [0x3543, 0xb450, 0xa5c1, 0x7873, 0x04d5, 0x9387, 0xf92d, 0xe437, 0x02f1, 0x1b43],
    [0xd95d, 0x4170, 0x8a93, 0x3d40, 0x54d0, 0x3701, 0x7d2e, 0x3802, 0x683b, 0xfcef],
    [0x7281, 0x6a8e, 0x3820, 0x3b98, 0x9afe, 0xe0ce, 0x0bb0, 0xbce5, 0x2320, 0x1a60],
    [0x2e57, 0xc27e, 0x82e6, 0x306c, 0xf7bd, 0x01bd, 0xdf15, 0x0800, 0xe3aa, 0x1cfc],
    [0x15bb, 0x820a, 0x7139, 0xd967, 0xff84, 0x9ef7, 0xb2d1, 0x29c0, 0x3a31, 0x37a8],
    [0x702a, 0x5b0d, 0x6b83, 0xe55d, 0xd6c4, 0x962c, 0xd106, 0x21b9, 0xc502, 0xcbbe],
    [0x54d8, 0x2882, 0xb453, 0xa2ea, 0xcbee, 0x6d2e, 0x459f, 0x1180, 0xb083, 0xf12c],
];

fn fixture() -> (Toc, ImageLayout, Vec<u8>) {
    let toc = Toc::from_starts(&[0, 1], 2).unwrap();
    let pcm: Vec<_> = (0..2352u32)
        .flat_map(|i| {
            let word = ((i * 0x9e37) ^ (i * i * 0x01f5) ^ 0x6d2b) as u16;
            word.to_le_bytes()
        })
        .collect();
    let layout = ImageLayout::from_image_len(pcm.len(), STRIDE).unwrap();
    (toc, layout, pcm)
}

fn reference_at_level(npar: u32) -> (RepairReference, SyndromeMatrix) {
    let rows = &SYNDROME_ROWS[..npar as usize];
    let wire_bytes: Vec<_> = rows
        .iter()
        .flatten()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let reference = RepairReference {
        entry_id: Some(1),
        ctdb_id: CTDB_ID,
        track_crcs: TRACK_CRCS.to_vec(),
        npar,
        xml_stride: 5,
        confidence: 10,
        syndrome: Some(rows.iter().map(|row| row[0]).collect()),
    };
    let parity = SyndromeMatrix::parse_parity_bytes(&wire_bytes, npar, STRIDE).unwrap();
    (reference, parity)
}

fn damage(pcm: &[u8], errors: &[(usize, u16)]) -> Vec<u8> {
    let mut damaged = pcm.to_vec();
    for &(symbol, xor) in errors {
        let [low, high] = xor.to_le_bytes();
        damaged[2 * symbol] ^= low;
        damaged[2 * symbol + 1] ^= high;
    }
    damaged
}

fn assert_fixes(plan: &RepairPlan, expected: &[(usize, u16)]) {
    let fixes: Vec<_> = plan
        .fixes
        .iter()
        .map(|fix| (fix.symbol_index, fix.xor))
        .collect();
    assert_eq!(fixes.as_slice(), expected);
    assert_eq!(plan.corrected_symbols as usize, expected.len());
}

#[test]
fn known_answer_repairs_interleaved_errors_at_capacity_and_rejects_one_more() {
    // For k errors with location values X_i, choosing magnitudes
    // 0xABC1 / product(X_i ^ X_j, j != i) cancels the first k-1 syndrome rows.
    // The next row equals 0xABC1 by Lagrange interpolation.
    let cases: [(u32, &[(usize, u16)]); 3] = [
        (4, &[(10, 0x501c), (2330, 0x501c)]),
        (
            8,
            &[(10, 0x8748), (20, 0x8703), (200, 0x7059), (2330, 0x7012)],
        ),
        (
            16,
            &[
                (10, 0xaac5),
                (20, 0x3981),
                (200, 0xc304),
                (450, 0x6910),
                (840, 0x2cff),
                (1210, 0x142c),
                (1920, 0x7e61),
                (2330, 0x7fe2),
            ],
        ),
    ];
    let (toc, layout, original) = fixture();
    let limits = RepairLimits::default();
    for (npar, stream_zero) in cases {
        let (reference, parity) = reference_at_level(npar);
        let mut errors = stream_zero.to_vec();
        errors.extend(stream_zero.iter().map(|&(symbol, xor)| (symbol + 9, xor)));
        errors.push((11, 0x00ef));
        errors.sort_unstable();
        let corrupted = damage(&original, &errors);
        let repaired = repair_image(
            &toc,
            &corrupted,
            &layout,
            &reference,
            &parity,
            &limits,
            &|| false,
        )
        .unwrap_or_else(|error| panic!("npar={npar}: {error}"));
        assert_eq!(repaired.patched_pcm, original, "npar={npar}");
        assert_fixes(&repaired.plan, &errors);
        assert_eq!(repaired.plan.streams_with_errors, 3);
        assert_eq!(repaired.plan.affected_sectors, [0, 1]);
        assert_eq!(repaired.verification.ctdb_id, CTDB_ID);
        assert_eq!(repaired.verification.track_crcs, TRACK_CRCS);

        // This extra error is in the last stream, after two correctable streams.
        let over_limit = damage(&corrupted, &[(2329, 0x308a)]);
        let snapshot = over_limit.clone();
        let error = repair_image(
            &toc,
            &over_limit,
            &layout,
            &reference,
            &parity,
            &limits,
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.code, CODE_TOO_MANY_ERRORS, "npar={npar}: {error}");
        assert!(error.message.contains("流 9"), "npar={npar}: {error}");
        assert_eq!(over_limit, snapshot);
    }
}

#[test]
fn known_answer_repairs_both_pressing_offset_limits() {
    let (toc, layout, reference_pcm) = fixture();
    let (reference, parity) = reference_at_level(8);
    for (offset, first, last) in [(4, 2, 2331), (-4, 18, 2347)] {
        let mut shifted_pcm = vec![0x77; reference_pcm.len()];
        let overlap = reference_pcm.len() - 16;
        let (from, to) = if offset > 0 { (16, 0) } else { (0, 16) };
        shifted_pcm[to..to + overlap].copy_from_slice(&reference_pcm[from..from + overlap]);
        let local = damage(&shifted_pcm, &[(first - 1, 0x3100), (last + 1, 0x00e1)]);
        let errors = [
            (first, 0xa500),
            (first + 1, 0x005a),
            (last - 1, 0x8000),
            (last, 0x0180),
        ];
        let corrupted = damage(&local, &errors);
        let base = local_syndrome(&corrupted, &layout, 8, &|| false).unwrap();
        let hit = find_ctdb_offset(
            &base,
            &corrupted,
            &layout,
            reference.syndrome.as_deref().unwrap(),
            &|| false,
        )
        .unwrap();
        assert_eq!(
            hit,
            Some(CtdbOffsetMatch {
                offset_pairs: offset,
                stream0_errors: 1,
            })
        );
        let shifted = shift_syndrome(&base, &corrupted, &layout, offset).unwrap();
        let repaired = repair_image_with_syndrome(
            &toc,
            &corrupted,
            &layout,
            &reference,
            &parity,
            &shifted,
            offset,
            &RepairLimits::default(),
            &|| false,
        )
        .unwrap_or_else(|error| panic!("offset={offset}: {error}"));
        assert_eq!(repaired.patched_pcm, local, "offset={offset}");
        assert_fixes(&repaired.plan, &errors);
        assert_eq!(repaired.plan.offset_pairs, offset);
        assert_eq!(repaired.verification.ctdb_id, CTDB_ID);
        assert_eq!(repaired.verification.track_crcs, TRACK_CRCS);
    }
}

#[test]
fn known_answer_offset_search_requires_spare_stream_zero_capacity() {
    let (toc, layout, reference_pcm) = fixture();
    let (reference, parity) = reference_at_level(8);
    let mut local = vec![0x77; reference_pcm.len()];
    local[..reference_pcm.len() - 16].copy_from_slice(&reference_pcm[16..]);
    let errors = [(2, 0xa500), (12, 0x005a), (22, 0x8000), (32, 0x0180)];
    for count in [3, 4] {
        let corrupted = damage(&local, &errors[..count]);
        let base = local_syndrome(&corrupted, &layout, 8, &|| false).unwrap();
        let hit = find_ctdb_offset(
            &base,
            &corrupted,
            &layout,
            reference.syndrome.as_deref().unwrap(),
            &|| false,
        )
        .unwrap();
        assert_eq!(
            hit,
            (count == 3).then_some(CtdbOffsetMatch {
                offset_pairs: 4,
                stream0_errors: 3,
            })
        );
        let shifted = shift_syndrome(&base, &corrupted, &layout, 4).unwrap();
        let repaired = repair_image_with_syndrome(
            &toc,
            &corrupted,
            &layout,
            &reference,
            &parity,
            &shifted,
            4,
            &RepairLimits::default(),
            &|| false,
        )
        .unwrap();
        assert_eq!(repaired.patched_pcm, local);
        assert_fixes(&repaired.plan, &errors[..count]);
    }
}

#[test]
fn known_answer_ctdb_id_blocks_above_capacity_miscorrection() {
    let (toc, layout, original) = fixture();
    let limits = RepairLimits::default();
    // In stream 3 the five coefficients of x^211 * product(x + 2^i, i=0..3)
    // occupy symbols 183 through 223. Their four syndrome rows sum to zero.
    // The first three errors therefore have the syndrome of the other two.
    let errors = [(183, 0x0001), (193, 0x000f), (203, 0x0036)];
    let corrupted = damage(&original, &errors);
    let snapshot = corrupted.clone();
    let (reference, parity) = reference_at_level(4);
    let plan = plan_repair(&corrupted, &layout, &reference, &parity, &limits, &|| false).unwrap();
    assert_fixes(&plan, &[(213, 0x0078), (223, 0x0040)]);
    let wrong_pcm = apply_fixes(&corrupted, &plan.fixes).unwrap();
    assert_eq!(
        local_syndrome(&wrong_pcm, &layout, 4, &|| false).unwrap(),
        parity
    );
    assert_eq!(
        ctdb_crc32_at_offset(&wrong_pcm, STRIDE, 0),
        Some(0x0773_bdf0)
    );
    let error = repair_image(
        &toc,
        &corrupted,
        &layout,
        &reference,
        &parity,
        &limits,
        &|| false,
    )
    .unwrap_err();
    assert_eq!(error.code, CODE_VERIFY_FAILED, "{error}");
    assert!(error.message.contains("CTDBID"), "{error}");
    assert_eq!(corrupted, snapshot);

    let (reference, parity) = reference_at_level(8);
    let repaired = repair_image(
        &toc,
        &corrupted,
        &layout,
        &reference,
        &parity,
        &limits,
        &|| false,
    )
    .unwrap();
    assert_fixes(&repaired.plan, &errors);
    assert_eq!(repaired.patched_pcm, original);
}

#[test]
fn known_answer_requires_complete_track_evidence_after_repair() {
    let (toc, layout, original) = fixture();
    let (mut reference, parity) = reference_at_level(4);
    let corrupted = damage(&original, &[(1176, 0x0100)]);
    let snapshot = corrupted.clone();
    for track_crcs in [vec![TRACK_CRCS[0]], vec![TRACK_CRCS[0], TRACK_CRCS[1] ^ 1]] {
        reference.track_crcs = track_crcs;
        let error = repair_image(
            &toc,
            &corrupted,
            &layout,
            &reference,
            &parity,
            &RepairLimits::default(),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.code, CODE_VERIFY_FAILED, "{error}");
        assert!(error.message.contains("逐轨 CRC 复核失败"), "{error}");
        assert_eq!(corrupted, snapshot);
    }
}

#[test]
fn repair_rejects_malformed_parity_matrix_with_valid_xml_column() {
    let (toc, layout, original) = fixture();
    let (reference, parity) = reference_at_level(4);
    let corrupted = damage(&original, &[(10, 0x8020)]);
    for len in [39, 41] {
        let mut malformed = parity.clone();
        malformed.values.resize(len, 0);
        let error = repair_image(
            &toc,
            &corrupted,
            &layout,
            &reference,
            &malformed,
            &RepairLimits::default(),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.code, CODE_PARITY_INVALID, "values={len}: {error}");
    }
}
