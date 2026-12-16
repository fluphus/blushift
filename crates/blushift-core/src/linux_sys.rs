//! Pure-safe Linux hardware parsing helpers shared by every Blushift host.
//!
//! This module deliberately contains **no FFI and no `unsafe`**: it only maps Linux
//! `/dev/srN` drive slots onto the platform-neutral single-character slot used by the
//! desktop GUI / WebUI / CLI and parses the stable kernel text interfaces (`/sys`,
//! `/proc`). The actual `ioctl`/`flock`/`kill` syscalls stay in the small audited platform
//! layer; the request numbers and status values live here as plain constants so callers do
//! not need a `libc` dependency.
//!
//! Everything is pure `std` and can be unit-tested on Windows and Linux. Linux drive slots
//! use `'0'..='9'` and `'a'..='z'` (at most 36 drives), while Windows drive letters stay
//! `'A'..='Z'`, so the two slot spaces never collide.

use std::path::PathBuf;

/// Highest supported Linux optical drive index (`sr35`).
pub const MAX_SR_INDEX: u8 = 35;

/// `CDROMREADTOCHDR` (`linux/cdrom.h`: `0x5305`; `0x5314` is `CDROMREADRAW`).
pub const CDROMREADTOCHDR: u64 = 0x5305;
/// `CDROMREADTOCENTRY` (`linux/cdrom.h`: `0x5306`).
pub const CDROMREADTOCENTRY: u64 = 0x5306;
/// `CDROMEJECT` (`linux/cdrom.h`: `0x5309`; standard, non-forced tray eject).
pub const CDROMEJECT: u64 = 0x5309;
/// `CDROMCLOSETRAY` (`linux/cdrom.h`: `0x5319`; retract the tray).
pub const CDROMCLOSETRAY: u64 = 0x5319;
/// `CDROM_DRIVE_STATUS` (`linux/cdrom.h`: `0x5326`; returns a `CDS_*` drive status).
pub const CDROM_DRIVE_STATUS: u64 = 0x5326;
/// `CDROM_DISC_STATUS` (`linux/cdrom.h`: `0x5327`; returns a `CDS_*` disc status).
pub const CDROM_DISC_STATUS: u64 = 0x5327;
/// `SG_IO` (`linux/sg.h`: `0x2285`; SCSI command passthrough through a block device).
pub const SG_IO: u64 = 0x2285;

/// `CDS_NO_DISC`: the drive is ready but no medium is loaded.
pub const CDS_NO_DISC: i32 = 1;
/// `CDS_TRAY_OPEN`: the tray is open.
pub const CDS_TRAY_OPEN: i32 = 2;
/// `CDS_DRIVE_NOT_READY`: the drive is not ready (spin-up / ejected / busy).
pub const CDS_DRIVE_NOT_READY: i32 = 3;
/// `CDS_DISC_OK`: a medium is loaded and ready.
pub const CDS_DISC_OK: i32 = 4;

/// `CDS_AUDIO`: the loaded medium is an audio CD.
pub const CDS_AUDIO: i32 = 100;
/// `CDS_DATA_1`: first data track / data-only medium.
pub const CDS_DATA_1: i32 = 101;
/// `CDS_DATA_2`: second data track / data-only medium.
pub const CDS_DATA_2: i32 = 102;
/// `CDS_MIXED`: mixed-mode medium (data + audio tracks).
pub const CDS_MIXED: i32 = 105;

/// A mounted Linux filesystem from `/proc/self/mounts` (or `/proc/mounts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxMountInfo {
    /// Device field (for optical drives this is `/dev/srN`).
    pub device: String,
    /// Mount point after kernel octal escape decoding.
    pub mount_point: PathBuf,
    /// Filesystem type (`udf`, `iso9660`, ...).
    pub fs_type: String,
    /// Mount options field (comma separated, unmodified).
    pub options: String,
}

/// Selected fields of `/proc/<pid>/stat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcPidStat {
    pub pid: u32,
    /// Executable name in parentheses (may contain spaces and parentheses).
    pub comm: String,
    /// Process state (field 3).
    pub state: char,
    /// Parent process id (field 4).
    pub ppid: u32,
    /// Process group id (field 5; can be negative for some kernel threads).
    pub pgrp: i32,
    /// Process start time in clock ticks since boot (field 22).
    pub starttime_ticks: u64,
}

/// Optical drive identity read from `/sys/class/block/srN/device/{vendor,model,rev}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfsDriveIdentity {
    /// SCSI vendor string with trailing padding trimmed.
    pub vendor: String,
    /// SCSI model/product string with trailing padding trimmed.
    pub model: String,
    /// SCSI revision/firmware string with trailing padding trimmed.
    pub revision: String,
    /// Human-readable name: vendor, model and revision joined by single spaces.
    pub display_name: String,
}

/// Parse a Linux `srN` name into its index.
///
/// Accepted forms: `"sr0"`, `"/dev/sr0"`, `"/sys/class/block/sr0"` and bare `"0"`.
/// Indexes above [`MAX_SR_INDEX`], negative/overflowing values, path traversal and
/// control characters are rejected.
pub fn sr_index_from_name(raw: &str) -> Option<u8> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let (name, had_path_prefix) = if let Some(rest) = raw.strip_prefix("/sys/class/block/") {
        (rest, true)
    } else if let Some(rest) = raw.strip_prefix("/dev/") {
        (rest, true)
    } else {
        (raw, false)
    };
    let digits = match name.strip_prefix("sr") {
        Some(digits) => digits,
        None if had_path_prefix => return None,
        None => name,
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index = digits.parse::<u32>().ok()?;
    u8::try_from(index)
        .ok()
        .filter(|index| *index <= MAX_SR_INDEX)
}

/// Map a Linux `srN` index to the platform-neutral drive slot character.
///
/// `0..=9` become `'0'..='9'`; `10..=35` become `'a'..='z'`. Indexes above
/// [`MAX_SR_INDEX`] return `None`.
pub fn slot_char_for_sr(index: u8) -> Option<char> {
    match index {
        0..=9 => Some(char::from(b'0' + index)),
        10..=MAX_SR_INDEX => Some(char::from(b'a' + (index - 10))),
        _ => None,
    }
}

/// Inverse of [`slot_char_for_sr`].
///
/// Only the Linux slot alphabet (`'0'..='9'`, `'a'..='z'`) is accepted; Windows drive
/// letters (`'A'..='Z'`) return `None`.
pub fn sr_index_from_slot(slot: char) -> Option<u8> {
    match slot {
        '0'..='9' => Some(slot as u8 - b'0'),
        'a'..='z' => Some(slot as u8 - b'a' + 10),
        _ => None,
    }
}

/// Build the Linux device node for an `srN` index (`/dev/srN`).
pub fn device_path_for_sr(index: u8) -> String {
    format!("/dev/sr{index}")
}

/// Build the Linux device node for a drive slot character, if it is a Linux slot.
pub fn device_path_for_slot(slot: char) -> Option<String> {
    sr_index_from_slot(slot).map(device_path_for_sr)
}

/// Stable drive id for a slot: `"sr0"` / `"sr10"` for Linux slots, `"F"` for Windows.
pub fn drive_id_for_slot(slot: char) -> String {
    match sr_index_from_slot(slot) {
        Some(index) => format!("sr{index}"),
        None => slot.to_ascii_uppercase().to_string(),
    }
}

/// Display label for a slot: `"/dev/sr0"` for Linux, `"F:"` for Windows letters.
pub fn display_drive_slot(slot: char) -> String {
    match sr_index_from_slot(slot) {
        Some(index) => device_path_for_sr(index),
        None => format!("{}:", slot.to_ascii_uppercase()),
    }
}

/// Decode the kernel's octal escapes in `/proc/self/mounts` fields.
///
/// Linux escapes space (`\040`), tab (`\011`), newline (`\012`) and backslash (`\134`)
/// as three octal digits. Any complete three-digit octal escape is decoded; incomplete
/// or out-of-byte-range sequences are preserved literally so a malformed file never loses
/// information.
pub fn unescape_proc_mount_field(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            output.push(ch);
            continue;
        }

        let mut digits = [0u8; 3];
        let mut count = 0;
        while count < digits.len() {
            match chars.peek().copied() {
                Some(next @ '0'..='7') => {
                    digits[count] = next as u8 - b'0';
                    count += 1;
                    chars.next();
                }
                _ => break,
            }
        }

        if count == 3 {
            let value = u16::from(digits[0]) * 64 + u16::from(digits[1]) * 8 + u16::from(digits[2]);
            if value <= 0xFF {
                output.push(char::from(value as u8));
                continue;
            }
        }

        // Incomplete or non-byte escape: keep the original text verbatim.
        output.push('\\');
        for digit in &digits[..count] {
            output.push(char::from(b'0' + *digit));
        }
    }
    output
}

/// Find the mount entry whose device field exactly equals `device_path`.
///
/// Returns the first match (a device can be mounted more than once). Blank or malformed
/// lines are skipped; the mount point is decoded with [`unescape_proc_mount_field`].
pub fn find_mount_for_device(mounts_content: &str, device_path: &str) -> Option<LinuxMountInfo> {
    if device_path.is_empty() {
        return None;
    }
    for line in mounts_content.lines() {
        let mut fields = line.split_whitespace();
        let Some(device) = fields.next() else {
            continue;
        };
        let Some(mount_point) = fields.next() else {
            continue;
        };
        let Some(fs_type) = fields.next() else {
            continue;
        };
        let Some(options) = fields.next() else {
            continue;
        };
        if device != device_path {
            continue;
        }
        return Some(LinuxMountInfo {
            device: device.to_string(),
            mount_point: PathBuf::from(unescape_proc_mount_field(mount_point)),
            fs_type: fs_type.to_string(),
            options: options.to_string(),
        });
    }
    None
}

/// Parse `/proc/<pid>/stat` without assuming the process name has no spaces/parentheses.
///
/// The command name is delimited by the first `(` and the last `)`; fields after the
/// closing delimiter are then parsed by position (`state` = 3, `ppid` = 4, `pgrp` = 5,
/// `starttime` = 22).
pub fn parse_proc_pid_stat(content: &str) -> Option<ProcPidStat> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if close <= open {
        return None;
    }

    let pid = content[..open].trim().parse::<u32>().ok()?;
    let comm = content[open + 1..close].to_string();

    let mut fields = content[close + 1..].split_whitespace();
    let state_field = fields.next()?;
    let mut state_chars = state_field.chars();
    let state = state_chars.next()?;
    if state_chars.next().is_some() {
        return None;
    }
    let ppid = fields.next()?.parse::<u32>().ok()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    // Fields 3..=21 are skipped by `nth(16)`; `starttime` is field 22 (index 19).
    let starttime_ticks = fields.nth(16)?.parse::<u64>().ok()?;

    Some(ProcPidStat {
        pid,
        comm,
        state,
        ppid,
        pgrp,
        starttime_ticks,
    })
}

fn clean_scsi_field(value: Option<&str>) -> String {
    value.unwrap_or_default().trim().to_string()
}

/// Parse the three sysfs identity attributes and trim SCSI fixed-width padding.
///
/// `display_name` joins the non-empty `vendor`, `model` and `revision` parts with single
/// spaces (manufacturer-embedded spaces inside the model are preserved), matching the
/// desktop drive label style.
pub fn parse_sysfs_drive_identity(
    vendor: Option<&str>,
    model: Option<&str>,
    rev: Option<&str>,
) -> SysfsDriveIdentity {
    let vendor = clean_scsi_field(vendor);
    let model = clean_scsi_field(model);
    let revision = clean_scsi_field(rev);
    let display_name = [vendor.as_str(), model.as_str(), revision.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    SysfsDriveIdentity {
        vendor,
        model,
        revision,
        display_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sr_index_accepts_documented_name_forms() {
        assert_eq!(sr_index_from_name("sr0"), Some(0));
        assert_eq!(sr_index_from_name("/dev/sr0"), Some(0));
        assert_eq!(sr_index_from_name("/sys/class/block/sr0"), Some(0));
        assert_eq!(sr_index_from_name("0"), Some(0));
        assert_eq!(sr_index_from_name("sr9"), Some(9));
        assert_eq!(sr_index_from_name("sr10"), Some(10));
        assert_eq!(sr_index_from_name("/dev/sr35"), Some(35));
        assert_eq!(sr_index_from_name("/sys/class/block/sr35"), Some(35));
        assert_eq!(sr_index_from_name("35"), Some(35));
        assert_eq!(sr_index_from_name("sr01"), Some(1));
    }

    #[test]
    fn sr_index_rejects_invalid_names_and_traversal() {
        for raw in [
            "",
            "sr",
            "/dev/",
            "/dev/sr",
            "/sys/class/block/",
            "sr-1",
            "-1",
            "sr+1",
            "sr36",
            "36",
            "sr255",
            "999",
            "4294967296",
            "999999999999999999999999",
            "sr0/",
            "/dev/sr0/",
            "/dev/0",
            "/sys/class/block/12",
            "sr0/../sr1",
            "../sr0",
            "/dev/../sr0",
            "/sys/class/block/../../dev/sr0",
            "/sys/class/block/sr0/device",
            "sr0 ",
            " sr0",
            "sr 0",
            "sr0\t",
            "sr0\n",
            "sr0:1",
            "sr0x",
            "xsr0",
            "SR0",
            "/DEV/SR0",
            "sr0\u{0}",
        ] {
            assert_eq!(sr_index_from_name(raw), None, "must reject {raw:?}");
        }
    }

    #[test]
    fn sr_index_range_is_exactly_zero_through_thirty_five() {
        for index in 0..=MAX_SR_INDEX {
            let name = format!("sr{index}");
            assert_eq!(sr_index_from_name(&name), Some(index));
            let path = format!("/dev/sr{index}");
            assert_eq!(sr_index_from_name(&path), Some(index));
        }
        assert_eq!(sr_index_from_name("sr36"), None);
        assert_eq!(sr_index_from_name("sr255"), None);
    }

    #[test]
    fn linux_slot_characters_match_the_documented_bijection() {
        assert_eq!(slot_char_for_sr(0), Some('0'));
        assert_eq!(slot_char_for_sr(9), Some('9'));
        assert_eq!(slot_char_for_sr(10), Some('a'));
        assert_eq!(slot_char_for_sr(11), Some('b'));
        assert_eq!(slot_char_for_sr(35), Some('z'));
        assert_eq!(slot_char_for_sr(36), None);
        assert_eq!(slot_char_for_sr(u8::MAX), None);
    }

    #[test]
    fn linux_slot_bijection_round_trips_for_every_drive() {
        for index in 0..=MAX_SR_INDEX {
            let slot = slot_char_for_sr(index).expect("in-range index has a slot");
            assert_eq!(sr_index_from_slot(slot), Some(index));
            assert_eq!(device_path_for_slot(slot), Some(format!("/dev/sr{index}")));
            assert!(
                !slot.is_ascii_uppercase(),
                "Linux slot {slot:?} must never collide with a Windows drive letter"
            );
        }
    }

    #[test]
    fn sr_index_from_slot_rejects_windows_and_other_characters() {
        for slot in ['A', 'Z', 'F', ':', '/', ' ', '\0', 'é', '中', '_'] {
            assert_eq!(sr_index_from_slot(slot), None, "must reject {slot:?}");
        }
    }

    #[test]
    fn device_paths_build_expected_nodes() {
        assert_eq!(device_path_for_sr(0), "/dev/sr0");
        assert_eq!(device_path_for_sr(9), "/dev/sr9");
        assert_eq!(device_path_for_sr(35), "/dev/sr35");
        assert_eq!(device_path_for_sr(255), "/dev/sr255");
        assert_eq!(device_path_for_slot('0'), Some("/dev/sr0".to_string()));
        assert_eq!(device_path_for_slot('a'), Some("/dev/sr10".to_string()));
        assert_eq!(device_path_for_slot('z'), Some("/dev/sr35".to_string()));
        assert_eq!(device_path_for_slot('A'), None);
        assert_eq!(device_path_for_slot(':'), None);
    }

    #[test]
    fn drive_ids_are_stable_for_linux_and_windows_slots() {
        assert_eq!(drive_id_for_slot('0'), "sr0");
        assert_eq!(drive_id_for_slot('9'), "sr9");
        assert_eq!(drive_id_for_slot('a'), "sr10");
        assert_eq!(drive_id_for_slot('z'), "sr35");
        assert_eq!(drive_id_for_slot('A'), "A");
        assert_eq!(drive_id_for_slot('F'), "F");
        assert_eq!(drive_id_for_slot('f'), "sr15");
        assert_eq!(drive_id_for_slot('?'), "?");
    }

    #[test]
    fn display_slots_use_linux_paths_or_windows_letters() {
        assert_eq!(display_drive_slot('0'), "/dev/sr0");
        assert_eq!(display_drive_slot('a'), "/dev/sr10");
        assert_eq!(display_drive_slot('f'), "/dev/sr15");
        assert_eq!(display_drive_slot('z'), "/dev/sr35");
        assert_eq!(display_drive_slot('A'), "A:");
        assert_eq!(display_drive_slot('?'), "?:");
    }

    #[test]
    fn proc_mount_unescape_handles_kernel_escapes() {
        assert_eq!(unescape_proc_mount_field("plain"), "plain");
        assert_eq!(
            unescape_proc_mount_field(r"/media/Blu\040ray"),
            "/media/Blu ray"
        );
        assert_eq!(unescape_proc_mount_field(r"a\011b"), "a\tb");
        assert_eq!(unescape_proc_mount_field(r"a\012b"), "a\nb");
        assert_eq!(unescape_proc_mount_field(r"a\134b"), "a\\b");
        assert_eq!(unescape_proc_mount_field(r"\040\011\012\134"), " \t\n\\");
        assert_eq!(unescape_proc_mount_field(r"中文\040光盘"), "中文 光盘");
        assert_eq!(unescape_proc_mount_field(r"\060\061\062"), "012");
    }

    #[test]
    fn proc_mount_unescape_preserves_malformed_sequences() {
        assert_eq!(unescape_proc_mount_field(r"a\04b"), r"a\04b");
        assert_eq!(unescape_proc_mount_field(r"trailing\04"), r"trailing\04");
        assert_eq!(unescape_proc_mount_field(r"a\400b"), r"a\400b");
        assert_eq!(unescape_proc_mount_field(r"a\777b"), r"a\777b");
        assert_eq!(unescape_proc_mount_field(r"a\xyz"), r"a\xyz");
        assert_eq!(unescape_proc_mount_field(r"a\"), "a\\");
        assert_eq!(unescape_proc_mount_field(r"\04\040"), "\\04 ");
    }

    #[test]
    fn mount_parser_finds_optical_device_and_unescapes_mount_point() {
        let mounts = concat!(
            "proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0\n",
            "/dev/sr0 /media/Blu-ray\\040Disc udf ro,nosuid,nodev 0 0\n",
            "/dev/sr1 /mnt/back\\134slash iso9660 rw 0 0\n",
        );

        let info = find_mount_for_device(mounts, "/dev/sr0").expect("sr0 is mounted");
        assert_eq!(info.device, "/dev/sr0");
        assert_eq!(info.mount_point, PathBuf::from("/media/Blu-ray Disc"));
        assert_eq!(info.fs_type, "udf");
        assert_eq!(info.options, "ro,nosuid,nodev");

        let backslash = find_mount_for_device(mounts, "/dev/sr1").expect("sr1 is mounted");
        assert_eq!(backslash.mount_point, PathBuf::from(r"/mnt/back\slash"));
    }

    #[test]
    fn mount_parser_requires_an_exact_device_match() {
        let mounts = "/dev/sr00 /mnt/wrong udf ro 0 0\n/dev/sr0 /mnt/right udf rw 0 0\n";
        assert_eq!(
            find_mount_for_device(mounts, "/dev/sr0")
                .expect("exact match")
                .mount_point,
            PathBuf::from("/mnt/right")
        );
        assert!(find_mount_for_device(mounts, "/dev/sr").is_none());
        assert!(find_mount_for_device(mounts, "/dev/sr1").is_none());
        assert!(find_mount_for_device(mounts, "").is_none());
        assert!(find_mount_for_device("", "/dev/sr0").is_none());
    }

    #[test]
    fn mount_parser_returns_first_match_and_skips_malformed_lines() {
        let mounts = concat!(
            "not-a-mount-line\n",
            "/dev/sr0\n",
            "/dev/sr0 /mnt/first udf ro 0 0\n",
            "/dev/sr0 /mnt/second udf rw 0 0\n",
        );
        assert_eq!(
            find_mount_for_device(mounts, "/dev/sr0")
                .expect("first complete line")
                .mount_point,
            PathBuf::from("/mnt/first")
        );
        assert!(find_mount_for_device("proc /proc proc rw\n", "/dev/sr0").is_none());
    }

    fn sample_proc_stat() -> &'static str {
        concat!(
            "4321 (weird ) name (x)) R 1 2 3 0 -1 4194560 100 0 5 6 7 8 0 0 20 0 1 0 ",
            "987654 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 ",
            "0 0 0 0 0 0 0\n",
        )
    }

    #[test]
    fn proc_pid_stat_handles_spaces_and_parentheses_in_comm() {
        let stat = parse_proc_pid_stat(sample_proc_stat()).expect("valid stat line");
        assert_eq!(stat.pid, 4321);
        assert_eq!(stat.comm, "weird ) name (x)");
        assert_eq!(stat.state, 'R');
        assert_eq!(stat.ppid, 1);
        assert_eq!(stat.pgrp, 2);
        assert_eq!(stat.starttime_ticks, 987654);
    }

    #[test]
    fn proc_pid_stat_parses_leading_spaces_and_negative_pgrp() {
        let content = concat!(
            "  99 (kworker/0:1) S 0 -1 0 0 -1 0 0 0 0 0 0 0 0 20 0 1 0 0 ",
            "12345 0 0\n",
        );
        let stat = parse_proc_pid_stat(content).expect("valid stat line");
        assert_eq!(stat.pid, 99);
        assert_eq!(stat.comm, "kworker/0:1");
        assert_eq!(stat.state, 'S');
        assert_eq!(stat.ppid, 0);
        assert_eq!(stat.pgrp, -1);
        assert_eq!(stat.starttime_ticks, 12345);
    }

    #[test]
    fn proc_pid_stat_handles_comm_ending_with_parenthesis() {
        let content = "7 (foo)) R 1 2 3 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 4242 0 0\n";
        let stat = parse_proc_pid_stat(content).expect("valid stat line");
        assert_eq!(stat.pid, 7);
        assert_eq!(stat.comm, "foo)");
        assert_eq!(stat.starttime_ticks, 4242);
    }

    #[test]
    fn proc_pid_stat_rejects_malformed_content() {
        for content in [
            "",
            "1 systemd S 1 2",
            "1 (systemd S 1 2",
            ") ( S 1 2",
            "abc (systemd) S 1 2",
            "1 (systemd) SS 1 2 3 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0",
            "1 (systemd) S -1 2 3 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0",
            "1 (systemd) S 1 nope 3 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0",
            "1 (systemd) S 1 2 3 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 nope 0 0",
            "1 (systemd) S 1 2 3 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 ",
        ] {
            assert_eq!(
                parse_proc_pid_stat(content),
                None,
                "must reject {content:?}"
            );
        }
    }

    #[test]
    fn sysfs_identity_trims_scsi_padding() {
        let identity =
            parse_sysfs_drive_identity(Some("PIONEER "), Some("BD-RW   BDR-211M   "), Some("1.53"));
        assert_eq!(identity.vendor, "PIONEER");
        assert_eq!(identity.model, "BD-RW   BDR-211M");
        assert_eq!(identity.revision, "1.53");
        assert_eq!(identity.display_name, "PIONEER BD-RW   BDR-211M 1.53");
    }

    #[test]
    fn sysfs_identity_preserves_manufacturer_spaces() {
        let identity =
            parse_sysfs_drive_identity(Some(" HL-DT-ST  "), Some("  BD-RE  WH16NS60 "), None);
        assert_eq!(identity.vendor, "HL-DT-ST");
        assert_eq!(identity.model, "BD-RE  WH16NS60");
        assert_eq!(identity.revision, "");
        assert_eq!(identity.display_name, "HL-DT-ST BD-RE  WH16NS60");
    }

    #[test]
    fn sysfs_identity_handles_missing_and_blank_fields() {
        let empty = parse_sysfs_drive_identity(None, None, None);
        assert!(empty.vendor.is_empty());
        assert!(empty.model.is_empty());
        assert!(empty.revision.is_empty());
        assert!(empty.display_name.is_empty());

        let blank = parse_sysfs_drive_identity(Some("   "), Some("\t"), Some("  "));
        assert!(blank.vendor.is_empty());
        assert!(blank.model.is_empty());
        assert!(blank.revision.is_empty());
        assert!(blank.display_name.is_empty());

        let revision_only = parse_sysfs_drive_identity(None, None, Some(" 1.02 "));
        assert_eq!(revision_only.display_name, "1.02");
    }

    #[test]
    fn cdrom_ioctl_and_status_constants_match_linux_uapi() {
        assert_eq!(CDROMREADTOCHDR, 0x5305);
        assert_eq!(CDROMREADTOCENTRY, 0x5306);
        assert_eq!(CDROMEJECT, 0x5309);
        assert_eq!(CDROMCLOSETRAY, 0x5319);
        assert_eq!(CDROM_DRIVE_STATUS, 0x5326);
        assert_eq!(CDROM_DISC_STATUS, 0x5327);
        assert_eq!(SG_IO, 0x2285);

        assert_eq!(CDS_NO_DISC, 1);
        assert_eq!(CDS_TRAY_OPEN, 2);
        assert_eq!(CDS_DRIVE_NOT_READY, 3);
        assert_eq!(CDS_DISC_OK, 4);
        assert_eq!(CDS_AUDIO, 100);
        assert_eq!(CDS_DATA_1, 101);
        assert_eq!(CDS_DATA_2, 102);
        assert_eq!(CDS_MIXED, 105);
    }
}
