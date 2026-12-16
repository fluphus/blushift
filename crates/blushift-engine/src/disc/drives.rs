//! 光驱盘符枚举（**只读盘符，不打开设备/不读盘**）。
//!
//! 实现：`kernel32!GetLogicalDrives` 返回盘符位图（bit0 = A:，最多 26 位），
//! 再用 `kernel32!GetDriveTypeW("X:\\") == DRIVE_CDROM (5)` 过滤出光驱。
//! `GetDriveType` 只查询设备类型，**不会读介质/访问光盘数据**，托盘空也安全。
//!
//! 硬约束（用户可能正在抓盘）：
//! - [`enumerate_drives`] 是**唯一**会批量查询光驱设备类型的公开入口；调用方只有
//!   `disc_list_drives`（用户显式点击）、`disc_probe_drive`（用户显式点击）与 R56 的
//!   `disc/watcher.rs` 后台轮询（每 2s 一次的只读廉价快照，不打开设备/不读盘）——
//!   **测试与其它自动启动路径禁止调用**；它现在返回 `io::Result<Vec<char>>`：
//!   `GetLogicalDrives` 失败（返回 0 且 `GetLastError != 0`）不再被静默吞成空列表；
//! - 单元测试只测纯函数 [`letters_from_mask`] / [`drive_root`] / [`cdrom_letters_from_mask`] /
//!   [`mask_to_result`]；
//! - 本模块不新增依赖（直接声明 kernel32 FFI，`windows` crate 未引入）。
//!
//! 为什么不用 WMI：WMI 查询慢、需要 COM 初始化、且可能触发设备 I/O；盘符枚举用 Win32 足够。

/// `GetDriveTypeW` 返回值：可移动盘。
pub const DRIVE_REMOVABLE: u32 = 2;
/// `GetDriveTypeW` 返回值：固定盘。
pub const DRIVE_FIXED: u32 = 3;
/// `GetDriveTypeW` 返回值：网络盘。
pub const DRIVE_REMOTE: u32 = 4;
/// `GetDriveTypeW` 返回值：光驱（CD-ROM/DVD/BD 均归此类）。
pub const DRIVE_CDROM: u32 = 5;
/// `GetDriveTypeW` 返回值：RAM 盘。
pub const DRIVE_RAMDISK: u32 = 6;

/// Windows 逻辑盘符上限（A-Z）。
const MAX_LOGICAL_DRIVES: u32 = 26;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    /// 返回逻辑盘符位图（bit0 = A:）；失败返回 0（错误码用 `GetLastError` 读取）。
    fn GetLogicalDrives() -> u32;
    /// 返回根路径（`"X:\\"`）对应的盘类型。
    fn GetDriveTypeW(root_path_name: *const u16) -> u32;
    /// 读取调用线程最近一次 Win32 错误码。
    fn GetLastError() -> u32;
    /// 设置调用线程的 Win32 错误码（用于区分「无盘符」与「调用失败」）。
    fn SetLastError(error_code: u32);
}

/// 盘符位图 → 盘符列表（纯函数；bit0=A:，最多 26 个）。
///
/// 例：`0b111` → `['A', 'B', 'C']`；`0b100` → `['C']`；`0` → 空。
pub fn letters_from_mask(mask: u32) -> Vec<char> {
    (0..MAX_LOGICAL_DRIVES)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| (b'A' + bit as u8) as char)
        .collect()
}

/// 盘符 → 根路径。
///
/// - Windows：`"X:\\"`（卷信息 API 要求以反斜杠结尾）；
/// - Linux：Linux 槽位（`'0'..='9'` / `'a'..='z'`）已挂载时返回挂载点（如
///   `/media/user/UHD_DISC`），未挂载时返回 `/dev/srN`；大写 `'A'..='Z'` 是
///   Windows 盘符，返回 `"X:\\"`（**绝不**折叠成小写槽位，`'F'` ≠ `sr15`）。
pub fn drive_root(letter: char) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Some(path) = crate::linux_hw::slot_device_path(letter) {
            if let Some(mount) = crate::linux_hw::find_mount_info(std::path::Path::new(&path)) {
                return Some(mount.mount_point.to_string_lossy().into_owned());
            }
            return Some(path);
        }
        if letter.is_ascii_uppercase() {
            return Some(format!("{letter}:\\"));
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let upper = letter.to_ascii_uppercase();
        if !upper.is_ascii_alphabetic() {
            return None;
        }
        Some(format!("{upper}:\\"))
    }
}

/// 盘符 → 卷信息查询根路径 `"X:\\"`（纯函数；**必须**以反斜杠结尾）。
///
/// `GetVolumeInformationW` / `GetDiskFreeSpaceExW` / `std::fs::metadata` 的卷根路径按
/// Win32 规定必须以 `\` 结尾（`"G:\\"`）。`"G:"` 表示「G: 的当前目录」而不是卷根，
/// `"\\.\G:"` 是设备路径（只适用于 `CreateFileW`/SPTI），二者传给卷信息 API 都可能得到
/// `ERROR_INVALID_PARAMETER (87)` 或 `ERROR_INVALID_NAME (123)`。
///
/// 所有卷信息查询必须走本函数，禁止在调用点自行拼接路径。
pub fn volume_root(letter: char) -> Option<String> {
    drive_root(letter)
}

/// 根据盘类型回调筛选光驱盘符（纯逻辑，测试注入 fake `drive_type`）。
///
/// 生产路径传入 [`real_drive_type`]；测试传入闭包，从而完全不触碰真实设备。
pub fn cdrom_letters_from_mask(mask: u32, mut drive_type: impl FnMut(char) -> u32) -> Vec<char> {
    letters_from_mask(mask)
        .into_iter()
        .filter(|letter| drive_type(*letter) == DRIVE_CDROM)
        .collect()
}

/// `GetLogicalDrives` 返回值 → `io::Result`（纯函数，区分「无盘符位图」与「调用失败」）。
///
/// `GetLogicalDrives` 失败时返回 0；成功时至少有一位（Windows 系统盘），但为语义严谨仍
/// 用调用方预先 `SetLastError(0)` 后的 `last_error` 区分：
/// - mask != 0 → `Ok(mask)`（有盘符，错误码无意义）；
/// - mask == 0 且 last_error == 0 → `Ok(0)`（调用成功但无逻辑盘，理论边界）；
/// - mask == 0 且 last_error != 0 → `Err(io::Error::from_raw_os_error(last_error))`。
pub fn mask_to_result(mask: u32, last_error: u32) -> std::io::Result<u32> {
    if mask != 0 || last_error == 0 {
        Ok(mask)
    } else {
        Err(std::io::Error::from_raw_os_error(last_error as i32))
    }
}

/// 真实枚举光驱盘符（`GetLogicalDrives` + `GetDriveTypeW`）。
///
/// # 安全
/// 这是**唯一**会批量查询光驱设备类型的公开入口；只枚举盘符、不打开设备卷、不读盘。
/// 用户抓盘期间仍禁止在测试/自动启动路径调用（避免任何设备 I/O 干扰）。
///
/// # 错误
/// `GetLogicalDrives` 失败时返回 `Err`（旧实现静默吞成空列表，排障信息丢失）。
pub fn enumerate_drives() -> std::io::Result<Vec<char>> {
    #[cfg(windows)]
    {
        // SAFETY: GetLogicalDrives 无参数、无副作用；SetLastError/GetLastError 只读写线程错误码。
        let mask = unsafe {
            SetLastError(0);
            let mask = GetLogicalDrives();
            let last_error = GetLastError();
            mask_to_result(mask, last_error)
        }?;
        Ok(cdrom_letters_from_mask(mask, real_drive_type))
    }
    #[cfg(target_os = "linux")]
    {
        // `/sys/class/block/sr*`（回退 `/dev/sr*`）；只读目录，不打开设备。
        crate::linux_hw::enumerate_sr_slots()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(Vec::new())
    }
}

/// 缺省盘符选择失败原因（R78：letter 未指定时「选有盘且空闲的光驱，不抢占忙碌盘」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultDriveSelectionError {
    /// 本机没有光驱。
    NoDrives,
    /// 有光驱但都没有介质（空托盘）。
    NoMedia {
        /// 被检查过的光驱盘符（升序）。
        drives: Vec<char>,
    },
    /// 有介质的光驱全部被租约占用（播放/抓取/探测中）——不得抢占。
    AllBusy {
        /// 有介质但被占用的光驱盘符（升序）。
        drives: Vec<char>,
    },
}

/// 缺省盘符选择使用的槽位归一化（Windows：A-Z 大写；Linux：数字/小写槽位）。
fn normalize_selection_slot(letter: char) -> Option<char> {
    #[cfg(target_os = "linux")]
    {
        crate::linux_hw::normalize_slot_char(letter)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let upper = letter.to_ascii_uppercase();
        upper.is_ascii_alphabetic().then_some(upper)
    }
}

/// 缺省盘符选择（**纯逻辑**；介质/租约状态由注入回调提供，单测不触碰设备）。
///
/// 规则：盘符统一大写、去重、升序；**只返回「有介质且未被占用」的光驱**（不抢占忙碌盘）。
/// 多个候选时取最小盘符（确定性，避免每次随机换盘）。
pub fn select_eligible_drive(
    letters: impl IntoIterator<Item = char>,
    mut media_present: impl FnMut(char) -> bool,
    mut leased: impl FnMut(char) -> bool,
) -> Result<char, DefaultDriveSelectionError> {
    let mut candidates: Vec<char> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for letter in letters {
        let Some(drive) = normalize_selection_slot(letter) else {
            continue;
        };
        if !seen.insert(drive) {
            continue;
        }
        candidates.push(drive);
    }
    candidates.sort_unstable();
    if candidates.is_empty() {
        return Err(DefaultDriveSelectionError::NoDrives);
    }
    let mut with_media: Vec<char> = Vec::new();
    let mut busy_with_media: Vec<char> = Vec::new();
    for drive in &candidates {
        if !media_present(*drive) {
            continue;
        }
        with_media.push(*drive);
        if leased(*drive) {
            busy_with_media.push(*drive);
            continue;
        }
        return Ok(*drive);
    }
    if busy_with_media.is_empty() {
        Err(DefaultDriveSelectionError::NoMedia { drives: candidates })
    } else {
        Err(DefaultDriveSelectionError::AllBusy {
            drives: busy_with_media,
        })
    }
}

/// 查询单个盘符的设备类型（真实 Win32 调用；测试禁止调用）。
///
/// `GetDriveTypeW` 只读设备类型，不访问介质内容。收窄为 `pub(crate)`：生产路径只应经
/// [`enumerate_drives`] 或 [`cdrom_letters_from_mask`] 的盘类型回调（[`super::watcher`] 过滤用）调用。
pub(crate) fn real_drive_type(letter: char) -> u32 {
    #[cfg(windows)]
    {
        let Some(root) = drive_root(letter) else {
            return 0;
        };
        let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: wide 以 NUL 结尾且在本调用期间存活；GetDriveTypeW 不保留指针。
        unsafe { GetDriveTypeW(wide.as_ptr()) }
    }
    #[cfg(target_os = "linux")]
    {
        // 只 `stat` 设备节点，不打开设备、不读盘。
        if crate::linux_hw::device_node_exists(letter) {
            DRIVE_CDROM
        } else {
            0
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = letter;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_from_mask_basic_vectors() {
        assert_eq!(letters_from_mask(0), Vec::<char>::new());
        assert_eq!(letters_from_mask(0b1), vec!['A']);
        assert_eq!(letters_from_mask(0b111), vec!['A', 'B', 'C']);
        assert_eq!(letters_from_mask(0b100), vec!['C']);
        // bit 25 = Z:；bit 26 以上不存在（GetLogicalDrives 只到 26 位）。
        assert_eq!(letters_from_mask(1 << 25), vec!['Z']);
        assert!(letters_from_mask(u32::MAX).len() == 26);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn drive_root_normalizes_and_validates() {
        assert_eq!(drive_root('f'), Some(r"F:\".to_string()));
        assert_eq!(drive_root('F'), Some(r"F:\".to_string()));
        assert_eq!(drive_root('a'), Some(r"A:\".to_string()));
        assert_eq!(drive_root('1'), None);
        assert_eq!(drive_root('\\'), None);
        assert_eq!(drive_root('中'), None);
        assert_eq!(drive_root('\0'), None);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn volume_root_always_has_trailing_backslash_and_is_not_device_path() {
        // 回归：GetVolumeInformationW 的根路径必须以 `\` 结尾，且不能是 `\\.\G:` 设备路径。
        for letter in 'A'..='Z' {
            let root = volume_root(letter).expect("ASCII 字母必然有卷根");
            assert!(root.ends_with('\\'), "{root:?} 必须以反斜杠结尾");
            assert_eq!(root.len(), 3, "{root:?} 必须是盘符 + 冒号 + 反斜杠");
            assert!(!root.starts_with(r"\\.\"), "{root:?} 不能是设备路径");
            assert!(!root.ends_with(':'), "{root:?} 不能缺少反斜杠");
            assert_eq!(root, format!("{letter}:\\"));
        }
        assert_eq!(volume_root('g'), Some(r"G:\".to_string()));
        assert_eq!(volume_root('1'), None);
        assert_eq!(volume_root('\\'), None);
        assert_eq!(volume_root('中'), None);
    }

    #[test]
    fn cdrom_filter_uses_injected_types_and_never_real_devices() {
        // 纯逻辑：位图 A,B,C,D,E 中把 B/D 报成光驱、其它不是。
        let mask = 0b1_1111;
        let cdroms = cdrom_letters_from_mask(mask, |letter| match letter {
            'B' | 'D' => DRIVE_CDROM,
            'A' | 'C' => DRIVE_FIXED,
            _ => DRIVE_REMOVABLE,
        });
        assert_eq!(cdroms, vec!['B', 'D']);
    }

    #[test]
    fn cdrom_filter_ignores_unset_bits() {
        let cdroms = cdrom_letters_from_mask(0b10, |_| DRIVE_CDROM);
        assert_eq!(cdroms, vec!['B']);
        assert!(cdrom_letters_from_mask(0, |_| DRIVE_CDROM).is_empty());
    }

    #[test]
    fn drive_type_constants_match_win32_semantics() {
        // GetDriveType 文档固定值。
        assert_eq!(DRIVE_REMOVABLE, 2);
        assert_eq!(DRIVE_FIXED, 3);
        assert_eq!(DRIVE_REMOTE, 4);
        assert_eq!(DRIVE_CDROM, 5);
        assert_eq!(DRIVE_RAMDISK, 6);
    }

    #[test]
    fn mask_to_result_distinguishes_empty_from_error() {
        // Minor：GetLogicalDrives 返回 0 时区分「调用失败」与「无盘符位图」。
        assert_eq!(mask_to_result(0, 0).unwrap(), 0);
        let error = mask_to_result(0, 5).unwrap_err(); // ERROR_ACCESS_DENIED
        assert_eq!(error.raw_os_error(), Some(5));
        // 有盘符时错误码无意义。
        assert_eq!(mask_to_result(0b100, 0).unwrap(), 0b100);
        assert_eq!(mask_to_result(0b100, 5).unwrap(), 0b100);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn select_eligible_drive_skips_busy_and_empty_and_is_deterministic() {
        // 双驱真机：F:（UHD，播放中）+ G:（空白 CD-RW，空闲）→ 缺省选 G:，不抢 F:。
        let chosen = select_eligible_drive(
            ['g', 'F', 'F'],
            |letter| matches!(letter, 'F' | 'G'),
            |letter| letter == 'F',
        )
        .expect("G: 空闲有盘应被选中");
        assert_eq!(chosen, 'G');

        // 两个都有盘且空闲：确定性选最小盘符。
        assert_eq!(
            select_eligible_drive(['G', 'F'], |_| true, |_| false).unwrap(),
            'F'
        );
        // 非光驱/非法盘符会被过滤（盘符统一大写、去重）。
        assert_eq!(
            select_eligible_drive(['f', '1', '\\'], |letter| letter == 'F', |_| false).unwrap(),
            'F'
        );
        // 没有光驱。
        assert_eq!(
            select_eligible_drive([], |_| true, |_| false),
            Err(DefaultDriveSelectionError::NoDrives)
        );
        // 有光驱但全部空托盘。
        assert_eq!(
            select_eligible_drive(['F', 'G'], |_| false, |_| false),
            Err(DefaultDriveSelectionError::NoMedia {
                drives: vec!['F', 'G']
            })
        );
        // 有盘但全部被租约占用（播放/抓取/探测中）→ 不得抢占。
        assert_eq!(
            select_eligible_drive(['F', 'G'], |_| true, |_| true),
            Err(DefaultDriveSelectionError::AllBusy {
                drives: vec!['F', 'G']
            })
        );
        // 只有被占用的盘有介质，另一台空 → 仍然是 AllBusy（不能抢占忙碌盘）。
        assert_eq!(
            select_eligible_drive(['F', 'G'], |letter| letter == 'F', |_| true),
            Err(DefaultDriveSelectionError::AllBusy { drives: vec!['F'] })
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_slots_are_normalized_without_touching_devices() {
        // 槽位映射/根路径只读 sysfs/proc，不打开设备；已挂载时根路径是挂载点。
        for (slot, node) in [('0', "/dev/sr0"), ('a', "/dev/sr10"), ('f', "/dev/sr15")] {
            let root = drive_root(slot).expect("合法 Linux 槽位必须有根路径");
            assert!(
                root == node || (root.starts_with('/') && !root.ends_with(':')),
                "slot={slot:?} root={root:?} node={node:?}"
            );
        }
        // 大写是 Windows 盘符：绝不能折叠成 /dev/sr15。
        assert_eq!(drive_root('F'), Some(r"F:\".to_string()));
        assert_eq!(drive_root('\\'), None);
        assert_eq!(drive_root('\0'), None);
        assert_eq!(real_drive_type('\\'), 0);
        // 本地没有该设备时必须返回 0，不能 panic。
        assert!(matches!(real_drive_type('z'), 0 | DRIVE_CDROM));

        // 注入回调：Linux 槽位保持小写/数字，不与 Windows 盘符混淆。
        let chosen = select_eligible_drive(
            ['a', '0', 'a'],
            |slot| matches!(slot, '0' | 'a'),
            |slot| slot == 'a',
        )
        .expect("槽位 0 空闲有盘应被选中");
        assert_eq!(chosen, '0');
    }
}
