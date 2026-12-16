//! CTDB（CUETools Database）校验客户端：`lookup2.php` XML 解析 + CTDBID 比对。
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//!
//! ## 协议（依据 r8 P1.3 + CUETools `CUETools.CTDB/CUEToolsDB.cs`）
//!
//! - `GET http://db.cuetools.net/lookup2.php?version=3&ctdb=1&fuzzy=0&metadata=none&toc=<TOC>`
//! - TOC 字符串 = **全部轨道** start（LBA frame）以 `:` 连接，DATA 轨前加 `-`，
//!   末尾接**整盘** lead-out（CUETools `CDImageLayout.ToString()` 语义，见
//!   `CUETools.CDImage/CDImage.cs:511-518`；尾部数据轨也必须写出）。查询仍
//!   要求音频区合法，并由 [`parse_ctdb_toc_audio_frames`] 从数据库 toc 反推
//!   音频长度做候选匹配（Track 01 pregap/HTOA 不同的 pressing 也能匹配）。
//! - 响应 XML：根 `<ctdb status=… message=… npar=…>`，每个 `<entry>` 属性含
//!   `id / crc32 / confidence / npar / stride / hasparity / parity / syndrome /
//!   trackcrcs / toc`；
//! - `<entry>` 为空 = 数据库未知该盘（CUETools 把 0 entry 当 404/NotFound）；
//! - verify：本地整盘音频镜像算 CTDBID（[`crate::cd::crc::ctdb_crc32`]），与
//!   `entry.crc32` 比较；数据库提供逐轨 CRC 时，还要求所有音频轨按顺序匹配。
//! - **R99 实验性 repair（后端默认不执行，仅显式请求才运行；R104 起 UI 默认开启）**：
//!   本模块负责 parity 的**有界下载/Range/超时/取消/重试/大小与布局校验**，
//!   RS 解码与写回在 [`crate::cd::repair`]。
//!   repair 只在「CTDB mismatch + 有 hasparity + 偏移已验证(占位) + offset=0 +
//!   无 HTOA + 用户风险确认」时由流水线调用；任何复核不一致都返回错误、绝不
//!   伪造成功/覆盖源文件。
//!
//! ## 许可证与上游复用（GPL 合规）
//!
//! Blushift 整体为 **GPL-3.0-or-later**（仓库根 `LICENSE`/`NOTICE`），
//! CUETools 为 GPL-2.0-or-later，二者兼容。本模块的 **R99 parity 获取/repair
//! 编排**参考/移植了以下上游代码的语义（另见 [`crate::cd::repair`] 文件头的移植清单）：
//!
//! - `CUETools.CTDB/CUEToolsDB.cs::FetchDB`：parity URL 解析（相对路径拼
//!   `urlbase`）、`Range` 渐进下载（4→8→16 npar）、`200 整文件/206 前缀` 的
//!   长度校验、`Bytes2Syndrome` 后 `syn[0,i] == entry.syndrome[0,i]` 首列校验
//!   —— [`CtdbClient::fetch_parity_with`] 的 Rust 移植（额外增加了 512 KiB
//!   上限、host 白名单、`HttpGate` 取消/预算与结构化错误码）。
//! - `CUEToolsDB.cs::DoVerify`：npar 4→8→16 渐进 `FetchDB`→`VerifyParity` 的
//!   循环与 `canRecover` 语义 —— [`CtdbClient::repair_with`] 的编排移植。
//! - `CUETools.CTDB/DBEntry.cs`：`stride = ctdbRespEntry.stride * 2`、
//!   `syndrome/trackcrcs` 解析 —— [`CtdbEntry::stride_symbols`] /
//!   [`CtdbEntry::syndrome_values`] 依同口径实现。
//! - `CUETools.AccurateRip/AccurateRip.cs` + `CDRepair.cs`：offset=0 下的
//!   `GetSyndrome`/`VerifyParity`/CRC 终检语义 —— 由 [`crate::cd::repair`]
//!   （整段移植，含上游版权声明）实现。
//!
//! 上游版权：**CUETools Copyright (C) 2008-2024 Gregory S. Chudov /
//! CUETools contributors，GPL-2.0-or-later**；移植后本文件按 GPL-3.0-or-later
//! 分发并保留上述来源说明。
//!
//! ## stride 单位（易错点）
//!
//! CUETools `DBEntry` 构造时执行 `this.stride = ctdbRespEntry.stride * 2`，
//! 随后 `CTDBCRC(offset)` 用 `stride / 2` 作为「首端裁剪的 stereo sample-pair
//! 数」。因此 **XML 里的 `stride` 是 CUETools 内部 stride 的一半**（默认 5880，
//! 即 10 扇区 = 5880 个 sample-pair）；喂给 [`crate::cd::crc::ctdb_crc32`] 时要
//! `× 2`（= 11760 = 10 扇区 × 588 pair × 2 sample）。
//! 为避免对协议的另一种解读（有资料称 XML stride 已是 sample 数）造成漏判，
//! [`CtdbEntry::candidate_strides`] 会同时尝试 `stride×2`、`stride` 与默认值；
//! 整盘 CTDBID 匹配后再核对数据库提供的逐轨 CRC。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;

use crate::cd::crc::{ArChecksums, CTDB_DEFAULT_STRIDE_SAMPLES, CrcError, ar_crc_v1_v2, eac_crc32};
use crate::cd::repair::{
    self, ImageLayout, MAX_NPAR, MAX_PARITY_BYTES, MIN_NPAR, NPAR_LEVELS, RepairError,
    RepairLimits, RepairReference, SyndromeMatrix, expected_parity_bytes, find_ctdb_offset,
    local_syndrome, repair_image_with_syndrome, shift_syndrome,
};
use crate::cd::toc::{BYTES_PER_SECTOR, SESSION_GAP_FRAMES, Toc};

use super::cache::MemoryCache;
use super::clock::{SharedClock, SystemClock};
use super::http::{HttpGate, OnlineFailureKind, SharedTransport};
use super::{DEFAULT_CACHE_TTL, DEFAULT_USER_AGENT};

/// CTDB 服务器基地址（协议为明文 http；CUETools 客户端同样用 http）。
pub const CTDB_BASE_URL: &str = "http://db.cuetools.net";
/// lookup2 协议版本。
pub const CTDB_PROTOCOL_VERSION: u32 = 3;

/// `ctdb_toc_string` 无法生成查询串时的统一提示：无音频轨，或音频区非法
/// （防拷盘/短间距尾部数据轨使 [`Toc::audio_leadout_lba`] 返回 `None`）。
/// [`CtdbClient::lookup`] 与 [`CtdbClient::verify`] 共用同一原因文案，避免
/// 同一 TOC 在两个入口给出互相矛盾的说明（R28 Minor 连带项）。
const TOC_UNQUERYABLE_MESSAGE: &str = "TOC 没有音频轨或音频区无法确定（尾随数据轨缺少会话边界证据）";

/// `<entry>` 未声明 `npar` 且根元素也没有时的 CTDB 默认级别（协议默认 8）。
const DEFAULT_ENTRY_NPAR: u32 = 8;

/// R111：跨压片 verify 的候选上限（按 confidence 降序优先）。
///
/// 旧实现逐 entry/逐 stride 调 [`find_ctdb_crc32_offset`]，每个候选都可能全盘
/// 重扫（800 MB 镜像 = 数百 MB 内存遍历），恶意/异常数据库返回大量 entry 时
/// 形成 CPU DoS；现在按 stride 分组，每个 stride 只扫一次，且候选有硬上限。
pub const MAX_CROSS_PRESSING_VERIFY_ENTRIES: usize = 64;

/// R111：单次 verify/repair 最多计算的不同 stride 数量上限。
///
/// 真实 CTDB 几乎只使用 `stride = 5880`（10 帧）；此上限防止明文 HTTP MITM
/// 返回含上万个互异 stride 的 1 MiB 恶意 XML 触发数千次 800 MB 整盘 CRC DoS。
const MAX_VERIFY_UNIQUE_STRIDES: usize = 16;

/// P1-2：候选条目或唯一 stride 超过搜索上限时的稳定错误码。
///
/// 截断代表「搜索没有完成」，并非「校验不通过」：[`CtdbClient::verify_with_report`]
/// 在未找到匹配且发生过截断时返回 `Unavailable`（而不是 `Mismatch`），避免把合法
/// 跨压片盘误判为坏 rip，也避免 `pipeline.rs` 触发不必要的 CTDB 云端纠错。
pub const TOO_MANY_CANDIDATES_CODE: &str = "CD_ONLINE_TOO_MANY_CANDIDATES";

/// 整盘 CRC 匹配，但无法用该条目完整核对逐轨 CRC。
pub const TRACK_CRC_VERIFY_FAILED_CODE: &str = "CD_ONLINE_CTDB_TRACK_CRC_VERIFY_FAILED";

/// R111：`m == 1`（无固定 CORE 退化分支）允许的 `S/2` 偏移搜索上限。
///
/// 真实 CD 上 `stride = 5880` 对应 `m >> 1000`；只有极短合成单测镜像或攻击者
/// 构造的超大 stride 会落入 `m == 1`。限制 `half <= 5880` 可完全保留小测试盘
/// 行为，同时阻断超大 stride 的 `O(N^2)` 扫描。
const MAX_SMALL_M_HALF_STRIDE: i32 = CTDB_DEFAULT_STRIDE_SAMPLES as i32;

/// 纯 O(1) 判定 `stride_symbols` 对 `image_len` 是否合法（避免截断前触发整盘 CRC）。
fn ctdb_stride_is_valid_for_image(image_len: usize, stride_symbols: u32) -> bool {
    if image_len % 4 != 0 || stride_symbols < 2 || stride_symbols % 2 != 0 {
        return false;
    }
    let total_symbols = image_len / 2;
    total_symbols / (stride_symbols as usize) >= 3
}

/// R111：本地 CTDB 修复计算（syndrome/CRC/RS 解码）的独立 CPU 预算。
///
/// 与 [`HttpGate`] 的网络 deadline（15–60 s）**解耦**：慢机器上 20 s 的
/// `local_syndrome` 不得被误判成网络超时，也不能让 parity 下载因预算耗尽而
/// 立即失败。CPU 预算耗尽 → [`repair::CODE_TOO_COMPLEX`]，只有用户取消才是
/// [`repair::CODE_CANCELLED`]。
pub const LOCAL_REPAIR_CPU_BUDGET: Duration = Duration::from_secs(180);

/// 生成 `lookup2.php` 查询 URL。
///
/// `toc` 由 [`ctdb_toc_string`] 生成；冒号/负号在 query 中合法，无需转义。
pub fn lookup_url(toc_string: &str) -> String {
    format!(
        "{CTDB_BASE_URL}/lookup2.php?version={CTDB_PROTOCOL_VERSION}&ctdb=1&fuzzy=0&metadata=none&toc={toc_string}"
    )
}

/// 由 TOC 生成 CTDB `toc=` 参数值（CUETools `CDImageLayout.ToString()` 同构）。
///
/// 规则（`CUETools.CDImage/CDImage.cs:511-518`）：
/// - 按 TOC 顺序写出**所有轨道**的绝对 start（LBA frame），数据轨加 `-` 前缀
///   （尾部数据轨也要写，数据库用它反推音频长度）；
/// - 末尾写**整盘** lead-out（[`Toc::leadout_lba`]），不是音频区 lead-out；
/// - 只查询时兼容 CUETools 对尾随数据轨的固定间距判断。校验和修复仍要求已确认的
///   [`Toc::audio_leadout_lba`]。
pub fn ctdb_toc_string(toc: &Toc) -> Option<String> {
    let tracks = toc.tracks();
    if toc.audio_leadout_lba().is_none() {
        let last_audio = toc.last_audio_index()?;
        let next_data = tracks.get(last_audio + 1)?;
        if next_data.start_lba.checked_sub(SESSION_GAP_FRAMES)? <= tracks[last_audio].start_lba {
            return None;
        }
    }
    let mut parts: Vec<String> = Vec::with_capacity(tracks.len() + 1);
    for track in tracks {
        if track.kind.is_audio() {
            parts.push(track.start_lba.to_string());
        } else {
            parts.push(format!("-{}", track.start_lba));
        }
    }
    parts.push(toc.leadout_lba().to_string());
    Some(parts.join(":"))
}

/// 从 CTDB `toc` 字符串反推**音频区帧数**（不含尾部数据轨的 11400 帧 session gap）。
///
/// 语法（`CUETools.CDImage/CDImage.FromString`）：`:` 分隔的绝对 LBA 列表，
/// 负数项 = 数据轨，最后一项 = 整盘 lead-out。解析规则：
/// - 至少 2 项；最后一项必须是正的整盘 lead-out；所有项的绝对值严格递增；
/// - 第一音频轨 = 最后一个非负项之前（含）的第一个非负项；
/// - 音频轨之后若出现数据轨（CD-Extra），音频区 lead-out = 数据轨 start − 11400；
/// - 否则音频区 lead-out = 整盘 lead-out；
/// - 返回 `audio_leadout − first_audio_start`（帧）。
///
/// 任一不满足（负数越界/非严格递增/无音频轨）返回 `None`，绝不猜测。
pub fn parse_ctdb_toc_audio_frames(toc_str: &str) -> Option<u32> {
    parse_ctdb_toc_audio_frames_impl(toc_str, SESSION_GAP_FRAMES)
}

/// 同 [`parse_ctdb_toc_audio_frames`]，但尾部数据轨**不扣** 11400 帧 session gap。
///
/// 单 session 混合盘（音频区 lead-out == 紧随的数据轨 start，没有多 session
/// 间隙）的数据库 toc 必须用本函数反推音频长度；多 session 盘仍应使用带 gap
/// 的版本（两者在普通 CD-Extra 上结果相差 11400，不能混用）。
pub fn parse_ctdb_toc_audio_frames_without_session_gap(toc_str: &str) -> Option<u32> {
    parse_ctdb_toc_audio_frames_impl(toc_str, 0)
}

/// [`parse_ctdb_toc_audio_frames`] / [`parse_ctdb_toc_audio_frames_without_session_gap`]
/// 的共用实现（`gap_frames` 为尾部数据轨相对音频区 lead-out 的 session gap 帧数）。
fn parse_ctdb_toc_audio_frames_impl(toc_str: &str, gap_frames: u32) -> Option<u32> {
    let raw_parts: Vec<&str> = toc_str.split(':').collect();
    if raw_parts.len() < 2 {
        return None;
    }
    let mut magnitudes: Vec<i64> = Vec::with_capacity(raw_parts.len());
    let mut is_data: Vec<bool> = Vec::with_capacity(raw_parts.len());
    for raw in &raw_parts {
        let trimmed = raw.trim();
        // 用原始符号判断数据轨："-0" 仍是数据轨（不能靠 i64 值判断）。
        let data = trimmed.starts_with('-');
        let value = trimmed.parse::<i64>().ok()?;
        if value < 0 && !data {
            return None;
        }
        magnitudes.push(value.checked_abs()?);
        is_data.push(data);
    }
    let last = magnitudes.len() - 1;
    let disc_leadout = magnitudes[last];
    if is_data[last] || disc_leadout <= 0 {
        return None;
    }
    // 所有绝对位置（含 lead-out）必须严格单增；重复/回绕都视为非法。
    for pair in magnitudes.windows(2) {
        if pair[1] <= pair[0] {
            return None;
        }
    }
    let first_audio = (0..last).find(|index| !is_data[*index])?;
    let first_audio_start = magnitudes[first_audio];
    let trailing_data_start = (first_audio..last)
        .find(|index| is_data[*index])
        .map(|index| magnitudes[index]);
    let audio_leadout = match trailing_data_start {
        Some(data_start) => data_start.checked_sub(i64::from(gap_frames))?,
        None => disc_leadout,
    };
    let frames = audio_leadout.checked_sub(first_audio_start)?;
    u32::try_from(frames).ok()
}

/// 本地 TOC 若有尾部数据轨，返回 `first_data.start_lba - audio_leadout_lba`
/// （单 session 混合盘为 `0`，标准 CD-Extra 为 `11400`，Full-TOC 自定义间距可为任意正值）。
fn local_trailing_data_session_gap(toc: &Toc) -> Option<u32> {
    let last_audio = toc.last_audio_index()?;
    let next = toc.tracks().get(last_audio + 1)?;
    if next.kind.is_audio() {
        return None;
    }
    next.start_lba.checked_sub(toc.audio_leadout_lba()?)
}

/// 本地 TOC 是否是「单 session 混合盘」（音频区 lead-out == 紧随的数据轨 start）。
#[cfg(test)]
fn toc_is_single_session_mixed(toc: &Toc) -> bool {
    local_trailing_data_session_gap(toc) == Some(0)
}

/// 数据库 `entry_toc` 是否匹配本地盘的音频区（verify/repair 候选选择共用）。
///
/// 依次接受：
/// 1. toc 字符串完全相等；
/// 2. 按标准 CD-Extra（扣 11400 帧）反推的音频长度 == 本地音频长度；
/// 3. 本地存在非标准尾部数据轨间距（单 session `gap == 0` 或 Full-TOC 动态间距如 `11900`）
///    时，按本地实测 `gap` 反推的音频长度 == 本地音频长度。
fn toc_matches_local_audio_frames(
    toc: &Toc,
    local_toc_str: &str,
    local_audio_frames: u32,
    entry_toc: &str,
) -> bool {
    if entry_toc == local_toc_str {
        return true;
    }
    if parse_ctdb_toc_audio_frames(entry_toc) == Some(local_audio_frames) {
        return true;
    }
    local_trailing_data_session_gap(toc).is_some_and(|gap| {
        gap != SESSION_GAP_FRAMES
            && parse_ctdb_toc_audio_frames_impl(entry_toc, gap) == Some(local_audio_frames)
    })
}

/// CTDB XML 解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtdbParseError {
    /// 错误描述。
    pub message: String,
}

// ----------------------------------------------------------------------
// 跨压片偏移感知 CRC（crc32_combine / O(S) 全偏移扫描）
// ----------------------------------------------------------------------

/// IEEE 802.3 反射多项式（与 [`eac_crc32`] 完全一致）。
const CRC32_POLYNOMIAL: u32 = 0xEDB8_8320;

/// 无 final-xor 的 CRC-32 查表（用于利用 CRC 的 XOR 线性性做偏移组合）。
const CRC32_RAW_TABLE: [u32; 256] = build_crc32_raw_table();

const fn build_crc32_raw_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0usize;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ CRC32_POLYNOMIAL
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}

/// 原始 CRC 状态更新（初值由调用方提供，无 final-xor）。
#[inline]
fn crc32_raw_update(crc: u32, byte: u8) -> u32 {
    (crc >> 8) ^ CRC32_RAW_TABLE[((crc ^ byte as u32) & 0xFF) as usize]
}

/// GF(2) 32×32 矩阵乘向量（每一行/列按 zlib 的 `gf2_matrix_times` 约定）。
fn gf2_matrix_times(matrix: &[u32; 32], mut vector: u32) -> u32 {
    let mut sum = 0u32;
    let mut index = 0usize;
    while vector != 0 {
        if vector & 1 != 0 {
            sum ^= matrix[index];
        }
        vector >>= 1;
        index += 1;
    }
    sum
}

/// 线性算子复合：`compose(a, b)(x) = a(b(x))`。
fn gf2_matrix_compose(left: &[u32; 32], right: &[u32; 32]) -> [u32; 32] {
    let mut composed = [0u32; 32];
    for index in 0..32 {
        composed[index] = gf2_matrix_times(left, right[index]);
    }
    composed
}

/// 单 bit 零移位的线性算子（zlib `crc32_combine` 的 `odd` 表）。
fn crc32_zero_bit_operator() -> [u32; 32] {
    let mut matrix = [0u32; 32];
    matrix[0] = CRC32_POLYNOMIAL;
    let mut row = 1u32;
    for slot in matrix.iter_mut().skip(1) {
        *slot = row;
        row <<= 1;
    }
    matrix
}

/// `2^k` 个零字节的线性算子表（k = 0..=63，覆盖全 64 位长度）。
fn crc32_shift_tables() -> &'static [[u32; 32]; 64] {
    static TABLES: OnceLock<[[u32; 32]; 64]> = OnceLock::new();
    TABLES.get_or_init(|| {
        let bit = crc32_zero_bit_operator();
        let mut identity = [0u32; 32];
        for (index, slot) in identity.iter_mut().enumerate() {
            *slot = 1u32 << index;
        }
        // 一个零字节 = 连续 8 次单 bit 零移位。
        let mut byte_operator = identity;
        for _ in 0..8 {
            byte_operator = gf2_matrix_compose(&bit, &byte_operator);
        }
        let mut tables = [[0u32; 32]; 64];
        tables[0] = byte_operator;
        for index in 1..64 {
            tables[index] = gf2_matrix_compose(&tables[index - 1], &tables[index - 1]);
        }
        tables
    })
}

/// 把**原始 CRC 状态**（无 final-xor）后接 `bytes` 个零字节（支持全 64 位长度）。
fn crc32_shift_zeros(mut crc: u32, mut bytes: usize) -> u32 {
    let tables = crc32_shift_tables();
    let mut index = 0usize;
    while bytes != 0 && index < tables.len() {
        if bytes & 1 != 0 {
            crc = gf2_matrix_times(&tables[index], crc);
        }
        bytes >>= 1;
        index += 1;
    }
    crc
}

/// 合并两段数据的标准 CRC-32（zlib `crc32_combine` 语义）。
///
/// 若 `crc1 == eac_crc32(a)`、`crc2 == eac_crc32(b)`，则返回
/// `eac_crc32(a || b)`。利用 CRC 的线性性：把第一段 CRC 状态推进 `len2` 个
/// 零字节（等价于在 `a` 之后补 `len2` 个零），再与第二段 CRC 异或；
/// `len2 == 0` 时直接返回 `crc1`。
pub fn crc32_combine(crc1: u32, crc2: u32, len2_bytes: usize) -> u32 {
    if len2_bytes == 0 {
        return crc1;
    }
    crc32_shift_zeros(crc1, len2_bytes) ^ crc2
}

/// 计算 CTDBID 时使用的**偏移窗口**：`L[base_start .. base_start + m·S]`。
///
/// `base_start = S − 2·offset_pairs`；返回字节区间 `(start, end)`。任何非法
/// 长度 / stride / 偏移返回 `None`（绝不 panic）。
fn ctdb_window_at_offset(
    image_pcm: &[u8],
    stride_symbols: u32,
    offset_pairs: i32,
) -> Option<(usize, usize)> {
    if image_pcm.len() % 4 != 0 || stride_symbols < 2 || stride_symbols % 2 != 0 {
        return None;
    }
    let stride = stride_symbols as usize;
    let total_symbols = image_pcm.len() / 2;
    if total_symbols / stride < 3 {
        return None;
    }
    if offset_pairs.unsigned_abs() >= stride_symbols / 2 {
        return None;
    }
    let m = total_symbols / stride - 2;
    let base_start = (stride as i64 - 2 * i64::from(offset_pairs)) as usize;
    let end = base_start.checked_add(m.checked_mul(stride)?)?;
    if end > total_symbols {
        return None;
    }
    Some((base_start * 2, end * 2))
}

/// 在指定**跨压片偏移**下计算整盘 CTDBID。
pub fn ctdb_crc32_at_offset(
    image_pcm: &[u8],
    stride_symbols: u32,
    offset_pairs: i32,
) -> Option<u32> {
    let (start, end) = ctdb_window_at_offset(image_pcm, stride_symbols, offset_pairs)?;
    Some(eac_crc32(&image_pcm[start..end]))
}

/// 整盘 CTDBID（offset = 0；与 [`crate::cd::crc::ctdb_crc32`] 同语义）。
pub fn ctdb_crc32(image_pcm: &[u8], stride_symbols: u32) -> Result<u32, CrcError> {
    if image_pcm.len() % 4 != 0 {
        return Err(CrcError::UnalignedPcm {
            bytes: image_pcm.len(),
        });
    }
    if stride_symbols == 0 || stride_symbols % 2 != 0 {
        return Err(CrcError::InvalidStride {
            stride: stride_symbols,
        });
    }
    let prefix_bytes =
        (stride_symbols as usize / 2)
            .checked_mul(4)
            .ok_or(CrcError::ImageTooShort {
                bytes: image_pcm.len(),
                minimum: usize::MAX,
            })?;
    let minimum = prefix_bytes.saturating_mul(3);
    if image_pcm.len() < minimum {
        return Err(CrcError::ImageTooShort {
            bytes: image_pcm.len(),
            minimum,
        });
    }
    ctdb_crc32_at_offset(image_pcm, stride_symbols, 0).ok_or(CrcError::ImageTooShort {
        bytes: image_pcm.len(),
        minimum,
    })
}

/// 扫描器分块大小（256 KiB）：构建固定 CORE 时按块检查取消，800 MB 整盘镜像
/// 也不会出现「一次完全不可中断的全盘遍历」。
const OFFSET_SCANNER_CHUNK_BYTES: usize = 256 * 1024;

/// 每个 stride 只构建一次的跨压片偏移 CRC 扫描器（R111）。
///
/// 旧 [`find_ctdb_crc32_offset`] 每次调用都会重算整盘 CORE（`m·S·2` 字节；
/// 80 分钟整盘≈800 MB，每 entry/每 stride 一次全盘遍历）。跨压片 verify 有
/// N 个候选时是 N 次全盘扫描；本结构把与偏移无关的 CORE/头尾前缀在
/// [`CtdbOffsetCrcScanner::build`] 中**只算一次**，随后
/// [`CtdbOffsetCrcScanner::find_all_offsets`] 用一次 `0, +1, −1, +2, −2, …`
/// 扫描同时解析多个 target CRC（最小 |offset| 优先，全部命中即提前结束）。
struct CtdbOffsetCrcScanner<'a> {
    image_pcm: &'a [u8],
    stride_symbols: u32,
    stride: usize,
    half: i32,
    /// `m == 1`（极短合成镜像）或 `S/2 <= 1`：没有固定 CORE，逐偏移直接切片。
    small_m: bool,
    init_term: u32,
    core_len_bytes: usize,
    core_raw: u32,
    head_full_raw: u32,
    head_prefix_raw: Vec<u32>,
    tail_prefix_raw: Vec<u32>,
}

impl<'a> CtdbOffsetCrcScanner<'a> {
    /// 构建扫描器。
    ///
    /// 返回 `Ok(None)`：镜像/stride 布局非法（与旧实现的 fail-closed 一致）；
    /// 返回 `Err(())`：构建过程中的全盘 CORE 计算被取消。
    fn build(
        image_pcm: &'a [u8],
        stride_symbols: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, ()> {
        if image_pcm.len() % 4 != 0 || stride_symbols < 2 || stride_symbols % 2 != 0 {
            return Ok(None);
        }
        let stride = stride_symbols as usize;
        let total_symbols = image_pcm.len() / 2;
        if total_symbols / stride < 3 {
            return Ok(None);
        }
        let m = total_symbols / stride - 2;
        let half = (stride_symbols / 2) as i32;
        // m == 1：窗口跨过「2S 核心边界」，没有固定 CORE；S/2 <= 1 时同理。
        // 拒绝 `m == 1` 且 `half > MAX_SMALL_M_HALF_STRIDE` 的超大恶意 stride（防止 O(N^2) DoS）。
        if m == 1 || half <= 1 {
            if m == 1 && half > MAX_SMALL_M_HALF_STRIDE {
                return Ok(None);
            }
            return Ok(Some(Self {
                image_pcm,
                stride_symbols,
                stride,
                half,
                small_m: true,
                init_term: 0,
                core_len_bytes: 0,
                core_raw: 0,
                head_full_raw: 0,
                head_prefix_raw: Vec::new(),
                tail_prefix_raw: Vec::new(),
            }));
        }
        if cancel() {
            return Err(());
        }
        let head_prefix_raw = prefix_raw_crc_pairs(image_pcm, stride, 0);
        let core_start_bytes = 2 * stride * 2;
        let core_end_bytes = m * stride * 2;
        if core_start_bytes > core_end_bytes || core_end_bytes > image_pcm.len() {
            return Ok(None);
        }
        let core_raw = crc32_raw_chunked(&image_pcm[core_start_bytes..core_end_bytes], cancel)?;
        let tail_prefix_raw = prefix_raw_crc_pairs(image_pcm, stride, core_end_bytes);
        let head_full_raw = head_prefix_raw[stride];
        let len_window = m * stride * 2;
        let init_term = crc32_shift_zeros(0xFFFF_FFFF, len_window) ^ 0xFFFF_FFFF;
        Ok(Some(Self {
            image_pcm,
            stride_symbols,
            stride,
            half,
            small_m: false,
            init_term,
            core_len_bytes: core_end_bytes - core_start_bytes,
            core_raw,
            head_full_raw,
            head_prefix_raw,
            tail_prefix_raw,
        }))
    }

    /// 单个偏移下的整盘 CTDBID（与 [`ctdb_crc32_at_offset`] 同值）。
    fn offset_crc(&self, offset_pairs: i32) -> Option<u32> {
        if self.small_m {
            return ctdb_crc32_at_offset(self.image_pcm, self.stride_symbols, offset_pairs);
        }
        let base_start = self.stride as i64 - 2 * i64::from(offset_pairs);
        let base_pair = usize::try_from(base_start).ok()? / 2;
        let head_len = (self.stride - base_pair) * 4;
        let tail_len = base_pair * 4;
        let head_raw =
            self.head_full_raw ^ crc32_shift_zeros(self.head_prefix_raw[base_pair], head_len);
        let core_tail_raw =
            crc32_shift_zeros(self.core_raw, tail_len) ^ self.tail_prefix_raw[base_pair];
        let window_raw =
            crc32_shift_zeros(head_raw, self.core_len_bytes + tail_len) ^ core_tail_raw;
        Some(self.init_term ^ window_raw)
    }

    /// 一次 `0, +1, −1, +2, −2, …` 扫描解析 `targets` 中所有 CRC。
    ///
    /// 返回 `crc -> offset_pairs`；同一 CRC 只记录首次命中（= 最小 |offset|）。
    /// 每 256 个偏移检查一次 `cancel()`；全部 target 命中后立即提前结束。
    fn find_all_offsets(
        &self,
        targets: &HashSet<u32>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<HashMap<u32, i32>, ()> {
        let mut found: HashMap<u32, i32> = HashMap::with_capacity(targets.len());
        if targets.is_empty() {
            return Ok(found);
        }
        let mut scanned = 0usize;
        for distance in 0..self.half {
            // distance=0 时 +0/−0 是同一个偏移，只算一次。
            for (index, offset_pairs) in [distance, -distance].into_iter().enumerate() {
                if distance == 0 && index == 1 {
                    break;
                }
                if (self.small_m || (scanned & 0xFF == 0)) && cancel() {
                    return Err(());
                }
                scanned += 1;
                let Some(crc) = self.offset_crc(offset_pairs) else {
                    continue;
                };
                if !targets.contains(&crc) || found.contains_key(&crc) {
                    continue;
                }
                found.insert(crc, offset_pairs);
                if found.len() == targets.len() {
                    return Ok(found);
                }
            }
        }
        Ok(found)
    }
}

/// 分块计算原始 CRC（无 final-xor），每块之前检查取消。
fn crc32_raw_chunked(bytes: &[u8], cancel: &dyn Fn() -> bool) -> Result<u32, ()> {
    let mut crc = 0u32;
    for chunk in bytes.chunks(OFFSET_SCANNER_CHUNK_BYTES) {
        if cancel() {
            return Err(());
        }
        for &byte in chunk {
            crc = crc32_raw_update(crc, byte);
        }
    }
    Ok(crc)
}

/// 在 **全部** `|offset_pairs| < S/2` 偏移中搜索使 CTDBID 等于 `target_crc32` 的
/// 最小 `|offset|` 偏移（可取消版本；被取消返回 `Err(())`）。
///
/// 通过 [`CtdbOffsetCrcScanner`] 构建固定 CORE / 头尾前缀并按 `0, +1, −1, +2, −2, …`
/// 顺序扫描（最小 `|offset|` 优先，包含 offset = 0）；批量调用方应直接复用 scanner
/// 以免重复扫描整盘。
pub fn find_ctdb_crc32_offset_with_cancel(
    image_pcm: &[u8],
    stride_symbols: u32,
    target_crc32: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<Option<i32>, ()> {
    let Some(scanner) = CtdbOffsetCrcScanner::build(image_pcm, stride_symbols, cancel)? else {
        return Ok(None);
    };
    let mut targets = HashSet::with_capacity(1);
    targets.insert(target_crc32);
    Ok(scanner
        .find_all_offsets(&targets, cancel)?
        .get(&target_crc32)
        .copied())
}

/// 在 **全部** `|offset_pairs| < S/2` 偏移中搜索使 CTDBID 等于 `target_crc32` 的
/// 最小 `|offset|` 偏移（无取消便捷封装）。
pub fn find_ctdb_crc32_offset(
    image_pcm: &[u8],
    stride_symbols: u32,
    target_crc32: u32,
) -> Option<i32> {
    find_ctdb_crc32_offset_with_cancel(image_pcm, stride_symbols, target_crc32, &|| false)
        .ok()
        .flatten()
}

/// 从 `start_bytes` 起、每 2 个 symbol（4 字节）一个采样点，返回 `0..=S` 个
/// sample-pair 的**原始 CRC 前缀**（无 final-xor）。
fn prefix_raw_crc_pairs(image_pcm: &[u8], stride: usize, start_bytes: usize) -> Vec<u32> {
    let mut prefix = Vec::with_capacity(stride + 1);
    let mut crc = 0u32;
    prefix.push(crc);
    for pair in 0..stride {
        let base = start_bytes + pair * 4;
        for &byte in &image_pcm[base..base + 4] {
            crc = crc32_raw_update(crc, byte);
        }
        prefix.push(crc);
    }
    prefix
}

/// 计算整盘音频镜像的逐轨 EAC CRC32（CTDB `trackcrcs` 对照用；offset = 0）。
pub fn local_track_crcs(toc: &Toc, image_pcm: &[u8], stride_symbols: u32) -> Option<Vec<u32>> {
    local_track_crcs_at_offset(toc, image_pcm, stride_symbols, 0)
}

/// 在指定**跨压片偏移**下计算逐轨 EAC CRC32（CTDB `trackcrcs` 偏移分区）。
///
/// 参考压片的轨道边界 `B` 映射到本地镜像字节 `B − 4·offset_pairs`：
/// - 首音频轨起点 = `(S − 2p)·2`（偏移窗口起点）；
/// - `idx > 0` 的轨道起点 = `track_start_bytes − 4p`；
/// - `idx < last` 的轨道终点 = `track_end_bytes − 4p`；
/// - 末音频轨终点 = `(S − 2p + m·S)·2`（偏移窗口终点）。
///
/// 单轨盘首尾都取窗口边界，因此恒等于 [`ctdb_crc32_at_offset`]。
pub fn local_track_crcs_at_offset(
    toc: &Toc,
    image_pcm: &[u8],
    stride_symbols: u32,
    offset_pairs: i32,
) -> Option<Vec<u32>> {
    if stride_symbols == 0 || ctdb_image_length_bytes(toc) != Some(image_pcm.len()) {
        return None;
    }
    if offset_pairs.unsigned_abs() >= stride_symbols / 2 {
        return None;
    }
    let first_audio = toc
        .tracks()
        .iter()
        .position(|track| track.kind.is_audio())?;
    let last_audio = toc.last_audio_index()?;
    let total_symbols = image_pcm.len() / 2;
    let stride = stride_symbols as usize;
    // 允许 full_strides == 2（m = 0）的边界：旧实现会把单轨 1 帧 + 半 stride
    // 裁成空区间并返回 `eac_crc32(&[]) == 0`；CTDB 正式镜像要求 ≥3 个 stride，
    // 这类极短输入只在合成回归里出现。
    let full_strides = total_symbols / stride;
    if full_strides < 2 {
        return None;
    }
    let m = full_strides - 2;
    let base_start = (stride as i64 - 2 * i64::from(offset_pairs)) as usize;
    let window_end = base_start.checked_add(m.checked_mul(stride)?)?;
    if window_end.checked_mul(2)? > image_pcm.len() {
        return None;
    }
    let shift_bytes = 4i64 * i64::from(offset_pairs);
    let window_start_bytes = base_start.checked_mul(2)?;
    let window_end_bytes = window_end.checked_mul(2)?;

    let mut crcs = Vec::with_capacity(last_audio - first_audio + 1);
    let mut offset_bytes = 0usize;
    for index in first_audio..=last_audio {
        let frames = toc.audio_track_length_frames(index)? as usize;
        let track_bytes = frames.checked_mul(BYTES_PER_SECTOR as usize)?;
        let end = offset_bytes.checked_add(track_bytes)?;
        let start = if index == first_audio {
            window_start_bytes
        } else {
            shifted_track_boundary(offset_bytes, shift_bytes)?
        };
        let stop = if index == last_audio {
            window_end_bytes
        } else {
            shifted_track_boundary(end, shift_bytes)?
        };
        if start > stop || stop > image_pcm.len() {
            return None;
        }
        crcs.push(eac_crc32(&image_pcm[start..stop]));
        offset_bytes = end;
    }
    Some(crcs)
}

/// 数据库提供逐轨 CRC 时，必须有同样数量的本地音频轨 CRC，并按顺序逐一相等。
pub(crate) fn check_track_crcs(expected: &[u32], local: Option<&[u32]>) -> Result<(), String> {
    if expected.is_empty() {
        return Ok(());
    }
    let local = local.ok_or_else(|| "无法按 TOC、镜像长度和压片偏移计算本地逐轨 CRC".to_owned())?;
    if expected.len() != local.len() {
        return Err(format!(
            "逐轨 CRC 数量不一致（数据库 {} 轨，本地 {} 轨）",
            expected.len(),
            local.len()
        ));
    }
    let mismatches = track_crc_mismatch_count(expected, local);
    if mismatches != 0 {
        return Err(format!(
            "逐轨 CRC 有 {mismatches}/{} 轨不匹配",
            expected.len()
        ));
    }
    Ok(())
}

fn track_crc_mismatch_count(expected: &[u32], local: &[u32]) -> usize {
    if expected.is_empty() {
        return 0;
    }
    // CUETools DBEntry 的 trackcrcs 数量等于 AudioTracks。零值仍按 CRC 比较。
    expected.len().abs_diff(local.len())
        + expected
            .iter()
            .zip(local)
            .filter(|(expected_crc, local_crc)| expected_crc != local_crc)
            .count()
}

/// `value − 4·offset_pairs`（参考压片字节边界 → 本地镜像字节边界）。
fn shifted_track_boundary(value: usize, shift_bytes: i64) -> Option<usize> {
    let shifted = i64::try_from(value).ok()?.checked_sub(shift_bytes)?;
    usize::try_from(shifted).ok()
}

impl std::fmt::Display for CtdbParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CTDB XML 解析失败：{}", self.message)
    }
}

impl std::error::Error for CtdbParseError {}

/// Base64 解码（忽略 ASCII 空白：CR/LF/空格/Tab；字母表/填充仍严格）。
fn decode_base64_whitespace(raw: &str) -> Result<Vec<u8>, CtdbParseError> {
    let compact: String = raw.chars().filter(|ch| !ch.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|error| CtdbParseError {
            message: format!("Base64 解码失败：{error}"),
        })
}

/// 一个 CTDB `<entry>`（同一条 CTDBID 的提交记录）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CtdbEntry {
    /// 提交记录 id。
    pub id: Option<u64>,
    /// CTDBID（整盘音频镜像 CRC32，`crc32` 属性，16 进制）。
    pub crc32: Option<u32>,
    /// 提交总 confidence（参与该盘校验的提交数之和）。
    pub confidence: Option<u32>,
    /// 校验符号数（parity 可纠错能力；> [`MAX_NPAR`] 时可用于 repair 的级别
    /// 钳制到 [`MAX_NPAR`]）。
    pub npar: Option<u32>,
    /// XML 原始 stride（CUETools 内部 stride 的一半，默认 5880）。
    pub stride: Option<u32>,
    /// parity 下载地址（repair 时经 [`resolve_parity_url`] 下载）。
    pub hasparity: Option<String>,
    /// 内联 parity（Base64，通常为空）。
    pub parity: Option<String>,
    /// syndrome（Base64，偏移容错用；本模块仅解析）。
    pub syndrome: Option<String>,
    /// 每轨 EAC CRC32（16 进制空格分隔；顺序 = 音频轨顺序）。
    pub trackcrcs: Vec<u32>,
    /// 提交方 TOC 布局字符串（`CDImageLayout.ToString()` 同构）。
    pub toc: Option<String>,
}

impl CtdbEntry {
    /// 候选 stride（单位 = 单个 16-bit sample，可直接喂
    /// [`crate::cd::crc::ctdb_crc32`]）：entry 声明的 `stride × 2` 与默认 11760。
    ///
    /// 不保留半 stride（5880）：CUETools `DBEntry` 明确执行
    /// `stride = ctdbRespEntry.stride * 2`；把 XML stride 当 sample 数只是同一
    /// 公式的重复计算，半 stride 反而扩大误命中面。
    pub fn candidate_strides(&self) -> Vec<u32> {
        let mut candidates = Vec::new();
        if let Some(stride) = self.stride {
            if let Some(symbols) = stride.checked_mul(2) {
                if symbols >= 2 && symbols % 2 == 0 {
                    candidates.push(symbols);
                }
            }
        }
        if !candidates.contains(&CTDB_DEFAULT_STRIDE_SAMPLES) {
            candidates.push(CTDB_DEFAULT_STRIDE_SAMPLES);
        }
        candidates
    }

    /// 该 entry 的 trackcrcs 与本地逐轨 CRC 比较，返回不匹配轨数。
    ///
    /// 条目提供逐轨 CRC 时，任一侧缺失的对应轨也计入不匹配。
    pub fn track_crc_mismatches(&self, local_track_crcs: &[u32]) -> usize {
        track_crc_mismatch_count(&self.trackcrcs, local_track_crcs)
    }
}

/// R99：CTDB parity / repair 相关的 entry 派生（纯函数，无 IO）。
impl CtdbEntry {
    /// entry 声明的内部 stride（单位 = 单个 16-bit sample）= XML stride × 2。
    ///
    /// R98 已实测：XML `stride` 是 CUETools 内部 stride 的一半（默认 5880）；
    /// repair 必须用 `stride × 2`（默认 11760）才能与 parity 文件布局一致。
    pub fn stride_symbols(&self) -> Option<u32> {
        self.stride?
            .checked_mul(2)
            .filter(|stride| *stride >= 2 && *stride % 2 == 0)
    }

    /// 是否有可用的 parity 下载地址（非空）。
    pub fn has_parity_url(&self) -> bool {
        self.hasparity
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
    }

    /// 解析 `syndrome` 属性（Base64 → u16 序列；按 parity 文件同款小端解释）。
    ///
    /// 返回：
    /// - `Ok(None)`：属性缺失/空串（服务器未提供，调用方跳过首列校验）；
    /// - `Ok(Some(values))`：值数 = `min(npar, MAX_NPAR)`（entry npar > 16 时
    ///   CTDB 只提供 16 个 syndrome 值，见 `DBEntry` 的 `Math.Min(maxNpar, npar)`）；
    /// - `Err(...)`：Base64 非法、字节数为奇数或值数与 npar 不一致——**不再静默
    ///   当成 `None`**，调用方必须映射为 `CD_CTDB_REPAIR_PARITY_INVALID`。
    ///
    /// Base64 解码忽略 ASCII 空白（CR/LF/空格/Tab），与 `Convert.FromBase64String`
    /// 一致；该值用于**下载完整性校验**（parity 首列必须与之一致）。
    pub fn syndrome_values(&self) -> Result<Option<Vec<u16>>, CtdbParseError> {
        let Some(raw) = self.syndrome.as_deref() else {
            return Ok(None);
        };
        if raw.trim().is_empty() {
            return Ok(None);
        }
        let bytes = decode_base64_whitespace(raw)?;
        if bytes.is_empty() || bytes.len() % 2 != 0 {
            return Err(CtdbParseError {
                message: format!("syndrome 解码后长度 {} 不是非空偶数字节", bytes.len()),
            });
        }
        if let Some(npar) = self.npar {
            let expected = (npar as usize).min(MAX_NPAR as usize);
            if bytes.len() / 2 != expected {
                return Err(CtdbParseError {
                    message: format!(
                        "syndrome 值数 {} 与 entry npar {npar}（上限 {MAX_NPAR}）不一致",
                        bytes.len() / 2
                    ),
                });
            }
        }
        Ok(Some(
            bytes
                .chunks_exact(2)
                .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                .collect(),
        ))
    }

    /// 可用于 repair 的 npar 级别。服务器可能报告 `npar > MAX_NPAR`（16）：
    /// 此时按上游 `Math.Min(entry.Npar, AccurateRipVerify.maxNpar)` 钳制到 16。
    pub fn repair_capable_npar(&self) -> Option<u32> {
        let npar = self.npar?;
        (npar >= MIN_NPAR && npar % 2 == 0).then_some(npar.min(MAX_NPAR))
    }

    /// 该 entry 是否具备 repair 的最低数据条件（有 parity URL、npar/stride/CTDBID 合法）。
    pub fn repair_ready(&self) -> bool {
        self.has_parity_url()
            && self.repair_capable_npar().is_some()
            && self.stride_symbols().is_some()
            && self.crc32.is_some()
    }
}

/// R99：parity 下载地址解析/白名单错误与响应校验错误统一用 [`RepairError`] 表达。
///
/// 只允许 CTDB 官方 parity 主机（明文 http，与 lookup 同源）：`p.cuetools.net`
/// 与 `db.cuetools.net`；`hasparity` 为相对路径（以 `/` 开头）时拼到
/// [`CTDB_BASE_URL`]。拒绝任意/自造 URL 与重定向（不跟随重定向由传输层保证）。
pub const PARITY_HOST_ALLOWLIST: [&str; 2] = ["p.cuetools.net", "db.cuetools.net"];

/// 解析 `hasparity` 为可下载的绝对 URL（host allowlist + 仅 http）。
pub fn resolve_parity_url(raw: &str) -> Result<String, RepairError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RepairError::new(
            repair::CODE_NO_PARITY,
            "CTDB entry 的 hasparity 为空".to_string(),
        ));
    }
    let absolute = if let Some(relative) = trimmed.strip_prefix('/') {
        // 只对相对 hasparity 拼接并归一化重复 '/'（如 "//parity/x"），绝不把
        // "http://" 的 scheme 分隔符也归一化掉。
        let mut joined = String::from(CTDB_BASE_URL);
        for segment in relative.split('/').filter(|segment| !segment.is_empty()) {
            joined.push('/');
            joined.push_str(segment);
        }
        if joined.len() == CTDB_BASE_URL.len() {
            return Err(RepairError::new(
                repair::CODE_PARITY_INVALID,
                "CTDB entry 的 hasparity 只有空路径".to_string(),
            ));
        }
        joined
    } else {
        trimmed.to_string()
    };
    let Some(rest) = absolute.strip_prefix("http://") else {
        return Err(RepairError::new(
            repair::CODE_PARITY_INVALID,
            format!("parity URL 必须是明文 http（CTDB 无 TLS）：{absolute}"),
        ));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(RepairError::new(
            repair::CODE_PARITY_INVALID,
            format!("parity URL 主机非法：{absolute}"),
        ));
    }
    let host = authority
        .rsplit_once(':')
        .map(|(host, port)| {
            if port.is_empty() || port.bytes().all(|byte| byte.is_ascii_digit()) {
                host
            } else {
                authority
            }
        })
        .unwrap_or(authority)
        .to_ascii_lowercase();
    if !PARITY_HOST_ALLOWLIST.contains(&host.as_str()) {
        return Err(RepairError::new(
            repair::CODE_PARITY_INVALID,
            format!(
                "parity URL 主机 {host:?} 不在允许列表 {PARITY_HOST_ALLOWLIST:?} 中（拒绝任意 URL）"
            ),
        ));
    }
    Ok(absolute)
}

/// R99：parity 下载结果（已校验大小/布局/XML syndrome 首列）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtdbParityDownload {
    /// 实际请求的 parity URL（绝对地址）。
    pub url: String,
    /// 本次下载的 npar 级别（4/8/16 渐进前缀）。
    pub npar: u32,
    /// 解析出的 syndrome 矩阵（行 = syndrome 序号、列 = 交错流）。
    pub matrix: SyndromeMatrix,
    /// 实际下载字节数（206 = npar×S×2；200 整文件取前缀时为其前缀长度）。
    pub downloaded_bytes: usize,
    /// 服务器返回的 HTTP 状态码（200/206）。
    pub http_status: u16,
}

// ----------------------------------------------------------------------
// R99：CTDB parity repair（实验性，后端默认不执行、仅显式请求才运行；R104 起 UI
// 默认开启；编排移植自 CUETools，见文件头 GPL 来源）
// ----------------------------------------------------------------------

/// R99：repair 触发条件/上限（由流水线从用户设置与偏移状态构造）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtdbRepairOptions {
    /// 设置开关（后端缺省关、仅显式请求才运行；UI R104 起默认开启）。
    pub enabled: bool,
    /// 用户风险确认（UI R104 起一次性持久确认；后端只接受显式 `confirmed=true`）。
    pub confirmed: bool,
    /// 读偏移是否已验证（R93/R94 状态占位；v1 只接受已验证 + offset=0）。
    pub offset_verified: bool,
    /// 未补偿的**残余**镜像读偏移（samples）；v1 只支持 0（否则 RS 位置整体
    /// 错位，返回 [`repair::CODE_OFFSET_UNSUPPORTED`]）。
    pub read_offset: i32,
    /// 抓轨器**已经补偿**掉的硬件读偏移（samples）：只用于判断 parity 保护带
    /// 是否足够覆盖 lead-in/lead-out；`|drive_read_offset| <= stride/2` 时仍可
    /// repair（常见 +6 / +667）。
    pub drive_read_offset: i32,
    /// 光驱是否允许 overread lead-in/lead-out（`-O`）：true 时越界样本真实
    /// 存在，不再用 `stride/2` 限制 `drive_read_offset`。
    pub overread_leadin_leadout: bool,
    /// 是否存在真实 HTOA（v1 不支持：CTDB parity 不覆盖 HTOA）。
    pub htoa_present: bool,
    /// R95：读盘自动重抓轮次是否已结束（进入 CTDB verify 阶段后恒为 true；
    /// 逐轮记录见 R95 的 `RipReport.read_attempts` / 结果 DTO `readAttempts`）。
    pub local_retries_exhausted: bool,
    /// 是否允许 confidence < 2 的条目（默认 false；DB 那份可能也是坏的）。
    pub allow_low_confidence: bool,
    /// 最多尝试多少条候选 entry（按 confidence 降序；默认 2）。
    pub max_entries: usize,
    /// parity 网络总预算（连接/请求/重试合计；默认 60s）。
    pub network_budget: Duration,
    /// RS 解码计算预算。
    pub limits: RepairLimits,
}

impl Default for CtdbRepairOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            confirmed: false,
            offset_verified: false,
            read_offset: 0,
            drive_read_offset: 0,
            overread_leadin_leadout: false,
            htoa_present: false,
            local_retries_exhausted: false,
            allow_low_confidence: false,
            max_entries: 2,
            network_budget: Duration::from_secs(60),
            limits: RepairLimits::default(),
        }
    }
}

/// 一次 repair 尝试的明细（UI 可展开；稳定 code 可复制）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CtdbRepairAttempt {
    /// entry id（parity 对象名）。
    pub entry_id: Option<u64>,
    /// entry confidence。
    pub confidence: u32,
    /// 本次尝试的 npar 级别。
    pub npar: u32,
    /// parity 下载字节数（未下载 = `None`）。
    pub downloaded_bytes: Option<usize>,
    /// 结果（`applied` / 错误码）。
    pub result: &'static str,
    /// 可复制原因。
    pub message: String,
}

/// repair 成功后 AR 复核结果（针对修补后 PCM）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CtdbRepairArRecheck {
    /// 修补前 AR 结论（`AccurateRip: …` 摘要，可空）。
    pub before_summary: Option<String>,
    /// 修补后 AR 结论摘要。
    pub after_summary: String,
    /// 修补后 AR 结论，区分实际 CRC 不匹配、未收录和未校验。
    #[serde(serialize_with = "CtdbRepairArRecheck::serialize_outcome")]
    pub after_outcome: super::VerificationOutcome,
    /// 修补后 AR 命中轨数。
    pub after_verified_tracks: usize,
    /// 修补后 PCM 的音频轨总数。
    pub after_total_tracks: usize,
}

impl CtdbRepairArRecheck {
    fn serialize_outcome<S: serde::Serializer>(
        outcome: &super::VerificationOutcome,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(outcome.as_str())
    }
}

/// repair 写出的 patched 产物（保留原文件；删除该文件即回滚）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CtdbRepairFile {
    /// 绝对路径。
    pub path: String,
    /// 字节数。
    pub size_bytes: u64,
    /// SHA-256（十六进制小写）。
    pub sha256: Option<String>,
}

/// R99：一次 CTDB repair 的最终报告（不含 PCM 本体；PCM 在 [`CtdbRepairOutcome`]）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CtdbRepairReport {
    /// 状态：`disabled` / `notConfirmed` / `notApplicable` / `notInDatabase` /
    /// `noParity` / `lowConfidence` / `applied` / `failed` / `cancelled`。
    pub status: &'static str,
    /// 稳定错误码（成功 = `Some(CD_CTDB_REPAIR_APPLIED)`；未尝试/失败见常量）。
    pub error_code: Option<&'static str>,
    /// 可复制中文摘要/原因。
    pub message: String,
    /// 命中的 entry id。
    pub entry_id: Option<u64>,
    /// entry confidence。
    pub confidence: Option<u32>,
    /// 实际使用的 npar。
    pub npar: Option<u32>,
    /// 内部 stride（符号数 = sample）。
    pub stride_symbols: Option<u32>,
    /// parity 下载 URL。
    pub parity_url: Option<String>,
    /// 本次读偏移（samples）。
    pub offset: i32,
    /// 修正的 16-bit sample（符号）数。
    pub corrected_symbols: u32,
    /// 含错误的交错流数。
    pub streams_with_errors: u32,
    /// 受影响 CD 扇区（相对镜像起点，0 基；升序去重）。
    pub affected_sectors: Vec<u32>,
    /// 受影响扇区的紧凑区间 `(start, end)`（含端点）。
    pub sector_ranges: Vec<(u32, u32)>,
    /// 修补前本地 CTDBID。
    pub ctdb_id_before: Option<u32>,
    /// 修复命中的数据库条目目标 CTDBID，供最终产物验收。
    #[serde(skip)]
    pub target_ctdb_id: Option<u32>,
    /// 修补后本地重算的 CTDBID。
    pub ctdb_id_after: Option<u32>,
    /// 修后逐轨 EAC CRC 命中数，未比对时为空。
    pub track_crcs_matched: Option<u32>,
    /// 修后逐轨 EAC CRC 参与比对轨数，未比对时为空。
    pub track_crcs_checked: Option<u32>,
    /// 修后 AR 复核（流水线填充；`None` = 未启用 AR 或未到该阶段）。
    pub ar_recheck: Option<CtdbRepairArRecheck>,
    /// 本次修复命中的**跨压片偏移**（stereo sample-pair；`None` = 未使用偏移，
    /// 即本地压片与 CTDB 参考压片同相或未发现偏移）。
    ///
    /// `Some(0)` 与 `None` 语义不同：前者明确「按 offset 0 修复」，后者「未尝试/
    /// 未匹配」。JSON 仅在 `Some` 时输出 `matchedOffset`，对既有诊断零破坏。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_offset: Option<i32>,
    /// patched WAV 证据文件（流水线落盘后填充；删除即回滚到原始读盘数据）。
    pub patched_files: Vec<CtdbRepairFile>,
    /// R104：流水线是否真的把 patched PCM 用作**最终 FLAC/CUE/log 的编码源**。
    ///
    /// `status == "applied"` 只说明修复/复核成功；本字段为 `true` 才代表最终
    /// 产物来自修复后 PCM（若最终重编码失败，流水线会回退原始 PCM 并置 `false`）。
    pub used_for_encoding: bool,
    /// 逐次尝试明细（entry × npar）。
    pub attempts: Vec<CtdbRepairAttempt>,
    /// 总耗时（毫秒）。
    pub elapsed_ms: u64,
}

impl CtdbRepairReport {
    fn empty(offset: i32) -> Self {
        Self {
            status: "notApplicable",
            error_code: Some(repair::CODE_NOT_APPLICABLE),
            message: String::new(),
            entry_id: None,
            confidence: None,
            npar: None,
            stride_symbols: None,
            parity_url: None,
            offset,
            corrected_symbols: 0,
            streams_with_errors: 0,
            affected_sectors: Vec::new(),
            sector_ranges: Vec::new(),
            ctdb_id_before: None,
            target_ctdb_id: None,
            ctdb_id_after: None,
            track_crcs_matched: None,
            track_crcs_checked: None,
            ar_recheck: None,
            matched_offset: None,
            patched_files: Vec::new(),
            used_for_encoding: false,
            attempts: Vec::new(),
            elapsed_ms: 0,
        }
    }

    /// 构造一个「未执行/不适用」报告（无 patched 数据）。
    pub fn skipped(status: &'static str, code: &'static str, message: impl Into<String>) -> Self {
        let mut report = Self::empty(0);
        report.status = status;
        report.error_code = Some(code);
        report.message = message.into();
        report
    }

    pub(crate) fn has_verified_target_ctdb_id(&self) -> bool {
        self.status == "applied"
            && self.target_ctdb_id.is_some()
            && self.ctdb_id_after == self.target_ctdb_id
    }

    fn finish(
        mut self,
        started: Instant,
        status: &'static str,
        code: Option<&'static str>,
        message: String,
    ) -> Self {
        self.status = status;
        self.error_code = code;
        self.message = message;
        self.elapsed_ms = started.elapsed().as_millis() as u64;
        self
    }
}

/// R99：repair 结果（报告 + 可写出的 patched 整盘 PCM）。
#[derive(Debug, Clone)]
pub struct CtdbRepairOutcome {
    /// 报告（UI/log/JSON 用；不含 PCM）。
    pub report: CtdbRepairReport,
    /// 成功时的 patched 整盘音频镜像（16-bit stereo LE；失败/未执行 = `None`）。
    pub patched_image_pcm: Option<Vec<u8>>,
}

impl CtdbRepairOutcome {
    /// 是否成功应用（只有成功才允许写出 patched 产物）。
    pub fn is_applied(&self) -> bool {
        self.report.has_verified_target_ctdb_id() && self.patched_image_pcm.is_some()
    }
}

/// 由 TOC 推导 CTDB 整盘音频镜像的字节数（纯音频连续区；失败 = `None`）。
///
/// 与流水线 `build_audio_image_pcm` 同口径：从第一音频轨 INDEX 01 到音频区
/// lead-out；音频轨之间夹 DATA 轨时返回 `None`（单段镜像无法表示）。
pub fn ctdb_image_length_bytes(toc: &Toc) -> Option<usize> {
    let first_audio = toc
        .tracks()
        .iter()
        .position(|track| track.kind.is_audio())?;
    let last_audio = toc.last_audio_index()?;
    if toc.tracks()[first_audio..=last_audio]
        .iter()
        .any(|track| !track.kind.is_audio())
    {
        return None;
    }
    let leadout = toc.audio_leadout_lba()?;
    let start = toc.tracks()[first_audio].start_lba;
    let frames = leadout.checked_sub(start)?;
    (frames as usize).checked_mul(BYTES_PER_SECTOR as usize)
}

/// 由整盘镜像重算每轨 AR v1/v2 CRC（repair 后复核用；纯计算，无网络）。
pub fn ar_checksums_from_image(toc: &Toc, image_pcm: &[u8]) -> Vec<ArChecksums> {
    let Some(first_audio) = toc.tracks().iter().position(|track| track.kind.is_audio()) else {
        return Vec::new();
    };
    let Some(last_audio) = toc.last_audio_index() else {
        return Vec::new();
    };
    let mut checksums = Vec::with_capacity(last_audio - first_audio + 1);
    let mut offset = 0usize;
    for index in first_audio..=last_audio {
        let Some(frames) = toc.audio_track_length_frames(index) else {
            return Vec::new();
        };
        let length = frames as usize * BYTES_PER_SECTOR as usize;
        let Some(slice) = image_pcm.get(offset..offset + length) else {
            return Vec::new();
        };
        let Ok(result) = ar_crc_v1_v2(slice, index == first_audio, index == last_audio) else {
            return Vec::new();
        };
        checksums.push(result);
        offset += length;
    }
    checksums
}

/// R111：repair 网络阶段的独立预算（**本地 CPU 时间不计入**）。
///
/// 旧实现把调用方 [`HttpGate`] 的 deadline 同时当作「网络预算」和本地 CPU
/// 取消条件：慢机器上 20 s 的 `local_syndrome` 会把网络预算吃掉，导致
/// `fetch_parity_with` 还没发请求就以 `BUDGET_EXHAUSTED` 失败。这里把网络预算
/// 独立记账：每次真实网络调用用「当前剩余网络预算」构造 fresh gate（共享用户
/// 取消闭包），调用结束后只扣减这次网络调用耗掉的时间。
struct RepairNetworkBudget {
    remaining: Duration,
    /// 本次网络调用开始时刻（`Some` = 正在计时，用于结算后扣减）。
    started: Option<Instant>,
}

impl RepairNetworkBudget {
    fn new(budget: Duration) -> Self {
        Self {
            remaining: budget,
            started: None,
        }
    }

    /// 进入一次网络调用：返回共享用户取消、deadline = 剩余网络预算的 gate。
    fn begin<'a>(&mut self, parent: &HttpGate<'a>) -> HttpGate<'a> {
        self.started = Some(Instant::now());
        parent.with_fresh_timeout(self.remaining)
    }

    /// 网络调用结束：只把这次调用消耗的时间记到网络预算（本地 CPU 不计）。
    fn finish(&mut self) {
        if let Some(started) = self.started.take() {
            self.remaining = self.remaining.saturating_sub(started.elapsed());
        }
    }
}

impl CtdbClient {
    /// R99：下载某条 entry 的 parity 前缀（渐进 npar 级别）。
    ///
    /// - URL 走 [`resolve_parity_url`]（host allowlist + 仅 http）；
    /// - `Range: bytes=0-(npar×S×2-1)`，接受 `206`（精确前缀）或 `200`（整文件取前缀）；
    /// - 响应体上限 [`MAX_PARITY_BYTES`]（512 KiB）；206 前缀长度必须精确匹配
    ///   `npar × S × 2`，200 接受不短于请求前缀的合法 payload（取前 expected 字节）；
    ///   解析后校验 XML `syndrome` 首列；
    /// - 复用 [`super::http::get_with_retry_allowed`]（有界重试 + [`HttpGate`]
    ///   取消/超时 + [`super::http::CTDB_ALLOWLIST`] 重定向最终 URL 校验）。
    pub fn fetch_parity_with(
        &self,
        entry: &CtdbEntry,
        npar: u32,
        gate: &HttpGate<'_>,
    ) -> Result<CtdbParityDownload, RepairError> {
        let url = resolve_parity_url(entry.hasparity.as_deref().unwrap_or_default())?;
        // hasparity 相对路径里的重复 '/' 已在 resolve_parity_url 归一化。
        let stride_symbols = entry.stride_symbols().ok_or_else(|| {
            RepairError::new(
                repair::CODE_PARITY_INVALID,
                "entry 缺少合法 stride（无法定位 parity 布局）".to_string(),
            )
        })?;
        let Some(entry_npar) = entry.repair_capable_npar() else {
            return Err(RepairError::new(
                repair::CODE_PARITY_INVALID,
                format!(
                    "entry npar {:?} 不受支持（需要 ≥{MIN_NPAR} 的偶数级别；> {MAX_NPAR} 时钳制到 {MAX_NPAR}）",
                    entry.npar
                ),
            ));
        };
        // 只允许请求 entry 声明（并钳制后）的级别：绝不请求 > entry_npar 的
        // 级别（上游 `Math.Min(entry.Npar, maxNpar)` 同口径）。
        if !NPAR_LEVELS.contains(&npar) || npar > entry_npar {
            return Err(RepairError::new(
                repair::CODE_PARITY_INVALID,
                format!(
                    "npar {npar} 非法（entry 可用 npar={entry_npar}；只支持渐进级别 {NPAR_LEVELS:?}）"
                ),
            ));
        }
        // malformed syndrome 必须在发请求前失败，否则会「无校验」接受下载内容。
        let xml_syndrome = entry.syndrome_values().map_err(|error| {
            RepairError::new(
                repair::CODE_PARITY_INVALID,
                format!("CTDB XML syndrome 非法：{error}"),
            )
        })?;
        let expected = expected_parity_bytes(npar, stride_symbols)?;
        let range = format!("bytes=0-{}", expected.saturating_sub(1));
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", "application/octet-stream"),
            ("Range", range.as_str()),
        ];
        if gate.should_abort() {
            return Err(RepairError::new(
                repair::CODE_CANCELLED,
                gate.abort_message(),
            ));
        }
        let response = match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "CTDB-PARITY",
            &url,
            &headers,
            MAX_PARITY_BYTES,
            gate,
            super::http::RetryPolicy::ar_ctdb(),
            // R111：parity 请求也必须校验**重定向最终 URL**（SSRF 修复）：
            // 只允许 CTDB 官方 http/https 主机，跨域重定向确定性拒绝。
            Some(&super::http::CTDB_ALLOWLIST),
        ) {
            Ok(response) => response,
            Err(diagnostics) => {
                // 只有用户取消或当前 parity gate 网络预算耗尽才归类为 CODE_CANCELLED；
                // 真正的离线/DNS/传输失败归为 CODE_DOWNLOAD_FAILED，保留真实诊断文案。
                if diagnostics.kind == OnlineFailureKind::Cancelled || gate.should_abort() {
                    return Err(RepairError::new(
                        repair::CODE_CANCELLED,
                        format!("parity 下载已中止：{}", diagnostics.describe()),
                    ));
                }
                return Err(RepairError::new(
                    repair::CODE_DOWNLOAD_FAILED,
                    format!("parity 下载失败：{}", diagnostics.describe()),
                ));
            }
        };
        if response.is_not_found() {
            // 404 = parity 对象不存在：语义是「无 parity」，且同 entry 的更高
            // npar 也不会存在（调用方据此停止该 entry 的级别重试）。
            return Err(RepairError::new(
                repair::CODE_NO_PARITY,
                format!("parity 不存在（HTTP 404）：{url}"),
            ));
        }
        if !response.is_success() {
            return Err(RepairError::new(
                repair::CODE_DOWNLOAD_FAILED,
                format!("parity 服务器错误 HTTP {}：{url}", response.status),
            ));
        }
        // 长度：206 必须是精确前缀；200 可能是整文件（entry npar 级别）或任意
        // 不短于请求前缀的合法 payload。CTDB parity 是 syndrome 级别前缀级联，
        // 只要 body ≥ expected 就取前 expected 字节（不因「比整文件短/长」丢弃
        // 合法 payload；entry npar > 16 时也只需前 16 级）。
        let body: &[u8] = match response.status {
            206 => {
                if response.body.len() != expected {
                    return Err(RepairError::new(
                        repair::CODE_PARITY_INVALID,
                        format!(
                            "parity 206 前缀长度不符：收到 {} 字节，npar={npar} × stride={stride_symbols} × 2 应为 {expected}",
                            response.body.len()
                        ),
                    ));
                }
                &response.body
            }
            200 => {
                if response.body.len() < expected {
                    return Err(RepairError::new(
                        repair::CODE_PARITY_INVALID,
                        format!(
                            "parity 200 响应过短：收到 {} 字节 < 请求前缀 {expected}（entry 可用 npar={entry_npar} × stride={stride_symbols} × 2）",
                            response.body.len()
                        ),
                    ));
                }
                &response.body[..expected]
            }
            other => {
                return Err(RepairError::new(
                    repair::CODE_DOWNLOAD_FAILED,
                    format!("parity 响应 HTTP {other} 不受支持（只接受 200/206）"),
                ));
            }
        };
        let matrix = SyndromeMatrix::parse_parity_bytes(body, npar, stride_symbols)?;
        if let Some(syndrome) = xml_syndrome {
            let prefix = &syndrome[..syndrome.len().min(npar as usize)];
            if !matrix.matches_xml_syndrome(prefix) {
                return Err(RepairError::new(
                    repair::CODE_PARITY_INVALID,
                    "parity 首列与 CTDB XML syndrome 不一致（下载损坏/参考不匹配）".to_string(),
                ));
            }
        }
        Ok(CtdbParityDownload {
            url,
            npar,
            matrix,
            downloaded_bytes: body.len(),
            http_status: response.status,
        })
    }

    /// R99：实验性 CTDB parity 云端纠错（后端默认不执行、需显式请求；v1 限
    /// offset=0 / 整盘镜像）。
    ///
    /// 流程（全部为内存操作，**不写盘/不覆盖源文件**）：
    /// 1. 门禁：启用 + 二次确认 + 偏移已验证且为 0 + 无 HTOA + 本地重试已尝试；
    /// 2. 必需输入：TOC 可生成 CTDB image 长度、镜像长度精确匹配；
    /// 3. lookup（复用缓存）→ 选 entry（音频区帧数一致、有 parity、confidence 策略）；
    ///    严格 toc 字符串相等只用于排序（Track 01 pregap/HTOA 差异不阻碍匹配）；
    /// 4. 若镜像本来就能 CTDB 命中 → `notApplicable`（无需修复）；
    /// 5. 逐 entry、逐 npar 4→8→16 渐进：下载 parity → RS 解码（[`repair_image`]）
    ///    → 重算 CTDBID/逐轨 CRC 复核；第一个通过即成功；
    /// 6. 全部失败 → `failed` + 明确错误码；取消 → `cancelled`。绝不返回假成功。
    pub fn repair_with(
        &self,
        toc: &Toc,
        image_pcm: &[u8],
        options: &CtdbRepairOptions,
        gate: &HttpGate<'_>,
    ) -> CtdbRepairOutcome {
        let started = Instant::now();
        let offset = options.read_offset;
        let mut report = CtdbRepairReport::empty(offset);
        let finish = |report: CtdbRepairReport,
                      status: &'static str,
                      code: Option<&'static str>,
                      message: String|
         -> CtdbRepairOutcome {
            CtdbRepairOutcome {
                report: report.finish(started, status, code, message),
                patched_image_pcm: None,
            }
        };

        if !options.enabled {
            return finish(
                report,
                "disabled",
                Some(repair::CODE_DISABLED),
                "CTDB 云端纠错未启用（后端仅显式请求才执行；实验功能）".to_string(),
            );
        }
        if !options.confirmed {
            return finish(
                report,
                "notConfirmed",
                Some(repair::CODE_DISABLED),
                "CTDB 云端纠错需要用户二次确认（风险确认对话框未通过）".to_string(),
            );
        }
        // v1 门禁：offset=0 且偏移已验证；不支持 HTOA；本地重试必须先失败。
        if !options.offset_verified {
            return finish(
                report,
                "notApplicable",
                Some(repair::CODE_NOT_APPLICABLE),
                "读偏移尚未验证：无法判断 mismatch 是坏道还是偏移错误，拒绝云端纠错".to_string(),
            );
        }
        if options.read_offset != 0 {
            return finish(
                report,
                "notApplicable",
                Some(repair::CODE_OFFSET_UNSUPPORTED),
                format!(
                    "v1 只支持残余 offset=0（当前未补偿读偏移 {:+}）；请先校准偏移或使用 CUETools 手动修复",
                    options.read_offset
                ),
            );
        }
        // 已补偿的硬件 drive offset：只有 parity 保护带（首/尾各 stride/2 个
        // stereo pair）能覆盖 |offset| 时才允许 repair；overread lead-in/out 的
        // 光驱越界样本真实存在，不受此限制。
        if !options.overread_leadin_leadout {
            let max_safe_pairs = CTDB_DEFAULT_STRIDE_SAMPLES / 2;
            if options.drive_read_offset.unsigned_abs() > max_safe_pairs {
                return finish(
                    report,
                    "notApplicable",
                    Some(repair::CODE_OFFSET_UNSUPPORTED),
                    format!(
                        "drive read offset {:+} sample pairs 超出 parity 保护带安全范围 ±{max_safe_pairs}（需 overread lead-in/out 或先补偿偏移）",
                        options.drive_read_offset
                    ),
                );
            }
        }
        if options.htoa_present {
            return finish(
                report,
                "notApplicable",
                Some(repair::CODE_NOT_APPLICABLE),
                "v1 不支持含真实 HTOA 的盘（CTDB parity 不覆盖 HTOA）".to_string(),
            );
        }
        if !options.local_retries_exhausted {
            return finish(
                report,
                "notApplicable",
                Some(repair::CODE_NOT_APPLICABLE),
                "本地重读/重抓尚未尝试：云端纠错是最后手段，请先完成本地重试".to_string(),
            );
        }
        let Some(toc_string) = toc.audio_leadout_lba().and_then(|_| ctdb_toc_string(toc)) else {
            return finish(
                report,
                "notApplicable",
                Some(repair::CODE_NOT_APPLICABLE),
                TOC_UNQUERYABLE_MESSAGE.to_string(),
            );
        };
        let Some(expected_len) = ctdb_image_length_bytes(toc) else {
            return finish(
                report,
                "notApplicable",
                Some(repair::CODE_NOT_APPLICABLE),
                "TOC 音频区不是连续整盘镜像（中间夹数据轨/尾部数据轨），v1 不支持".to_string(),
            );
        };
        if image_pcm.len() != expected_len {
            return finish(
                report,
                "notApplicable",
                Some(repair::CODE_NOT_APPLICABLE),
                format!(
                    "镜像长度 {} 与 TOC 音频区长度 {expected_len} 不一致（非整盘镜像/HTOA 混入），拒绝纠错",
                    image_pcm.len()
                ),
            );
        }
        let Some(local_audio_frames) = u32::try_from(expected_len / BYTES_PER_SECTOR as usize).ok()
        else {
            return finish(
                report,
                "notApplicable",
                Some(repair::CODE_NOT_APPLICABLE),
                "TOC 音频区帧数超出 u32 范围".to_string(),
            );
        };
        // R111：本地 CPU 阶段只看用户取消。调用方的 HttpGate deadline 是「网络
        // 预算」，不得让「本地 syndrome 还没开始算」就直接判 cancelled；网络调用
        // 由 RepairNetworkBudget 独立记账（见下）。
        if gate.is_cancelled() {
            return finish(
                report,
                "cancelled",
                Some(repair::CODE_CANCELLED),
                "CTDB 云端纠错已取消（用户取消）".to_string(),
            );
        }

        // 网络预算独立于本地 CPU：默认 options.network_budget（流水线按同一值
        // 构造 gate）。每次真实网络调用用剩余预算的 fresh gate（共享用户取消）。
        let mut network_budget = RepairNetworkBudget::new(options.network_budget);
        let lookup_gate = network_budget.begin(gate);
        let (lookup, _stale_age) = self.lookup_with(toc, &lookup_gate);
        network_budget.finish();
        let response = match lookup {
            CtdbLookup::Found(response) => response,
            CtdbLookup::NotFound => {
                return finish(
                    report,
                    "notInDatabase",
                    Some(repair::CODE_NOT_IN_DB),
                    "CTDB 未收录该盘：没有云端参考数据，无法纠错（请走本地重试/换盘）".to_string(),
                );
            }
            CtdbLookup::Network { message } => {
                return finish(
                    report,
                    "failed",
                    Some(repair::CODE_DOWNLOAD_FAILED),
                    message,
                );
            }
            CtdbLookup::Server { status } => {
                return finish(
                    report,
                    "failed",
                    Some(repair::CODE_DOWNLOAD_FAILED),
                    format!("CTDB 服务器错误 HTTP {status}（未下载 parity）"),
                );
            }
            CtdbLookup::Malformed { message } => {
                return finish(
                    report,
                    "failed",
                    Some(repair::CODE_DOWNLOAD_FAILED),
                    message,
                );
            }
        };

        // 本地 CPU 预算（180 s）从 lookup 之后开始：与网络预算完全分开，
        // 慢机器上的长期 syndrome/RS 计算只会命中 TOO_COMPLEX，不会冒充用户取消
        // 或网络超时；用户取消（gate.is_cancelled）仍然立即生效。
        let cpu_deadline = Instant::now() + LOCAL_REPAIR_CPU_BUDGET;
        let local_cancel = || gate.is_cancelled() || Instant::now() >= cpu_deadline;

        let finish_ctdbid_match = |mut report: CtdbRepairReport,
                                   entry: &CtdbEntry,
                                   stride,
                                   matched_offset: Option<i32>| {
            report.matched_offset = matched_offset;
            let offset_pairs = matched_offset.unwrap_or(0);
            if !entry.trackcrcs.is_empty() {
                let local = local_track_crcs_at_offset(toc, image_pcm, stride, offset_pairs);
                if let Err(reason) = check_track_crcs(&entry.trackcrcs, local.as_deref()) {
                    return finish(
                        report,
                        "failed",
                        Some(repair::CODE_VERIFY_FAILED),
                        format!(
                            "镜像 CTDBID 匹配（压片偏移 {offset_pairs:+} sample pairs），逐轨校验未通过（{reason}）"
                        ),
                    );
                }
            }
            finish(
                report,
                if offset_pairs == 0 {
                    "notApplicable"
                } else {
                    "notNeeded"
                },
                Some(repair::CODE_NOT_APPLICABLE),
                format!("镜像在压片偏移 {offset_pairs:+} sample pairs 处匹配数据库 CTDBID（无需修复）"),
            )
        };

        // 镜像的 CTDBID 已匹配时无需下载 parity；核对该条目提供的逐轨 CRC。
        // 同一 stride 的整盘 CRC 只算一次（多 entry/多级别复用）；受 `local_cancel`
        // 与 `MAX_VERIFY_UNIQUE_STRIDES` 约束，防止恶意 XML 多 stride CPU DoS。
        let mut crc_cache: HashMap<u32, Option<u32>> = HashMap::new();
        for entry in &response.entries {
            if local_cancel() {
                let failure = classify_local_failure(
                    RepairError::new(repair::CODE_CANCELLED, "本地校验已中止"),
                    gate,
                );
                return match failure {
                    LocalFailure::Cancelled(error) => {
                        finish(report, "cancelled", Some(error.code), error.message)
                    }
                    LocalFailure::BudgetExhausted(error) | LocalFailure::Other(error) => {
                        finish(report, "failed", Some(error.code), error.message)
                    }
                };
            }
            let Some(expected) = entry.crc32 else {
                continue;
            };
            for stride in entry.candidate_strides() {
                if local_cancel() {
                    let failure = classify_local_failure(
                        RepairError::new(repair::CODE_CANCELLED, "本地校验已中止"),
                        gate,
                    );
                    return match failure {
                        LocalFailure::Cancelled(error) => {
                            finish(report, "cancelled", Some(error.code), error.message)
                        }
                        LocalFailure::BudgetExhausted(error) | LocalFailure::Other(error) => {
                            finish(report, "failed", Some(error.code), error.message)
                        }
                    };
                }
                if !crc_cache.contains_key(&stride) && crc_cache.len() >= MAX_VERIFY_UNIQUE_STRIDES
                {
                    continue;
                }
                if cached_ctdb_crc32(&mut crc_cache, image_pcm, stride) == Some(expected) {
                    return finish_ctdbid_match(report, entry, stride, None);
                }
            }
        }

        // 选候选：按**音频区帧数**匹配（不同 pressing 的 Track 01 pregap/HTOA
        // 起点不同，但音频长度一致仍可 repair）；严格 toc 字符串相等只用于排序。
        // R111：单 session 混合盘（无 11400 帧 session gap）额外用「不扣 gap」
        // 反推音频长度，避免这类盘永远匹配不到数据库 toc。
        let mut low_confidence_entries = 0usize;
        let mut missing_parity = 0usize;
        let mut candidates: Vec<(&CtdbEntry, bool)> = Vec::new();
        for entry in &response.entries {
            let Some(entry_toc) = entry.toc.as_deref() else {
                continue;
            };
            if !toc_matches_local_audio_frames(toc, &toc_string, local_audio_frames, entry_toc) {
                continue;
            }
            if !entry.repair_ready() {
                if !entry.has_parity_url() {
                    missing_parity += 1;
                }
                continue;
            }
            if !options.allow_low_confidence && entry.confidence.unwrap_or(0) < 2 {
                low_confidence_entries += 1;
                continue;
            }
            candidates.push((entry, entry_toc == toc_string.as_str()));
        }
        candidates.sort_by(|(left, left_exact), (right, right_exact)| {
            right_exact
                .cmp(left_exact)
                .then(
                    right
                        .confidence
                        .unwrap_or(0)
                        .cmp(&left.confidence.unwrap_or(0)),
                )
                .then(right.npar.unwrap_or(0).cmp(&left.npar.unwrap_or(0)))
        });
        let max_entries = options.max_entries.max(1);
        candidates.truncate(max_entries);
        if candidates.is_empty() {
            // lowConfidence 优先于 noParity：前者只是策略拒绝（用户可显式允许），
            // 后者才是真的没有云端数据。
            let (status, code, message) = if low_confidence_entries > 0 {
                (
                    "lowConfidence",
                    repair::CODE_LOW_CONFIDENCE,
                    format!(
                        "匹配音频区长度的 entry confidence 全部 < 2（{low_confidence_entries} 条）：DB 参考可能同样损坏，默认拒绝纠错（如确需可显式允许）"
                    ),
                )
            } else if missing_parity > 0 {
                (
                    "noParity",
                    repair::CODE_NO_PARITY,
                    format!(
                        "CTDB 有音频长度匹配的条目但无 parity（{missing_parity} 条）；没有云端纠错数据，请走本地重试/换盘"
                    ),
                )
            } else {
                (
                    "noParity",
                    repair::CODE_NO_PARITY,
                    "CTDB 没有可用 parity 条目（hasparity/npar/stride 不满足）".to_string(),
                )
            };
            return finish(report, status, Some(code), message);
        }

        // R111：base syndrome **按需**计算：初始只算
        // `max(xml syndrome 级数, 首个 npar 级别)` 行；候选真正升级到 8/16 时
        // 才用 extend_local_syndrome 追加（既有行逐位复用），慢机器上「4 行
        // 足够」的场景不再为 16 行白付 4 倍 CPU。按 stride 缓存跨 entry 复用。
        let mut base_syndrome_cache: HashMap<u32, SyndromeMatrix> = HashMap::new();

        let mut last_error: Option<RepairError> = None;
        let mut cancelled = false;
        for (entry, _exact_toc) in candidates {
            // 本地阶段只看用户取消：调用方 gate 的 deadline 是网络预算，不应在
            // 本地 CPU 计算前就判 cancelled（网络由 RepairNetworkBudget 记账）。
            if gate.is_cancelled() {
                cancelled = true;
                last_error = Some(RepairError::new(
                    repair::CODE_CANCELLED,
                    "CTDB 云端纠错已取消（用户取消）",
                ));
                break;
            }
            // 本地 CPU 预算耗尽：后续候选只会同样立即失败，直接以 TOO_COMPLEX 终止。
            if Instant::now() >= cpu_deadline {
                last_error = Some(RepairError::new(
                    repair::CODE_TOO_COMPLEX,
                    format!(
                        "本地纠错计算预算（{} s）已用尽（本地 CPU 计算不计入网络预算；可重试更大预算）",
                        LOCAL_REPAIR_CPU_BUDGET.as_secs()
                    ),
                ));
                break;
            }
            // 每个候选独立报告字段：失败候选不得把 entry/parity/CRC 残留在最终报告里。
            report.entry_id = None;
            report.confidence = None;
            report.npar = None;
            report.stride_symbols = None;
            report.parity_url = None;
            report.ctdb_id_before = None;
            report.ctdb_id_after = None;
            report.track_crcs_matched = None;
            report.track_crcs_checked = None;
            report.matched_offset = None;
            report.corrected_symbols = 0;
            report.streams_with_errors = 0;
            report.affected_sectors.clear();
            report.sector_ranges.clear();
            let Some(entry_npar) = entry.repair_capable_npar() else {
                continue;
            };
            let Some(stride_symbols) = entry.stride_symbols() else {
                continue;
            };
            let Some(entry_crc32) = entry.crc32 else {
                continue;
            };
            let layout = match ImageLayout::from_image_len(image_pcm.len(), stride_symbols) {
                Ok(layout) => layout,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            // malformed syndrome 必须在任何 CPU 重活/下载之前失败。
            let xml_syndrome = match entry.syndrome_values() {
                Ok(values) => values,
                Err(error) => {
                    // malformed syndrome：不能「无校验」下载 parity；该候选失败。
                    let error = RepairError::new(
                        repair::CODE_PARITY_INVALID,
                        format!("CTDB XML syndrome 非法：{error}"),
                    );
                    report.attempts.push(CtdbRepairAttempt {
                        entry_id: entry.id,
                        confidence: entry.confidence.unwrap_or(0),
                        npar: entry_npar,
                        downloaded_bytes: None,
                        result: error.code,
                        message: error.message.clone(),
                    });
                    last_error = Some(error);
                    continue;
                }
            };
            let levels: Vec<u32> = NPAR_LEVELS
                .iter()
                .copied()
                .filter(|level| *level <= entry_npar)
                .collect();
            // find_ctdb_offset 用 min(xml_syndrome.len(), base.npar) 级做 BM/Chien，
            // 因此初始行数必须覆盖 XML syndrome；repair 首个级别通常只需 4 行。
            let initial_npar = xml_syndrome
                .as_deref()
                .map_or(0, |values| values.len() as u32)
                .max(levels.first().copied().unwrap_or(MIN_NPAR));
            let mut base_syn = match ensure_base_syndrome(
                &mut base_syndrome_cache,
                image_pcm,
                &layout,
                initial_npar,
                &local_cancel,
            ) {
                Ok(matrix) => matrix,
                Err(error) => match classify_local_failure(error, gate) {
                    LocalFailure::Cancelled(error) => {
                        cancelled = true;
                        last_error = Some(error);
                        break;
                    }
                    // CPU 预算耗尽：后续候选只会同样立即失败，直接终止。
                    LocalFailure::BudgetExhausted(error) => {
                        last_error = Some(error);
                        break;
                    }
                    LocalFailure::Other(error) => {
                        last_error = Some(error);
                        continue;
                    }
                },
            };
            report.entry_id = entry.id;
            report.confidence = entry.confidence;
            report.stride_symbols = Some(stride_symbols);
            report.ctdb_id_before = cached_ctdb_crc32(&mut crc_cache, image_pcm, stride_symbols);
            let exact_toc = entry.toc.as_deref() == Some(toc_string.as_str());
            // 确定跨压片偏移：优先用 XML syndrome 的偏移搜索（与 CUETools
            // FindOffset 同口径）；无 syndrome 时退化为整盘 CTDBID 搜索。
            let pressing_offset = if let Some(values) = xml_syndrome.as_deref() {
                match find_ctdb_offset(&base_syn, image_pcm, &layout, values, &local_cancel) {
                    Ok(None) => {
                        if exact_toc {
                            // 同一 TOC 但流 0 错误数达到 npar/2：仍允许 offset=0 尝试，
                            // 由逐流 RS 解码给出明确结论（不因搜索失败而直接判死）。
                            0
                        } else {
                            let error = RepairError::new(
                                repair::CODE_PARITY_MISMATCH,
                                "本地流 0 syndrome 与数据库 XML syndrome 在所有可搜索压片偏移上都不匹配（跨压片参考不符）"
                                    .to_string(),
                            );
                            report.attempts.push(CtdbRepairAttempt {
                                entry_id: entry.id,
                                confidence: entry.confidence.unwrap_or(0),
                                npar: entry_npar,
                                downloaded_bytes: None,
                                result: error.code,
                                message: error.message.clone(),
                            });
                            last_error = Some(error);
                            continue;
                        }
                    }
                    Ok(Some(hit)) => {
                        let clean = hit.stream0_errors == 0
                            && ctdb_crc32_at_offset(image_pcm, stride_symbols, hit.offset_pairs)
                                == Some(entry_crc32);
                        if clean {
                            return finish_ctdbid_match(
                                report,
                                entry,
                                stride_symbols,
                                Some(hit.offset_pairs),
                            );
                        }
                        hit.offset_pairs
                    }
                    Err(error) => {
                        // 本地 CPU 阶段：区分「用户取消」与「CPU 预算耗尽」。
                        let failure = classify_local_failure(error, gate);
                        let classified = match &failure {
                            LocalFailure::Cancelled(error)
                            | LocalFailure::BudgetExhausted(error)
                            | LocalFailure::Other(error) => error.clone(),
                        };
                        report.attempts.push(CtdbRepairAttempt {
                            entry_id: entry.id,
                            confidence: entry.confidence.unwrap_or(0),
                            npar: entry_npar,
                            downloaded_bytes: None,
                            result: classified.code,
                            message: classified.message.clone(),
                        });
                        match failure {
                            LocalFailure::Cancelled(error) => {
                                cancelled = true;
                                last_error = Some(error);
                                break;
                            }
                            LocalFailure::BudgetExhausted(error) => {
                                last_error = Some(error);
                                break;
                            }
                            LocalFailure::Other(error) => {
                                last_error = Some(error);
                                continue;
                            }
                        }
                    }
                }
            } else {
                match find_ctdb_crc32_offset_with_cancel(
                    image_pcm,
                    stride_symbols,
                    entry_crc32,
                    &local_cancel,
                ) {
                    Ok(Some(offset_pairs)) => {
                        return finish_ctdbid_match(
                            report,
                            entry,
                            stride_symbols,
                            Some(offset_pairs),
                        );
                    }
                    Ok(None) => 0,
                    Err(()) => {
                        let failure = classify_local_failure(
                            RepairError::new(repair::CODE_CANCELLED, "跨压片偏移 CRC 搜索已中止"),
                            gate,
                        );
                        let classified = match &failure {
                            LocalFailure::Cancelled(error)
                            | LocalFailure::BudgetExhausted(error)
                            | LocalFailure::Other(error) => error.clone(),
                        };
                        report.attempts.push(CtdbRepairAttempt {
                            entry_id: entry.id,
                            confidence: entry.confidence.unwrap_or(0),
                            npar: entry_npar,
                            downloaded_bytes: None,
                            result: classified.code,
                            message: classified.message.clone(),
                        });
                        match failure {
                            LocalFailure::Cancelled(error) => {
                                cancelled = true;
                                last_error = Some(error);
                                break;
                            }
                            LocalFailure::BudgetExhausted(error) => {
                                last_error = Some(error);
                                break;
                            }
                            LocalFailure::Other(error) => {
                                last_error = Some(error);
                                continue;
                            }
                        }
                    }
                }
            };
            report.matched_offset = Some(pressing_offset);
            // Combined guard-band safety gate：drive offset 与压片偏移的净余量
            // 必须仍落在首/尾保护带内（正 drive 看尾部 laststride，负 drive 看
            // 首部 stride）。overread lead-in/out 时越界样本真实存在，不受限制。
            if !options.overread_leadin_leadout {
                let margin_ok = if options.drive_read_offset > 0 {
                    i64::from(options.drive_read_offset)
                        <= i64::from(layout.laststride) / 2 + i64::from(pressing_offset)
                } else if options.drive_read_offset < 0 {
                    i64::from(-options.drive_read_offset)
                        <= i64::from(stride_symbols) / 2 - i64::from(pressing_offset)
                } else {
                    true
                };
                if !margin_ok {
                    let error = RepairError::new(
                        repair::CODE_OFFSET_UNSUPPORTED,
                        format!(
                            "drive read offset {:+} sample pairs + 压片偏移 {pressing_offset:+} 超出 parity 保护带安全范围（需 overread lead-in/out 或先补偿偏移）",
                            options.drive_read_offset
                        ),
                    );
                    report.attempts.push(CtdbRepairAttempt {
                        entry_id: entry.id,
                        confidence: entry.confidence.unwrap_or(0),
                        npar: entry_npar,
                        downloaded_bytes: None,
                        result: error.code,
                        message: error.message.clone(),
                    });
                    last_error = Some(error);
                    continue;
                }
            }
            // O(npar×S) 平移（不重扫整盘）；随后按下载级别裁行。升级 npar 时
            // 会重新平移（O(npar×S) 很小），但整盘 CORE 永不重算。
            let mut shifted = match shift_syndrome(&base_syn, image_pcm, &layout, pressing_offset) {
                Ok(shifted) => shifted,
                Err(error) => {
                    let failure = classify_local_failure(error, gate);
                    let classified = match &failure {
                        LocalFailure::Cancelled(error)
                        | LocalFailure::BudgetExhausted(error)
                        | LocalFailure::Other(error) => error.clone(),
                    };
                    report.attempts.push(CtdbRepairAttempt {
                        entry_id: entry.id,
                        confidence: entry.confidence.unwrap_or(0),
                        npar: entry_npar,
                        downloaded_bytes: None,
                        result: classified.code,
                        message: classified.message.clone(),
                    });
                    match failure {
                        LocalFailure::Cancelled(error) => {
                            cancelled = true;
                            last_error = Some(error);
                            break;
                        }
                        LocalFailure::BudgetExhausted(error) => {
                            last_error = Some(error);
                            break;
                        }
                        LocalFailure::Other(error) => {
                            last_error = Some(error);
                            continue;
                        }
                    }
                }
            };
            for level in levels {
                // 本地阶段只看用户取消（网络 deadline 不参与）。
                if gate.is_cancelled() {
                    cancelled = true;
                    last_error = Some(RepairError::new(
                        repair::CODE_CANCELLED,
                        "CTDB 云端纠错已取消（用户取消）",
                    ));
                    break;
                }
                // npar 升级（4 → 8 → 16）只在真正尝试该级别时扩展缺失行。
                if shifted.npar < level {
                    match repair::extend_local_syndrome(
                        &base_syn,
                        image_pcm,
                        &layout,
                        level,
                        &local_cancel,
                    ) {
                        Ok(extended) => {
                            base_syn = extended;
                            base_syndrome_cache.insert(stride_symbols, base_syn.clone());
                        }
                        Err(error) => match classify_local_failure(error, gate) {
                            LocalFailure::Cancelled(error) => {
                                cancelled = true;
                                last_error = Some(error);
                                break;
                            }
                            LocalFailure::BudgetExhausted(error) => {
                                last_error = Some(error);
                                break;
                            }
                            LocalFailure::Other(error) => {
                                last_error = Some(error);
                                break;
                            }
                        },
                    }
                    match shift_syndrome(&base_syn, image_pcm, &layout, pressing_offset) {
                        Ok(reshifted) => shifted = reshifted,
                        Err(error) => {
                            last_error = Some(error);
                            break;
                        }
                    }
                }
                // 网络下载：独立网络预算（共享用户取消）；本地 CPU 时间不计入。
                let parity_gate = network_budget.begin(gate);
                let downloaded = self.fetch_parity_with(entry, level, &parity_gate);
                network_budget.finish();
                let downloaded = match downloaded {
                    Ok(downloaded) => {
                        report.parity_url = Some(downloaded.url.clone());
                        downloaded
                    }
                    Err(error) => {
                        report.attempts.push(CtdbRepairAttempt {
                            entry_id: entry.id,
                            confidence: entry.confidence.unwrap_or(0),
                            npar: level,
                            downloaded_bytes: None,
                            result: error.code,
                            message: error.message.clone(),
                        });
                        if error.code == repair::CODE_CANCELLED {
                            if gate.is_cancelled() {
                                cancelled = true;
                                last_error = Some(error);
                            } else {
                                // 网络预算（与 CPU 预算分开记账）耗尽：不是用户取消。
                                last_error = Some(RepairError::new(
                                    repair::CODE_DOWNLOAD_FAILED,
                                    format!(
                                        "parity 下载网络预算已用尽（本地 CPU 时间不计入网络预算）：{}",
                                        error.message
                                    ),
                                ));
                            }
                            break;
                        }
                        if error.code == repair::CODE_NO_PARITY {
                            // 404 = parity 不存在：同 entry 的更高 npar 也不可能成功。
                            last_error = Some(error);
                            break;
                        }
                        last_error = Some(error);
                        continue;
                    }
                };
                report.npar = Some(level);
                let reference = RepairReference {
                    entry_id: entry.id,
                    ctdb_id: entry_crc32,
                    track_crcs: entry.trackcrcs.clone(),
                    npar: level,
                    xml_stride: entry.stride.unwrap_or(0),
                    confidence: entry.confidence.unwrap_or(0),
                    syndrome: xml_syndrome
                        .as_ref()
                        .map(|values| values[..values.len().min(level as usize)].to_vec()),
                };
                let local_syn = if shifted.npar > level {
                    let row_len = level as usize * stride_symbols as usize;
                    SyndromeMatrix {
                        npar: level,
                        stride_symbols,
                        values: shifted.values[..row_len].to_vec(),
                    }
                } else {
                    shifted.clone()
                };
                match repair_image_with_syndrome(
                    toc,
                    image_pcm,
                    &layout,
                    &reference,
                    &downloaded.matrix,
                    &local_syn,
                    pressing_offset,
                    &options.limits,
                    &local_cancel,
                ) {
                    Ok(repaired) => {
                        let checked = repaired.verification.track_crcs_checked as u32;
                        let track_crc_summary = if checked == 0 {
                            "数据库未提供逐轨 CRC".to_owned()
                        } else {
                            format!("{checked} 轨 CRC 复核通过")
                        };
                        report.attempts.push(CtdbRepairAttempt {
                            entry_id: entry.id,
                            confidence: entry.confidence.unwrap_or(0),
                            npar: level,
                            downloaded_bytes: Some(downloaded.downloaded_bytes),
                            result: "applied",
                            message: format!(
                                "npar={level} 偏移 {pressing_offset:+} 修复 {} 个符号（{} 条流），修后 CTDBID {:08X} 复核通过，{track_crc_summary}",
                                repaired.plan.corrected_symbols,
                                repaired.plan.streams_with_errors,
                                repaired.verification.ctdb_id
                            ),
                        });
                        let message = format!(
                            "CTDB 云端纠错成功（entry {:?}，confidence {}，npar={level}，压片偏移 {pressing_offset:+} sample pairs，修正 {} 个 16-bit sample / {} 条流 / {} 个扇区，修后 CTDBID {:08X} 复核通过，{track_crc_summary}）",
                            entry.id,
                            entry.confidence.unwrap_or(0),
                            repaired.plan.corrected_symbols,
                            repaired.plan.streams_with_errors,
                            repaired.plan.affected_sectors.len(),
                            repaired.verification.ctdb_id
                        );
                        report.corrected_symbols = repaired.plan.corrected_symbols;
                        report.streams_with_errors = repaired.plan.streams_with_errors;
                        report.affected_sectors = repaired.plan.affected_sectors.clone();
                        report.sector_ranges = repaired.plan.sector_ranges();
                        report.target_ctdb_id = Some(reference.ctdb_id);
                        report.ctdb_id_after = Some(repaired.verification.ctdb_id);
                        report.track_crcs_matched = (checked > 0)
                            .then_some(repaired.verification.track_crcs_matched as u32);
                        report.track_crcs_checked = (checked > 0).then_some(checked);
                        report.matched_offset = Some(pressing_offset);
                        return CtdbRepairOutcome {
                            report: report.finish(
                                started,
                                "applied",
                                Some(repair::CODE_APPLIED),
                                message,
                            ),
                            patched_image_pcm: Some(repaired.patched_pcm),
                        };
                    }
                    Err(error) => {
                        // RS 解码也会检查 cancel：区分用户取消 / CPU 预算耗尽。
                        let failure = classify_local_failure(error, gate);
                        let classified = match &failure {
                            LocalFailure::Cancelled(error)
                            | LocalFailure::BudgetExhausted(error)
                            | LocalFailure::Other(error) => error.clone(),
                        };
                        report.attempts.push(CtdbRepairAttempt {
                            entry_id: entry.id,
                            confidence: entry.confidence.unwrap_or(0),
                            npar: level,
                            downloaded_bytes: Some(downloaded.downloaded_bytes),
                            result: classified.code,
                            message: classified.message.clone(),
                        });
                        match failure {
                            LocalFailure::Cancelled(error) => {
                                cancelled = true;
                                last_error = Some(error);
                                break;
                            }
                            LocalFailure::BudgetExhausted(error) => {
                                last_error = Some(error);
                                break;
                            }
                            LocalFailure::Other(error) => {
                                last_error = Some(error);
                            }
                        }
                    }
                }
            }
            if cancelled {
                break;
            }
        }
        let last_error = last_error.unwrap_or_else(|| {
            RepairError::new(
                repair::CODE_TOO_MANY_ERRORS,
                "所有候选 entry/npar 级别均无法修复（错误超出 RS 纠错能力）".to_string(),
            )
        });
        if cancelled {
            finish(
                report,
                "cancelled",
                Some(repair::CODE_CANCELLED),
                format!("CTDB 云端纠错已取消：{}", last_error.message),
            )
        } else {
            finish(
                report,
                "failed",
                Some(last_error.code),
                format!(
                    "CTDB 云端纠错失败（原镜像/原产物不变，未写盘）：{}",
                    last_error.message
                ),
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CtdbResponse {
    /// 根元素 `status` 属性。
    pub status: Option<String>,
    /// 根元素 `message` 属性。
    pub message: Option<String>,
    /// 根元素 `npar` 属性（服务器全局值）。
    pub npar: Option<u32>,
    /// 根元素 `updateurl` 属性。
    pub updateurl: Option<String>,
    /// 提交记录列表。
    pub entries: Vec<CtdbEntry>,
}

/// 解析 `lookup2.php` XML 响应。
///
/// 手写最小 XML 属性扫描（不引入 XML 依赖）：只依赖 `<ctdb …>` 与 `<entry …>`
/// 两种自闭合/开始标签的属性，忽略命名空间子元素/文本。响应不是 CTDB XML
/// （例如 HTML 错误页）时返回错误，绝不 panic。
pub fn parse_ctdb_response(body: &[u8]) -> Result<CtdbResponse, CtdbParseError> {
    let text = std::str::from_utf8(body).map_err(|error| CtdbParseError {
        message: format!("响应不是 UTF-8 文本：{error}"),
    })?;
    let root_attrs = find_tag_attributes(text, "ctdb");
    if root_attrs.is_empty() {
        return Err(CtdbParseError {
            message: "响应中没有 <ctdb> 根元素（可能不是 CTDB 协议响应）".to_owned(),
        });
    }
    let root = &root_attrs[0];
    let root_npar = parse_decimal_attribute(root, "npar");
    let status = attribute(root, "status");
    if status
        .as_deref()
        .is_some_and(|status| status.to_ascii_lowercase().contains("error"))
    {
        return Err(CtdbParseError {
            message: format!(
                "CTDB 返回错误状态 status={:?} message={:?}",
                status.unwrap_or_default(),
                attribute(root, "message").unwrap_or_default()
            ),
        });
    }

    let mut entries = Vec::new();
    for attrs in find_tag_attributes(text, "entry") {
        if attribute(&attrs, "toc").is_none() && attribute(&attrs, "crc32").is_none() {
            // CUETools 跳过没有 toc 的 entry；这里同样忽略残缺 entry，避免假结果。
            continue;
        }
        let trackcrcs = match attribute(&attrs, "trackcrcs") {
            Some(value) if !value.trim().is_empty() => parse_track_crcs(&value)?,
            _ => Vec::new(),
        };
        entries.push(CtdbEntry {
            id: parse_decimal_u64_attribute(&attrs, "id"),
            crc32: parse_hex_attribute(&attrs, "crc32")?,
            confidence: parse_decimal_attribute(&attrs, "confidence"),
            // entry 缺省 npar → 继承根元素 → 协议默认 8（缺失时若留 None，
            // syndrome 校验会被静默跳过）。
            npar: parse_decimal_attribute(&attrs, "npar")
                .or(root_npar)
                .or(Some(DEFAULT_ENTRY_NPAR)),
            stride: parse_decimal_attribute(&attrs, "stride"),
            hasparity: attribute(&attrs, "hasparity"),
            parity: attribute(&attrs, "parity"),
            syndrome: attribute(&attrs, "syndrome"),
            trackcrcs,
            toc: attribute(&attrs, "toc"),
        });
    }

    Ok(CtdbResponse {
        status,
        message: attribute(root, "message"),
        npar: root_npar,
        updateurl: attribute(root, "updateurl"),
        entries,
    })
}

/// CTDB 查询结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtdbLookup {
    /// 查到 entry（至少一条）。
    Found(CtdbResponse),
    /// 数据库无此盘（0 entry）。
    NotFound,
    /// 传输错误（离线/超时）：未校验。
    Network {
        /// 错误描述。
        message: String,
    },
    /// 非 2xx/404 状态。
    Server {
        /// HTTP 状态码。
        status: u16,
    },
    /// XML 响应损坏。
    Malformed {
        /// 错误描述。
        message: String,
    },
}

impl CtdbLookup {
    /// 是否查到 entry。
    pub fn is_found(&self) -> bool {
        matches!(self, CtdbLookup::Found(_))
    }

    /// 是否属于「无法校验」。
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            CtdbLookup::Network { .. } | CtdbLookup::Server { .. } | CtdbLookup::Malformed { .. }
        )
    }
}

impl std::fmt::Display for CtdbLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CtdbLookup::Found(response) => {
                write!(f, "CTDB 收录（{} 条记录）", response.entries.len())
            }
            CtdbLookup::NotFound => write!(f, "CTDB 未收录"),
            CtdbLookup::Network { message } => write!(f, "CTDB 网络错误（未校验）：{message}"),
            CtdbLookup::Server { status } => write!(f, "CTDB 服务器错误 HTTP {status}"),
            CtdbLookup::Malformed { message } => write!(f, "CTDB 响应损坏：{message}"),
        }
    }
}

/// 校验通过时的详细信息。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CtdbVerified {
    /// 命中的 entry 下标。
    pub entry_index: usize,
    /// 本地算出的 CTDBID。
    pub ctdb_id: u32,
    /// entry confidence。
    pub confidence: u32,
    /// 实际使用的 stride（单位 = sample）。
    pub stride: u32,
    /// entry 是否有 parity（本模块不下载）。
    pub has_parity: bool,
    /// 参与比较的逐轨 CRC 数（0 = 服务器未给 trackcrcs）。
    pub track_crcs_checked: usize,
    /// 逐轨 CRC 不匹配数。
    pub track_crc_mismatches: usize,
    /// entry 的 toc 属性是否与本地生成的 TOC 字符串一致。
    pub toc_matches: bool,
    /// 跨压片/非零匹配偏移（stereo sample-pair）；`None` = 精确 offset 0 命中。
    ///
    /// 第二轮跨压片匹配才会给出非零值；offset=0 精确命中固定为 `None`，
    /// 因此 `Some(0)` 永不出现。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_offset: Option<i32>,
}

/// CTDB verify 的完整报告（`CtdbVerdict` + 跨压片偏移）。
///
/// 设计说明：`CtdbVerdict::Verified(CtdbVerified)` 是既有公开 API，被流水线等
/// 模块以结构体字面量构造；为保持并行开发期间 `cargo check` 全绿，这里用独立
/// 报告承载 `matched_offset`，由 [`CtdbClient::verify_with_report`] 返回。
/// [`CtdbClient::verify_with`] 继续返回兼容的 `(CtdbVerdict, staleAge)`。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CtdbVerifyReport {
    /// 结论状态：`verified` / `mismatch` / `unknown` / `unavailable`。
    pub status: &'static str,
    /// 详细结论。
    #[serde(flatten)]
    pub verdict: CtdbVerdict,
    /// 跨压片偏移（stereo sample-pair）；`None` = 精确 offset 0 命中或未校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_offset: Option<i32>,
}

impl CtdbVerifyReport {
    /// 按 verdict 推导稳定状态字符串。
    pub fn status_of(verdict: &CtdbVerdict) -> &'static str {
        match verdict {
            CtdbVerdict::Verified(_) => "verified",
            CtdbVerdict::Mismatch { .. } => "mismatch",
            CtdbVerdict::Unknown => "unknown",
            CtdbVerdict::Unavailable { .. } => "unavailable",
        }
    }

    fn new(verdict: CtdbVerdict, matched_offset: Option<i32>) -> Self {
        Self {
            status: Self::status_of(&verdict),
            verdict,
            matched_offset,
        }
    }
}

impl std::fmt::Display for CtdbVerifyReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // F4：偏移/逐轨 CRC 细节已由 `CtdbVerdict::Verified` 的 Display 统一输出，
        // 报告层直接委托，避免同一偏移被打印两次（报告仍保留独立 `matched_offset`
        // 供结构化消费方读取）。
        write!(formatter, "{}", self.verdict)
    }
}

/// CTDB verify 结论（**只校验，不修复**）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CtdbVerdict {
    /// 整盘 CTDBID 及条目提供的逐轨 CRC 匹配（confidence 为提交总数）。
    Verified(CtdbVerified),
    /// 有记录但 CTDBID 不匹配（可能是坏 rip 或不同 pressing/offset）。
    Mismatch {
        /// 数据库期望的 CTDBID（最后一条有 crc32 的 entry）。
        expected: u32,
        /// 本地算出的 CTDBID。
        actual: u32,
        /// 该 entry 的 confidence。
        confidence: u32,
    },
    /// 数据库未收录该盘。
    Unknown,
    /// 无法校验（离线/服务器/响应损坏）。
    Unavailable {
        /// 原因描述。
        message: String,
    },
}

impl CtdbVerdict {
    /// 是否 verified。
    pub fn is_verified(&self) -> bool {
        matches!(self, CtdbVerdict::Verified(_))
    }

    /// R88：归一化校验结论（严格区分「未收录 / 网络失败 / 校验不通过」）。
    ///
    /// `Unknown` 是**数据库明确未收录**（灰），不是网络失败，也不代表抓轨错误；
    /// `Mismatch` 才是校验不通过（红）；`Unavailable` 按诊断 `[CODE]` 分类
    ///（网络失败/限流/取消 → 黄/灰「未校验」）。
    pub fn outcome(&self) -> super::http::VerificationOutcome {
        use super::http::{OnlineFailureKind, VerificationOutcome};
        match self {
            CtdbVerdict::Verified(_) => VerificationOutcome::Verified,
            CtdbVerdict::Mismatch { .. } => VerificationOutcome::ChecksumMismatch,
            CtdbVerdict::Unknown => VerificationOutcome::NotInDatabase,
            CtdbVerdict::Unavailable { .. }
                if self.failure_code() == Some(TRACK_CRC_VERIFY_FAILED_CODE) =>
            {
                VerificationOutcome::NotChecked
            }
            CtdbVerdict::Unavailable { message } => OnlineFailureKind::from_message(message)
                .map(VerificationOutcome::from_failure)
                .unwrap_or(VerificationOutcome::ServerError),
        }
    }

    /// 稳定错误码（`Unavailable` 诊断/`Mismatch`/`Unknown` 有值；Verified 为 `None`）。
    pub fn failure_code(&self) -> Option<&'static str> {
        use super::http::{CHECKSUM_MISMATCH_CODE, NOT_IN_DATABASE_CODE, OnlineFailureKind};
        match self {
            CtdbVerdict::Verified(_) => None,
            CtdbVerdict::Mismatch { .. } => Some(CHECKSUM_MISMATCH_CODE),
            CtdbVerdict::Unknown => Some(NOT_IN_DATABASE_CODE),
            CtdbVerdict::Unavailable { message } => {
                let code = message
                    .strip_prefix('[')
                    .and_then(|text| text.split_once(']'));
                if code.is_some_and(|(code, _)| code == TRACK_CRC_VERIFY_FAILED_CODE) {
                    Some(TRACK_CRC_VERIFY_FAILED_CODE)
                } else {
                    OnlineFailureKind::from_message(message).map(OnlineFailureKind::code)
                }
            }
        }
    }

    /// 可复制诊断（网络失败等带 `[CODE] stage=CTDB; host=…; attempts=…` 的完整文案）。
    pub fn diagnostics(&self) -> Option<&str> {
        match self {
            CtdbVerdict::Unavailable { message } if self.failure_code().is_some() => Some(message),
            _ => None,
        }
    }
}

impl std::fmt::Display for CtdbVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CtdbVerdict::Verified(verified) => {
                // F4（P1-1/P2-5）：offset-0 + 0 逐轨不一致时保持既有文案完全不变；
                // 非零偏移/逐轨 CRC 不一致追加明确细节，绝不静默。
                let non_zero_offset = verified.matched_offset.filter(|&offset| offset != 0);
                let track_mismatches = verified.track_crc_mismatches;
                match (non_zero_offset, track_mismatches) {
                    (Some(offset), mismatches) if mismatches > 0 => write!(
                        f,
                        "CTDB verified OK, confidence {} [{:08X}] (offset {offset:+} sample pairs, \
                         {mismatches} track CRC mismatch(es))",
                        verified.confidence, verified.ctdb_id
                    ),
                    (Some(offset), _) => write!(
                        f,
                        "CTDB verified OK, confidence {} [{:08X}] (offset {offset:+} sample pairs)",
                        verified.confidence, verified.ctdb_id
                    ),
                    (None, mismatches) if mismatches > 0 => write!(
                        f,
                        "CTDB verified OK, confidence {} [{:08X}] ({mismatches} track CRC mismatch(es))",
                        verified.confidence, verified.ctdb_id
                    ),
                    (None, _) => write!(
                        f,
                        "CTDB verified OK, confidence {} [{:08X}]",
                        verified.confidence, verified.ctdb_id
                    ),
                }
            }
            CtdbVerdict::Mismatch {
                expected,
                actual,
                confidence,
            } => write!(
                f,
                "CTDB mismatch（本地 {:08X} ≠ 数据库 {:08X}，confidence {confidence}）",
                actual, expected
            ),
            CtdbVerdict::Unknown => write!(f, "CTDB 未收录"),
            CtdbVerdict::Unavailable { message } => write!(f, "CTDB 未校验：{message}"),
        }
    }
}

/// CTDB 在线客户端。
///
/// - 查询结果按 TOC 字符串缓存（确定性结果 Found/NotFound 才缓存）；
/// - 请求带 User-Agent（CTDB 无正式速率限制，但保持串行/低频）；
/// - 不做 repair、不下载 parity。
pub struct CtdbClient {
    transport: SharedTransport,
    user_agent: String,
    cache: MemoryCache<CtdbLookup>,
}

impl CtdbClient {
    /// 生产默认（系统时钟 / 24h 缓存）。
    pub fn new(transport: SharedTransport) -> Self {
        Self::with_parts(
            transport,
            DEFAULT_USER_AGENT,
            DEFAULT_CACHE_TTL,
            Arc::new(SystemClock),
        )
    }

    /// 全参数构造（测试注入 MockTransport / TestClock）。
    pub fn with_parts(
        transport: SharedTransport,
        user_agent: impl Into<String>,
        cache_ttl: Duration,
        clock: SharedClock,
    ) -> Self {
        Self {
            transport,
            user_agent: user_agent.into(),
            cache: MemoryCache::with_clock(cache_ttl, clock),
        }
    }

    /// 清空缓存。
    pub fn clear_cache(&self) {
        self.cache.clear();
    }

    /// 查询一张盘在 CTDB 的记录（按 TOC 字符串缓存）。
    ///
    /// 兼容入口：不取消、无时限、不使用过期缓存回退。
    pub fn lookup(&self, toc: &Toc) -> CtdbLookup {
        self.lookup_with(toc, &super::http::HttpGate::never()).0
    }

    /// 可取消/有时限、且带离线过期缓存回退的查询。
    ///
    /// 返回值第二个元素 `Some(age)` 表示结果为**网络失败后回退的过期缓存**，
    /// 调用方必须写 warning/log。
    pub fn lookup_with(
        &self,
        toc: &Toc,
        gate: &super::http::HttpGate<'_>,
    ) -> (CtdbLookup, Option<Duration>) {
        let Some(toc_string) = ctdb_toc_string(toc) else {
            return (
                CtdbLookup::Malformed {
                    message: format!("{TOC_UNQUERYABLE_MESSAGE}，无法查询 CTDB"),
                },
                None,
            );
        };
        if let Some(cached) = self.cache.get(&toc_string) {
            return (cached.value, None);
        }
        if gate.should_abort() {
            return self.offline_fallback(
                &toc_string,
                CtdbLookup::Network {
                    message: gate.abort_message(),
                },
            );
        }

        let url = lookup_url(&toc_string);
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", "text/xml, application/xml"),
        ];
        let outcome = match super::http::get_with_retry_allowed(
            self.transport.as_ref(),
            "CTDB",
            &url,
            &headers,
            super::http::MAX_JSON_RESPONSE_BYTES,
            gate,
            super::http::RetryPolicy::ar_ctdb(),
            // R111：lookup 也必须校验**重定向最终 URL**（SSRF 修复）：只允许
            // CTDB 官方 http/https 主机，跨域重定向确定性拒绝（不重试）。
            Some(&super::http::CTDB_ALLOWLIST),
        ) {
            Ok(response) => {
                if response.is_not_found() {
                    CtdbLookup::NotFound
                } else if response.is_success() {
                    if response.is_html() {
                        CtdbLookup::Malformed {
                            message: "服务器返回 HTML 而不是 XML".to_owned(),
                        }
                    } else {
                        match parse_ctdb_response(&response.body) {
                            Ok(parsed) if parsed.entries.is_empty() => CtdbLookup::NotFound,
                            Ok(parsed) => CtdbLookup::Found(parsed),
                            Err(error) => CtdbLookup::Malformed {
                                message: error.to_string(),
                            },
                        }
                    }
                } else {
                    CtdbLookup::Server {
                        status: response.status,
                    }
                }
            }
            // R88：响应体超限是确定性协议错误（不重试）。
            Err(diagnostics) if diagnostics.last_error_kind == "response_too_large" => {
                CtdbLookup::Malformed {
                    message: diagnostics.describe(),
                }
            }
            // R88：网络/超时/5xx 重试耗尽 → 可复制诊断（分类 + attempts/host/url）。
            Err(diagnostics) => CtdbLookup::Network {
                message: diagnostics.describe(),
            },
        };

        if matches!(outcome, CtdbLookup::Found(_) | CtdbLookup::NotFound) {
            self.cache.insert(toc_string, outcome.clone());
            return (outcome, None);
        }
        match outcome {
            CtdbLookup::Network { .. } | CtdbLookup::Server { .. } => {
                self.offline_fallback(&toc_string, outcome)
            }
            other => (other, None),
        }
    }

    /// 网络/服务器失败时的过期缓存回退（没有缓存则原样返回失败结局）。
    fn offline_fallback(
        &self,
        toc_string: &str,
        outcome: CtdbLookup,
    ) -> (CtdbLookup, Option<Duration>) {
        match self.cache.get_ignore_ttl(toc_string) {
            Some(stale) => (stale.value, Some(stale.age)),
            None => (outcome, None),
        }
    }

    /// 校验整盘音频镜像（**只校验，不修复**）。
    ///
    /// `image_pcm` 是整盘音频镜像的 16-bit stereo LE PCM（长度 = 音频区帧数 ×
    /// 2352 字节），**从 Track 01 INDEX 01 开始、不含 Track 01 pregap/HTOA**
    /// （CTDB 镜像排除 `TOC.Pregap`），与 [`crate::cd::crc::ctdb_crc32`] 的输入
    /// 契约一致；`Toc::audio_leadout_lba` 返回 `None`（防拷盘/短间距尾部数据轨）
    /// 时直接返回 `Unavailable`，不会用伪造长度算 CTDBID。
    ///
    /// 兼容入口：不取消、无时限、不使用过期缓存回退。
    pub fn verify(&self, toc: &Toc, image_pcm: &[u8]) -> CtdbVerdict {
        self.verify_with(toc, image_pcm, &super::http::HttpGate::never())
            .0
    }

    /// 可取消/有时限、且带离线过期缓存回退的整盘校验。
    ///
    /// 返回值第二个元素 `Some(age)` 表示 CTDB 数据库响应来自**过期缓存回退**，
    /// 调用方必须写 warning/log（本地镜像/CRC 仍是本次真实计算结果）。
    pub fn verify_with(
        &self,
        toc: &Toc,
        image_pcm: &[u8],
        gate: &super::http::HttpGate<'_>,
    ) -> (CtdbVerdict, Option<Duration>) {
        let (report, stale_age) = self.verify_with_report(toc, image_pcm, gate);
        (report.verdict, stale_age)
    }

    /// 整盘校验的完整报告（含跨压片 `matched_offset`）。
    ///
    /// 顺序（与 CUETools 的「精确优先、偏移容错」语义一致）：
    /// 1. 先按 offset = 0 在所有 entry/candidate stride 上找精确命中；
    /// 2. 未命中时，只对**音频区帧数一致**的 entry 做跨压片偏移 CRC 搜索
    ///    （[`find_ctdb_crc32_offset`]），核对通过后返回匹配偏移；
    /// 3. 仍未命中 → 原有 mismatch/unknown/unavailable 结论。
    ///
    /// 两轮均要求条目提供的逐轨 CRC 完整匹配。
    pub fn verify_with_report(
        &self,
        toc: &Toc,
        image_pcm: &[u8],
        gate: &super::http::HttpGate<'_>,
    ) -> (CtdbVerifyReport, Option<Duration>) {
        let Some(toc_string) = toc.audio_leadout_lba().and_then(|_| ctdb_toc_string(toc)) else {
            return (
                CtdbVerifyReport::new(
                    CtdbVerdict::Unavailable {
                        message: TOC_UNQUERYABLE_MESSAGE.to_owned(),
                    },
                    None,
                ),
                None,
            );
        };
        let (lookup, stale_age) = self.lookup_with(toc, gate);
        let response = match lookup {
            CtdbLookup::Found(response) => response,
            CtdbLookup::NotFound => {
                return (CtdbVerifyReport::new(CtdbVerdict::Unknown, None), stale_age);
            }
            CtdbLookup::Network { message } => {
                return (
                    CtdbVerifyReport::new(CtdbVerdict::Unavailable { message }, None),
                    stale_age,
                );
            }
            CtdbLookup::Server { status } => {
                return (
                    CtdbVerifyReport::new(
                        CtdbVerdict::Unavailable {
                            message: format!("CTDB 服务器错误 HTTP {status}"),
                        },
                        None,
                    ),
                    stale_age,
                );
            }
            CtdbLookup::Malformed { message } => {
                return (
                    CtdbVerifyReport::new(CtdbVerdict::Unavailable { message }, None),
                    stale_age,
                );
            }
        };

        let mut crc_cache: HashMap<u32, Option<u32>> = HashMap::new();
        let mut track_crc_cache = HashMap::new();
        let mut track_crc_failure = None;
        let mut track_crcs_match = |entry: &CtdbEntry, stride, offset_pairs| {
            if entry.trackcrcs.is_empty() {
                return true;
            }
            let local = track_crc_cache
                .entry((stride, offset_pairs))
                .or_insert_with(|| {
                    local_track_crcs_at_offset(toc, image_pcm, stride, offset_pairs)
                });
            if let Err(reason) = check_track_crcs(&entry.trackcrcs, local.as_deref()) {
                track_crc_failure.get_or_insert_with(|| {
                    format!(
                        "[{TRACK_CRC_VERIFY_FAILED_CODE}] CTDBID 匹配（压片偏移 {offset_pairs:+} sample pairs），逐轨校验未通过（{reason}）"
                    )
                });
                return false;
            }
            true
        };
        // 以最高 confidence 条目报告原始镜像的不匹配。repair 按 TOC 和 parity 独立选条目。
        let mut best_mismatch: Option<(u32, u32, u32)> = None;
        // P1-2：任一轮因候选/唯一 stride 上限跳过合法搜索 → 只能报「未完成校验」，
        // 绝不能报 mismatch（否则会误导用户并触发不必要的云端纠错）。
        let mut truncated_search = false;

        // 第一轮：offset = 0 精确命中优先，受唯一 stride 上限与 gate 约束。
        for (entry_index, entry) in response.entries.iter().enumerate() {
            if gate.should_abort() {
                return (
                    CtdbVerifyReport::new(
                        CtdbVerdict::Unavailable {
                            message: gate.abort_message(),
                        },
                        None,
                    ),
                    stale_age,
                );
            }
            let Some(expected) = entry.crc32 else {
                continue;
            };
            let confidence = entry.confidence.unwrap_or(0);
            for stride in entry.candidate_strides() {
                if gate.should_abort() {
                    return (
                        CtdbVerifyReport::new(
                            CtdbVerdict::Unavailable {
                                message: gate.abort_message(),
                            },
                            None,
                        ),
                        stale_age,
                    );
                }
                if !ctdb_stride_is_valid_for_image(image_pcm.len(), stride) {
                    // P1-2：非法 stride 必须在写缓存槽前过滤（否则垃圾 stride 会挤占
                    // 16 个合法槽位，导致后续真实 entry 被误判为 mismatch）。
                    continue;
                }
                if !crc_cache.contains_key(&stride) && crc_cache.len() >= MAX_VERIFY_UNIQUE_STRIDES
                {
                    truncated_search = true;
                    continue;
                }
                let Some(actual) = cached_ctdb_crc32(&mut crc_cache, image_pcm, stride) else {
                    continue;
                };
                if actual != expected {
                    let better = best_mismatch.map_or(true, |(_, _, best)| confidence > best);
                    if better {
                        best_mismatch = Some((expected, actual, confidence));
                    }
                    continue;
                }
                if !track_crcs_match(entry, stride, 0) {
                    continue;
                }
                return (
                    CtdbVerifyReport::new(
                        CtdbVerdict::Verified(CtdbVerified {
                            entry_index,
                            ctdb_id: actual,
                            confidence,
                            stride,
                            has_parity: entry
                                .hasparity
                                .as_deref()
                                .is_some_and(|url| !url.is_empty()),
                            track_crcs_checked: entry.trackcrcs.len(),
                            track_crc_mismatches: 0,
                            toc_matches: entry.toc.as_deref() == Some(toc_string.as_str()),
                            matched_offset: None,
                        }),
                        None,
                    ),
                    stale_age,
                );
            }
        }

        // 第二轮：跨压片偏移匹配（只对音频长度一致的 entry；bounds 由 ImageLayout
        // 同款校验保证，非法镜像长度直接跳过）。
        //
        // R111（CPU DoS）：预筛选仅做 O(1) 布局检查（截断前零整盘 CRC 扫描），
        // 每条 entry 均检查 `gate.should_abort()`；按 confidence 降序截断到
        // [`MAX_CROSS_PRESSING_VERIFY_ENTRIES`] 且唯一 stride 不超过
        // [`MAX_VERIFY_UNIQUE_STRIDES`]，再按 stride 分组，每个 stride 只构建一次
        // [`CtdbOffsetCrcScanner`] 并在单次扫描中解析全部候选 CRC。
        let local_audio_frames = (image_pcm.len() % BYTES_PER_SECTOR as usize == 0)
            .then_some(image_pcm.len() / BYTES_PER_SECTOR as usize)
            .and_then(|frames| u32::try_from(frames).ok());
        if let Some(local_audio_frames) = local_audio_frames {
            // (entry_index, entry, stride, expected, confidence)
            let mut candidates: Vec<(usize, &CtdbEntry, u32, u32, u32)> = Vec::new();
            for (entry_index, entry) in response.entries.iter().enumerate() {
                if gate.should_abort() {
                    return (
                        CtdbVerifyReport::new(
                            CtdbVerdict::Unavailable {
                                message: gate.abort_message(),
                            },
                            None,
                        ),
                        stale_age,
                    );
                }
                let Some(expected) = entry.crc32 else {
                    continue;
                };
                let Some(entry_toc) = entry.toc.as_deref() else {
                    continue;
                };
                if !toc_matches_local_audio_frames(toc, &toc_string, local_audio_frames, entry_toc)
                {
                    continue;
                }
                let confidence = entry.confidence.unwrap_or(0);
                for stride in entry.candidate_strides() {
                    if !ctdb_stride_is_valid_for_image(image_pcm.len(), stride) {
                        continue;
                    }
                    candidates.push((entry_index, entry, stride, expected, confidence));
                }
            }
            // 高 confidence 优先；同级按响应顺序/stride 保证确定性。
            candidates.sort_by(|left, right| {
                right
                    .4
                    .cmp(&left.4)
                    .then(left.0.cmp(&right.0))
                    .then(left.2.cmp(&right.2))
            });
            if candidates.len() > MAX_CROSS_PRESSING_VERIFY_ENTRIES {
                // P1-2：截断表示「没有搜索完」，不得把剩余候选判成 mismatch。
                truncated_search = true;
            }
            candidates.truncate(MAX_CROSS_PRESSING_VERIFY_ENTRIES);
            // 按 stride 分组，并保持排序后的确定性处理顺序（唯一 stride 有界）。
            let mut stride_order: Vec<u32> = Vec::new();
            let mut groups: HashMap<u32, Vec<(usize, &CtdbEntry, u32)>> = HashMap::new();
            for (entry_index, entry, stride, expected, _confidence) in candidates {
                if !groups.contains_key(&stride) {
                    if stride_order.len() >= MAX_VERIFY_UNIQUE_STRIDES {
                        truncated_search = true;
                        continue;
                    }
                    stride_order.push(stride);
                }
                groups
                    .entry(stride)
                    .or_default()
                    .push((entry_index, entry, expected));
            }
            for stride in stride_order {
                if gate.should_abort() {
                    return (
                        CtdbVerifyReport::new(
                            CtdbVerdict::Unavailable {
                                message: gate.abort_message(),
                            },
                            None,
                        ),
                        stale_age,
                    );
                }
                let Some(group) = groups.get(&stride) else {
                    continue;
                };
                let targets: HashSet<u32> =
                    group.iter().map(|(_, _, expected)| *expected).collect();
                let scanner =
                    match CtdbOffsetCrcScanner::build(image_pcm, stride, &|| gate.should_abort()) {
                        Ok(Some(scanner)) => scanner,
                        // 非法镜像长度/stride：该 stride 没有可搜索偏移（fail closed）。
                        Ok(None) => continue,
                        Err(()) => {
                            return (
                                CtdbVerifyReport::new(
                                    CtdbVerdict::Unavailable {
                                        message: gate.abort_message(),
                                    },
                                    None,
                                ),
                                stale_age,
                            );
                        }
                    };
                let offsets = match scanner.find_all_offsets(&targets, &|| gate.should_abort()) {
                    Ok(offsets) => offsets,
                    Err(()) => {
                        return (
                            CtdbVerifyReport::new(
                                CtdbVerdict::Unavailable {
                                    message: gate.abort_message(),
                                },
                                None,
                            ),
                            stale_age,
                        );
                    }
                };
                for (entry_index, entry, expected) in group {
                    let Some(offset_pairs) = offsets.get(expected).copied() else {
                        continue;
                    };
                    if gate.should_abort() {
                        return (
                            CtdbVerifyReport::new(
                                CtdbVerdict::Unavailable {
                                    message: gate.abort_message(),
                                },
                                None,
                            ),
                            stale_age,
                        );
                    }
                    if !track_crcs_match(entry, stride, offset_pairs) {
                        continue;
                    }
                    // F4（P1-1）：跨压片命中偏移随 CtdbVerified + 报告一起返回；
                    // offset=0 精确命中已在第一轮返回，这里绝不发出 `Some(0)`。
                    let matched_offset = (offset_pairs != 0).then_some(offset_pairs);
                    return (
                        CtdbVerifyReport::new(
                            CtdbVerdict::Verified(CtdbVerified {
                                entry_index: *entry_index,
                                ctdb_id: *expected,
                                confidence: entry.confidence.unwrap_or(0),
                                stride,
                                has_parity: entry
                                    .hasparity
                                    .as_deref()
                                    .is_some_and(|url| !url.is_empty()),
                                track_crcs_checked: entry.trackcrcs.len(),
                                track_crc_mismatches: 0,
                                toc_matches: entry.toc.as_deref() == Some(toc_string.as_str()),
                                matched_offset,
                            }),
                            matched_offset,
                        ),
                        stale_age,
                    );
                }
            }
        }

        // CTDBID 已匹配但逐轨复核未完成或不一致，无法据此认定 PCM 有可纠错的坏样本。
        if let Some(message) = track_crc_failure {
            return (
                CtdbVerifyReport::new(CtdbVerdict::Unavailable { message }, None),
                stale_age,
            );
        }

        // P1-2：搜索被截断 → 返回 Unavailable（稳定码），绝不返回 Mismatch：
        // mismatch 会进入 pipeline.rs 的云端纠错分支，可能对合法跨压片盘做无谓修复。
        if truncated_search {
            return (
                CtdbVerifyReport::new(
                    CtdbVerdict::Unavailable {
                        message: format!(
                            "[{TOO_MANY_CANDIDATES_CODE}] CTDB 数据库候选条目或有效 stride 超过搜索上限（最多 {MAX_CROSS_PRESSING_VERIFY_ENTRIES} 条 / {MAX_VERIFY_UNIQUE_STRIDES} 种 stride），未完成全部跨压片校验（不判定为 mismatch，不触发云端纠错）"
                        ),
                    },
                    None,
                ),
                stale_age,
            );
        }
        let verdict = match best_mismatch {
            Some((expected, actual, confidence)) => CtdbVerdict::Mismatch {
                expected,
                actual,
                confidence,
            },
            None => CtdbVerdict::Unavailable {
                message: "CTDB 响应没有可用的 crc32/entry".to_owned(),
            },
        };
        (CtdbVerifyReport::new(verdict, None), stale_age)
    }
}

/// 按 stride 缓存整盘 CTDBID 计算（verify/repair 会对同一 stride 反复查询）。
fn cached_ctdb_crc32(
    cache: &mut HashMap<u32, Option<u32>>,
    image_pcm: &[u8],
    stride: u32,
) -> Option<u32> {
    *cache
        .entry(stride)
        .or_insert_with(|| ctdb_crc32(image_pcm, stride).ok())
}

/// 取（必要时扩展）某 stride 的 offset=0 本地 syndrome，至少 `npar` 行。
///
/// 跨 entry 复用：已有 4 行时升级到 8/16 只追加缺失行（[`repair::extend_local_syndrome`]），
/// 不会重算既有行或整盘 CORE。返回克隆以便调用方在扩展期间继续读取。
fn ensure_base_syndrome(
    cache: &mut HashMap<u32, SyndromeMatrix>,
    image_pcm: &[u8],
    layout: &ImageLayout,
    npar: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<SyndromeMatrix, RepairError> {
    let stride = layout.stride_symbols;
    if let Some(existing) = cache.get(&stride) {
        if existing.npar >= npar {
            return Ok(existing.clone());
        }
        let extended = repair::extend_local_syndrome(existing, image_pcm, layout, npar, cancel)?;
        cache.insert(stride, extended.clone());
        return Ok(extended);
    }
    let matrix = local_syndrome(image_pcm, layout, npar, cancel)?;
    cache.insert(stride, matrix.clone());
    Ok(matrix)
}

/// 本地 CPU 阶段错误的三种归宿（用户取消 / CPU 预算耗尽 / 其它确定性错误）。
enum LocalFailure {
    /// 用户点了取消 → [`repair::CODE_CANCELLED`]。
    Cancelled(RepairError),
    /// 本地计算预算（[`LOCAL_REPAIR_CPU_BUDGET`]）耗尽 → [`repair::CODE_TOO_COMPLEX`]。
    BudgetExhausted(RepairError),
    /// 布局/参数等确定性错误，原样上报。
    Other(RepairError),
}

/// 本地 CPU 阶段只以 [`repair::CODE_CANCELLED`] 表达「被 cancel 闭包中止」；
/// 用调用方 gate 的 `is_cancelled()`（**只看用户取消**）区分它与本地预算耗尽。
fn classify_local_failure(error: RepairError, gate: &HttpGate<'_>) -> LocalFailure {
    if error.code != repair::CODE_CANCELLED {
        return LocalFailure::Other(error);
    }
    if gate.is_cancelled() {
        return LocalFailure::Cancelled(error);
    }
    LocalFailure::BudgetExhausted(RepairError::new(
        repair::CODE_TOO_COMPLEX,
        format!(
            "本地纠错计算预算（{} s）已用尽（本地 CPU 计算不计入网络预算；可重试更大预算）：{}",
            LOCAL_REPAIR_CPU_BUDGET.as_secs(),
            error.message
        ),
    ))
}

// ----------------------------------------------------------------------
// 最小 XML 属性扫描（只处理 CTDB 需要的开始标签属性）
// ----------------------------------------------------------------------

/// 找出所有指定本地名（忽略命名空间前缀）的标签属性，按出现顺序返回。
fn find_tag_attributes(body: &str, tag: &str) -> Vec<HashMap<String, String>> {
    let mut result = Vec::new();
    let mut cursor = 0usize;
    while let Some(open_rel) = body[cursor..].find('<') {
        let open = cursor + open_rel;
        let rest = &body[open..];
        // 注释/CDATA/处理指令/DOCTYPE 的内容不是标签：必须整体跳过，否则其中的
        // 伪 <entry> 会变成假条目（或把正常条目截断）。
        if let Some((content_start, terminator)) = markup_skip_prefix(rest) {
            let Some(end_rel) = rest[content_start..].find(terminator) else {
                break;
            };
            cursor = open + content_start + end_rel + terminator.len();
            continue;
        }
        let after = &body[open + 1..];
        let Some(end_rel) = find_tag_end(after) else {
            break;
        };
        let inner = after[..end_rel].trim_start();
        let name_end = inner
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(inner.len());
        let name = &inner[..name_end];
        let local_name = name.rsplit(':').next().unwrap_or(name);
        if local_name == tag {
            result.push(parse_attributes(&inner[name_end..]));
        }
        cursor = open + 1 + end_rel + 1;
    }
    result
}

/// 识别需要整体跳过的标记：返回 `(内容起点, 结束符)`。
fn markup_skip_prefix(rest: &str) -> Option<(usize, &'static str)> {
    if rest.starts_with("<!--") {
        Some((4, "-->"))
    } else if rest.starts_with("<![CDATA[") {
        Some((9, "]]>"))
    } else if rest.starts_with("<?") {
        Some((2, "?>"))
    } else if rest.starts_with("<!") {
        Some((2, ">"))
    } else {
        None
    }
}

/// 从 `'<'` 之后开始找标签结束 `'>'` 的下标（跳过引号内的 `>`）。
fn find_tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (index, ch) in text.char_indices() {
        match quote {
            Some(current) => {
                if ch == current {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '>' => return Some(index),
                _ => {}
            },
        }
    }
    None
}

/// 解析一段属性文本（`name="value" name2='value2'`）。
fn parse_attributes(text: &str) -> HashMap<String, String> {
    let mut attributes = HashMap::new();
    let mut chars = text.char_indices().peekable();
    loop {
        while chars.peek().is_some_and(|(_, ch)| ch.is_whitespace()) {
            chars.next();
        }
        let mut name = String::new();
        while let Some((_, ch)) = chars.peek() {
            if *ch == '=' || ch.is_whitespace() {
                break;
            }
            name.push(*ch);
            chars.next();
        }
        if name.is_empty() {
            break;
        }
        while chars.peek().is_some_and(|(_, ch)| ch.is_whitespace()) {
            chars.next();
        }
        if !matches!(chars.next(), Some((_, '='))) {
            break;
        }
        while chars.peek().is_some_and(|(_, ch)| ch.is_whitespace()) {
            chars.next();
        }
        let Some((_, quote @ ('"' | '\''))) = chars.next() else {
            break;
        };
        let mut value = String::new();
        let mut closed = false;
        for (_, ch) in chars.by_ref() {
            if ch == quote {
                closed = true;
                break;
            }
            value.push(ch);
        }
        if !closed {
            break;
        }
        attributes
            .entry(name.to_ascii_lowercase())
            .or_insert_with(|| unescape_xml(&value));
    }
    attributes
}

/// 读取字符串属性。
fn attribute(attributes: &HashMap<String, String>, name: &str) -> Option<String> {
    attributes.get(name).cloned()
}

/// 读取十进制 u32 属性（非法时返回 `None`，不 panic）。
fn parse_decimal_attribute(attributes: &HashMap<String, String>, name: &str) -> Option<u32> {
    attributes
        .get(name)
        .and_then(|value| value.trim().parse().ok())
}

/// 读取十进制 u64 属性（CTDB `id` 可能超出 u32）。
fn parse_decimal_u64_attribute(attributes: &HashMap<String, String>, name: &str) -> Option<u64> {
    attributes
        .get(name)
        .and_then(|value| value.trim().parse().ok())
}

/// 读取 16 进制 u32 属性（`crc32` 等；支持可选 `0x` 前缀）。
fn parse_hex_attribute(
    attributes: &HashMap<String, String>,
    name: &str,
) -> Result<Option<u32>, CtdbParseError> {
    let Some(value) = attributes.get(name) else {
        return Ok(None);
    };
    let text = value.trim();
    let text = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u32::from_str_radix(text, 16)
        .map(Some)
        .map_err(|_| CtdbParseError {
            message: format!("属性 {name}=\"{value}\" 不是合法 16 进制 u32"),
        })
}

/// 解析 `trackcrcs`（空格分隔的 16 进制 CRC 列表）。
fn parse_track_crcs(value: &str) -> Result<Vec<u32>, CtdbParseError> {
    value
        .split_whitespace()
        .map(|token| {
            let text = token
                .strip_prefix("0x")
                .or_else(|| token.strip_prefix("0X"))
                .unwrap_or(token);
            u32::from_str_radix(text, 16).map_err(|_| CtdbParseError {
                message: format!("trackcrcs 含非法 16 进制值：{token}"),
            })
        })
        .collect()
}

/// 最小 XML 实体反转义（`&amp; &lt; &gt; &quot; &apos;` 与数字引用）。
fn unescape_xml(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(position) = rest.find('&') {
        output.push_str(&rest[..position]);
        let tail = &rest[position..];
        let Some(end) = tail.find(';') else {
            output.push_str(tail);
            return output;
        };
        let entity = &tail[1..end];
        let replacement: Option<char> = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| {
                    entity
                        .strip_prefix('#')
                        .and_then(|decimal| decimal.parse::<u32>().ok())
                })
                .and_then(char::from_u32),
        };
        match replacement {
            Some(replacement) => {
                output.push(replacement);
                rest = &tail[end + 1..];
            }
            None => {
                // 未知实体：保留 '&'，跳过它继续扫描（不会死循环）。
                output.push('&');
                rest = &tail[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::MockTransport;
    use crate::cd::toc::{Toc, TrackKind};

    const CTDB_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<ctdb xmlns="http://db.cuetools.net/ns/mmd-1.0#" status="stable" npar="8" updateurl="http://db.cuetools.net/update.php">
  <entry id="12345" crc32="A1B2C3D4" confidence="12" npar="8" stride="5880"
         hasparity="http://db.cuetools.net/parity/12345.bin"
         syndrome="AAECAwQFBgcICQoLDA0ODw=="
         trackcrcs="DEADBEEF 0BADF00D 12345678"
         toc="0:15000:30000:45000"/>
  <entry id="67890" crc32="00112233" confidence="4" npar="4" stride="5880"
         trackcrcs="11111111 22222222 33333333"
         toc="0:15000:30000:45000"/>
</ctdb>"#;

    fn toc_two_tracks() -> Toc {
        // 音频区 700 帧：Track1 300 帧 + Track2 400 帧（PCM 约 1.6 MB，可接受）。
        Toc::from_starts(&[0, 300], 700).unwrap()
    }

    fn toc_with_trailing_data() -> Toc {
        Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
                (30_000, TrackKind::Data, None),
            ],
            40_000,
        )
        .unwrap()
        .with_audio_leadout_override(18_600)
        .unwrap()
    }

    /// 构造 toc_two_tracks 对应的整盘 PCM（确定性的非静音数据）。
    fn two_track_image() -> Vec<u8> {
        (0..700u32 * 588)
            .flat_map(|pair| {
                let value = pair.wrapping_mul(2_654_435_761).wrapping_add(7);
                value.to_le_bytes()
            })
            .collect()
    }

    fn mock_client(mock: Arc<MockTransport>, clock: Arc<TestClock>) -> CtdbClient {
        CtdbClient::with_parts(
            mock,
            "Blushift-test/0.1 (https://example.test)",
            Duration::from_secs(60),
            clock,
        )
    }

    #[test]
    fn toc_string_for_pure_audio_disc() {
        let toc = Toc::from_starts(&[0, 15_000, 45_000], 67_500).unwrap();
        assert_eq!(
            ctdb_toc_string(&toc).as_deref(),
            Some("0:15000:45000:67500")
        );
    }

    #[test]
    fn toc_string_includes_trailing_data_track_and_uses_disc_leadout() {
        let toc = toc_with_trailing_data();
        // 音频区 lead-out = 数据轨 start(30000) - 11400 = 18600（音频镜像/CRC 用）。
        assert_eq!(toc.audio_leadout_lba(), Some(18_600));
        // CUETools CDImageLayout.ToString()：全部轨道 + 整盘 lead-out。
        assert_eq!(
            ctdb_toc_string(&toc).as_deref(),
            Some("0:15000:-30000:40000")
        );
        // 从数据库 toc 反推音频长度 = 18600（尾部数据轨扣 session gap）。
        assert_eq!(
            parse_ctdb_toc_audio_frames("0:15000:-30000:40000"),
            Some(18_600)
        );
    }

    #[test]
    fn parse_ctdb_toc_audio_frames_handles_cd_extra_and_pregap_variants() {
        // 纯音频：lead-out - first start。
        assert_eq!(
            parse_ctdb_toc_audio_frames("0:15000:45000:67500"),
            Some(67_500)
        );
        // CD-Extra：尾部数据轨 start=30000 → 音频 lead-out=18600。
        assert_eq!(
            parse_ctdb_toc_audio_frames("0:15000:-30000:40000"),
            Some(18_600)
        );
        // 跨 pregap：Track 01 起点 150（HTOA 型 pressing）但音频长度相同 → 仍匹配。
        assert_eq!(
            parse_ctdb_toc_audio_frames("150:15150:-30150:40150"),
            Some(18_600)
        );
        // 数据轨在开头（PlayStation 型）："-0" 仍按数据轨处理，首音频在 10000。
        assert_eq!(parse_ctdb_toc_audio_frames("-0:10000:20000"), Some(10_000));
        // 非法输入：过短/非数字/非严格递增/负 lead-out/session gap 不足。
        for invalid in [
            "",
            "0",
            "0:0:1000",
            "0:1000:-500",
            "0:1000:500",
            "0:abc:1000",
            "0:1000:-900",
            "-1000:-500:0",
        ] {
            assert_eq!(parse_ctdb_toc_audio_frames(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn toc_string_prefixes_interior_data_track_with_dash() {
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (30_000, TrackKind::Data, None),
                (60_000, TrackKind::Audio, None),
            ],
            90_000,
        )
        .unwrap();
        assert_eq!(
            ctdb_toc_string(&toc).as_deref(),
            Some("0:-30000:60000:90000")
        );
    }

    #[test]
    fn toc_string_is_none_when_audio_region_is_invalid() {
        // Major ③ 连带：防拷盘/短间距尾部数据轨使 audio_leadout_lba 返回 None，
        // 不能生成伪造的 CTDB toc（旧实现会给出 "...:50001" 的 1 帧假末轨）。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (51_000, TrackKind::Data, None),
            ],
            80_000,
        )
        .unwrap();
        assert_eq!(toc.audio_leadout_lba(), None);
        assert_eq!(ctdb_toc_string(&toc), None);
    }

    #[test]
    fn toc_string_is_none_without_audio_tracks() {
        let toc = Toc::from_layout(&[(0, TrackKind::Data, None)], 10_000).unwrap();
        assert_eq!(ctdb_toc_string(&toc), None);
    }

    #[test]
    fn ambiguous_trailing_data_toc_is_queryable_but_cannot_verify_pcm() {
        let toc = Toc::from_layout(
            &[(0, TrackKind::Audio, None), (15_000, TrackKind::Data, None)],
            20_000,
        )
        .unwrap();
        assert_eq!(ctdb_toc_string(&toc).as_deref(), Some("0:-15000:20000"));
        assert_eq!(ctdb_image_length_bytes(&toc), None);
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new());
        let CtdbVerdict::Unavailable { message } = client.verify(&toc, &[]) else {
            panic!("音频边界未确认，CTDB 校验必须拒绝");
        };
        assert!(message.contains("会话边界证据"), "{message}");
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn lookup_and_verify_share_unified_message_for_unqueryable_toc() {
        // Nit（R33）：lookup 不能固定提示「TOC 没有音频轨」——R28 后 ctdb_toc_string
        // 还会因音频区非法（audio_leadout_lba() == None）返回 None；两个入口统一。
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new());

        // 无音频轨（纯数据盘）。
        let data_only = Toc::from_layout(&[(0, TrackKind::Data, None)], 10_000).unwrap();
        let CtdbLookup::Malformed { message } = client.lookup(&data_only) else {
            panic!("无音频轨 lookup 必须是 Malformed");
        };
        assert!(message.contains("TOC 没有音频轨或音频区无法确定"), "{message}");
        assert!(message.contains("无法查询 CTDB"), "{message}");

        // 防拷盘/短间距尾部数据轨：audio(0)/audio(50_000)/data(51_000)。
        let invalid_region = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (51_000, TrackKind::Data, None),
            ],
            80_000,
        )
        .unwrap();
        assert_eq!(invalid_region.audio_leadout_lba(), None);
        let CtdbLookup::Malformed {
            message: region_lookup_message,
        } = client.lookup(&invalid_region)
        else {
            panic!("音频区非法 lookup 必须是 Malformed");
        };
        assert_eq!(
            region_lookup_message, message,
            "无音频轨与音频区非法必须共用统一文案"
        );
        let CtdbVerdict::Unavailable {
            message: verify_message,
        } = client.verify(&invalid_region, &[])
        else {
            panic!("音频区非法 verify 必须是 Unavailable");
        };
        assert_eq!(verify_message, TOC_UNQUERYABLE_MESSAGE);
        assert!(
            region_lookup_message.starts_with(&verify_message),
            "lookup 文案必须以 verify 的统一提示开头：{region_lookup_message}"
        );
        // 两条路径都在生成 toc 串时就返回，均不得发出网络请求。
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn lookup_url_contains_required_parameters() {
        let url = lookup_url("0:15000:45000:67500");
        assert_eq!(
            url,
            "http://db.cuetools.net/lookup2.php?version=3&ctdb=1&fuzzy=0&metadata=none&toc=0:15000:45000:67500"
        );
    }

    #[test]
    fn parse_ctdb_xml_maps_entry_attributes() {
        let response = parse_ctdb_response(CTDB_XML.as_bytes()).unwrap();
        assert_eq!(response.status.as_deref(), Some("stable"));
        assert_eq!(response.npar, Some(8));
        assert_eq!(response.entries.len(), 2);

        let entry = &response.entries[0];
        assert_eq!(entry.id, Some(12_345));
        assert_eq!(entry.crc32, Some(0xA1B2_C3D4));
        assert_eq!(entry.confidence, Some(12));
        assert_eq!(entry.npar, Some(8));
        assert_eq!(entry.stride, Some(5_880));
        assert_eq!(
            entry.hasparity.as_deref(),
            Some("http://db.cuetools.net/parity/12345.bin")
        );
        assert_eq!(entry.syndrome.as_deref(), Some("AAECAwQFBgcICQoLDA0ODw=="));
        assert_eq!(entry.trackcrcs, vec![0xDEAD_BEEF, 0x0BAD_F00D, 0x1234_5678]);
        assert_eq!(entry.toc.as_deref(), Some("0:15000:30000:45000"));
        assert_eq!(entry.candidate_strides(), vec![11_760]);
    }

    #[test]
    fn parse_ctdb_xml_handles_entities_and_single_quotes() {
        let xml = r#"<ctdb status='parity needed' message='conf &amp; ok'><entry crc32='00000001' toc='0:1:2'/></ctdb>"#;
        let response = parse_ctdb_response(xml.as_bytes()).unwrap();
        assert_eq!(response.status.as_deref(), Some("parity needed"));
        assert_eq!(response.message.as_deref(), Some("conf & ok"));
        assert_eq!(response.entries[0].crc32, Some(1));
    }

    #[test]
    fn parse_ctdb_response_rejects_non_ctdb_bodies() {
        assert!(parse_ctdb_response(b"<html>error</html>").is_err());
        assert!(parse_ctdb_response(b"").is_err());
        assert!(parse_ctdb_response(&[0xFF, 0xFE, 0x00]).is_err());
        // status 含 error → 解析失败（数据库访问错误，不是「未收录」）。
        let error = r#"<ctdb status="database access error" message="boom"/>"#;
        let error = parse_ctdb_response(error.as_bytes()).unwrap_err();
        assert!(error.to_string().contains("database access error"));
    }

    #[test]
    fn parse_ctdb_xml_skips_comments_cdata_and_inherits_root_npar() {
        let xml = r#"<ctdb status="stable" npar="16">
  <!-- <entry crc32="DEADBEEF" toc="0:1" npar="4"/> -->
  <metadata><![CDATA[<entry crc32="BADBAD" toc="0:2"/>]]></metadata>
  <entry crc32="00112233" stride="5880"/>
</ctdb>"#;
        let response = parse_ctdb_response(xml.as_bytes()).unwrap();
        assert_eq!(response.entries.len(), 1, "注释/CDATA 内的 entry 必须忽略");
        assert_eq!(response.entries[0].crc32, Some(0x0011_2233));
        assert_eq!(
            response.entries[0].npar,
            Some(16),
            "entry 缺失 npar 继承根元素"
        );
        assert_eq!(response.npar, Some(16));
    }

    #[test]
    fn parse_ctdb_xml_defaults_missing_entry_npar_to_eight() {
        let xml = r#"<ctdb status="stable"><entry crc32="00112233" toc="0:1"/></ctdb>"#;
        let response = parse_ctdb_response(xml.as_bytes()).unwrap();
        assert_eq!(response.entries[0].npar, Some(8));
    }

    #[test]
    fn parse_ctdb_skips_entries_without_toc_or_crc_and_rejects_bad_hex() {
        let xml = r#"<ctdb><entry confidence="1"/><entry crc32="zz" toc="0:1"/></ctdb>"#;
        assert!(parse_ctdb_response(xml.as_bytes()).is_err());
    }

    #[test]
    fn local_track_crcs_uses_ctdb_guard_band_trims() {
        let toc = toc_two_tracks();
        let image = two_track_image();
        let stride = CTDB_DEFAULT_STRIDE_SAMPLES;
        let crcs = local_track_crcs(&toc, &image, stride).unwrap();
        assert_eq!(crcs.len(), 2);
        let prefix = stride as usize * 2;
        let total_symbols = image.len() / 2;
        let suffix = (stride as usize + total_symbols % stride as usize) * 2;
        // 首轨只裁 leading；末轨只裁 trailing；中间轨（此处无）不裁。
        assert_eq!(crcs[0], eac_crc32(&image[prefix..300 * 2352]));
        assert_eq!(crcs[1], eac_crc32(&image[300 * 2352..700 * 2352 - suffix]));
        // 单轨盘：双端裁剪 == CTDBID（C1 的核心断言）。
        let single_toc = Toc::from_starts(&[0], 700).unwrap();
        let single = local_track_crcs(&single_toc, &image, stride).unwrap();
        assert_eq!(single, vec![ctdb_crc32(&image, stride).unwrap()]);
        // 镜像过短 / 奇数字节 / stride 0 → None（不 panic）。
        assert_eq!(local_track_crcs(&toc, &image[..1000], stride), None);
        let odd = image.len() - 1;
        assert_eq!(local_track_crcs(&toc, &image[..odd], stride), None);
        assert_eq!(local_track_crcs(&toc, &image, 0), None);
        // 轨道比保护带还短 → None（fail closed）。
        let one_frame_toc = Toc::from_starts(&[0], 1).unwrap();
        let one_frame = vec![7u8; BYTES_PER_SECTOR as usize];
        assert_eq!(local_track_crcs(&one_frame_toc, &one_frame, stride), None);
        // 恰好裁成空切片（单轨 1 帧，stride=588 → prefix=suffix=1176 B）→ 0。
        let tiny = vec![0x5Au8; BYTES_PER_SECTOR as usize];
        assert_eq!(local_track_crcs(&one_frame_toc, &tiny, 588), Some(vec![0]));
    }

    #[test]
    fn local_track_crcs_follow_contiguous_audio_tracks_of_mixed_mode() {
        let stride = CTDB_DEFAULT_STRIDE_SAMPLES;
        let image = two_track_image();
        let data_first = Toc::from_layout(
            &[
                (0, TrackKind::Data, None),
                (150, TrackKind::Audio, None),
                (450, TrackKind::Audio, None),
            ],
            850,
        )
        .unwrap();
        let interleaved = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (300, TrackKind::Data, None),
                (450, TrackKind::Audio, None),
            ],
            850,
        )
        .unwrap();
        let audio_crcs = local_track_crcs(&toc_two_tracks(), &image, stride).unwrap();
        assert_eq!(
            local_track_crcs(&data_first, &image, stride).as_deref(),
            Some(audio_crcs.as_slice())
        );
        assert_eq!(local_track_crcs(&interleaved, &image, stride), None);
        let data_placeholder = [&[0], audio_crcs.as_slice()].concat();
        assert!(check_track_crcs(&data_placeholder, Some(&audio_crcs)).is_err());
        assert!(check_track_crcs(&[0, 42], Some(&[0, 42])).is_ok());
    }

    // ------------------------------------------------------------------
    // 客户端 verify（MockTransport，零网络）
    // ------------------------------------------------------------------

    fn verified_xml(image: &[u8], stride_xml: u32, confidence: u32) -> String {
        let ctdb_id = ctdb_crc32(image, stride_xml * 2).unwrap();
        let track_crcs = local_track_crcs(&toc_two_tracks(), image, stride_xml * 2).unwrap();
        let track_crcs_hex: Vec<String> =
            track_crcs.iter().map(|crc| format!("{crc:08X}")).collect();
        format!(
            r#"<ctdb status="stable" npar="8"><entry id="1" crc32="{ctdb_id:08X}" confidence="{confidence}" npar="8" stride="{stride_xml}" hasparity="http://x/parity.bin" trackcrcs="{}" toc="{}"/></ctdb>"#,
            track_crcs_hex.join(" "),
            ctdb_toc_string(&toc_two_tracks()).unwrap()
        )
    }

    #[test]
    fn verify_returns_verified_when_ctdbid_matches() {
        let image = two_track_image();
        let xml = verified_xml(&image, 5_880, 12);
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = mock_client(mock.clone(), TestClock::new());

        let verdict = client.verify(&toc_two_tracks(), &image);
        let CtdbVerdict::Verified(verified) = &verdict else {
            panic!("应 verified：{verdict:?}");
        };
        assert_eq!(verified.confidence, 12);
        assert_eq!(verified.entry_index, 0);
        assert_eq!(verified.stride, 11_760);
        assert!(verified.has_parity);
        assert_eq!(verified.track_crcs_checked, 2);
        assert_eq!(verified.track_crc_mismatches, 0);
        assert!(verified.toc_matches);
        assert!(verdict.to_string().contains("verified OK"));

        // 第二次 verify 走缓存，不再请求。
        assert!(client.verify(&toc_two_tracks(), &image).is_verified());
        assert_eq!(mock.request_count(), 1);
        assert_eq!(
            mock.request_urls()[0],
            lookup_url(&ctdb_toc_string(&toc_two_tracks()).unwrap())
        );
    }

    #[test]
    fn verify_reports_mismatch_for_wrong_image() {
        let image = two_track_image();
        let mut other = image.clone();
        // 翻转中间若干 sample，CTDBID 必然变化。
        for byte in &mut other[500_000..500_100] {
            *byte ^= 0xFF;
        }
        let xml = verified_xml(&image, 5_880, 9);
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = mock_client(mock.clone(), TestClock::new());

        let verdict = client.verify(&toc_two_tracks(), &other);
        match verdict {
            CtdbVerdict::Mismatch {
                expected,
                actual,
                confidence,
            } => {
                assert_eq!(confidence, 9);
                assert_ne!(expected, actual);
            }
            other => panic!("应 mismatch：{other:?}"),
        }
    }

    #[test]
    fn verify_reports_highest_confidence_mismatch_entry() {
        let image = two_track_image();
        // 两个 entry 都不匹配；高 confidence 的在后面，Mismatch 必须报它。
        let xml = r#"<ctdb status="stable">
  <entry crc32="11111111" confidence="3" stride="5880" toc="0:15000:30000:45000"/>
  <entry crc32="22222222" confidence="9" stride="5880" toc="0:15000:30000:45000"/>
</ctdb>"#;
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = mock_client(mock.clone(), TestClock::new());
        match client.verify(&toc_two_tracks(), &image) {
            CtdbVerdict::Mismatch {
                expected,
                confidence,
                ..
            } => {
                assert_eq!(expected, 0x2222_2222);
                assert_eq!(confidence, 9);
            }
            other => panic!("应 mismatch：{other:?}"),
        }
    }

    #[test]
    fn verify_returns_unknown_when_database_has_no_entry() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), r#"<ctdb status="stable"/>"#);
        let client = mock_client(mock.clone(), TestClock::new());
        assert_eq!(
            client.verify(&toc_two_tracks(), &two_track_image()),
            CtdbVerdict::Unknown
        );
        // 未收录结果被缓存。
        assert_eq!(
            client.verify(&toc_two_tracks(), &two_track_image()),
            CtdbVerdict::Unknown
        );
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn verify_returns_unavailable_on_network_error() {
        let mock = Arc::new(MockTransport::new());
        mock.push_error("offline");
        let client = mock_client(mock.clone(), TestClock::new());
        assert!(matches!(
            client.verify(&toc_two_tracks(), &two_track_image()),
            CtdbVerdict::Unavailable { .. }
        ));
    }

    #[test]
    fn verify_does_not_panic_on_unaligned_image() {
        let mock = Arc::new(MockTransport::new());
        let xml = verified_xml(&two_track_image(), 5_880, 1);
        mock.push_bytes(Some("text/xml"), xml);
        let client = mock_client(mock.clone(), TestClock::new());
        let mut unaligned = two_track_image();
        unaligned.push(0);
        // 4 字节不对齐 → ctdb_crc32 返回错误 → 当作 mismatch/unavailable，不 panic。
        let verdict = client.verify(&toc_two_tracks(), &unaligned);
        assert!(!verdict.is_verified());
    }

    #[test]
    fn verify_supports_xml_stride_interpreted_as_samples() {
        // 若服务器 stride 已是 sample 数（11760），candidate_strides 仍应命中。
        let image = two_track_image();
        let ctdb_id = ctdb_crc32(&image, 11_760).unwrap();
        let xml = format!(
            r#"<ctdb status="stable"><entry crc32="{ctdb_id:08X}" confidence="3" stride="11760" toc="x"/></ctdb>"#
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = mock_client(mock.clone(), TestClock::new());
        let verdict = client.verify(&toc_two_tracks(), &image);
        let CtdbVerdict::Verified(verified) = verdict else {
            panic!("两种 stride 解读都应命中");
        };
        assert_eq!(verified.stride, 11_760);
        assert_eq!(verified.track_crcs_checked, 0);
    }

    #[test]
    fn verify_falls_back_to_stale_database_cache_when_offline() {
        let image = two_track_image();
        let xml = verified_xml(&image, 5_880, 9);
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let clock = TestClock::new();
        let client = mock_client(mock.clone(), clock.clone());
        assert!(client.verify(&toc_two_tracks(), &image).is_verified());

        // 数据库缓存过期（TTL 60s → 2h），网络失败 → 回退过期库数据校验本地镜像。
        clock.advance(Duration::from_secs(2 * 3600));
        mock.push_timeout("offline");
        let gate = crate::cd::online::http::HttpGate::never();
        let (verdict, stale_age) = client.verify_with(&toc_two_tracks(), &image, &gate);
        assert!(verdict.is_verified(), "应回退过期 CTDB 库结果：{verdict:?}");
        let age = stale_age.expect("回退过期缓存必须报告缓存年龄");
        assert!(age >= Duration::from_secs(2 * 3600), "{age:?}");
    }

    #[test]
    fn lookup_aborts_without_request_when_gate_cancelled() {
        let mock = Arc::new(MockTransport::new());
        let client = mock_client(mock.clone(), TestClock::new());
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let check = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        let gate = crate::cd::online::http::HttpGate::from_cancel(&check);
        let (outcome, stale_age) = client.lookup_with(&toc_two_tracks(), &gate);
        assert!(matches!(outcome, CtdbLookup::Network { .. }), "{outcome:?}");
        assert!(stale_age.is_none());
        assert_eq!(mock.request_count(), 0, "取消后不得发请求");
    }

    #[test]
    fn lookup_rejects_oversized_response_with_stable_code() {
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(
            Some("text/xml"),
            vec![b'<'; crate::cd::online::http::MAX_JSON_RESPONSE_BYTES + 1],
        );
        let client = mock_client(mock.clone(), TestClock::new());
        let outcome = client.lookup(&toc_two_tracks());
        let CtdbLookup::Malformed { message } = outcome else {
            panic!("超大响应必须判为 Malformed：{outcome:?}");
        };
        assert!(
            message.contains("[CD_ONLINE_RESPONSE_TOO_LARGE]"),
            "必须带稳定错误码：{message}"
        );
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    #[ignore = "真实网络测试：需要 BLUSHIFT_ONLINE_TEST=1 且显式 --ignored"]
    fn live_ctdb_lookup_is_env_gated() {
        // 真实网络测试：默认 #[ignore]；BLUSHIFT_ONLINE_TEST=1 时显式运行。
        if std::env::var("BLUSHIFT_ONLINE_TEST").as_deref() != Ok("1") {
            return;
        }
        let transport: SharedTransport = Arc::new(crate::cd::online::http::UreqTransport::new());
        let client = CtdbClient::new(transport);
        // whipper ladyhawke 夹具 TOC（12 音频轨 + 尾部数据轨）。
        let starts = [
            0u32, 15_537, 31_691, 50_866, 66_466, 81_202, 99_409, 115_920, 133_093, 149_847,
            161_560, 177_682,
        ];
        let mut layout: Vec<(u32, TrackKind, Option<u32>)> = starts
            .iter()
            .map(|start| (*start, TrackKind::Audio, None))
            .collect();
        layout.push((207_106, TrackKind::Data, None));
        let toc = Toc::from_layout(&layout, 210_385).unwrap();
        let outcome = client.lookup(&toc);
        match outcome {
            CtdbLookup::Found(response) => {
                assert_eq!(response.entries.len(), 1, "紧凑测试只断言至少解析出 entry");
                assert!(response.entries[0].crc32.is_some());
            }
            // 网络不可用/未收录都不算失败（live 冒烟测试）。
            CtdbLookup::NotFound | CtdbLookup::Network { .. } | CtdbLookup::Server { .. } => {}
            CtdbLookup::Malformed { .. } => panic!("CTDB 返回无法解析的响应"),
        }
    }
}

/// R99：parity 下载 / 云端纠错编排单测（全部离线；MockTransport 模拟 Range/状态码）。
#[cfg(test)]
mod repair_tests {
    use super::*;
    use crate::cd::online::clock::TestClock;
    use crate::cd::online::http::{HttpGate, HttpResponse, MockTransport, REDIRECT_REJECTED_CODE};
    use crate::cd::repair::{self, DEFAULT_STRIDE_SYMBOLS, ImageLayout, local_syndrome};
    use crate::cd::toc::{Toc, TrackKind};
    use base64::Engine as _;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn test_client(mock: Arc<MockTransport>) -> CtdbClient {
        CtdbClient::with_parts(
            mock,
            "Blushift-test/0.1 (https://example.test)",
            Duration::from_secs(60),
            TestClock::new(),
        )
    }

    fn fail_if_cancelled() -> bool {
        false
    }

    fn ignore_cancel() -> bool {
        false
    }

    /// 确定性 PRNG 合成镜像（不含任何真实音乐/版权数据）。
    fn prng_image(total_symbols: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        let mut pcm = Vec::with_capacity(total_symbols * 2);
        for _ in 0..total_symbols {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let value = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u16;
            pcm.extend_from_slice(&value.to_le_bytes());
        }
        pcm
    }

    fn syndrome_base64(values: &[u16]) -> String {
        let mut bytes = Vec::with_capacity(values.len() * 2);
        for value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn sample_toc(frames: u32) -> Toc {
        Toc::from_starts(&[0], frames).expect("TOC")
    }

    fn parity_body_for(image: &[u8], layout: &ImageLayout, npar: u32) -> Vec<u8> {
        local_syndrome(image, layout, npar, &fail_if_cancelled)
            .expect("合成 parity")
            .to_parity_bytes()
    }

    fn xml_with_entry(
        crc32: u32,
        confidence: u32,
        npar: u32,
        track_crcs: &[u32],
        syndrome_b64: &str,
        toc_string: &str,
    ) -> String {
        let track_crcs_hex: Vec<String> =
            track_crcs.iter().map(|crc| format!("{crc:08X}")).collect();
        format!(
            r#"<ctdb status="stable"><entry id="99" crc32="{crc32:08X}" confidence="{confidence}" npar="{npar}" stride="5880" hasparity="http://p.cuetools.net/99" syndrome="{syndrome_b64}" trackcrcs="{}" toc="{toc_string}"/></ctdb>"#,
            track_crcs_hex.join(" ")
        )
    }

    // ---- hasparity URL 解析/白名单 ----

    #[test]
    fn parity_url_respects_host_allowlist_and_http_only() {
        assert_eq!(
            resolve_parity_url("/1234").unwrap(),
            "http://db.cuetools.net/1234"
        );
        // 重复 '/' 归一化（只处理路径，不碰 scheme://）。
        assert_eq!(
            resolve_parity_url("//1234").unwrap(),
            "http://db.cuetools.net/1234"
        );
        assert_eq!(
            resolve_parity_url("/parity//1234").unwrap(),
            "http://db.cuetools.net/parity/1234"
        );
        assert_eq!(
            resolve_parity_url("http://p.cuetools.net/168724").unwrap(),
            "http://p.cuetools.net/168724"
        );
        assert_eq!(
            resolve_parity_url("http://DB.cuetools.net/parity/1.bin").unwrap(),
            "http://DB.cuetools.net/parity/1.bin"
        );
        for raw in [
            "",
            "   ",
            "/",
            "https://p.cuetools.net/1",
            "http://evil.example/1",
            "http://p.cuetools.net.evil.example/1",
            "http://user:pw@p.cuetools.net/1",
            "ftp://p.cuetools.net/1",
        ] {
            let error = resolve_parity_url(raw).unwrap_err();
            assert_eq!(
                error.code,
                if raw.trim().is_empty() {
                    repair::CODE_NO_PARITY
                } else {
                    repair::CODE_PARITY_INVALID
                },
                "raw={raw:?}"
            );
        }
    }

    fn parity_entry(npar: u32, syndrome_b64: &str) -> CtdbEntry {
        CtdbEntry {
            id: Some(99),
            crc32: Some(0xAABB_CCDD),
            confidence: Some(5),
            npar: Some(npar),
            stride: Some(5_880),
            hasparity: Some("http://p.cuetools.net/99".to_string()),
            parity: None,
            syndrome: Some(syndrome_b64.to_string()),
            trackcrcs: Vec::new(),
            toc: Some("0:30".to_string()),
        }
    }

    #[test]
    fn entry_helpers_decode_syndrome_and_repair_capability() {
        let entry = parity_entry(4, &syndrome_base64(&[1, 2, 3, 4]));
        assert_eq!(entry.stride_symbols(), Some(11_760));
        assert_eq!(entry.syndrome_values().unwrap(), Some(vec![1, 2, 3, 4]));
        assert!(entry.repair_ready());
        assert_eq!(entry.repair_capable_npar(), Some(4));
        let odd = parity_entry(4, "AAECAwQFBgcICQoLDA0ODw=="); // 16 字节 ≠ npar=4
        assert!(odd.syndrome_values().is_err(), "长度不符不得静默为 None");
        let mut eight = odd.clone();
        eight.npar = Some(8);
        assert!(eight.syndrome_values().is_ok());
        assert!(!parity_entry(3, &syndrome_base64(&[1, 2, 3])).repair_ready());
        // npar > 16：可用级别钳制到 16，syndrome 只提供 16 个值。
        let mut big = parity_entry(32, &syndrome_base64(&[1; 16]));
        assert_eq!(big.repair_capable_npar(), Some(16));
        assert_eq!(big.syndrome_values().unwrap().unwrap().len(), 16);
        // malformed base64 不再是 None。
        big.syndrome = Some("!!!not-base64!!!".to_string());
        assert!(big.syndrome_values().is_err());
        assert!(parity_entry(0, "").repair_capable_npar().is_none());
    }

    #[test]
    fn syndrome_base64_ignores_ascii_whitespace() {
        let b64 = syndrome_base64(&[1, 2, 3, 4]);
        let noisy = format!("{}\r\n{}\t{}", &b64[..4], &b64[4..8], &b64[8..]);
        let entry = parity_entry(4, &noisy);
        assert_eq!(entry.syndrome_values().unwrap(), Some(vec![1, 2, 3, 4]));
    }

    #[test]
    fn candidate_strides_do_not_include_half_stride() {
        let entry = parity_entry(8, "");
        assert_eq!(entry.stride_symbols(), Some(11_760));
        assert_eq!(entry.candidate_strides(), vec![11_760]);
        assert!(!entry.candidate_strides().contains(&5_880));
        // XML stride 已是 sample 数（11760）：保留 23520 + 默认 11760。
        let samples_entry = CtdbEntry {
            stride: Some(11_760),
            ..entry
        };
        assert_eq!(samples_entry.candidate_strides(), vec![23_520, 11_760]);
        // 缺失/非法 stride 只回退默认值。
        let missing = CtdbEntry {
            stride: None,
            ..samples_entry
        };
        assert_eq!(missing.candidate_strides(), vec![11_760]);
    }

    // ---- parity 下载：Range/大小/校验/重试/取消 ----

    #[test]
    fn fetch_parity_downloads_prefix_with_range_and_validates_layout() {
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let npar = 4u32;
        let expected = (npar as usize) * (stride as usize) * 2;
        let mut body = vec![0u8; expected];
        let syndrome = [0x1122u16, 0x3344, 0x5566, 0x7788];
        for (index, value) in syndrome.iter().enumerate() {
            body[index * stride as usize * 2..index * stride as usize * 2 + 2]
                .copy_from_slice(&value.to_le_bytes());
        }
        let entry = parity_entry(npar, &syndrome_base64(&syndrome));
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            body,
        ));
        let client = test_client(mock.clone());
        let gate = HttpGate::never();
        let downloaded = client.fetch_parity_with(&entry, npar, &gate).unwrap();
        assert_eq!(downloaded.npar, npar);
        assert_eq!(downloaded.http_status, 206);
        assert_eq!(downloaded.downloaded_bytes, expected);
        assert_eq!(downloaded.url, "http://p.cuetools.net/99");
        assert_eq!(downloaded.matrix.column_zero(), syndrome.to_vec());
        assert_eq!(mock.request_count(), 1);
        let request = &mock.requests()[0];
        let expected_range = format!("bytes=0-{}", expected - 1);
        assert_eq!(
            request
                .headers
                .iter()
                .find(|(name, _)| name == "Range")
                .map(|(_, value)| value.as_str()),
            Some(expected_range.as_str())
        );
    }

    #[test]
    fn fetch_parity_accepts_full_200_response_and_takes_prefix() {
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let entry = parity_entry(8, &syndrome_base64(&[1, 2]));
        // entry npar=8：整文件 8×S×2；请求 npar=4 前缀。
        let mut full_body = vec![0u8; 8 * stride as usize * 2];
        for (index, value) in [1u16, 2].iter().enumerate() {
            full_body[index * stride as usize * 2..index * stride as usize * 2 + 2]
                .copy_from_slice(&value.to_le_bytes());
        }
        let entry = CtdbEntry {
            syndrome: None,
            ..entry
        };
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            200,
            Some("application/octet-stream"),
            full_body,
        ));
        let client = test_client(mock.clone());
        let downloaded = client
            .fetch_parity_with(&entry, 4, &HttpGate::never())
            .unwrap();
        assert_eq!(downloaded.http_status, 200);
        assert_eq!(downloaded.downloaded_bytes, 4 * stride as usize * 2);
    }

    #[test]
    fn fetch_parity_rejects_truncated_tampered_and_missing() {
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let syndrome = [7u16, 8, 9, 10];
        let entry = parity_entry(4, &syndrome_base64(&syndrome));
        let expected = 4 * stride as usize * 2;

        // 截断（长度不符）。
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            vec![0u8; expected - 2],
        ));
        let client = test_client(mock.clone());
        let error = client
            .fetch_parity_with(&entry, 4, &HttpGate::never())
            .unwrap_err();
        assert_eq!(error.code, repair::CODE_PARITY_INVALID, "{error}");

        // 下载内容被篡改（首列与 XML syndrome 不一致）。
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            vec![0u8; expected],
        ));
        let client = test_client(mock.clone());
        let error = client
            .fetch_parity_with(&entry, 4, &HttpGate::never())
            .unwrap_err();
        assert_eq!(error.code, repair::CODE_PARITY_INVALID, "{error}");

        // 404 → 「无 parity」（不是下载/布局错误；调用方据此不再重试其他级别）。
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let client = test_client(mock.clone());
        let error = client
            .fetch_parity_with(&entry, 4, &HttpGate::never())
            .unwrap_err();
        assert_eq!(error.code, repair::CODE_NO_PARITY, "{error}");

        // 传输超时（重试耗尽）→ 下载失败，绝不返回空/伪造 parity。
        let mock = Arc::new(MockTransport::new());
        mock.push_timeout("offline");
        let client = test_client(mock.clone());
        let error = client
            .fetch_parity_with(&entry, 4, &HttpGate::never())
            .unwrap_err();
        assert_eq!(error.code, repair::CODE_DOWNLOAD_FAILED, "{error}");
    }

    #[test]
    fn fetch_parity_rejects_short_200_and_malformed_syndrome() {
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let syndrome = [7u16, 8, 9, 10];
        let entry = parity_entry(4, &syndrome_base64(&syndrome));
        let expected = 4 * stride as usize * 2;

        // 200 但 body 短于请求前缀 → 布局错误。
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            200,
            Some("application/octet-stream"),
            vec![0u8; expected - 2],
        ));
        let client = test_client(mock.clone());
        let error = client
            .fetch_parity_with(&entry, 4, &HttpGate::never())
            .unwrap_err();
        assert_eq!(error.code, repair::CODE_PARITY_INVALID, "{error}");

        // malformed syndrome：联网前就失败（绝不「无校验」接受下载内容）。
        let mut bad = parity_entry(4, "");
        bad.syndrome = Some("!!!not-base64!!!".to_string());
        let mock = Arc::new(MockTransport::new());
        let client = test_client(mock.clone());
        let error = client
            .fetch_parity_with(&bad, 4, &HttpGate::never())
            .unwrap_err();
        assert_eq!(error.code, repair::CODE_PARITY_INVALID, "{error}");
        assert_eq!(mock.request_count(), 0, "syndrome 非法必须在联网前失败");

        // 不允许请求 > entry 可用级别。
        let mock = Arc::new(MockTransport::new());
        let client = test_client(mock.clone());
        let error = client
            .fetch_parity_with(&parity_entry(4, ""), 8, &HttpGate::never())
            .unwrap_err();
        assert_eq!(error.code, repair::CODE_PARITY_INVALID, "{error}");
        assert_eq!(mock.request_count(), 0);
    }

    #[test]
    fn fetch_parity_clamps_entry_npar_above_max_and_accepts_long_200() {
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let values: Vec<u16> = (1..=16).collect();
        // entry 声明 20 级（> MAX_NPAR）：可用级别钳制 16，syndrome 只有 16 个值。
        let entry = parity_entry(20, &syndrome_base64(&values));
        assert_eq!(entry.repair_capable_npar(), Some(16));
        // 200 返回 20 级整文件（< 512 KiB 上限）→ 取前 4 级前缀。
        let mut body = vec![0u8; 20 * stride as usize * 2];
        for (index, value) in values[..4].iter().enumerate() {
            body[index * stride as usize * 2..index * stride as usize * 2 + 2]
                .copy_from_slice(&value.to_le_bytes());
        }
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            200,
            Some("application/octet-stream"),
            body,
        ));
        let client = test_client(mock.clone());
        let downloaded = client
            .fetch_parity_with(&entry, 4, &HttpGate::never())
            .unwrap();
        assert_eq!(downloaded.http_status, 200);
        assert_eq!(downloaded.npar, 4);
        assert_eq!(downloaded.downloaded_bytes, 4 * stride as usize * 2);
        assert_eq!(downloaded.matrix.column_zero(), values[..4].to_vec());

        // 请求 16 级（= 钳制后的 entry 级别）也允许。
        let mut full = vec![0u8; 16 * stride as usize * 2];
        for (index, value) in values.iter().enumerate() {
            full[index * stride as usize * 2..index * stride as usize * 2 + 2]
                .copy_from_slice(&value.to_le_bytes());
        }
        let mock = Arc::new(MockTransport::new());
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            full,
        ));
        let client = test_client(mock.clone());
        let downloaded = client
            .fetch_parity_with(&entry, 16, &HttpGate::never())
            .unwrap();
        assert_eq!(downloaded.npar, 16);
        assert_eq!(downloaded.matrix.column_zero(), values);
    }

    #[test]
    fn fetch_parity_cancel_and_budget_abort_without_request() {
        let entry = parity_entry(4, &syndrome_base64(&[1, 2, 3, 4]));
        let mock = Arc::new(MockTransport::new());
        let client = test_client(mock.clone());
        // 取消闭包恒真。
        let cancelled = || true;
        let gate = HttpGate::from_cancel(&cancelled);
        let error = client.fetch_parity_with(&entry, 4, &gate).unwrap_err();
        assert_eq!(error.code, repair::CODE_CANCELLED);
        assert_eq!(mock.request_count(), 0, "取消后不得发请求");
        // 截止时刻已过（预算耗尽）。
        let gate = HttpGate::new(
            &ignore_cancel,
            Some(Instant::now() - Duration::from_secs(1)),
        );
        let error = client.fetch_parity_with(&entry, 4, &gate).unwrap_err();
        assert_eq!(error.code, repair::CODE_CANCELLED);
        assert_eq!(mock.request_count(), 0, "预算耗尽后不得发请求");
    }

    // ---- repair 编排门禁/全链路 ----

    fn base_options() -> CtdbRepairOptions {
        CtdbRepairOptions {
            enabled: true,
            confirmed: true,
            offset_verified: true,
            read_offset: 0,
            drive_read_offset: 0,
            overread_leadin_leadout: false,
            htoa_present: false,
            local_retries_exhausted: true,
            allow_low_confidence: false,
            max_entries: 2,
            network_budget: Duration::from_secs(10),
            limits: repair::RepairLimits::default(),
        }
    }

    fn frames_image(frames: u32, seed: u64) -> (Toc, Vec<u8>) {
        let toc = sample_toc(frames);
        let total_symbols = frames as usize * BYTES_PER_SECTOR as usize / 2;
        (toc, prng_image(total_symbols, seed))
    }

    #[test]
    fn repair_gates_reject_without_network() {
        let (toc, image) = frames_image(30, 0x1111);
        let mock = Arc::new(MockTransport::new());
        let client = test_client(mock.clone());
        let gate = HttpGate::never();
        let cases: Vec<(CtdbRepairOptions, &str)> = vec![
            (
                CtdbRepairOptions {
                    enabled: false,
                    ..base_options()
                },
                "disabled",
            ),
            (
                CtdbRepairOptions {
                    confirmed: false,
                    ..base_options()
                },
                "notConfirmed",
            ),
            (
                CtdbRepairOptions {
                    offset_verified: false,
                    ..base_options()
                },
                "notApplicable",
            ),
            (
                CtdbRepairOptions {
                    read_offset: 667,
                    ..base_options()
                },
                "notApplicable",
            ),
            (
                CtdbRepairOptions {
                    htoa_present: true,
                    ..base_options()
                },
                "notApplicable",
            ),
            (
                CtdbRepairOptions {
                    local_retries_exhausted: false,
                    ..base_options()
                },
                "notApplicable",
            ),
        ];
        for (options, expected) in cases {
            let outcome = client.repair_with(&toc, &image, &options, &gate);
            assert_eq!(outcome.report.status, expected, "{:?}", outcome.report);
            assert!(outcome.patched_image_pcm.is_none());
            assert_eq!(mock.request_count(), 0, "门禁失败不得联网（{expected}）");
        }
    }

    #[test]
    fn repair_reports_not_in_database_and_low_confidence() {
        let (toc, image) = frames_image(30, 0x2222);
        let layout = ImageLayout::from_image_len(image.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        let parity = local_syndrome(&image, &layout, 4, &fail_if_cancelled).unwrap();
        let toc_string = ctdb_toc_string(&toc).unwrap();
        let gate = HttpGate::never();

        // 404 → notInDatabase。
        let mock = Arc::new(MockTransport::new());
        mock.push_status(404);
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &image, &base_options(), &gate);
        assert_eq!(outcome.report.status, "notInDatabase");
        assert_eq!(outcome.report.error_code, Some(repair::CODE_NOT_IN_DB));

        // confidence=1（<2）→ lowConfidence，下载 parity 前拒绝。
        let xml = xml_with_entry(
            0,
            1,
            4,
            &[],
            &syndrome_base64(&parity.column_zero()),
            &toc_string,
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &image, &base_options(), &gate);
        assert_eq!(outcome.report.status, "lowConfidence");
        assert_eq!(outcome.report.error_code, Some(repair::CODE_LOW_CONFIDENCE));
        assert_eq!(mock.request_count(), 1, "只查库、不下载 parity");

        // low confidence + 缺 parity 同时存在：lowConfidence 优先（更接近可修复）。
        let xml = format!(
            r#"<ctdb status="stable"><entry id="1" crc32="00000000" confidence="1" npar="4" stride="5880" hasparity="http://p.cuetools.net/1" syndrome="{syn}" toc="{toc}"/><entry id="2" crc32="00000000" confidence="9" npar="4" stride="5880" toc="{toc}"/></ctdb>"#,
            syn = syndrome_base64(&parity.column_zero()),
            toc = toc_string
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &image, &base_options(), &gate);
        assert_eq!(outcome.report.status, "lowConfidence");
        assert_eq!(outcome.report.error_code, Some(repair::CODE_LOW_CONFIDENCE));
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn repair_applies_parity_fix_and_verifies_ctdbid() {
        let (toc, pristine) = frames_image(30, 0x3333);
        let layout = ImageLayout::from_image_len(pristine.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        assert_eq!(layout.stridecount, 1);
        let npar = 4u32;
        let parity = local_syndrome(&pristine, &layout, npar, &fail_if_cancelled).unwrap();
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let track_crcs = local_track_crcs(&toc, &pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let toc_string = ctdb_toc_string(&toc).unwrap();
        // m=1：每条流只有 1 个数据符号，损坏 2 条流（= npar/2）恰好在上限。
        let mut corrupted = pristine.clone();
        for stream in [3u32, 7_000] {
            let index = layout.symbol_index(stream, 0).unwrap();
            corrupted[index * 2] ^= 0xA5;
            corrupted[index * 2 + 1] ^= 0x5A;
        }
        assert_ne!(corrupted, pristine);

        let xml = xml_with_entry(
            ctdb_id,
            5,
            npar,
            &track_crcs,
            &syndrome_base64(&parity.column_zero()),
            &toc_string,
        );
        let parity_body = parity.to_parity_bytes();
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            parity_body,
        ));
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &HttpGate::never());

        let report = &outcome.report;
        assert_eq!(report.status, "applied", "{report:?}");
        assert_eq!(report.error_code, Some(repair::CODE_APPLIED));
        assert_eq!(report.npar, Some(npar));
        assert_eq!(report.corrected_symbols, 2);
        assert_eq!(report.track_crcs_matched, Some(track_crcs.len() as u32));
        assert_eq!(report.ctdb_id_after, Some(ctdb_id));
        assert_eq!(report.attempts.len(), 1);
        assert_eq!(report.attempts[0].result, "applied");
        let patched = outcome.patched_image_pcm.expect("成功必须返回 patched PCM");
        assert_eq!(patched, pristine, "修复后必须逐字节还原");
        // 请求 1 = lookup，请求 2 = parity（带 Range）。
        assert_eq!(mock.request_count(), 2);
        let parity_request = &mock.requests()[1];
        assert!(
            parity_request
                .headers
                .iter()
                .any(|(name, value)| name == "Range" && value.starts_with("bytes=0-")),
            "{parity_request:?}"
        );
    }

    /// 30 帧、两轨（各 15 帧）的合成镜像：m=1，适合快速跑 repair 编排。
    fn two_track_30_frame_case(seed: u64) -> (Toc, Vec<u8>, ImageLayout, u32, SyndromeMatrix) {
        let toc = Toc::from_starts(&[0, 15], 30).unwrap();
        let pristine = prng_image(30 * (BYTES_PER_SECTOR as usize / 2), seed);
        let layout = ImageLayout::from_image_len(pristine.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        assert_eq!(layout.stridecount, 1);
        let npar = 4u32;
        let parity = local_syndrome(&pristine, &layout, npar, &fail_if_cancelled).unwrap();
        (toc, pristine, layout, npar, parity)
    }

    #[test]
    fn repair_rejects_partial_track_crcs_and_reports_disc_only_verification() {
        let (toc, pristine, layout, npar, parity) = two_track_30_frame_case(0xEAC);
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let track_crcs = local_track_crcs(&toc, &pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        let index = layout.symbol_index(7, 0).unwrap();
        corrupted[index * 2] ^= 0xA5;

        for entry_track_crcs in [&track_crcs[..1], &[]] {
            let xml = xml_with_entry(
                ctdb_id,
                5,
                npar,
                entry_track_crcs,
                &syndrome_base64(&parity.column_zero()),
                &ctdb_toc_string(&toc).unwrap(),
            );
            let mock = Arc::new(MockTransport::new());
            mock.push_bytes(Some("text/xml"), xml);
            mock.push_response(HttpResponse::new(
                206,
                Some("application/octet-stream"),
                parity.to_parity_bytes(),
            ));
            let client = test_client(mock.clone());
            let outcome = client.repair_with(&toc, &corrupted, &base_options(), &HttpGate::never());
            assert_eq!(mock.request_count(), 2);
            assert_eq!(outcome.report.track_crcs_checked, None);
            assert_eq!(outcome.report.track_crcs_matched, None);
            if entry_track_crcs.is_empty() {
                assert!(outcome.is_applied(), "{:?}", outcome.report);
                assert_eq!(
                    outcome.patched_image_pcm.as_deref(),
                    Some(pristine.as_slice())
                );
                assert!(outcome.report.message.contains("数据库未提供逐轨 CRC"));
                assert!(
                    outcome.report.attempts[0]
                        .message
                        .contains("数据库未提供逐轨 CRC")
                );
            } else {
                assert_eq!(outcome.report.status, "failed", "{:?}", outcome.report);
                assert_eq!(outcome.report.error_code, Some(repair::CODE_VERIFY_FAILED));
                assert!(outcome.patched_image_pcm.is_none());

                let already_matches =
                    client.repair_with(&toc, &pristine, &base_options(), &HttpGate::never());
                assert_eq!(
                    already_matches.report.error_code,
                    Some(repair::CODE_VERIFY_FAILED)
                );
                assert!(already_matches.patched_image_pcm.is_none());
                assert_eq!(mock.request_count(), 2);
            }
        }
    }

    #[test]
    fn repair_offset_gates_drive_and_residual_offsets() {
        let (toc, pristine, layout, npar, parity) = two_track_30_frame_case(0x6161);
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let track_crcs = local_track_crcs(&toc, &pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        for stream in [3u32, 11_000] {
            let index = layout.symbol_index(stream, 0).unwrap();
            corrupted[index * 2] ^= 0x11;
        }
        let xml = xml_with_entry(
            ctdb_id,
            5,
            npar,
            &track_crcs,
            &syndrome_base64(&parity.column_zero()),
            &ctdb_toc_string(&toc).unwrap(),
        );
        let gate = HttpGate::never();

        // 1) 残余 read_offset != 0 → OFFSET_UNSUPPORTED，且不联网。
        let mock = Arc::new(MockTransport::new());
        let client = test_client(mock.clone());
        let outcome = client.repair_with(
            &toc,
            &corrupted,
            &CtdbRepairOptions {
                read_offset: 667,
                ..base_options()
            },
            &gate,
        );
        assert_eq!(outcome.report.status, "notApplicable");
        assert_eq!(
            outcome.report.error_code,
            Some(repair::CODE_OFFSET_UNSUPPORTED)
        );
        assert!(outcome.patched_image_pcm.is_none());
        assert_eq!(mock.request_count(), 0, "offset 门禁不得联网");

        // 2) 已补偿的 |drive offset| <= stride/2（+6 / +667）→ 允许 repair。
        for drive in [6, 667] {
            let mock = Arc::new(MockTransport::new());
            mock.push_bytes(Some("text/xml"), xml.clone());
            mock.push_response(HttpResponse::new(
                206,
                Some("application/octet-stream"),
                parity.to_parity_bytes(),
            ));
            let client = test_client(mock.clone());
            let outcome = client.repair_with(
                &toc,
                &corrupted,
                &CtdbRepairOptions {
                    drive_read_offset: drive,
                    ..base_options()
                },
                &gate,
            );
            assert_eq!(
                outcome.report.status, "applied",
                "drive={drive}: {:?}",
                outcome.report
            );
            assert_eq!(
                outcome.patched_image_pcm.as_deref(),
                Some(pristine.as_slice())
            );
        }

        // 3) 6000 > 5880 且未 overread → OFFSET_UNSUPPORTED，且不联网。
        let mock = Arc::new(MockTransport::new());
        let client = test_client(mock.clone());
        let outcome = client.repair_with(
            &toc,
            &corrupted,
            &CtdbRepairOptions {
                drive_read_offset: 6_000,
                ..base_options()
            },
            &gate,
        );
        assert_eq!(
            outcome.report.error_code,
            Some(repair::CODE_OFFSET_UNSUPPORTED)
        );
        assert_eq!(mock.request_count(), 0);

        // 4) overread lead-in/out → 同一 6000 允许 repair。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            parity.to_parity_bytes(),
        ));
        let client = test_client(mock.clone());
        let outcome = client.repair_with(
            &toc,
            &corrupted,
            &CtdbRepairOptions {
                drive_read_offset: 6_000,
                overread_leadin_leadout: true,
                ..base_options()
            },
            &gate,
        );
        assert_eq!(outcome.report.status, "applied", "{:?}", outcome.report);
    }

    #[test]
    fn repair_matches_entries_by_audio_frames_not_exact_toc() {
        let (toc, pristine, layout, npar, parity) = two_track_30_frame_case(0x7171);
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let track_crcs = local_track_crcs(&toc, &pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        for stream in [7u32, 11_000] {
            let index = layout.symbol_index(stream, 0).unwrap();
            corrupted[index * 2] ^= 0xA5;
        }
        // 数据库是按另一个 pressing 提交的 TOC（Track 01 起点 150，音频长度仍 30）。
        let foreign_toc = "150:165:180";
        assert_eq!(parse_ctdb_toc_audio_frames(foreign_toc), Some(30));
        assert_ne!(foreign_toc, ctdb_toc_string(&toc).unwrap());
        let xml = xml_with_entry(
            ctdb_id,
            5,
            npar,
            &track_crcs,
            &syndrome_base64(&parity.column_zero()),
            foreign_toc,
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            parity.to_parity_bytes(),
        ));
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &HttpGate::never());
        assert_eq!(outcome.report.status, "applied", "{:?}", outcome.report);
        assert_eq!(
            outcome.patched_image_pcm.as_deref(),
            Some(pristine.as_slice())
        );
    }

    #[test]
    fn repair_prioritizes_exact_toc_before_confidence() {
        let (toc, pristine, layout, npar, parity) = two_track_30_frame_case(0x8181);
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let track_crcs = local_track_crcs(&toc, &pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        for stream in [5u32, 10_500] {
            let index = layout.symbol_index(stream, 0).unwrap();
            corrupted[index * 2] ^= 0x5A;
        }
        let exact_toc = ctdb_toc_string(&toc).unwrap();
        let syndrome = syndrome_base64(&parity.column_zero());
        let crcs: Vec<String> = track_crcs.iter().map(|crc| format!("{crc:08X}")).collect();
        let crcs = crcs.join(" ");
        // entry 1：toc 精确但 crc32 错（confidence 5）；entry 2：跨 pregap toc 但
        // crc32 正确（confidence 9）。精确 toc 必须先尝试，即使 confidence 更低。
        let xml = format!(
            r#"<ctdb status="stable"><entry id="1" crc32="{wrong:08X}" confidence="5" npar="{npar}" stride="5880" hasparity="http://p.cuetools.net/1" syndrome="{syndrome}" trackcrcs="{crcs}" toc="{exact_toc}"/><entry id="2" crc32="{good:08X}" confidence="9" npar="{npar}" stride="5880" hasparity="http://p.cuetools.net/2" syndrome="{syndrome}" trackcrcs="{crcs}" toc="150:165:180"/></ctdb>"#,
            wrong = ctdb_id ^ 0xFFFF_FFFF,
            good = ctdb_id,
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        for _ in 0..2 {
            mock.push_response(HttpResponse::new(
                206,
                Some("application/octet-stream"),
                parity.to_parity_bytes(),
            ));
        }
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &HttpGate::never());
        assert_eq!(outcome.report.status, "applied", "{:?}", outcome.report);
        assert_eq!(outcome.report.entry_id, Some(2));
        assert_eq!(outcome.report.confidence, Some(9));
        assert_eq!(
            outcome.report.attempts.len(),
            2,
            "{:?}",
            outcome.report.attempts
        );
        assert_eq!(outcome.report.attempts[0].entry_id, Some(1));
        assert_eq!(outcome.report.attempts[1].entry_id, Some(2));
        assert_eq!(
            outcome.patched_image_pcm.as_deref(),
            Some(pristine.as_slice())
        );
    }

    #[test]
    fn repair_rejects_malformed_syndrome_without_download() {
        let (toc, pristine, layout, npar, _parity) = two_track_30_frame_case(0x9191);
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        let index = layout.symbol_index(9, 0).unwrap();
        corrupted[index * 2] ^= 0x22;
        let xml = xml_with_entry(
            ctdb_id,
            5,
            npar,
            &[],
            "!!!not-base64!!!",
            &ctdb_toc_string(&toc).unwrap(),
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &HttpGate::never());
        assert_eq!(outcome.report.status, "failed");
        assert_eq!(outcome.report.error_code, Some(repair::CODE_PARITY_INVALID));
        assert_eq!(mock.request_count(), 1, "syndrome 非法不得下载 parity");
        assert!(
            outcome
                .report
                .attempts
                .iter()
                .any(|attempt| attempt.result == repair::CODE_PARITY_INVALID)
        );
    }

    #[test]
    fn repair_does_not_retry_parity_levels_after_404() {
        let (toc, pristine, layout, _, _) = two_track_30_frame_case(0xA1A1);
        let npar = 16u32;
        let parity = local_syndrome(&pristine, &layout, npar, &fail_if_cancelled).unwrap();
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        for stream in [1u32, 2, 11_000] {
            let index = layout.symbol_index(stream, 0).unwrap();
            corrupted[index * 2] ^= 0x33;
        }
        let xml = xml_with_entry(
            ctdb_id,
            5,
            npar,
            &[],
            &syndrome_base64(&parity.column_zero()),
            &ctdb_toc_string(&toc).unwrap(),
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        mock.push_status(404);
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &HttpGate::never());
        assert_eq!(outcome.report.status, "failed");
        assert_eq!(outcome.report.error_code, Some(repair::CODE_NO_PARITY));
        // lookup + 仅 1 次 parity 请求（npar=4）；404 后不浪费 8/16 的请求。
        assert_eq!(mock.request_count(), 2);
        assert_eq!(outcome.report.attempts.len(), 1);
    }

    #[test]
    fn repair_aborts_when_image_already_verifies() {
        let (toc, pristine) = frames_image(30, 0x4444);
        let layout = ImageLayout::from_image_len(pristine.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        let parity = local_syndrome(&pristine, &layout, 4, &fail_if_cancelled).unwrap();
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let xml = xml_with_entry(
            ctdb_id,
            5,
            4,
            &[],
            &syndrome_base64(&parity.column_zero()),
            &ctdb_toc_string(&toc).unwrap(),
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &pristine, &base_options(), &HttpGate::never());
        assert_eq!(outcome.report.status, "notApplicable");
        assert!(outcome.patched_image_pcm.is_none());
        assert_eq!(mock.request_count(), 1, "已通过 CTDB 的镜像不得下载 parity");
    }

    #[test]
    fn repair_cancelled_during_parity_download_keeps_no_patched_data() {
        let (toc, pristine) = frames_image(30, 0x5555);
        let layout = ImageLayout::from_image_len(pristine.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        let parity = local_syndrome(&pristine, &layout, 4, &fail_if_cancelled).unwrap();
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        let index = layout.symbol_index(3, 0).unwrap();
        corrupted[index * 2] ^= 0x11;
        let xml = xml_with_entry(
            ctdb_id,
            5,
            4,
            &[],
            &syndrome_base64(&parity.column_zero()),
            &ctdb_toc_string(&toc).unwrap(),
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock.clone());
        let cancelled = AtomicBool::new(true);
        let check = || cancelled.load(Ordering::Relaxed);
        let gate = HttpGate::from_cancel(&check);
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &gate);
        assert_eq!(outcome.report.status, "cancelled", "{:?}", outcome.report);
        assert!(outcome.patched_image_pcm.is_none());
        assert_eq!(mock.request_count(), 0, "取消后不得发网络请求");
    }

    // ------------------------------------------------------------------
    // 跨压片偏移：crc32_combine / 偏移 CRC 搜索 / 偏移逐轨 CRC /
    // verify_with_report / repair_with 全链路
    // ------------------------------------------------------------------

    /// 构造「本地压片相对参考压片偏移 `offset_pairs`」的镜像：
    /// `L[j] = R[j + 2·offset_pairs]`；越界样本用确定性 PRNG 填充。
    fn shifted_pressing_image(reference: &[u8], offset_pairs: i32, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        let symbols = reference.len() / 2;
        let shift = 2 * offset_pairs as isize;
        let mut image = Vec::with_capacity(reference.len());
        for symbol in 0..symbols {
            let source = symbol as isize + shift;
            let value = if (0..symbols as isize).contains(&source) {
                let byte = source as usize * 2;
                u16::from_le_bytes([reference[byte], reference[byte + 1]])
            } else {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u16
            };
            image.extend_from_slice(&value.to_le_bytes());
        }
        image
    }

    /// 偏移坐标下 `(stream, t)` 的本地 symbol 下标。
    fn shifted_symbol_index(stride: u32, offset_pairs: i32, stream: u32, t: u32) -> usize {
        let base_start = (stride as isize - 2 * offset_pairs as isize) as usize;
        base_start + t as usize * stride as usize + stream as usize
    }

    fn xor_symbol_at(image: &mut [u8], symbol_index: usize, value: u16) {
        image[symbol_index * 2] ^= (value & 0xFF) as u8;
        image[symbol_index * 2 + 1] ^= (value >> 8) as u8;
    }

    /// 可生成任意 XML stride 的 entry（`syndrome`/`trackcrcs` 均为可选）。
    fn cross_pressing_xml(
        crc32: u32,
        npar: u32,
        stride_xml: u32,
        track_crcs: &[u32],
        syndrome_b64: Option<&str>,
        toc_string: &str,
    ) -> String {
        let track_crcs_hex: Vec<String> =
            track_crcs.iter().map(|crc| format!("{crc:08X}")).collect();
        let syndrome = syndrome_b64
            .map(|value| format!(r#" syndrome="{value}""#))
            .unwrap_or_default();
        format!(
            r#"<ctdb status="stable"><entry id="77" crc32="{crc32:08X}" confidence="9" npar="{npar}" stride="{stride_xml}" hasparity="http://p.cuetools.net/77"{syndrome} trackcrcs="{}" toc="{toc_string}"/></ctdb>"#,
            track_crcs_hex.join(" ")
        )
    }

    #[test]
    fn crc32_combine_matches_eac_crc32_across_split_points() {
        let data = prng_image(4000, 0x0C2B_1E);
        let whole = eac_crc32(&data);
        for split in [
            0usize,
            1,
            3,
            4,
            5,
            588,
            2352,
            2353,
            data.len() - 1,
            data.len(),
        ] {
            let first = &data[..split];
            let second = &data[split..];
            let crc1 = eac_crc32(first);
            let crc2 = eac_crc32(second);
            assert_eq!(
                crc32_combine(crc1, crc2, second.len()),
                whole,
                "split={split}"
            );
        }
        // 0 字节第二段 = 原样返回第一段（zlib 语义）。
        assert_eq!(crc32_combine(whole, 0xDEAD_BEEF, 0), whole);
        // 空第一段（crc1 = 0）→ 第二段原样。
        let crc2 = eac_crc32(&data);
        assert_eq!(crc32_combine(eac_crc32(&[]), crc2, data.len()), crc2);
        // 多段任意切分。
        let (a, rest) = data.split_at(1234);
        let (b, c) = rest.split_at(2000);
        let combined = crc32_combine(
            crc32_combine(eac_crc32(a), eac_crc32(b), b.len()),
            eac_crc32(c),
            c.len(),
        );
        assert_eq!(combined, whole);
    }

    #[test]
    fn find_ctdb_crc32_offset_matches_naive_on_m1_m2_m5() {
        let stride = 408u32;
        for m in [1usize, 2, 5] {
            let total_symbols = (m + 2) * stride as usize;
            let reference = prng_image(total_symbols, 0x51F0 ^ m as u64);
            let reference_crc = ctdb_crc32(&reference, stride).unwrap();
            assert_eq!(
                reference_crc,
                crate::cd::crc::ctdb_crc32(&reference, stride).unwrap(),
                "本地 ctdb_crc32 必须与 crc 模块 offset=0 完全一致"
            );
            for offset in [0i32, 48, -102, 200, -200] {
                let local = shifted_pressing_image(&reference, offset, 0xABC0 + m as u64);
                let base = (stride as i64 - 2 * offset as i64) as usize;
                let naive = eac_crc32(&local[base * 2..(base + m * stride as usize) * 2]);
                assert_eq!(
                    ctdb_crc32_at_offset(&local, stride, offset),
                    Some(naive),
                    "m={m} offset={offset}: 偏移窗口必须与朴素切片一致"
                );
                assert_eq!(
                    find_ctdb_crc32_offset(&local, stride, naive),
                    Some(offset),
                    "m={m} offset={offset}: 快速偏移搜索必须命中"
                );
            }
            // 无关 target 必须返回 None（32 位 CRC 碰撞概率可忽略）。
            assert_eq!(
                find_ctdb_crc32_offset(&reference, stride, reference_crc ^ 0x00FF_FFFF),
                None
            );
            // 非法偏移 / 非 4 字节对齐镜像必须 fail closed。
            assert_eq!(ctdb_crc32_at_offset(&reference, stride, 204), None);
            assert_eq!(ctdb_crc32_at_offset(&reference, stride, -204), None);
            assert_eq!(
                ctdb_crc32_at_offset(&reference[..reference.len() - 2], stride, 0),
                None
            );
        }
    }

    #[test]
    fn local_track_crcs_at_offset_matches_reference_pressing() {
        let stride = 4704u32; // 4 扇区（保证 (m+2)·S 能整除 2352）
        let m = 5usize;
        let total_symbols = (m + 2) * stride as usize;
        let frames = u32::try_from(total_symbols * 2 / BYTES_PER_SECTOR as usize).unwrap();
        let reference = prng_image(total_symbols, 0x7C0F_FEE);
        let toc_single = Toc::from_starts(&[0], frames).unwrap();
        let toc_multi = Toc::from_starts(&[0, frames / 2], frames).unwrap();
        let reference_multi = local_track_crcs(&toc_multi, &reference, stride).unwrap();
        assert_eq!(reference_multi.len(), 2);
        assert_eq!(
            local_track_crcs_at_offset(&toc_multi, &reference, stride, 0),
            Some(reference_multi.clone()),
            "offset=0 必须与既有 local_track_crcs 完全一致"
        );
        for offset in [0i32, 48, -102, 200, -200] {
            let local = shifted_pressing_image(&reference, offset, 0xDEF0 ^ offset as u64);
            assert_eq!(
                local_track_crcs_at_offset(&toc_multi, &local, stride, offset),
                Some(reference_multi.clone()),
                "offset={offset}: 多轨偏移分区必须复算参考 pressing 的 trackcrcs"
            );
            assert_eq!(
                local_track_crcs_at_offset(&toc_single, &local, stride, offset),
                Some(vec![ctdb_crc32_at_offset(&local, stride, offset).unwrap()]),
                "offset={offset}: 单轨必须等于偏移 CTDBID"
            );
        }
    }

    #[test]
    fn verify_with_report_finds_cross_pressing_offsets() {
        let stride = 4704u32;
        let m = 3usize;
        let total_symbols = (m + 2) * stride as usize;
        let frames = u32::try_from(total_symbols * 2 / BYTES_PER_SECTOR as usize).unwrap();
        let toc = Toc::from_starts(&[0], frames).unwrap();
        let reference = prng_image(total_symbols, 0x1CE_2026);
        let reference_crc = ctdb_crc32(&reference, stride).unwrap();
        let reference_track_crcs = local_track_crcs(&toc, &reference, stride).unwrap();
        let toc_string = ctdb_toc_string(&toc).unwrap();
        let xml = cross_pressing_xml(
            reference_crc,
            4,
            stride / 2,
            &reference_track_crcs,
            None,
            &toc_string,
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock.clone());
        let gate = HttpGate::never();

        // offset 0 精确命中：matched_offset = None（既有语义不变）。
        let (report, _) = client.verify_with_report(&toc, &reference, &gate);
        assert_eq!(report.status, "verified");
        assert_eq!(report.matched_offset, None);
        let CtdbVerdict::Verified(verified) = &report.verdict else {
            panic!("应 verified：{report:?}");
        };
        assert_eq!(verified.matched_offset, None);
        assert_eq!(verified.track_crc_mismatches, 0);
        assert_eq!(verified.track_crcs_checked, reference_track_crcs.len());

        for offset in [48i32, -102] {
            let local = shifted_pressing_image(&reference, offset, 0xF00D ^ offset as u64);
            let (report, _) = client.verify_with_report(&toc, &local, &gate);
            assert_eq!(report.status, "verified", "offset={offset}: {report:?}");
            assert_eq!(report.matched_offset, Some(offset), "offset={offset}");
            let CtdbVerdict::Verified(verified) = &report.verdict else {
                panic!("应 verified：{report:?}");
            };
            assert_eq!(verified.matched_offset, Some(offset), "offset={offset}");
            assert_eq!(verified.stride, stride);
            assert_eq!(verified.track_crcs_checked, reference_track_crcs.len());
            assert_eq!(verified.track_crc_mismatches, 0);
            // 兼容入口仍返回 Verified。
            assert!(client.verify_with(&toc, &local, &gate).0.is_verified());
        }
        // 库查询只发生一次（同一 TOC 缓存命中）。
        assert_eq!(mock.request_count(), 1);
    }

    #[test]
    fn verify_rejects_incomplete_or_conflicting_track_crcs_at_any_matched_offset() {
        let stride = 4704u32;
        let (_, reference) = frames_image(20, 0x4D15_2026);
        let toc = Toc::from_starts(&[0, 10], 20).unwrap();
        let reference_crc = ctdb_crc32(&reference, stride).unwrap();
        let track_crcs = local_track_crcs(&toc, &reference, stride).unwrap();
        assert_ne!(track_crcs[1], 0);
        let toc_string = ctdb_toc_string(&toc).unwrap();

        for (entry_track_crcs, reason) in [
            (vec![track_crcs[0]], "数量不一致"),
            ([track_crcs.as_slice(), &[0]].concat(), "数量不一致"),
            (vec![track_crcs[0], 0], "1/2 轨不匹配"),
        ] {
            let xml = cross_pressing_xml(
                reference_crc,
                4,
                stride / 2,
                &entry_track_crcs,
                None,
                &toc_string,
            );
            let mock = Arc::new(MockTransport::new());
            mock.push_bytes(Some("text/xml"), xml);
            let client = test_client(mock);
            for offset in [0, 48, -102] {
                let local = shifted_pressing_image(&reference, offset, 0xBEEF_2026);
                let (report, _) = client.verify_with_report(&toc, &local, &HttpGate::never());
                assert_eq!(report.status, "unavailable", "offset={offset}: {report:?}");
                assert_eq!(
                    report.verdict.failure_code(),
                    Some(TRACK_CRC_VERIFY_FAILED_CODE)
                );
                assert_ne!(report.verdict.outcome().badge(), "green");
                let text = report.verdict.diagnostics().unwrap();
                assert!(text.contains(&format!("偏移 {offset:+} sample pairs")), "{text}");
                assert!(text.contains(reason), "{text}");
            }
        }
    }

    #[test]
    fn verify_rejects_uncomputable_local_tracks_even_with_matching_disc_crc() {
        let stride = 4704u32;
        let (toc, reference) = frames_image(20, 0xCD);
        let reference_crc = ctdb_crc32(&reference, stride).unwrap();
        let track_crcs = local_track_crcs(&toc, &reference, stride).unwrap();
        let xml = cross_pressing_xml(
            reference_crc,
            4,
            stride / 2,
            &track_crcs,
            None,
            &ctdb_toc_string(&toc).unwrap(),
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock);
        let wrong_toc = Toc::from_starts(&[0], 21).unwrap();
        let verdict = client.verify(&wrong_toc, &reference);
        assert!(!verdict.is_verified(), "{verdict:?}");
        assert_eq!(verdict.failure_code(), Some(TRACK_CRC_VERIFY_FAILED_CODE));
        assert!(verdict.to_string().contains("无法按 TOC"));
    }

    #[test]
    fn ctdb_verdict_display_includes_offset_and_track_mismatches() {
        // F4：offset-0 + 0 mismatch 的既有文案必须逐字不变；非零偏移/逐轨不一致
        // 才追加细节（避免影响旧 log/结果断言）。
        let base = CtdbVerified {
            entry_index: 0,
            ctdb_id: 0x1234_5678,
            confidence: 12,
            stride: 11_760,
            has_parity: false,
            track_crcs_checked: 2,
            track_crc_mismatches: 0,
            toc_matches: true,
            matched_offset: None,
        };
        assert_eq!(
            CtdbVerdict::Verified(base.clone()).to_string(),
            "CTDB verified OK, confidence 12 [12345678]"
        );
        // `Some(0)` 视为精确 offset 0：文案不变。
        let mut exact_zero = base.clone();
        exact_zero.matched_offset = Some(0);
        assert_eq!(
            CtdbVerdict::Verified(exact_zero).to_string(),
            "CTDB verified OK, confidence 12 [12345678]"
        );
        let mut with_offset = base.clone();
        with_offset.matched_offset = Some(48);
        assert_eq!(
            CtdbVerdict::Verified(with_offset).to_string(),
            "CTDB verified OK, confidence 12 [12345678] (offset +48 sample pairs)"
        );
        let mut with_mismatches = base.clone();
        with_mismatches.track_crc_mismatches = 2;
        assert_eq!(
            CtdbVerdict::Verified(with_mismatches).to_string(),
            "CTDB verified OK, confidence 12 [12345678] (2 track CRC mismatch(es))"
        );
        let mut both = base;
        both.matched_offset = Some(-102);
        both.track_crc_mismatches = 1;
        assert_eq!(
            CtdbVerdict::Verified(both).to_string(),
            "CTDB verified OK, confidence 12 [12345678] \
             (offset -102 sample pairs, 1 track CRC mismatch(es))"
        );
    }

    #[test]
    fn repair_with_applies_cross_pressing_offset_fix() {
        let stride = 4704u32;
        let m = 3usize;
        let total_symbols = (m + 2) * stride as usize;
        let frames = u32::try_from(total_symbols * 2 / BYTES_PER_SECTOR as usize).unwrap();
        let toc = Toc::from_starts(&[0], frames).unwrap();
        let reference = prng_image(total_symbols, 0x2B2B_2B);
        let layout = ImageLayout::from_image_len(reference.len(), stride).unwrap();
        assert_eq!(layout.stridecount as usize, m);
        let npar = 4u32;
        let parity = local_syndrome(&reference, &layout, npar, &fail_if_cancelled).unwrap();
        let reference_crc = ctdb_crc32(&reference, stride).unwrap();
        let reference_track_crcs = local_track_crcs(&toc, &reference, stride).unwrap();
        let xml = cross_pressing_xml(
            reference_crc,
            npar,
            stride / 2,
            &reference_track_crcs,
            Some(&syndrome_base64(&parity.column_zero())),
            &ctdb_toc_string(&toc).unwrap(),
        );
        let parity_body = parity.to_parity_bytes();

        for offset in [48i32, -102] {
            let local = shifted_pressing_image(&reference, offset, 0xCAFE ^ offset as u64);
            // 每条流最多 npar/2 = 2 个错；流 0 只放 1 个（find_ctdb_offset 的
            // allowed_errors 严格 < npar/2）。
            let targets: &[(u32, u32)] = if offset > 0 {
                &[(0, 0), (1000, 1), (1000, 2), (4000, 0)]
            } else {
                &[(0, 1), (4600, 1), (4600, 2), (1000, 0)]
            };
            let mut corrupted = local.clone();
            let mut state = 0x99u64 ^ offset as u64;
            for (stream, t) in targets {
                let index = shifted_symbol_index(stride, offset, *stream, *t);
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let value = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u16 | 1;
                xor_symbol_at(&mut corrupted, index, value);
            }
            assert_ne!(corrupted, local);

            let mock = Arc::new(MockTransport::new());
            mock.push_bytes(Some("text/xml"), xml.clone());
            mock.push_response(HttpResponse::new(
                206,
                Some("application/octet-stream"),
                parity_body.clone(),
            ));
            let client = test_client(mock.clone());
            let outcome = client.repair_with(&toc, &corrupted, &base_options(), &HttpGate::never());
            assert_eq!(
                outcome.report.status, "applied",
                "offset={offset}: {:?}",
                outcome.report
            );
            assert_eq!(outcome.report.matched_offset, Some(offset));
            assert_eq!(
                outcome.report.corrected_symbols as usize,
                targets.len(),
                "offset={offset}"
            );
            assert_eq!(
                outcome.patched_image_pcm.as_deref(),
                Some(local.as_slice()),
                "offset={offset}: patched PCM 必须逐字节还原本地压片"
            );
            assert_eq!(mock.request_count(), 2, "lookup + parity");

            // 同一偏移下已完整命中的镜像 → notNeeded（不下载 parity）。
            let mock = Arc::new(MockTransport::new());
            mock.push_bytes(Some("text/xml"), xml.clone());
            let client = test_client(mock.clone());
            let outcome = client.repair_with(&toc, &local, &base_options(), &HttpGate::never());
            assert_eq!(outcome.report.status, "notNeeded", "{:?}", outcome.report);
            assert_eq!(outcome.report.matched_offset, Some(offset));
            assert!(outcome.patched_image_pcm.is_none());
            assert_eq!(mock.request_count(), 1);
        }
    }

    #[test]
    fn repair_combined_guard_band_rejects_without_overread_and_accepts_with() {
        let stride = 408u32; // S/2 = 204：offset +200 时 -500 drive 净余量仅 4
        let m = 47usize;
        let total_symbols = (m + 2) * stride as usize;
        let frames = u32::try_from(total_symbols * 2 / BYTES_PER_SECTOR as usize).unwrap();
        let toc = Toc::from_starts(&[0], frames).unwrap();
        let reference = prng_image(total_symbols, 0x600D_BEEF);
        let layout = ImageLayout::from_image_len(reference.len(), stride).unwrap();
        let npar = 4u32;
        let parity = local_syndrome(&reference, &layout, npar, &fail_if_cancelled).unwrap();
        let reference_crc = ctdb_crc32(&reference, stride).unwrap();
        let reference_track_crcs = local_track_crcs(&toc, &reference, stride).unwrap();
        let xml = cross_pressing_xml(
            reference_crc,
            npar,
            stride / 2,
            &reference_track_crcs,
            Some(&syndrome_base64(&parity.column_zero())),
            &ctdb_toc_string(&toc).unwrap(),
        );
        let offset = 200i32;
        let local = shifted_pressing_image(&reference, offset, 0x1BAD_5EED);
        let mut corrupted = local.clone();
        xor_symbol_at(
            &mut corrupted,
            shifted_symbol_index(stride, offset, 0, 0),
            0x5A5A,
        );
        xor_symbol_at(
            &mut corrupted,
            shifted_symbol_index(stride, offset, 100, 10),
            0xA5A5,
        );

        // 1) 无 overread：-500 drive + +200 压片偏移 → 超出保护带，不下载 parity。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml.clone());
        let client = test_client(mock.clone());
        let outcome = client.repair_with(
            &toc,
            &corrupted,
            &CtdbRepairOptions {
                drive_read_offset: -500,
                ..base_options()
            },
            &HttpGate::never(),
        );
        assert_eq!(outcome.report.status, "failed", "{:?}", outcome.report);
        assert_eq!(
            outcome.report.error_code,
            Some(repair::CODE_OFFSET_UNSUPPORTED),
            "{:?}",
            outcome.report
        );
        assert_eq!(outcome.report.matched_offset, Some(offset));
        assert!(outcome.patched_image_pcm.is_none());
        assert_eq!(mock.request_count(), 1, "保护带拒绝不得下载 parity");

        // 2) overread lead-in/out：同一组合允许修复。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            parity.to_parity_bytes(),
        ));
        let client = test_client(mock.clone());
        let outcome = client.repair_with(
            &toc,
            &corrupted,
            &CtdbRepairOptions {
                drive_read_offset: -500,
                overread_leadin_leadout: true,
                ..base_options()
            },
            &HttpGate::never(),
        );
        assert_eq!(outcome.report.status, "applied", "{:?}", outcome.report);
        assert_eq!(outcome.report.matched_offset, Some(offset));
        assert_eq!(outcome.patched_image_pcm.as_deref(), Some(local.as_slice()));
    }

    // ------------------------------------------------------------------
    // R111：单 session 混合盘 TOC 匹配 / 重定向 SSRF / 单遍偏移扫描 /
    // CPU 与网络预算分离
    // ------------------------------------------------------------------

    #[test]
    fn parse_ctdb_toc_audio_frames_without_session_gap_only_for_single_session_mixed() {
        // 纯音频：两种口径一致。
        assert_eq!(
            parse_ctdb_toc_audio_frames_without_session_gap("0:15000:45000:67500"),
            Some(67_500)
        );
        assert_eq!(
            parse_ctdb_toc_audio_frames_without_session_gap("0:15000:45000:67500"),
            parse_ctdb_toc_audio_frames("0:15000:45000:67500")
        );
        // 多 session CD-Extra：带 gap = 18600，不带 gap = 30000（口径不可混用）。
        assert_eq!(
            parse_ctdb_toc_audio_frames("0:15000:-30000:40000"),
            Some(18_600)
        );
        assert_eq!(
            parse_ctdb_toc_audio_frames_without_session_gap("0:15000:-30000:40000"),
            Some(30_000)
        );
        // 单 session 混合盘（数据轨紧跟音频区，无 11400 gap）：带 gap 会下溢失败，
        // 只有「不扣 gap」能反推出真实音频长度。
        assert_eq!(parse_ctdb_toc_audio_frames("0:30:-60:100"), None);
        assert_eq!(
            parse_ctdb_toc_audio_frames_without_session_gap("0:30:-60:100"),
            Some(60)
        );
        // 非法输入仍 fail closed。
        for invalid in ["", "0", "0:0:1000", "0:1000:-900", "-1000:-500:0"] {
            assert_eq!(
                parse_ctdb_toc_audio_frames_without_session_gap(invalid),
                None,
                "{invalid:?}"
            );
        }
    }

    /// 单 session 混合盘（音频 leadout 由 Full TOC 精确覆盖为数据轨起点）。
    fn single_session_mixed_toc() -> Toc {
        Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (30, TrackKind::Audio, None),
                (60, TrackKind::Data, None),
            ],
            100,
        )
        .unwrap()
        .with_audio_leadout_override(60)
        .unwrap()
    }

    #[test]
    fn verify_matches_single_session_mixed_disc_entry_by_audio_frames() {
        let toc = single_session_mixed_toc();
        assert!(toc_is_single_session_mixed(&toc));
        assert_eq!(toc.audio_leadout_lba(), Some(60));
        assert_eq!(ctdb_toc_string(&toc).as_deref(), Some("0:30:-60:100"));
        let (_, reference) = frames_image(60, 0x51A1);
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let entry_crc = ctdb_crc32(&reference, stride).unwrap();
        // 另一种 Track 01 起点的同长度 pressing（单 session 混合盘）。
        let entry_toc = "150:180:-210:250";
        assert_eq!(parse_ctdb_toc_audio_frames(entry_toc), None);
        assert_eq!(
            parse_ctdb_toc_audio_frames_without_session_gap(entry_toc),
            Some(60)
        );
        assert!(toc_matches_local_audio_frames(
            &toc,
            "0:30:-60:100",
            60,
            entry_toc
        ));
        // 多 session 盘不得误用「不扣 gap」口径：本地音频长度 18600 ≠ 无 gap 的 30000。
        assert!(!toc_matches_local_audio_frames(
            &toc,
            "0:30:-60:100",
            60,
            "0:15000:-30000:40000"
        ));

        // 本地是相对数据库参考压片的 +48 偏移 pressing：必须命中第二轮跨压片匹配。
        let local = shifted_pressing_image(&reference, 48, 0x7E57);
        let xml = cross_pressing_xml(entry_crc, 4, stride / 2, &[], None, entry_toc);
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock);
        let (report, _) = client.verify_with_report(&toc, &local, &HttpGate::never());
        assert_eq!(report.status, "verified", "{report:?}");
        assert_eq!(report.matched_offset, Some(48));
        let CtdbVerdict::Verified(verified) = &report.verdict else {
            panic!("应 verified：{report:?}");
        };
        assert_eq!(verified.stride, stride);
    }

    #[test]
    fn offset_scanner_resolves_multiple_cross_pressing_targets_in_one_pass() {
        let stride = 4704u32;
        let m = 3usize;
        let total_symbols = (m + 2) * stride as usize;
        let local = prng_image(total_symbols, 0x5CA1_2E);
        // 两个不同压片偏移各自对应的数据库 target（同一 local 镜像的两条假设）。
        let target_plus = ctdb_crc32_at_offset(&local, stride, 48).unwrap();
        let target_minus = ctdb_crc32_at_offset(&local, stride, -102).unwrap();
        let mut targets = HashSet::new();
        targets.insert(target_plus);
        targets.insert(target_minus);
        targets.insert(0xDEAD_BEEF);

        let scanner = CtdbOffsetCrcScanner::build(&local, stride, &|| false)
            .unwrap()
            .unwrap();
        let found = scanner.find_all_offsets(&targets, &|| false).unwrap();
        assert_eq!(found.len(), 2, "未知 target 不应产出结果：{found:?}");
        assert_eq!(found.get(&target_plus), Some(&48));
        assert_eq!(found.get(&target_minus), Some(&-102));
        // 兼容单 target 入口：结果与批处理完全一致（最小 |offset| 优先）。
        assert_eq!(
            find_ctdb_crc32_offset(&local, stride, target_plus),
            Some(48)
        );
        assert_eq!(
            find_ctdb_crc32_offset(&local, stride, target_minus),
            Some(-102)
        );
        assert_eq!(find_ctdb_crc32_offset(&local, stride, 0xDEAD_BEEF), None);
    }

    #[test]
    fn offset_scanner_cancels_cleanly_build_and_scan() {
        let stride = 4704u32;
        let m = 3usize;
        let total_symbols = (m + 2) * stride as usize;
        let local = prng_image(total_symbols, 0xC0FF_EE);
        // 构建阶段（全盘 CORE）取消：直接 Err，不返回半成品 scanner。
        assert!(CtdbOffsetCrcScanner::build(&local, stride, &|| true).is_err());
        // 扫描阶段每 256 个偏移检查一次：未知 target 会扫到很远，取消即 Err。
        let scanner = CtdbOffsetCrcScanner::build(&local, stride, &|| false)
            .unwrap()
            .unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let cancel = || calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 1;
        let mut targets = HashSet::new();
        targets.insert(0x1234_5678);
        assert!(scanner.find_all_offsets(&targets, &cancel).is_err());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "第 2 次检查（scanned=256）必须命中取消"
        );
    }

    #[test]
    fn verify_caps_cross_pressing_candidates_and_prefers_high_confidence() {
        let stride = 4704u32;
        let m = 3usize;
        let total_symbols = (m + 2) * stride as usize;
        let frames = u32::try_from(total_symbols * 2 / BYTES_PER_SECTOR as usize).unwrap();
        let toc = Toc::from_starts(&[0], frames).unwrap();
        let toc_string = ctdb_toc_string(&toc).unwrap();
        let reference = prng_image(total_symbols, 0xCAFE_2026);
        let entry_crc = ctdb_crc32(&reference, stride).unwrap();
        let local = shifted_pressing_image(&reference, 48, 0xF00D);
        let total_entries = MAX_CROSS_PRESSING_VERIFY_ENTRIES + 6;

        let build_xml = |real_confidence: u32| {
            let mut xml = String::from(r#"<ctdb status="stable">"#);
            for index in 0..total_entries {
                let (crc, confidence, entry_toc) = if index + 1 == total_entries {
                    (entry_crc, real_confidence, toc_string.as_str())
                } else {
                    // 无关 CRC：只增加候选数量，不参与匹配。
                    (0xDEAD_0000u32 + index as u32, 10, toc_string.as_str())
                };
                xml.push_str(&format!(
                    r#"<entry id="{index}" crc32="{crc:08X}" confidence="{confidence}" npar="4" stride="{}" toc="{entry_toc}"/>"#,
                    stride / 2
                ));
            }
            xml.push_str("</ctdb>");
            xml
        };

        // 真实 entry confidence 最高 → 排序后在 cap 内，仍能跨压片 verified。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), build_xml(99));
        let client = test_client(mock);
        let (report, _) = client.verify_with_report(&toc, &local, &HttpGate::never());
        assert_eq!(report.status, "verified", "{report:?}");
        assert_eq!(report.matched_offset, Some(48));

        // 真实 entry confidence 最低（且 entry 数量 > cap）→ 被截断，不得全盘重扫；
        // 更重要的是：截断 ≠ 校验不通过，必须返回 Unavailable + 稳定码，绝不 mismatch。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), build_xml(1));
        let client = test_client(mock);
        let (report, _) = client.verify_with_report(&toc, &local, &HttpGate::never());
        assert_eq!(report.status, "unavailable", "{report:?}");
        let CtdbVerdict::Unavailable { message } = &report.verdict else {
            panic!("截断搜索必须返回 Unavailable（不得 mismatch）：{report:?}");
        };
        assert!(
            message.contains(TOO_MANY_CANDIDATES_CODE),
            "必须带 TOO_MANY_CANDIDATES 稳定码：{message}"
        );
        assert!(
            !matches!(&report.verdict, CtdbVerdict::Mismatch { .. }),
            "截断搜索不得判定 mismatch：{report:?}"
        );
    }

    #[test]
    fn invalid_strides_never_evict_valid_stride_from_verify_cache() {
        // P1-2 回归：20 条垃圾 stride 排在有效 entry 之前，不得挤占第一轮的
        // MAX_VERIFY_UNIQUE_STRIDES 个缓存槽，导致有效 entry 被跳过并误报结论。
        //
        // 15 帧镜像：内部 stride 5880 合法（17640 / 5880 = 3），默认 11760 非法
        // （17640 / 11760 = 1 < 3），因此垃圾 entry 的默认候选也全是非法 stride。
        let (toc, reference) = frames_image(15, 0x1E_A600);
        let valid_stride = 5_880u32;
        assert!(ctdb_stride_is_valid_for_image(
            reference.len(),
            valid_stride
        ));
        assert!(
            !ctdb_stride_is_valid_for_image(reference.len(), CTDB_DEFAULT_STRIDE_SAMPLES),
            "测试前置：默认 stride 必须对该短镜像非法"
        );
        let expected = ctdb_crc32(&reference, valid_stride).unwrap();
        // 故意给一个与本地音频长度不匹配的 toc：第二轮跨压片搜索不会替第一轮
        // 「兜底」命中，回归只检验第一轮缓存槽行为（否则测试无法区分修复前后）。
        let non_matching_toc = "0:30";
        let mut xml = String::from(r#"<ctdb status="stable">"#);
        for index in 0..20u32 {
            // XML stride × 2 远大于镜像：O(1) 合法性检查必然拒绝。
            let garbage_xml_stride = 20_000 + index * 100;
            assert!(!ctdb_stride_is_valid_for_image(
                reference.len(),
                garbage_xml_stride * 2
            ));
            xml.push_str(&format!(
                r#"<entry id="{index}" crc32="DEAD{index:04X}" confidence="50" npar="4" stride="{garbage_xml_stride}" toc="{non_matching_toc}"/>"#
            ));
        }
        // XML stride 2940 → candidate_strides() 的内部 stride 5880（samples）。
        xml.push_str(&format!(
            r#"<entry id="99" crc32="{expected:08X}" confidence="9" npar="4" stride="2940" toc="{non_matching_toc}"/>"#
        ));
        xml.push_str("</ctdb>");

        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock);
        let (report, _) = client.verify_with_report(&toc, &reference, &HttpGate::never());
        assert_eq!(report.status, "verified", "{report:?}");
        let CtdbVerdict::Verified(verified) = &report.verdict else {
            panic!("有效 stride 不得被 20 条垃圾 stride 挤出缓存：{report:?}");
        };
        assert_eq!(verified.stride, valid_stride);
        assert_eq!(verified.matched_offset, None);
        assert!(
            !verified.toc_matches,
            "entry toc 与本地不同：精确 CTDBID 命中仍成立，但不得谎报 toc 一致"
        );
    }

    #[test]
    fn lookup_and_parity_reject_cross_host_redirects() {
        // lookup：302 跟随重定向后落到非 CTDB 主机 → 确定性拒绝（不重试）。
        let mock = Arc::new(MockTransport::new());
        mock.push_response(
            HttpResponse::new(302, None::<String>, Vec::new())
                .with_final_url("https://evil.example/x"),
        );
        let client = test_client(mock.clone());
        let (outcome, _) = client.lookup_with(&sample_toc(700), &HttpGate::never());
        let CtdbLookup::Network { message } = outcome else {
            panic!("跨域重定向必须映射为「未校验（网络）」：{outcome:?}");
        };
        assert!(
            message.contains(REDIRECT_REJECTED_CODE),
            "必须带稳定重定向拒绝码：{message}"
        );
        assert_eq!(mock.request_count(), 1, "确定性拒绝不得重试");
        let urls = mock.request_urls();
        assert!(urls[0].starts_with("http://db.cuetools.net/"));

        // parity：302 重定向到非 CTDB 主机（含 IP 字面量）→ 拒绝使用响应。
        let entry = parity_entry(4, &syndrome_base64(&[1, 2, 3, 4]));
        for evil in ["https://evil.example/x", "http://127.0.0.1/evil"] {
            let mock = Arc::new(MockTransport::new());
            mock.push_response(
                HttpResponse::new(302, None::<String>, Vec::new()).with_final_url(evil),
            );
            let client = test_client(mock.clone());
            let error = client
                .fetch_parity_with(&entry, 4, &HttpGate::never())
                .unwrap_err();
            assert_eq!(error.code, repair::CODE_DOWNLOAD_FAILED);
            assert!(
                error.message.contains(REDIRECT_REJECTED_CODE),
                "{evil}: {}",
                error.message
            );
            assert_eq!(mock.request_count(), 1, "{evil}: 确定性拒绝不得重试");
        }
    }

    #[test]
    fn repair_ignores_expired_http_deadline_for_local_cpu_but_respects_user_cancel() {
        // 完整 repair 链路：调用方 gate 的 deadline 已过期（模拟本地 CPU 计算吃掉
        // 网络 deadline）时，lookup + parity 下载仍必须成功——网络预算独立记账，
        // 本地 CPU 只看用户取消。
        let (toc, pristine) = frames_image(30, 0x7777);
        let layout = ImageLayout::from_image_len(pristine.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        let parity = local_syndrome(&pristine, &layout, 4, &fail_if_cancelled).unwrap();
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        let index = layout.symbol_index(3, 0).unwrap();
        corrupted[index * 2] ^= 0x11;
        let xml = xml_with_entry(
            ctdb_id,
            5,
            4,
            &[],
            &syndrome_base64(&parity.column_zero()),
            &ctdb_toc_string(&toc).unwrap(),
        );
        let expired = HttpGate::new(
            &ignore_cancel,
            Some(Instant::now() - Duration::from_secs(1)),
        );
        assert!(expired.is_expired());
        assert!(!expired.is_cancelled());

        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml.clone());
        mock.push_response(HttpResponse::new(
            206,
            Some("application/octet-stream"),
            parity.to_parity_bytes(),
        ));
        let client = test_client(mock.clone());
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &expired);
        assert_eq!(outcome.report.status, "applied", "{:?}", outcome.report);
        assert_eq!(
            outcome.patched_image_pcm.as_deref(),
            Some(pristine.as_slice())
        );
        assert_eq!(mock.request_count(), 2, "lookup + parity 必须真实发出");

        // 同一过期 deadline 但用户取消 → 仍立即 cancelled，且零网络请求。
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        let client = test_client(mock.clone());
        let cancelled = AtomicBool::new(true);
        let check = || cancelled.load(Ordering::Relaxed);
        let cancelled_gate = HttpGate::new(&check, Some(Instant::now() - Duration::from_secs(1)));
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &cancelled_gate);
        assert_eq!(outcome.report.status, "cancelled", "{:?}", outcome.report);
        assert_eq!(outcome.report.error_code, Some(repair::CODE_CANCELLED));
        assert!(outcome.patched_image_pcm.is_none());
        assert_eq!(mock.request_count(), 0, "取消后不得发网络请求");
    }

    #[test]
    fn find_ctdb_crc32_offset_with_cancel_aborts_cleanly_including_small_m() {
        let (_, image) = frames_image(30, 0x3333);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let cancel_always = || {
            calls.fetch_add(1, Ordering::Relaxed);
            true
        };
        assert_eq!(
            find_ctdb_crc32_offset_with_cancel(
                &image,
                DEFAULT_STRIDE_SYMBOLS,
                0xDEAD_BEEF,
                &cancel_always
            ),
            Err(())
        );
        assert!(calls.load(Ordering::Relaxed) >= 1);

        // small_m (m == 1) 路径也必须立即响应取消。
        let small_image = vec![0x5Au8; 3 * 200 * 2]; // stride=200 → m=1, half=100
        assert_eq!(
            find_ctdb_crc32_offset_with_cancel(&small_image, 200, 0x1234_5678, &|| true),
            Err(())
        );
    }

    #[test]
    fn toc_matches_local_audio_frames_supports_custom_full_toc_session_gap() {
        // Full-TOC 自定义 11900 帧 session 间隙（音频 0..1000，数据轨 12900，lead-out 15000）。
        let toc = Toc::new(
            vec![
                crate::cd::toc::Track::audio(1, 0),
                crate::cd::toc::Track::data(2, 12_900),
            ],
            15_000,
        )
        .unwrap()
        .with_audio_leadout_override(1_000)
        .unwrap();
        let local_toc_str = ctdb_toc_string(&toc).unwrap();
        // 另一压片 Track 1 pregap 偏移 +32 帧，但音频长度仍为 1000、间隙仍为 11900：
        assert!(toc_matches_local_audio_frames(
            &toc,
            &local_toc_str,
            1_000,
            "32:-12932:15032"
        ));
        // 间隙不符（例如按 11400 计算则音频长为 1500 ≠ 1000）不得误匹配：
        assert!(!toc_matches_local_audio_frames(
            &toc,
            &local_toc_str,
            1_000,
            "32:-13932:16032"
        ));
    }

    #[test]
    fn repair_offline_parity_download_reports_download_failed_not_network_budget() {
        let (toc, pristine) = frames_image(30, 0x9999);
        let layout = ImageLayout::from_image_len(pristine.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        let parity = local_syndrome(&pristine, &layout, 4, &fail_if_cancelled).unwrap();
        let ctdb_id = ctdb_crc32(&pristine, DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut corrupted = pristine.clone();
        let index = layout.symbol_index(2, 0).unwrap();
        corrupted[index * 2] ^= 0x22;
        let xml = xml_with_entry(
            ctdb_id,
            5,
            4,
            &[],
            &syndrome_base64(&parity.column_zero()),
            &ctdb_toc_string(&toc).unwrap(),
        );
        let mock = Arc::new(MockTransport::new());
        mock.push_bytes(Some("text/xml"), xml);
        // 模拟 parity 下载离线/DNS 失败（重试用尽）。
        for _ in 0..8 {
            mock.push_error("DNS lookup failed");
        }
        let client = test_client(mock);
        let outcome = client.repair_with(&toc, &corrupted, &base_options(), &HttpGate::never());
        assert_eq!(outcome.report.status, "failed");
        assert_eq!(
            outcome.report.error_code,
            Some(repair::CODE_DOWNLOAD_FAILED)
        );
        assert!(
            !outcome.report.message.contains("网络预算已用尽"),
            "离线/DNS 失败不得误报为网络预算耗尽：{}",
            outcome.report.message
        );
    }
}
