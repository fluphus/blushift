use super::*;
use crate::cd::cyanrip::{FlacExecutableDecoder, FlacToWavDecoder};
use crate::cd::cyanrip_output::wav_pcm_from_file;
use crate::cd::online::OnlineConfig;
use crate::cd::online::clock::TestClock;
use crate::cd::online::http::{HttpResponse, MockTransport};
use crate::cd::toc::BYTES_PER_SECTOR;

// Two-sector known answer from cd/repair/known_answers.rs. Keep the wire fixture
// independent of the Rust syndrome and CRC implementations under test.
const REPAIR_CRC: u32 = 0xf4a9_489e;
const MISMATCH_CRC: u32 = 0x0123_4567;
const DAMAGED_CRC: u32 = 0x828d_03a2;
const TRACK_CRCS: &str = "897721B3 F6FDAA13";
#[rustfmt::skip]
const PARITY_ROWS: [[u16; 10]; 4] = [
    [0x7869, 0xc01b, 0xe06f, 0xd5cd, 0x652d, 0xbb27, 0xac7b, 0x6d69, 0x2611, 0x7143],
    [0x3175, 0xc386, 0x2f2b, 0x38c9, 0xa330, 0x0228, 0x8049, 0x33ca, 0xe7da, 0xb03b],
    [0xc83a, 0xbfef, 0x0192, 0xdd85, 0x26ac, 0xefdf, 0xffb9, 0xcbad, 0x2e8f, 0xca9c],
    [0xeba5, 0xf454, 0x49c9, 0x5ec8, 0x74a9, 0xea34, 0x1d05, 0xfbe0, 0xcb39, 0xf39a],
];

fn pristine_pcm() -> Vec<u8> {
    (0..2352u32)
        .flat_map(|index| {
            let word = ((index * 0x9e37) ^ (index * index * 0x01f5) ^ 0x6d2b) as u16;
            word.to_le_bytes()
        })
        .collect()
}

fn damaged_pcm() -> Vec<u8> {
    let mut pcm = pristine_pcm();
    for (symbol, xor) in [(10, 0x501cu16), (2330, 0x501c), (11, 0x00ef)] {
        let [low, high] = xor.to_le_bytes();
        pcm[2 * symbol] ^= low;
        pcm[2 * symbol + 1] ^= high;
    }
    pcm
}

struct FixtureBackend(Vec<u8>);

impl RipBackendFactory for FixtureBackend {
    fn create(&self) -> Result<Box<dyn RippingBackend>, RipError> {
        Ok(Box::new(Self(self.0.clone())))
    }
}

impl RippingBackend for FixtureBackend {
    fn name(&self) -> &'static str {
        "ctdb-fixture"
    }

    fn read_disc(
        &mut self,
        _drive: &str,
        _toc: &Toc,
        settings: &ReadSettings,
        _progress: &mut dyn FnMut(BackendRipProgress),
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<CapturedDisc, BackendError> {
        let required_matches = settings.repeat_rips;
        let tracks = self
            .0
            .chunks_exact(BYTES_PER_SECTOR as usize)
            .enumerate()
            .map(|(index, pcm)| {
                let read_verification = (required_matches != CD_REPEAT_RIPS_DISABLED).then(|| {
                    let copy_crc = crc::eac_crc32(pcm);
                    let passes = required_matches + 1;
                    let mut crcs = vec![copy_crc; usize::from(passes)];
                    // Track 2 has a genuine repeat-read failure on the original drive PCM.
                    let limit_reached = index == 1;
                    if limit_reached {
                        crcs[0] ^= 1;
                    }
                    RepeatReadVerification {
                        required_matches,
                        passes,
                        crcs,
                        output_crc: (!limit_reached).then_some(copy_crc),
                        limit_reached,
                    }
                });
                CapturedTrack {
                    number: (index + 1) as u8,
                    pcm_le_bytes: pcm.to_vec(),
                    errors: Vec::new(),
                    read_verification,
                }
            })
            .collect();
        Ok(CapturedDisc {
            tracks,
            ..CapturedDisc::default()
        })
    }
}

fn rip_fixture(
    output_dir: &Path,
    encoder: &dyn EncoderFactory,
    track_crcs: &str,
    repeat_rips: u8,
) -> RipReport {
    let toc = Toc::from_starts(&[0, 1], 2).unwrap();
    let probe = FakeProbe::new(fake_probe_report(toc, false));
    let backend = FixtureBackend(damaged_pcm());
    let mock = Arc::new(MockTransport::new());
    mock.push_bytes(
        Some("text/xml"),
        format!(
            r#"<ctdb status="stable">
            <entry id="2" crc32="{MISMATCH_CRC:08X}" confidence="90" stride="5" toc="150:151:152"/>
            <entry id="1" crc32="{REPAIR_CRC:08X}" confidence="1" npar="4" stride="5"
                   hasparity="http://p.cuetools.net/known-1" syndrome="aXh1MTrIpes="
                   trackcrcs="{track_crcs}" toc="0:1:2"/>
            </ctdb>"#
        ),
    );
    let parity: Vec<u8> = PARITY_ROWS
        .iter()
        .flatten()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    mock.push_response(HttpResponse::new(
        206,
        Some("application/octet-stream"),
        parity,
    ));
    let online = LiveOnlineChecks {
        client: OnlineClient::with_parts(OnlineConfig::default(), mock.clone(), TestClock::new()),
    };
    let offsets = synthetic_offset_table(0, "PIONEER  - BD-RW   BDR-UD04", 255);
    let deps = RipDeps {
        probe: &probe,
        backend_factory: &backend,
        encoder_factory: encoder,
        online: &online,
        offsets: Some(&offsets),
        calibration: None,
        extra_warnings: Vec::new(),
    };
    let mut request = default_request(output_dir);
    request.accurate_rip = false;
    request.split_tracks = true;
    request.repeat_rips = repeat_rips;
    request.ctdb_repair = Some(CtdbRepairRequest {
        enabled: true,
        confirmed: true,
        allow_low_confidence: true,
    });
    let report = run_rip(
        "ctdb-fixture",
        &deps,
        &request,
        &CancelToken::new(),
        &mut |_| {},
    )
    .expect("离线修复用例必须保留抓轨产物");
    assert!(report.offset_verified);
    assert!(
        matches!(
            report.ctdb.as_ref(),
            Some(CtdbVerdict::Mismatch {
                actual: DAMAGED_CRC,
                expected: MISMATCH_CRC,
                confidence: 90
            })
        ),
        "{:?}",
        report.ctdb
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(requests[0].url.ends_with("toc=0:1:2"), "{requests:?}");
    assert!(requests[1].url.ends_with("/known-1"), "{requests:?}");
    assert!(
        requests[1]
            .headers
            .iter()
            .any(|(name, value)| name == "Range" && value == "bytes=0-79")
    );
    report
}

#[derive(Default)]
struct PcmEncoderFactory {
    calls: AtomicU64,
    fail_from: Option<u64>,
}

impl EncoderFactory for PcmEncoderFactory {
    fn create(&self) -> Result<Box<dyn FlacEncoder>, RipError> {
        let call = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Box::new(PcmEncoder(
            self.fail_from.is_some_and(|first| call >= first),
        )))
    }
}

// Writes PCM unchanged so tests can identify the exact bytes committed after an encode error.
struct PcmEncoder(bool);

impl PcmEncoder {
    fn write_pcm(
        &self,
        path: &Path,
        pcm: &[u8],
        number: Option<u8>,
    ) -> Result<EncodedFile, EncodeError> {
        fs::write(path, pcm).unwrap();
        if self.0 {
            return Err(EncodeError::new(
                encoder::EncodeErrorKind::ProcessFailed,
                "encoder fixture failed after writing a file",
            ));
        }
        Ok(EncodedFile {
            label: path.file_name().unwrap().to_string_lossy().into_owned(),
            output_path: path.to_path_buf(),
            input_bytes: pcm.len(),
            is_htoa: false,
            track_number: number,
        })
    }
}

impl FlacEncoder for PcmEncoder {
    fn encode_whole_image(
        &self,
        request: &WholeImageEncodeRequest<'_>,
        _progress: &mut dyn FnMut(EncodeProgress),
    ) -> Result<EncodeOutcome, EncodeError> {
        Ok(EncodeOutcome {
            files: vec![self.write_pcm(&request.output_path, request.pcm, None)?],
            elapsed_ms: 0,
        })
    }

    fn encode_tracks(
        &self,
        request: &SplitTracksEncodeRequest<'_>,
        _progress: &mut dyn FnMut(EncodeProgress),
    ) -> Result<EncodeOutcome, EncodeError> {
        let files = request
            .tracks
            .iter()
            .map(|track| self.write_pcm(&track.output_path, track.pcm, track.number))
            .collect::<Result<_, _>>()?;
        Ok(EncodeOutcome {
            files,
            elapsed_ms: 0,
        })
    }
}

fn assert_audio_outputs(
    report: &RipReport,
    pcm: &[u8],
    mut read_pcm: impl FnMut(&Path) -> Vec<u8>,
) {
    let mut checked = Vec::new();
    for output in &report.outputs {
        let expected = match output.kind {
            OutputKind::Image => pcm,
            OutputKind::Track => {
                let sector = BYTES_PER_SECTOR as usize;
                let start = (usize::from(output.track_number.unwrap()) - 1) * sector;
                &pcm[start..start + sector]
            }
            _ => continue,
        };
        assert_eq!(
            read_pcm(&output.path),
            expected,
            "{}",
            output.path.display()
        );
        checked.push(output.track_number);
    }
    assert_eq!(checked, [None, Some(1), Some(2)]);
}

fn assert_repair_manifest(report: &RipReport) {
    assert!(report.repair_applied);
    assert_eq!(report.encoding_source, CD_ENCODING_SOURCE_REPAIRED);
    let repair = report.ctdb_repair.as_ref().unwrap();
    assert!(repair.used_for_encoding);
    assert_eq!(repair.entry_id, Some(1));
    assert_eq!(repair.confidence, Some(1));
    assert_eq!(repair.ctdb_id_before, Some(DAMAGED_CRC));
    assert_eq!(repair.target_ctdb_id, Some(REPAIR_CRC));
    assert_eq!(repair.ctdb_id_after, Some(REPAIR_CRC));
    assert_eq!(repair.track_crcs_checked, Some(2));
    assert_eq!(repair.track_crcs_matched, Some(2));
    assert_eq!(repair.corrected_symbols, 3);
    let manifest = fs::read_to_string(report.manifest_path.as_ref().unwrap()).unwrap();
    for output in &report.outputs {
        assert!(manifest.contains(&log::sha256_file(&output.path).unwrap()));
    }
    assert_eq!(
        wav_pcm_from_file(Path::new(&repair.patched_files[0].path)).unwrap(),
        pristine_pcm()
    );
}

#[test]
fn ctdb_manifest_uses_the_repaired_candidate_from_mock_parity() {
    let temp = TempDir::new("ctdb-multicandidate");
    let report = rip_fixture(temp.path(), &PcmEncoderFactory::default(), TRACK_CRCS, 2);
    assert_repair_manifest(&report);
    assert_audio_outputs(&report, &pristine_pcm(), |path| fs::read(path).unwrap());

    let parsed = parse_json_log(&report);
    let original = &parsed.ctdb_repair.as_ref().unwrap().original_track_reads;
    assert_eq!(original.len(), 2);
    assert_eq!(original[0].test_crc, original[0].copy_crc);
    assert!(original[0].copy_ok);
    assert!(original[0].repeat_read.as_ref().unwrap().consistent);
    assert_eq!(original[1].test_crc, None);
    assert!(!original[1].copy_ok);
    assert!(original[1].repeat_read.as_ref().unwrap().limit_reached);

    let damaged = damaged_pcm();
    let pristine = pristine_pcm();
    let sector = BYTES_PER_SECTOR as usize;
    for (index, (track, original_read)) in parsed.tracks.iter().zip(original).enumerate() {
        let range = index * sector..(index + 1) * sector;
        let original_crc = crc::eac_crc32(&damaged[range.clone()]);
        let repaired_crc = crc::eac_crc32(&pristine[range]);
        assert_ne!(original_crc, repaired_crc);
        assert_eq!(original_read.number, track.number);
        assert_eq!(original_read.copy_crc, Some(original_crc));
        assert_eq!(track.eac_crc, Some(repaired_crc));
        assert_eq!(track.test_crc, None);
        assert!(track.repeat_read.is_none());
        assert!(!track.copy_ok);
        assert_eq!(report.tracks[index].eac_crc, Some(repaired_crc));
        assert!(!report.tracks[index].copy_ok);
    }
    let log_text = fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
    assert_eq!(
        log_text
            .matches("Copy                    : N/A (CTDB-repaired PCM)")
            .count(),
        2
    );
    assert!(
        log_text.contains("Test & copy: not applicable to CTDB-repaired FLAC"),
        "{log_text}"
    );
    assert!(
        log_text
            .contains("Original drive Test & copy: repeat-read verification failed on track(s) 02"),
        "{log_text}"
    );
    assert!(!log_text.contains("There were errors"), "{log_text}");
    assert!(!log_text.contains("No errors occurred"), "{log_text}");
    assert!(!log_text.contains("观测到 0 轮"), "{log_text}");
    assert!(
        report
            .log_summary
            .iter()
            .any(|line| line.starts_with("Test & Copy 不适用"))
    );
}

#[test]
fn ctdb_reencode_error_preserves_original_outputs_and_withholds_manifest() {
    let temp = TempDir::new("ctdb-reencode-failure");
    // The fourth call is the repaired split encode, after the repaired whole image was written.
    let encoder = PcmEncoderFactory {
        fail_from: Some(4),
        ..PcmEncoderFactory::default()
    };
    let report = rip_fixture(temp.path(), &encoder, TRACK_CRCS, 2);
    assert_eq!(encoder.calls.load(Ordering::Relaxed), 4);
    assert!(!report.repair_applied);
    assert_eq!(report.encoding_source, CD_ENCODING_SOURCE_ORIGINAL);
    let repair = report.ctdb_repair.as_ref().unwrap();
    assert_eq!(repair.ctdb_id_after, Some(REPAIR_CRC));
    assert!(!repair.used_for_encoding);
    let parsed = parse_json_log(&report);
    assert!(
        parsed
            .ctdb_repair
            .as_ref()
            .unwrap()
            .original_track_reads
            .is_empty()
    );
    assert!(parsed.tracks[0].copy_ok);
    assert_eq!(parsed.tracks[0].test_crc, parsed.tracks[0].eac_crc);
    assert!(parsed.tracks[0].repeat_read.as_ref().unwrap().consistent);
    assert!(!parsed.tracks[1].copy_ok);
    assert!(parsed.tracks[1].repeat_read.as_ref().unwrap().limit_reached);
    assert_audio_outputs(&report, &damaged_pcm(), |path| fs::read(path).unwrap());
    assert_eq!(
        wav_pcm_from_file(Path::new(&repair.patched_files[0].path)).unwrap(),
        pristine_pcm()
    );
    assert!(report.manifest_path.is_none());
    assert!(!report.output_dir.join("SHA256SUMS.txt").exists());
    let log_text = fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
    assert!(log_text.contains("CTDB 修复后重编码失败"), "{log_text}");
    assert!(
        log_text.contains("Copy                    : NOT OK"),
        "{log_text}"
    );
    assert!(log_text.contains("There were errors"), "{log_text}");
    assert!(
        !log_text.contains("not applicable to CTDB-repaired FLAC"),
        "{log_text}"
    );
    assert!(
        !report
            .log_summary
            .iter()
            .any(|line| line.starts_with("Test & Copy 不适用"))
    );
    assert!(
        log_text.contains("encoder fixture failed after writing a file"),
        "{log_text}"
    );
}

#[test]
fn ctdb_manifest_requires_complete_track_crc_evidence_from_mock_parity() {
    for (track_crcs, applied) in [("", true), ("897721B3 00000000", false)] {
        let temp = TempDir::new("ctdb-incomplete-track-evidence");
        let report = rip_fixture(
            temp.path(),
            &PcmEncoderFactory::default(),
            track_crcs,
            CD_REPEAT_RIPS_DISABLED,
        );
        let repair = report.ctdb_repair.as_ref().unwrap();
        assert_eq!(report.repair_applied, applied);
        assert_eq!(repair.used_for_encoding, applied);
        let reason = report.manifest_skipped_reason.as_deref().unwrap();
        let pcm = if applied {
            assert!(report.tracks.iter().all(|track| !track.copy_ok));
            assert!(reason.contains("缺少完整逐轨 CRC 证据"), "{reason}");
            assert_eq!(repair_verify_label(repair), "passed_whole_disc_only");
            assert!(
                repair.message.contains("数据库未提供逐轨 CRC"),
                "{}",
                repair.message
            );
            assert!(
                !repair.message.contains("轨 CRC 复核通过"),
                "{}",
                repair.message
            );
            pristine_pcm()
        } else {
            assert!(report.tracks.iter().all(|track| track.copy_ok));
            assert_eq!(
                repair.error_code,
                Some(crate::cd::repair::CODE_VERIFY_FAILED)
            );
            assert!(repair.patched_files.is_empty());
            damaged_pcm()
        };
        assert!(report.manifest_path.is_none());
        assert!(!report.output_dir.join("SHA256SUMS.txt").exists());
        assert_audio_outputs(&report, &pcm, |path| fs::read(path).unwrap());
    }
}

#[test]
fn ctdb_mismatch_with_unverified_offset_is_inconclusive_in_manifest_and_log() {
    let temp = TempDir::new("ctdb-offset-unverified");
    let harness = Harness::new(Toc::from_starts(&[0, 1], 2).unwrap(), false);
    harness.online.ctdb_mismatch.store(true, Ordering::Relaxed);
    let (result, _) = run(&harness, &default_request(temp.path()), None);
    let report = result.unwrap();
    assert!(!report.offset_verified);
    assert!(report.manifest_path.is_none());
    assert!(!report.output_dir.join("SHA256SUMS.txt").exists());
    let reason = report.manifest_skipped_reason.as_deref().unwrap();
    let inconclusive = "不能据此判定坏盘";
    assert!(
        reason.contains("读偏移未验证") && reason.contains(inconclusive),
        "{reason}"
    );
    assert!(!reason.contains("校验未通过"), "{reason}");
    assert!(
        report
            .log_summary
            .iter()
            .any(|line| line.contains(inconclusive))
    );
    let log_text = fs::read_to_string(report.log_text_path.as_ref().unwrap()).unwrap();
    assert!(log_text.contains(inconclusive), "{log_text}");
    assert!(!log_text.contains("[CD_VERIFY_NOT_PASSED]"), "{log_text}");
}

#[test]
#[ignore = "requires a local Xiph FLAC executable via BLUSHIFT_FLAC_EXE"]
fn ctdb_repair_mock_parity_through_real_flac_readback() {
    let flac = PathBuf::from(std::env::var_os("BLUSHIFT_FLAC_EXE").expect("BLUSHIFT_FLAC_EXE"));
    let temp = TempDir::new("ctdb-real-flac");
    let encoder = XiphEncoderFactory {
        config: FlacEncoderConfig::new(&flac),
    };
    let report = rip_fixture(temp.path(), &encoder, TRACK_CRCS, CD_REPEAT_RIPS_DISABLED);
    assert_repair_manifest(&report);
    let decoder = FlacExecutableDecoder::new(flac);
    let wav = temp.path().join("readback.wav");
    assert_audio_outputs(&report, &pristine_pcm(), |path| {
        decoder.decode_to_wav(path, &wav).unwrap();
        wav_pcm_from_file(&wav).unwrap()
    });
}
