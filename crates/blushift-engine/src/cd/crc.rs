//! 校验和：AccurateRip 每轨 CRC v1/v2（+ 450 帧偏移检测 CRC）、EAC CRC32、
//! CTDB 整盘 CRC32。
//!
//! ## AccurateRip v1/v2 逐轨 CRC（精确规格）
//!
//! 依据 cyanrip `src/checksums.h::crip_process_checksums()` 与 whipper
//! `src/accuraterip-checksum.c`（两者逐行一致，均通过真实光盘/AR 数据库回归）：
//!
//! - 把 16-bit stereo 44.1 kHz **小端 PCM** 按每 2 个 sample（= 4 字节）读成
//!   一个 `u32`：低 16 位 = 左声道，高 16 位 = 右声道（一个 u32 = 一个
//!   stereo sample-pair）；每个扇区 588 个 u32；
//! - 位置权重 `k` 在**本轨内**从 1 开始递增（不是全盘绝对位置）；
//! - `v1 = Σ (u32[k] × k) mod 2^32`（只取 64 位乘积低 32 位）；
//! - `v2 = v1 + Σ high32(u32[k] × k) mod 2^32`（低 32 位与高 32 位分别累加，
//!   修掉 v1 中右声道部分位不参与运算的盲区；两条记录在数据库独立存在，
//!   客户端应同时算、任一命中即视为精确）；
//! - **首轨**跳过开头 5 个扇区（`2940` 个 u32），**末轨**跳过结尾 5 个扇区；
//! - 边界语义严格照抄参考实现：循环中先判断 `k ∈ [from, to]` 再加权，其中
//!   `from = 2940`（首轨）、`to = len - 2940`（末轨），比较均为闭区间。因此
//!   首轨实际从第 2940 个 sample-pair 开始加权（相当于跳过前 2939 个），末轨
//!   加权到倒数第 2940 个为止（跳过最后 2940 个）——单轨盘共排除 5879 个
//!   sample-pair。这是参考实现（cyanrip / whipper / CUETools 一致）的既有语义，
//!   照抄才能与 AR 数据库对齐，不要"修正"成 2940/2940。
//!
//! 首/末轨标志由 TOC 决定：按 TOC 序号第一个**音频**轨为 first、最后一个音频轨
//! 为 last；HTOA 不参与（HTOA 不属于任何轨）。
//!
//! ## gap 归属（AccurateRip 输入 PCM 的范围，重要）
//!
//! AccurateRip 每轨 CRC 的输入是该轨 **INDEX 01 → 下一轨 INDEX 01** 的 PCM：
//!
//! - **不含本轨自身的 INDEX 00**（本轨 pregap 音频在上一轨尾部 / 或按 gap
//!   策略被丢弃，不属于本轨）；
//! - **包含下一轨的 INDEX 00**（gap 音频按 EAC/cyanrip 默认追加到前轨）；
//! - HTOA 不属于任何 TOC 轨道，单次读盘时单独抓取，不进入任何轨的 CRC。
//!
//! ## 其它 CRC
//!
//! - [`eac_crc32`]：EAC 风格逐轨 "Copy CRC"，即标准 CRC-32（IEEE 802.3，反射，
//!   初值 0xFFFF_FFFF，末尾异或 0xFFFF_FFFF）对整轨 PCM 字节流；对应 EAC 的
//!   `Null samples used in CRC calculations : Yes`（null sample 也参与 CRC）；
//! - [`ctdb_crc32`]：CTDBID（整盘镜像 CRC32），按 CUETools 的 `stride` /
//!   `laststride` 公式**双端裁剪**（见函数文档）—— 二期 CTDB verify 用；
//!   规格来自 r8 + CUETools `AccurateRip.cs::CTDBCRC` / `CDRepair.cs` 对照。

use std::error::Error;
use std::fmt;

/// 每个 CD 扇区的 stereo sample-pair（u32）数量：2352 / 4 = 588。
pub const SECTOR_SAMPLE_PAIRS: u32 = 588;

/// AccurateRip 首/末轨跳过的 sample-pair 数：5 扇区 × 588 = 2940。
pub const SKIP_SAMPLE_PAIRS: u32 = 5 * SECTOR_SAMPLE_PAIRS;

/// 450 帧偏移检测 CRC 覆盖的 **sample-pair 下标**（0 基半开区间
/// `[POS_450_START, POS_450_END)`；权重 = 下标 − START + 1 = 1..=588）。
///
/// 对应「本轨第 450 个 CD 帧（0 基）起 1 个扇区」：450 × 588 = 264600 起，
/// 451 × 588 = 265188 止（exclusive）。旧注释写成「闭区间、1 基」与实现不符。
const POS_450_START: u64 = 450 * SECTOR_SAMPLE_PAIRS as u64; // 264600
const POS_450_END: u64 = 451 * SECTOR_SAMPLE_PAIRS as u64; // 265188

/// CUETools CTDB `stride` 的默认值（单位：单个 16-bit sample，即 stereo
/// sample-pair × 2）：`10 × 588 × 2 = 11760`，半长 = 10 个扇区。
///
/// 对应 CUETools `CUEToolsDB.Init()` 里的 `new CDRepairEncode(ar, 10 * 588 * 2)`；
/// CTDB 服务器响应里的 `stride` 字段决定实际值，客户端必须用同一值才能复算
/// CTDBID（`DBEntry.stride == verify.Stride` 时才能比对）。
pub const CTDB_DEFAULT_STRIDE_SAMPLES: u32 = 10 * 588 * 2;
/// 默认 stride 对应的双端裁剪「半长」（扇区数，10）。
pub const CTDB_DEFAULT_HALF_STRIDE_SECTORS: u32 = 10;
/// （兼容旧名）默认首端裁剪扇区数——现在尾端裁剪由 stride/laststride 公式决定。
#[deprecated(note = "CTDB 尾裁不是固定 10 扇区；请用 ctdb_crc32(image, stride)")]
pub const CTDB_TRIM_SECTORS: u32 = CTDB_DEFAULT_HALF_STRIDE_SECTORS;
/// 扇区字节数（16-bit stereo 44.1 kHz）。
pub const BYTES_PER_SECTOR: usize = 2352;

/// AccurateRip 逐轨 CRC 结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArChecksums {
    /// v1：只累加 64 位乘积的低 32 位。
    pub v1: u32,
    /// v2：同时累加高 32 位（v1 + Σ high32）。
    pub v2: u32,
}

/// 校验和计算错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrcError {
    /// PCM 字节数不是 4 的倍数（16-bit stereo 采样必须成对）。
    UnalignedPcm { bytes: usize },
    /// 镜像短于 CTDB 双端裁剪需要的字节数：至少 `3 × (stride/2) × 4` 字节
    /// （默认 30 扇区 = 70560 B），否则裁剪后无数据可算。
    ImageTooShort { bytes: usize, minimum: usize },
    /// CTDB `stride` 非法（必须是非 0 的偶数，且与镜像长度兼容）。
    InvalidStride { stride: u32 },
}

impl fmt::Display for CrcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CrcError::UnalignedPcm { bytes } => write!(
                f,
                "PCM 字节数 {bytes} 不是 4 的倍数（16-bit stereo sample-pair 必须完整）"
            ),
            CrcError::ImageTooShort { bytes, minimum } => {
                write!(
                    f,
                    "镜像只有 {bytes} 字节，CTDB 按 stride/laststride 裁剪后至少需要 {minimum} 字节"
                )
            }
            CrcError::InvalidStride { stride } => write!(
                f,
                "CTDB stride {stride} 非法：必须是非 0 的偶数（单位 = 16-bit sample）"
            ),
        }
    }
}

impl Error for CrcError {}

/// 计算 AccurateRip v1/v2 逐轨 CRC。
///
/// - `pcm_le_bytes`：该轨的 16-bit stereo little-endian PCM。范围是该轨
///   **INDEX 01 → 下一轨 INDEX 01**：**含下一轨 INDEX 00（pregap）**、
///   **不含本轨自身 INDEX 00**、不含 HTOA（HTOA 不属于任何 TOC 轨道）；
/// - `is_first_track`：该轨是 TOC 中第一个**音频**轨（跳过开头 5 扇区）；
/// - `is_last_track`：该轨是 TOC 中最后一个**音频**轨（跳过结尾 5 扇区）。
///
/// 单轨盘应两个标志都传 `true`。PCM 长度必须是 4 的倍数，否则返回
/// [`CrcError::UnalignedPcm`]（不 panic、不静默丢弃尾部字节）。
pub fn ar_crc_v1_v2(
    pcm_le_bytes: &[u8],
    is_first_track: bool,
    is_last_track: bool,
) -> Result<ArChecksums, CrcError> {
    if pcm_le_bytes.len() % 4 != 0 {
        return Err(CrcError::UnalignedPcm {
            bytes: pcm_le_bytes.len(),
        });
    }

    let sample_pairs = (pcm_le_bytes.len() / 4) as u64;
    let mut from: u64 = 0;
    let mut to: u64 = sample_pairs;
    if is_first_track {
        from += SKIP_SAMPLE_PAIRS as u64;
    }
    if is_last_track {
        // 真实轨道远长于 2940 sample-pair；短到无法跳过时按 0 处理（C 参考实现
        // 的 uint32 下溢在此场景下不可达，这里选择安全语义而不是复刻下溢）。
        to = to.saturating_sub(SKIP_SAMPLE_PAIRS as u64);
    }

    let mut v1: u32 = 0;
    let mut v2: u32 = 0;
    let mut position: u64 = 1;

    for chunk in pcm_le_bytes.chunks_exact(4) {
        let value = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if position >= from && position <= to {
            let product = (value as u64) * position;
            let low = product as u32;
            let high = (product >> 32) as u32;
            v1 = v1.wrapping_add(low);
            v2 = v2.wrapping_add(high).wrapping_add(low);
        }
        position += 1;
    }

    Ok(ArChecksums { v1, v2 })
}

/// 计算 AccurateRip 响应里每轨第二个 4 字节 CRC（常称 `checksum_450` /
/// Frame450CRC，用于读偏移检测）。
///
/// 规格照抄 cyanrip `src/checksums.h`：始终取**本轨第 450 帧起 1 个扇区**
/// （0 基半开 `[264600, 265188)` sample-pair，权重 1..=588），与首/末轨跳过
/// 区间无关（参考实现中该累加独立于 `acu_start/acu_end` 门限）。本任务的一期
/// AR 校验只需 v1/v2；此函数供后续偏移搜索/多 pressing 匹配使用。
///
/// 实现直接切片 `pcm[450×2352 .. 451×2352]`（O(1) 定位，不再扫描整轨）；
/// 轨道**不足 451 个完整 CD 帧**（`sample_pairs < 265188`，含只有 450.x 帧的
/// 截断输入）时返回 0 —— 不再返回半个扇区的和（旧实现边界 bug）。
pub fn ar_crc_450(pcm_le_bytes: &[u8]) -> Result<u32, CrcError> {
    if pcm_le_bytes.len() % 4 != 0 {
        return Err(CrcError::UnalignedPcm {
            bytes: pcm_le_bytes.len(),
        });
    }

    let sample_pairs = (pcm_le_bytes.len() / 4) as u64;
    if sample_pairs < POS_450_END {
        return Ok(0);
    }
    let start = POS_450_START as usize; // 0 基 sample-pair 下标（含）= 264600
    let end = POS_450_END as usize; // exclusive = 265188

    let mut sum: u32 = 0;
    for (offset, chunk) in pcm_le_bytes[start * 4..end * 4].chunks_exact(4).enumerate() {
        let value = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let weight = offset as u32 + 1; // 1..=588
        sum = sum.wrapping_add(value.wrapping_mul(weight));
    }
    Ok(sum)
}

/// 标准 CRC-32（IEEE 802.3 / zlib / EAC "Copy CRC"）查找表。
///
/// 反射多项式 `0xEDB8_8320`、初值 `0xFFFF_FFFF`、末尾异或 `0xFFFF_FFFF`；
/// 编译期生成（`const fn`，零运行时初始化、零新增依赖）。
const CRC32_TABLE: [u32; 256] = build_crc32_table();

const fn build_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0usize;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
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

/// 标准 CRC-32（IEEE 802.3 / zlib / EAC "Copy CRC"）：反射多项式 0xEDB88320，
/// 初值 0xFFFF_FFFF，末尾异或 0xFFFF_FFFF。
///
/// 使用 256 项查表：783 MB 整盘镜像约 7.8 亿次查表迭代（旧逐位实现约 63 亿次
/// 串行迭代）；对应 EAC log 的 `Null samples used in CRC calculations : Yes`
/// （null sample 正常参与 CRC，不做剔除）。
pub fn eac_crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for byte in bytes {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ *byte as u32) & 0xFF) as usize];
    }
    crc ^ 0xFFFF_FFFF
}

/// CTDBID：整盘音频镜像的 CRC32，按 CUETools `stride`/`laststride` 公式双端裁剪。
///
/// ## 规格（CUETools `AccurateRip.cs::CTDBCRC` + `CDRepair.cs`）
///
/// CUETools 的 `stride` 单位是**单个 16-bit sample**（= stereo sample-pair × 2），
/// 默认 `10 * 588 * 2 = 11760`（见 [`CTDB_DEFAULT_STRIDE_SAMPLES`]）；服务器响应
/// 的 `stride` 字段决定实际值，客户端必须用同一 stride 才能复算 CTDBID。
///
/// 设镜像共 `P` 个 stereo sample-pair（`image_pcm.len() / 4`）：
///
/// ```text
/// prefix_pairs = stride / 2                       # 默认 5880 pairs = 10 扇区
/// laststride   = stride + (P * 2) % stride        # 11760 + 2*(P % 5880)
/// suffix_pairs = laststride / 2                   # 5880 + (P % 5880) pairs
/// CTDBID       = CRC32(image[prefix_pairs*4 .. (P - suffix_pairs)*4])
/// ```
///
/// 即**首端固定裁 stride/2（默认 10 扇区），尾端裁 laststride/2 = stride/2 +
/// (P % (stride/2))**；按整扇区镜像换算，默认尾裁 **10–19 扇区**（总长为 10
/// 扇区整数倍时恰好 10）。旧实现固定双端各 10 扇区，在约 90% 真实 CD 上 CTDBID
/// 必然不匹配。
///
/// 与 [`eac_crc32`] 同一 CRC-32 参数（null sample 参与 CRC）。PCM 必须 4 字节
/// 对齐（16-bit stereo sample-pair 完整）；`stride` 必须是非 0 偶数。
///
/// ## 输入契约（Major ⑦）
///
/// `image_pcm` 必须是**整盘音频镜像**：从 **Track 01 INDEX 01** 开始、到音频区
/// lead-out 结束，**不含 Track 01 pregap / HTOA**（对照 CUETools
/// `AccurateRip.cs:408`，CTDB 镜像排除 `TOC.Pregap`）。若调用方直接喂入含 HTOA
/// 的整轨 PCM，会静默算出错误的 CTDBID（长度/偏移都对不上），本函数无法校验
/// 内容范围，只能由调用方保证。
///
/// ## 最小长度
///
/// 公式决定 `prefix_pairs + suffix_pairs = 2*prefix_pairs + (P % prefix_pairs)`，
/// 因此 `P < 3*prefix_pairs` 时裁剪后无数据；最小输入为
/// `3 × prefix_pairs × 4` 字节（默认 30 扇区 = 70560 B）。旧实现的
/// `prefix_bytes + suffix_bytes + 4` 会随 P 变化且失真（例如 P=5000 pairs 报
/// 67044 B，调用方按此提供仍然失败）。
pub fn ctdb_crc32(image_pcm: &[u8], stride: u32) -> Result<u32, CrcError> {
    if image_pcm.len() % 4 != 0 {
        return Err(CrcError::UnalignedPcm {
            bytes: image_pcm.len(),
        });
    }
    if stride == 0 || stride % 2 != 0 {
        return Err(CrcError::InvalidStride { stride });
    }

    let total_pairs = image_pcm.len() / 4;
    let prefix_pairs = (stride / 2) as usize;
    let prefix_bytes = prefix_pairs.checked_mul(4).ok_or(CrcError::ImageTooShort {
        bytes: image_pcm.len(),
        minimum: usize::MAX,
    })?;
    // P < 3*prefix 时裁剪后无数据（P < 2*prefix 连双端都放不下）。
    let minimum = prefix_bytes.checked_mul(3).ok_or(CrcError::ImageTooShort {
        bytes: image_pcm.len(),
        minimum: usize::MAX,
    })?;
    if image_pcm.len() < minimum {
        return Err(CrcError::ImageTooShort {
            bytes: image_pcm.len(),
            minimum,
        });
    }

    // CUETools：laststride = stride + (finalSampleCount * 2) % stride。
    // finalSampleCount 是 stereo sample-pair 数，×2 换算成单个 16-bit sample。
    let stride_u64 = stride as u64;
    let laststride = stride_u64 + ((total_pairs as u64) * 2) % stride_u64;
    let suffix_pairs = (laststride / 2) as usize;
    // 已保证 len >= 3*prefix_bytes，而 suffix_pairs <= 2*prefix_pairs - 1，
    // 故切片区间非空且不越界；仍用 checked_mul 防御 32 位平台。
    let suffix_bytes = suffix_pairs.checked_mul(4).ok_or(CrcError::ImageTooShort {
        bytes: image_pcm.len(),
        minimum: usize::MAX,
    })?;

    Ok(eac_crc32(
        &image_pcm[prefix_bytes..image_pcm.len() - suffix_bytes],
    ))
}

/// [`ctdb_crc32`] 的默认 stride 便捷入口（`10 * 588 * 2`，半长 10 扇区）。
pub fn ctdb_crc32_default(image_pcm: &[u8]) -> Result<u32, CrcError> {
    ctdb_crc32(image_pcm, CTDB_DEFAULT_STRIDE_SAMPLES)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 与 Python 参考脚本完全一致的确定性 PCM 生成器：
    /// `u32[i] = (i * 2654435761 + seed) mod 2^32`（LE 编码）。
    /// 期望 CRC 由独立 Python 实现（镜像 cyanrip checksums.h）计算。
    fn pattern_pcm(sample_pairs: u32, seed: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(sample_pairs as usize * 4);
        for i in 0..sample_pairs {
            let value = (i as u64)
                .wrapping_mul(2_654_435_761)
                .wrapping_add(seed as u64) as u32;
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn ar_crc_real_world_vector_first_track() {
        let pcm = pattern_pcm(300_000, 1);
        let crc = ar_crc_v1_v2(&pcm, true, false).unwrap();
        assert_eq!(crc.v1, 0xD7E7_CDAE);
        assert_eq!(crc.v2, 0x14DF_B472);
    }

    #[test]
    fn ar_crc_real_world_vector_middle_track() {
        let pcm = pattern_pcm(7_000, 2);
        let crc = ar_crc_v1_v2(&pcm, false, false).unwrap();
        assert_eq!(crc.v1, 0xCDF8_3650);
        assert_eq!(crc.v2, 0xCEB3_1D04);
        // 中间轨不跳过首尾，且长度不足 450 帧 → 450 CRC 为 0
        assert_eq!(ar_crc_450(&pcm).unwrap(), 0);
    }

    #[test]
    fn ar_crc_real_world_vector_last_track() {
        let pcm = pattern_pcm(9_000, 3);
        let crc = ar_crc_v1_v2(&pcm, false, true).unwrap();
        assert_eq!(crc.v1, 0x1E4E_9C76);
        assert_eq!(crc.v2, 0x1EDA_9D66);
    }

    #[test]
    fn ar_crc_450_vector_on_long_first_track() {
        let pcm = pattern_pcm(300_000, 1);
        assert_eq!(ar_crc_450(&pcm).unwrap(), 0x83A1_E17A);
    }

    #[test]
    fn ar_crc_single_track_5000_pairs_is_empty_after_skips() {
        // from = 2940, to = 5000 - 2940 = 2060 → from > to，无 sample 参与
        let pcm = pattern_pcm(5_000, 4);
        let crc = ar_crc_v1_v2(&pcm, true, true).unwrap();
        assert_eq!(crc, ArChecksums { v1: 0, v2: 0 });
    }

    #[test]
    fn ar_crc_single_track_boundary_5880_pairs() {
        // from = 2940, to = 5880 - 2940 = 2940 → 只有第 2940 个 sample 参与
        let pcm = pattern_pcm(5_880, 5);
        let crc = ar_crc_v1_v2(&pcm, true, true).unwrap();
        assert_eq!(crc.v1, 0x8C52_EBC0);
        assert_eq!(crc.v2, 0x8C52_F05D);
    }

    #[test]
    fn ar_crc_single_track_5879_pairs_is_empty_after_skips() {
        let pcm = pattern_pcm(5_879, 6);
        let crc = ar_crc_v1_v2(&pcm, true, true).unwrap();
        assert_eq!(crc, ArChecksums { v1: 0, v2: 0 });
    }

    #[test]
    fn ar_crc_flags_change_result() {
        let pcm = pattern_pcm(10_000, 7);
        let middle = ar_crc_v1_v2(&pcm, false, false).unwrap();
        let first = ar_crc_v1_v2(&pcm, true, false).unwrap();
        let last = ar_crc_v1_v2(&pcm, false, true).unwrap();
        assert_ne!(middle, first);
        assert_ne!(middle, last);
        assert_ne!(first, last);
    }

    #[test]
    fn ar_crc_rejects_unaligned_pcm() {
        assert_eq!(
            ar_crc_v1_v2(&[0u8; 3], false, false),
            Err(CrcError::UnalignedPcm { bytes: 3 })
        );
        assert_eq!(
            ar_crc_450(&[0u8; 7]),
            Err(CrcError::UnalignedPcm { bytes: 7 })
        );
    }

    #[test]
    fn ar_crc_stereo_layout_is_low_left_high_right() {
        // 单个 sample-pair：L = 0x0001, R = 0x0002 → u32 = 0x0002_0001，weight 1
        let pcm = [0x01u8, 0x00, 0x02, 0x00];
        let crc = ar_crc_v1_v2(&pcm, false, false).unwrap();
        assert_eq!(crc.v1, 0x0002_0001);
        assert_eq!(crc.v2, 0x0002_0001); // 乘积不溢出 32 位，高 32 位为 0
    }

    #[test]
    fn eac_crc32_known_vectors() {
        // 标准 CRC-32 公开测试向量
        assert_eq!(eac_crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(eac_crc32(b""), 0);
        // Python 参考实现算出的 PCM 向量
        let pcm = pattern_pcm(300_000, 1);
        assert_eq!(eac_crc32(&pcm), 0xB472_8E10);
    }

    #[test]
    fn ctdb_crc32_uses_stride_and_laststride_trims() {
        // 默认 stride = 10*588*2 = 11760（半长 10 扇区）。
        // 20_000 pairs：prefix = 5880 pairs（10 扇区），
        // P*2 % stride = 40000 % 11760 = 4720 → laststride = 16480，
        // suffix = 8240 pairs（14 扇区）。期望值由独立 Python(zlib.crc32) 复算。
        let image = pattern_pcm(20_000, 0x1234_5678);
        assert_eq!(
            ctdb_crc32(&image, CTDB_DEFAULT_STRIDE_SAMPLES).unwrap(),
            0x2E3A_6362
        );
        assert_eq!(ctdb_crc32_default(&image).unwrap(), 0x2E3A_6362);
        // 尾裁不是固定 10 扇区：跨 10 扇区边界后必须按剩余扇区数变化。
        let prefix = (CTDB_DEFAULT_STRIDE_SAMPLES as usize / 2) * 4;
        let suffix = (5880 + (20_000 % 5880)) * 4;
        assert_eq!(
            ctdb_crc32(&image, CTDB_DEFAULT_STRIDE_SAMPLES).unwrap(),
            eac_crc32(&image[prefix..image.len() - suffix])
        );
    }

    #[test]
    fn ctdb_crc32_laststride_remainder_vectors() {
        // 345 扇区 = 202_860 pairs（非 10 扇区整数倍）：
        // prefix = 5880，P % 5880 = 2940 → suffix = 8820 pairs（15 扇区）。
        assert_eq!(
            ctdb_crc32(&pattern_pcm(202_860, 7), CTDB_DEFAULT_STRIDE_SAMPLES).unwrap(),
            0x44F0_333E
        );
        // 2_000_000 pairs：P % 5880 = 800 → suffix = 6680 pairs。旧固定双 10 扇区
        // 算法在这里必然算错，此向量钉死 laststride 公式。
        assert_eq!(
            ctdb_crc32(&pattern_pcm(2_000_000, 9), CTDB_DEFAULT_STRIDE_SAMPLES).unwrap(),
            0xE0D7_40E0
        );
        // 恰好 10 扇区整数倍（30 扇区 = 17640 pairs）→ laststride = stride，
        // 双端各裁 10 扇区（中间剩 10 扇区）。
        let image = pattern_pcm(17_640, 1);
        assert_eq!(
            ctdb_crc32(&image, CTDB_DEFAULT_STRIDE_SAMPLES).unwrap(),
            eac_crc32(&image[5_880 * 4..image.len() - 5_880 * 4])
        );
        // 双端裁剪吃掉全部数据（20 扇区 = 11760 pairs）→ ImageTooShort，
        // 不能返回对空切片算的"看起来合法"的 CRC32。
        assert!(matches!(
            ctdb_crc32(&pattern_pcm(11_760, 1), CTDB_DEFAULT_STRIDE_SAMPLES),
            Err(CrcError::ImageTooShort { .. })
        ));
    }

    #[test]
    fn ar_crc_450_requires_451_full_frames() {
        // Major ⑧：不足 451 个完整 CD 帧（含 450.x 帧的截断输入）必须返回 0，
        // 不能返回半个扇区的和。
        assert_eq!(ar_crc_450(&pattern_pcm(450 * 588, 5)).unwrap(), 0);
        assert_eq!(ar_crc_450(&pattern_pcm(450 * 588 + 587, 5)).unwrap(), 0);
        assert_eq!(ar_crc_450(&pattern_pcm(451 * 588 - 1, 5)).unwrap(), 0);

        // 恰好 451 帧：权重 1..=588，按 pattern 公式独立复算。
        let mut expected: u32 = 0;
        for offset in 0..588u64 {
            let index = 450 * 588 + offset;
            let value = (index.wrapping_mul(2_654_435_761).wrapping_add(5)) as u32;
            expected = expected.wrapping_add(value.wrapping_mul(offset as u32 + 1));
        }
        let full = pattern_pcm(451 * 588, 5);
        assert_eq!(ar_crc_450(&full).unwrap(), expected);
        // 更长的轨只取该扇区，结果不变
        assert_eq!(
            ar_crc_450(&pattern_pcm(452 * 588, 5)).unwrap(),
            expected,
            "450 CRC 只覆盖第 450 帧起 1 个扇区"
        );
    }

    #[test]
    fn ctdb_crc32_minimum_is_three_prefix_blocks() {
        // Major ⑦：最小输入 = 3 × (stride/2) × 4 = 30 扇区 = 70560 B，与 P 无关；
        // 20..=29 扇区一律 ImageTooShort，且 minimum 字段准确。
        let prefix_bytes = (CTDB_DEFAULT_STRIDE_SAMPLES as usize / 2) * 4;
        assert_eq!(prefix_bytes, 10 * BYTES_PER_SECTOR); // 23520
        for sectors in 20u32..=29 {
            assert_eq!(
                ctdb_crc32(&pattern_pcm(sectors * 588, 7), CTDB_DEFAULT_STRIDE_SAMPLES),
                Err(CrcError::ImageTooShort {
                    bytes: sectors as usize * 588 * 4,
                    minimum: prefix_bytes * 3,
                }),
                "{sectors} 扇区镜像应报 ImageTooShort"
            );
        }
        // 旧实现按 prefix+suffix+4 报 67044 B，调用方按此提供仍然失败。
        assert_eq!(
            ctdb_crc32(&pattern_pcm(5_000, 0), CTDB_DEFAULT_STRIDE_SAMPLES),
            Err(CrcError::ImageTooShort {
                bytes: 5_000 * 4,
                minimum: prefix_bytes * 3,
            })
        );
        // 恰好 30 扇区：双端各裁 10 扇区后的 CRC（边界可通过）。
        let image = pattern_pcm(30 * 588, 7);
        assert_eq!(
            ctdb_crc32(&image, CTDB_DEFAULT_STRIDE_SAMPLES).unwrap(),
            eac_crc32(&image[prefix_bytes..image.len() - prefix_bytes])
        );
    }

    #[test]
    fn ctdb_crc32_accepts_alternate_stride() {
        // 服务器响应 stride 可能不同；同一镜像不同 stride 必须得到不同结果，
        // 且用小 stride 时等价于按该 stride 的公式裁剪。
        let image = pattern_pcm(100_000, 0x0102_0304);
        let default = ctdb_crc32(&image, CTDB_DEFAULT_STRIDE_SAMPLES).unwrap();
        let other = ctdb_crc32(&image, 5 * 588 * 2).unwrap();
        assert_ne!(default, other);
        // 手工复算 stride = 5*588*2 = 5880：prefix = 2940 pairs（5 扇区）；
        // laststride = 5880 + (100000*2)%5880 = 5880 + 80 = 5960 → suffix = 2980 pairs。
        let stride = 5 * 588u32 * 2;
        let prefix = (stride / 2) as usize * 4;
        let laststride = stride as u64 + ((100_000u64 * 2) % stride as u64);
        let suffix = (laststride / 2) as usize * 4;
        assert_eq!(other, eac_crc32(&image[prefix..image.len() - suffix]));
    }

    #[test]
    fn ctdb_crc32_rejects_bad_input() {
        // 4 字节对齐失败（Blocking/Major 要求）
        let mut unaligned = pattern_pcm(20_000, 0x1234_5678);
        unaligned.push(0);
        assert_eq!(
            ctdb_crc32(&unaligned, CTDB_DEFAULT_STRIDE_SAMPLES),
            Err(CrcError::UnalignedPcm {
                bytes: unaligned.len()
            })
        );
        // stride 非法：0 / 奇数
        let image = pattern_pcm(20_000, 1);
        assert_eq!(
            ctdb_crc32(&image, 0),
            Err(CrcError::InvalidStride { stride: 0 })
        );
        assert_eq!(
            ctdb_crc32(&image, 11_759),
            Err(CrcError::InvalidStride { stride: 11_759 })
        );
        // 短镜像：裁剪后无数据
        assert!(matches!(
            ctdb_crc32(&pattern_pcm(5_000, 0), CTDB_DEFAULT_STRIDE_SAMPLES),
            Err(CrcError::ImageTooShort { .. })
        ));
        assert!(ctdb_crc32(&[], CTDB_DEFAULT_STRIDE_SAMPLES).is_err());
    }

    #[test]
    fn error_display_is_stable() {
        assert!(
            CrcError::UnalignedPcm { bytes: 3 }
                .to_string()
                .contains('3')
        );
        assert!(
            CrcError::ImageTooShort {
                bytes: 1,
                minimum: 2
            }
            .to_string()
            .contains("stride")
        );
        assert!(
            CrcError::InvalidStride { stride: 3 }
                .to_string()
                .contains('3')
        );
    }
}
