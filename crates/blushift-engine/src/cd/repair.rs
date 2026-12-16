//! R99/R104：实验性 CTDB parity 云端纠错（后端默认不执行、仅显式请求才运行；
//! UI R104 起默认开启）。
//!
//! SPDX-License-Identifier: GPL-3.0-or-later
//!
//! # 许可证与上游代码来源（GPL 合规声明）
//!
//! Blushift 整体已改为 **GPL-3.0-or-later**（见仓库根 `LICENSE`/`NOTICE`），
//! 因此本模块**允许并实际参考/移植** CUETools（GPL-2.0-or-later）的算法实现。
//! 复用清单：
//!
//! - CUETools `CUETools.Parity/RsDecode.cs`：`calcSigmaMBM`（Modified
//!   Berlekamp–Massey）、`chienSearch`（朴素循环版本；未移植 `chienFast` 优化）、
//!   `setLastErrorPos` —— [`calc_sigma_mbm`]/[`chien_search`] 为其 Rust 等价移植
//!   （C# unsafe 指针/日志域 → Rust Vec/域元素；分支/索引/迭代语义保持一致）。
//! - CUETools `CUETools.Parity/Galois.cs`：GF(2^16) `0x1100B` exp/log 表、
//!   `toPos`/`mulExp`/`divExp`/`makeEncodeGx`、`doForney` —— 本文件
//!   [`Gf16Tables`]/[`do_forney`] 为其等价移植。
//! - CUETools `CUETools.Parity/Parity2Syndrome.cs`：`Parity2Syndrome`（offset=0）
//!   的变换公式 —— 本文件 [`local_syndrome`] 用等价的闭式求值 `d_s(α^i)` 实现
//!   （报告 §2.3 给出代数等价推导，§2.5 测试用移植的 LFSR+变换作黄金交叉验证）。
//! - CUETools `CUETools.AccurateRip/AccurateRip.cs`：`GetSyndrome`（offset=0）、
//!   `SyndromeCalc16`/`makeEncodeTable` 的 LFSR 语义、`InitCDRepair`/
//!   `stridecount`/`laststride` 与 CTDBID 裁剪口径 —— 本文件 [`ImageLayout`]
//!   与 [`local_syndrome`] 依其语义实现/校验。
//! - CUETools `CUETools.AccurateRip/CDRepair.cs`：`VerifyParity` 的
//!   「Δsyn → BM/Chien/Forney → 位置换算 `toPos*n + part` → 逐流纠错上限
//!   `npar/2` → 修后 CRC 终检」主流程 —— [`decode_stream`]/[`plan_repair`] 按其
//!   语义移植；v1 固定 `actualOffset=0`，因此未使用 `FindOffset` 与
//!   leadin/leadout 回绕分支。
//! - 上游版权：**CUETools Copyright (C) 2008-2024 Gregory S. Chudov /
//!   CUETools contributors**（GPL-2.0-or-later）；`RsDecode.cs` 原始实现来自
//!   **Masayuki Miyazaki 的 reed-solomon 项目**
//!   （<http://sourceforge.jp/projects/reedsolomon/>，版权声明随上游保留）。
//!
//! 以上上游代码按 GPL-2.0-or-later 授权，与本项目 GPL-3.0-or-later 兼容；
//! 移植后的本文件按 GPL-3.0-or-later 分发，保留上游版权与来源说明。
//! CTDB **数据库内容**（parity/syndrome 数据）按 CTDB wiki 为 public domain，
//! 仅运行时下载、不随包分发。
//!
//! # 数学模型
//!
//! CTDB parity 文件（`npar × stride × 2` 字节，无文件头）与 XML `syndrome`
//! 的语义可以用「GF(2^16) 上的多项式求值」描述（等价于上游 LFSR+变换，
//! 推导与上游交叉验证见 R99 报告 §2）：
//!
//! - 域：GF(2^16)，本原多项式 `0x1100B`，本原元 `α = 2`；
//! - `stride` 在 XML 中单位是 sample-pair（默认 5880）；内部符号数
//!   `S = stride × 2`（默认 11760，即 10 个 CD 扇区 = 10×588×2 个 16-bit sample）；
//! - 整盘镜像的 16-bit LE sample 序列按 `k` 分配 `流 s = k mod S`、
//!   `位置 pos = k div S`；每个流 `s ∈ [0,S)` 是一条 RS 码字；
//! - 码字数据 = 位置 `pos ∈ 1..=m` 的符号（`m = total_symbols/S − 2`；首、尾
//!   各一个 stride 是保护带，不参与码字，也无法修复）；与上游
//!   `CDRepair(stridecount = total/S − 2)` / `CDRepairFix.Write` 的区间一致；
//! - 采用传输顺序的数据多项式 `d_s(x) = Σ_t d_t x^{m-1-t}`，
//!   CTDB syndrome 即 **`syn[s][i] = d_s(α^i)`**（`i = 0..npar-1`），
//!   等价于上游 `GetSyndrome(offset=0)`（`SyndromeCalc16` LFSR + `Parity2Syndrome`）。
//! - parity 文件布局（u16 LE）：`file[i*S + s] = syn[s][i]`（= 上游
//!   `ParityToSyndrome.Syndrome2Bytes`），XML `syndrome` 属性 = 流 0 的 npar 个值。
//!
//! 因此差错向量 `e_t` 的 syndrome 为
//! `Δsyn[i] = Σ e_t α^{i(m-1-t)}`，是标准 Vandermonde 结构：
//! **错误位置参数 `X_t = α^{m-1-t}`**；上游 `chienSearch` 找到的 `ps = α^i`
//! 经 `toPos(stridecount, ps) = stridecount−1−log(ps)` 得到的正是本文件的
//! 位置 `t`，`doForney` 给出的错误值与上游逐位一致（见 [`decode_stream`]）。
//!
//! # 安全边界（v1，与 R98/R99 任务板一致）
//!
//! - 只支持 **offset = 0**（读偏移已验证且与 CTDB 参考对齐），不做 ±5880 偏移搜索；
//! - 只支持**整盘音频镜像**（从 Track 01 INDEX 01 起、不含 HTOA、不含尾部数据轨）；
//! - 首/尾保护带内的错误不可修：解码后必须重算 CTDBID + 逐轨 EAC CRC，全部
//!   与数据库记录逐位相等才算成功；任何不一致 → [`RepairError`]（调用方不得
//!   落盘 patched 结果，原镜像保持不变）；
//! - 每个流最多纠 `npar/2` 个符号错，超出即明确失败（不猜、不伪造成功）；
//! - 所有循环都可取消（`cancel` 闭包），并受 [`RepairLimits`] 计算预算约束。

use std::sync::OnceLock;

use crate::cd::toc::{BYTES_PER_SECTOR, Toc};

use super::online::ctdb::{
    check_track_crcs, ctdb_crc32_at_offset, ctdb_image_length_bytes, local_track_crcs_at_offset,
};
// ---------------------------------------------------------------------------
// 稳定错误码（与现有 `[CD_ONLINE_*]` / `[CD_*]` 风格一致；UI 可复制）
// ---------------------------------------------------------------------------

/// 功能未启用/用户未二次确认。
pub const CODE_DISABLED: &str = "CD_CTDB_REPAIR_DISABLED";
/// 当前盘/镜像不满足 v1 适用范围（偏移未验证、非整盘、有 HTOA、纯数据轨等）。
pub const CODE_NOT_APPLICABLE: &str = "CD_CTDB_REPAIR_NOT_APPLICABLE";
/// 数据库无该盘记录。
pub const CODE_NOT_IN_DB: &str = "CD_CTDB_REPAIR_NOT_IN_DB";
/// 条目无 parity 下载地址。
pub const CODE_NO_PARITY: &str = "CD_CTDB_REPAIR_NO_PARITY";
/// confidence 低于 2（实验功能默认拒绝；需要显式 opt-in）。
pub const CODE_LOW_CONFIDENCE: &str = "CD_CTDB_REPAIR_LOW_CONFIDENCE";
/// parity 下载/传输失败。
pub const CODE_DOWNLOAD_FAILED: &str = "CD_CTDB_REPAIR_PARITY_DOWNLOAD_FAILED";
/// parity 大小/布局/下载内容校验失败（尺寸不符、XML syndrome 不匹配等）。
pub const CODE_PARITY_INVALID: &str = "CD_CTDB_REPAIR_PARITY_INVALID";
/// 本地流 0 syndrome 与所有可搜索压片偏移都不匹配（参考压片/XML syndrome 不符）。
pub const CODE_PARITY_MISMATCH: &str = "CD_CTDB_REPAIR_PARITY_MISMATCH";
/// 错误数量超出 RS 纠错能力（某条流 > npar/2 个符号错，或位置落在保护带外）。
pub const CODE_TOO_MANY_ERRORS: &str = "CD_CTDB_REPAIR_TOO_MANY_ERRORS";
/// 计算预算耗尽（避免病态输入长时间占用；可重试更大预算）。
pub const CODE_TOO_COMPLEX: &str = "CD_CTDB_REPAIR_TOO_COMPLEX";
/// 修复后复核失败（CTDBID / 逐轨 CRC 不一致）——已回滚，原镜像不变。
pub const CODE_VERIFY_FAILED: &str = "CD_CTDB_REPAIR_VERIFY_FAILED";
/// 读偏移未补偿/超出 parity 保护带安全范围（v1：残余 `read_offset` 必须为 0，
/// 且已补偿的硬件 drive offset 必须落在 `±stride/2` 内）。
pub const CODE_OFFSET_UNSUPPORTED: &str = "CD_CTDB_REPAIR_OFFSET_UNSUPPORTED";
/// 用户取消。
pub const CODE_CANCELLED: &str = "CD_CTDB_REPAIR_CANCELLED";
/// 成功。
pub const CODE_APPLIED: &str = "CD_CTDB_REPAIR_APPLIED";

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// parity 响应体上限：最大 npar=16 × stride 11760 × 2 B = 376,320 B，
/// 留到 512 KiB（与 R98 §6.6 建议一致，防伪造/超大响应）。
pub const MAX_PARITY_BYTES: usize = 512 * 1024;

/// CTDB 默认 stride（XML 单位 = sample-pair）：10 扇区。
pub const DEFAULT_XML_STRIDE: u32 = 10 * 588;
/// CTDB 默认 stride（内部符号数，单个 16-bit sample 计）：10 扇区 × 588 pair × 2。
pub const DEFAULT_STRIDE_SYMBOLS: u32 = DEFAULT_XML_STRIDE * 2;
/// 支持的 npar 级别（proof：npar/2 个符号纠错能力；渐进 4 → 8 → 16）。
pub const NPAR_LEVELS: [u32; 3] = [4, 8, 16];
/// npar 上限（CUETools 客户端同口径）。
pub const MAX_NPAR: u32 = 16;
/// 最低可用 npar。
pub const MIN_NPAR: u32 = 4;

// ---------------------------------------------------------------------------
// GF(2^16)（本原多项式 0x1100B）
// ---------------------------------------------------------------------------

/// GF(2^16) 本原多项式：x^16 + x^12 + x^3 + x + 1。
pub const GF16_POLY: u32 = 0x1_100B;
/// 乘法群阶。
pub const GF16_ORDER: u32 = 65_535;
/// 本原元（多项式 x 的根）。
pub const GF16_ALPHA: u16 = 2;

/// GF(2^16) exp/log 查表（`exp` 长度 2×65535，乘法免取模）。
pub struct Gf16Tables {
    /// 幂表：`exp[e] = α^e`（e 允许 [0, 2×65535) 以便 `log a + log b` 直接索引）。
    exp: Vec<u16>,
    /// 对数表：`log[v] = e` 使 `α^e = v`（`log[0]` 无定义，恒 0）。
    log: Vec<u16>,
}

impl Gf16Tables {
    fn build() -> Self {
        let order = GF16_ORDER as usize;
        let mut exp = vec![0u16; order * 2];
        let mut log = vec![0u16; 65_536];
        let mut value: u32 = 1;
        for exponent in 0..order {
            exp[exponent] = value as u16;
            log[value as usize] = exponent as u16;
            value <<= 1;
            if value & 0x1_0000 != 0 {
                value ^= GF16_POLY;
            }
        }
        debug_assert_eq!(value, 1, "0x1100B 必须是本原多项式");
        // 第二个周期：`mul` 用 `log a + log b`（最大 2×65534）直接索引 exp，
        // 因此 exp 必须按乘法群周期性填满 [order, 2*order)。
        for exponent in order..order * 2 {
            exp[exponent] = exp[exponent - order];
        }
        Self { exp, log }
    }

    /// 乘（`0` 吸收）。
    #[inline]
    pub fn mul(&self, a: u16, b: u16) -> u16 {
        if a == 0 || b == 0 {
            return 0;
        }
        let index = self.log[a as usize] as usize + self.log[b as usize] as usize;
        self.exp[index]
    }

    /// 除（`b != 0`；调用方保证）。
    #[inline]
    pub fn div(&self, a: u16, b: u16) -> u16 {
        if a == 0 {
            return 0;
        }
        debug_assert_ne!(b, 0, "GF(2^16) 除数不能为 0");
        let log_a = self.log[a as usize] as i32;
        let log_b = self.log[b as usize] as i32;
        let index = (log_a - log_b).rem_euclid(GF16_ORDER as i32) as usize;
        self.exp[index]
    }

    /// 逆元（`a != 0`）。
    #[inline]
    pub fn inv(&self, a: u16) -> u16 {
        debug_assert_ne!(a, 0, "GF(2^16) 0 没有逆元");
        self.exp[(GF16_ORDER as usize - self.log[a as usize] as usize) % GF16_ORDER as usize]
    }

    /// `α^exponent`（指数任意整数，自动取模）。
    #[inline]
    pub fn alpha_pow(&self, exponent: i64) -> u16 {
        let normalized = exponent.rem_euclid(GF16_ORDER as i64) as usize;
        self.exp[normalized]
    }

    /// `a · α^exponent`（等价上游 `Galois.mulExp`；`exponent` 任意整数自动取模）。
    #[inline]
    pub fn mul_alpha_pow(&self, a: u16, exponent: i64) -> u16 {
        if a == 0 {
            return 0;
        }
        let normalized = exponent.rem_euclid(GF16_ORDER as i64) as usize;
        self.exp[self.log[a as usize] as usize + normalized]
    }

    /// `a / α^exponent`（等价上游 `Galois.divExp`；`a == 0` 返回 0）。
    #[inline]
    pub fn div_alpha_pow(&self, a: u16, exponent: i64) -> u16 {
        if a == 0 {
            return 0;
        }
        let normalized = exponent.rem_euclid(GF16_ORDER as i64) as usize;
        let index = (self.log[a as usize] as usize + GF16_ORDER as usize - normalized)
            % (GF16_ORDER as usize);
        self.exp[index]
    }
}

/// 进程内单例 GF(2^16) 表（懒初始化；只读，线程安全）。
pub fn gf16() -> &'static Gf16Tables {
    static TABLES: OnceLock<Gf16Tables> = OnceLock::new();
    TABLES.get_or_init(Gf16Tables::build)
}

// ---------------------------------------------------------------------------
// 镜像布局 / syndrome 矩阵
// ---------------------------------------------------------------------------

/// 整盘音频镜像的 CTDB 布局参数（全部由镜像字节数与 stride 派生，不做 I/O）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageLayout {
    /// 内部 stride（符号数 = 单个 16-bit sample）：`XML stride × 2`。
    pub stride_symbols: u32,
    /// 镜像 u16 符号总数 = `image_bytes / 2`。
    pub total_symbols: usize,
    /// 每条交错流的码字数据符号数 `m = total/S − 2`（首尾保护带各 1 个 stride）。
    pub stridecount: u32,
    /// 尾部保护带长度（符号数）：`S + total % S`。
    pub laststride: u32,
}

impl ImageLayout {
    /// 由镜像字节数构造布局；非法输入返回 [`CODE_PARITY_INVALID`]。
    ///
    /// 规则（与 R98 §3.3 一致）：
    /// - 镜像长度必须为 4 的倍数（16-bit stereo LE，成对 sample）；
    /// - stride 必须为偶数且 ≥ 2（symbol 数计）；
    /// - `total_symbols / S ≥ 3`（需要至少 1 个 stride 的数据 + 2 个保护带）。
    pub fn from_image_len(image_bytes: usize, stride_symbols: u32) -> Result<Self, RepairError> {
        if image_bytes == 0 || image_bytes % 4 != 0 {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!("整盘镜像长度 {image_bytes} 不是 4 的倍数（16-bit stereo LE）"),
            ));
        }
        if stride_symbols < 2 || stride_symbols % 2 != 0 {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!("stride {stride_symbols} 非法（必须是 ≥2 的偶数，单位 = 16-bit sample）"),
            ));
        }
        let total_symbols = image_bytes / 2;
        let stride = stride_symbols as usize;
        let full_strides = total_symbols / stride;
        if full_strides < 3 {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!(
                    "镜像过短（{total_symbols} 符号 / stride {stride_symbols} = {full_strides} 个 stride）；至少需要 3 个 stride（1 数据 + 2 保护带）"
                ),
            ));
        }
        // GF(2^16) 码字上限：块数 + 最大 npar 必须 ≤ 65535（上游 CDRepair
        // 构造器同口径 `(finalSampleCount*2 + stride - 1)/stride + npar >
        // galois.Max`）。布局阶段用 MAX_NPAR 预留最坏情况，plan_repair 再用
        // 实际 npar 复核；否则 Chien 搜索的位置 log 会绕回产生伪根。
        let blocks_with_parity = full_strides
            .checked_add(MAX_NPAR as usize)
            .ok_or_else(|| RepairError::new(CODE_PARITY_INVALID, "块数溢出".to_string()))?;
        if blocks_with_parity > GF16_ORDER as usize {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!(
                    "镜像块数 {full_strides} + 最大 npar {MAX_NPAR} 超过 GF(2^16) 码长上限 {GF16_ORDER}（镜像过长/stride 过小）"
                ),
            ));
        }
        let remainder = total_symbols % stride;
        let stridecount = u32::try_from(full_strides - 2).map_err(|_| {
            RepairError::new(CODE_PARITY_INVALID, "stridecount 超出 u32 范围".to_string())
        })?;
        let laststride = u32::try_from(stride + remainder).map_err(|_| {
            RepairError::new(CODE_PARITY_INVALID, "laststride 超出 u32 范围".to_string())
        })?;
        Ok(Self {
            stride_symbols,
            total_symbols,
            stridecount,
            laststride,
        })
    }

    /// 流 `s` 的码字第 `t`（0 基、传输顺序）个数据符号在镜像中的 u16 下标。
    ///
    /// 位置 `pos = t + 1`（跳过首个 stride 保护带）；越界返回 `None`。
    #[inline]
    pub fn symbol_index(&self, stream: u32, t: u32) -> Option<usize> {
        if stream >= self.stride_symbols || t >= self.stridecount {
            return None;
        }
        let index = stream as usize + (t as usize + 1) * self.stride_symbols as usize;
        (index < self.total_symbols).then_some(index)
    }

    /// 该 u16 下标是否落在首/尾保护带（码字不覆盖、不可修复）。
    pub fn is_guard_band_symbol(&self, index: usize) -> bool {
        if index >= self.total_symbols {
            return true;
        }
        let stride = self.stride_symbols as usize;
        index < stride || index >= (self.stridecount as usize + 1) * stride
    }
}

/// 一块 syndrome 矩阵（`npar` 行 × `S` 条流；行序 = syndrome 序号 i，列序 = 流）。
///
/// 内存布局 `values[i*S + s]` **与 CTDB parity 文件的 u16 布局完全一致**，
/// 因此下载字节可直接深拷贝/逐 u16 解析，无需转置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyndromeMatrix {
    /// syndrome 序号数（= npar 级别）。
    pub npar: u32,
    /// 每条交错流符号数 `S = XML stride × 2`。
    pub stride_symbols: u32,
    /// `npar × S` 个 u16，布局 `values[i*S + s]`。
    pub values: Vec<u16>,
}

impl SyndromeMatrix {
    /// 从 parity 文件字节解析（要求长度精确 = `npar × S × 2`）。
    pub fn parse_parity_bytes(bytes: &[u8], npar: u32, stride_symbols: u32) -> Result<Self, RepairError> {
        if !(MIN_NPAR..=MAX_NPAR).contains(&npar) || npar % 2 != 0 {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!("npar {npar} 非法（只支持 {MIN_NPAR}/{}/{MAX_NPAR}）", NPAR_LEVELS[1]),
            ));
        }
        let expected = expected_parity_bytes(npar, stride_symbols)?;
        if bytes.len() != expected {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!(
                    "parity 大小不符：收到 {} 字节，npar={npar} × stride={stride_symbols} × 2 应为 {expected} 字节",
                    bytes.len()
                ),
            ));
        }
        let mut values = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks_exact(2) {
            values.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Ok(Self {
            npar,
            stride_symbols,
            values,
        })
    }

    /// 序列化为 parity 文件字节（小端 u16；测试/合成向量用）。
    pub fn to_parity_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.values.len() * 2);
        for value in &self.values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    /// 流 0 的 npar 个 syndrome 值（= CTDB XML `syndrome` 属性语义）。
    pub fn column_zero(&self) -> Vec<u16> {
        (0..self.npar as usize)
            .map(|i| self.values[i * self.stride_symbols as usize])
            .collect()
    }

    /// 与 XML `syndrome`（流 0 列）比对（下载完整性 / 参考对齐校验）。
    pub fn matches_xml_syndrome(&self, syndrome: &[u16]) -> bool {
        syndrome.len() == self.npar as usize && self.column_zero() == syndrome
    }

    /// 逐 u16 异或（要求形状一致）——本地 syndrome ⊕ 数据库 syndrome = Δsyn。
    pub fn xor_delta(&self, other: &Self) -> Result<Vec<u16>, RepairError> {
        if self.npar != other.npar || self.stride_symbols != other.stride_symbols {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                "两块 syndrome 矩阵形状不一致".to_string(),
            ));
        }
        Ok(self
            .values
            .iter()
            .zip(other.values.iter())
            .map(|(a, b)| a ^ b)
            .collect())
    }
}

/// `npar × stride × 2` 字节数（含溢出校验）。
pub fn expected_parity_bytes(npar: u32, stride_symbols: u32) -> Result<usize, RepairError> {
    if !(MIN_NPAR..=MAX_NPAR).contains(&npar) || npar % 2 != 0 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!("npar {npar} 非法（只支持 {MIN_NPAR}/{}/{MAX_NPAR}）", NPAR_LEVELS[1]),
        ));
    }
    if stride_symbols < 2 || stride_symbols % 2 != 0 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!("stride {stride_symbols} 非法（必须是 ≥2 的偶数）"),
        ));
    }
    let bytes = (npar as usize)
        .checked_mul(stride_symbols as usize)
        .and_then(|value| value.checked_mul(2))
        .ok_or_else(|| RepairError::new(CODE_PARITY_INVALID, "parity 大小溢出".to_string()))?;
    if bytes > MAX_PARITY_BYTES {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!("parity 大小 {bytes} 超过 {MAX_PARITY_BYTES} 字节上限"),
        ));
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// 本地 syndrome 计算（数据多项式求值）
// ---------------------------------------------------------------------------

/// 取消检查闭包类型（与在线层 `HttpGate` 的取消闭包同语义）。
pub type CancelFn<'a> = &'a dyn Fn() -> bool;

/// 计算整盘镜像在**本地压片对齐**（offset = 0）的本地 syndrome 矩阵。
///
/// 等价于 [`local_syndrome_at_offset`] 的 `offset_pairs = 0` 快路径。
pub fn local_syndrome(
    image_pcm: &[u8],
    layout: &ImageLayout,
    npar: u32,
    cancel: CancelFn<'_>,
) -> Result<SyndromeMatrix, RepairError> {
    local_syndrome_at_offset(image_pcm, layout, npar, 0, cancel)
}

/// 校验压片偏移并返回本地镜像中 CTDB 载荷窗口的起始 symbol 下标。
///
/// `base_start = S − 2·offset_pairs`；有效范围 `|offset_pairs| < S/2`
///（`base_start ∈ [2, 2S−2]`）。非法偏移返回 [`CODE_OFFSET_UNSUPPORTED`]。
pub fn offset_base_start(layout: &ImageLayout, offset_pairs: i32) -> Result<usize, RepairError> {
    let stride = layout.stride_symbols as i64;
    if u64::from(offset_pairs.unsigned_abs()) >= (stride / 2) as u64 {
        return Err(RepairError::new(
            CODE_OFFSET_UNSUPPORTED,
            format!(
                "压片偏移 {offset_pairs:+} sample pairs 超出可搜索范围（须 |offset| < stride/2 = {}）",
                stride / 2
            ),
        ));
    }
    let base_start = stride - 2 * i64::from(offset_pairs);
    debug_assert!((2..=2 * stride - 2).contains(&base_start));
    usize::try_from(base_start).map_err(|_| {
        RepairError::new(CODE_OFFSET_UNSUPPORTED, "压片偏移换算溢出".to_string())
    })
}

/// 校验整盘镜像长度 + 布局 + 压片偏移，返回 `(base_start, stride, m)`（symbol 单位）。
fn syndrome_window(
    image_pcm: &[u8],
    layout: &ImageLayout,
    offset_pairs: i32,
) -> Result<(usize, usize, usize), RepairError> {
    if image_pcm.len() < layout.total_symbols * 2 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "整盘镜像长度与布局不符（读取越界）".to_string(),
        ));
    }
    let base_start = offset_base_start(layout, offset_pairs)?;
    let stride = layout.stride_symbols as usize;
    let m = layout.stridecount as usize;
    let window_end = m
        .checked_mul(stride)
        .and_then(|length| length.checked_add(base_start))
        .ok_or_else(|| RepairError::new(CODE_PARITY_INVALID, "偏移窗口大小溢出".to_string()))?;
    if window_end > layout.total_symbols {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "偏移后的 CTDB 载荷窗口超出镜像范围".to_string(),
        ));
    }
    Ok((base_start, stride, m))
}

/// 计算 syndrome 的**单一行**（Horner：`d_s(α^i)`，`beta = α^i`）。
///
/// 取消检查在 `t` 维度上每 16 个 stride 一次：80 分钟整盘（m ≈ 34k）下用户
/// 取消必须立即响应，而不是等整行/整盘算完（每行本身是 O(m·S)）。
fn fill_syndrome_row(
    image_pcm: &[u8],
    base_start: usize,
    stride: usize,
    m: usize,
    row: &mut [u16],
    beta: u16,
    cancel: CancelFn<'_>,
) -> Result<(), RepairError> {
    debug_assert_eq!(row.len(), stride, "syndrome 行宽必须等于 stride");
    let tables = gf16();
    for t in 0..m {
        if t & 15 == 0 && cancel() {
            return Err(RepairError::cancelled());
        }
        let base = base_start + t * stride;
        if beta == 1 {
            for (s, slot) in row.iter_mut().enumerate() {
                *slot ^= read_symbol(image_pcm, base + s);
            }
        } else {
            for (s, slot) in row.iter_mut().enumerate() {
                *slot = tables.mul(*slot, beta) ^ read_symbol(image_pcm, base + s);
            }
        }
    }
    Ok(())
}

/// 计算整盘镜像在「相对 CTDB 参考压片偏移 `offset_pairs`」处的本地 syndrome。
///
/// 坐标约定（CUETools `CDRepair.cs::OffsettedCRC` / `AccurateRip.cs::CTDBCRC`
/// 的等价闭式）：
/// - 每个样本对 = 2 个 16-bit symbol；有效偏移 `|offset_pairs| < S/2`；
/// - 本地镜像 `L` 在偏移 `p` 处与 CTDB 参考 `R` 对齐，当且仅当
///   `L[S − 2p + k] == R[S + k]`（`k ∈ [0, m·S)`）；
/// - 码字第 `t` 个数据符号位于 `base_start + t·S + stream`，
///   `base_start = S − 2p`（落在首/尾保护带内，但这是参考压片的**数据**区）。
pub fn local_syndrome_at_offset(
    image_pcm: &[u8],
    layout: &ImageLayout,
    npar: u32,
    offset_pairs: i32,
    cancel: CancelFn<'_>,
) -> Result<SyndromeMatrix, RepairError> {
    expected_parity_bytes(npar, layout.stride_symbols)?;
    let (base_start, stride, m) = syndrome_window(image_pcm, layout, offset_pairs)?;
    let tables = gf16();
    let mut values = vec![0u16; npar as usize * stride];
    // 行 i 对应的 Horner 乘数 β = α^i 及其指数（β=1 时可用异或快路径）。
    for i in 0..npar as usize {
        if cancel() {
            return Err(RepairError::cancelled());
        }
        let beta = tables.alpha_pow(i as i64);
        let row = &mut values[i * stride..(i + 1) * stride];
        fill_syndrome_row(image_pcm, base_start, stride, m, row, beta, cancel)?;
    }
    Ok(SyndromeMatrix {
        npar,
        stride_symbols: layout.stride_symbols,
        values,
    })
}

/// 在已有本地 syndrome 上**只追加**新行，扩展到 `target_npar`。
///
/// repair 的 npar 是渐进级别（4 → 8 → 16）：候选只需第一次尝试的级别，失败后
/// 才升级。旧实现一次性算最高 16 行，慢机器上让「4 行足够」的场景多付 4 倍
/// CPU；本函数只补 `existing.npar .. target_npar`，既有行**逐位复用**（与
/// [`local_syndrome_at_offset`] 的 offset=0 结果完全一致）。
///
/// - `target_npar <= existing.npar`：原样返回（不截断，调用方按需裁剪）；
/// - 形状/stride/布局非法：返回 [`CODE_PARITY_INVALID`]（绝不静默重算错行）；
/// - 每个新增行都经取消检查（`cancel()` 为真 → [`CODE_CANCELLED`]）。
pub fn extend_local_syndrome(
    existing: &SyndromeMatrix,
    image_pcm: &[u8],
    layout: &ImageLayout,
    target_npar: u32,
    cancel: CancelFn<'_>,
) -> Result<SyndromeMatrix, RepairError> {
    expected_parity_bytes(target_npar, layout.stride_symbols)?;
    if existing.stride_symbols != layout.stride_symbols {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "syndrome stride {} 与布局 stride {} 不一致",
                existing.stride_symbols, layout.stride_symbols
            ),
        ));
    }
    let (base_start, stride, m) = syndrome_window(image_pcm, layout, 0)?;
    if existing.values.len() != existing.npar as usize * stride {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "syndrome 矩阵形状非法（values 长度与 npar×stride 不符）".to_string(),
        ));
    }
    if target_npar <= existing.npar {
        return Ok(existing.clone());
    }
    let tables = gf16();
    let mut values = existing.values.clone();
    values.reserve((target_npar - existing.npar) as usize * stride);
    for i in existing.npar as usize..target_npar as usize {
        if cancel() {
            return Err(RepairError::cancelled());
        }
        let beta = tables.alpha_pow(i as i64);
        let start = i * stride;
        values.resize(start + stride, 0);
        let row = &mut values[start..start + stride];
        fill_syndrome_row(image_pcm, base_start, stride, m, row, beta, cancel)?;
    }
    Ok(SyndromeMatrix {
        npar: target_npar,
        stride_symbols: layout.stride_symbols,
        values,
    })
}

#[inline]
fn read_symbol(image_pcm: &[u8], symbol_index: usize) -> u16 {
    let offset = symbol_index * 2;
    u16::from_le_bytes([image_pcm[offset], image_pcm[offset + 1]])
}

/// 由 offset = 0 的 `base_syn`（一次整盘 O(npar×S×m) 扫描）**平移**出任意压片
/// 偏移的 syndrome，无需再次扫描整盘（O(npar×S)，< 1 ms 量级）。
///
/// 推导（`p = offset_pairs`，`raw_start = S − 2p + s`，`part = raw_start % S`）：
/// - `block == 1`：该流的数据块完全对齐 → 直接取 `base_syn[part]`；
/// - `block == 0`（`p > 0`，流起点落在 lead-in）：旧流末尾 symbol 被丢弃、
///   新流起点 symbol 被加入：
///   `new = (old ^ dropped) / α^i ^ added·α^{i(m−1)}`；
/// - `block == 2`（`p < 0`，流起点越过第 2 个保护带）：旧流首 symbol 被丢弃、
///   新流末尾 symbol 被加入：
///   `new = α^i·(old ^ dropped·α^{i(m−1)}) ^ added`。
pub fn shift_syndrome(
    base_syn: &SyndromeMatrix,
    image_pcm: &[u8],
    layout: &ImageLayout,
    offset_pairs: i32,
) -> Result<SyndromeMatrix, RepairError> {
    if base_syn.stride_symbols != layout.stride_symbols {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "syndrome stride {} 与布局 stride {} 不一致",
                base_syn.stride_symbols, layout.stride_symbols
            ),
        ));
    }
    if base_syn.values.len() != base_syn.npar as usize * layout.stride_symbols as usize {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "syndrome 矩阵形状非法（values 长度与 npar×stride 不符）".to_string(),
        ));
    }
    if image_pcm.len() < layout.total_symbols * 2 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "整盘镜像长度与布局不符（读取越界）".to_string(),
        ));
    }
    let base_start = offset_base_start(layout, offset_pairs)?;
    if offset_pairs == 0 {
        return Ok(base_syn.clone());
    }
    let stride = layout.stride_symbols as usize;
    let m = layout.stridecount as usize;
    if m == 0 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "stridecount = 0：没有可平移的码字数据".to_string(),
        ));
    }
    let window_end = m
        .checked_mul(stride)
        .and_then(|length| length.checked_add(base_start))
        .ok_or_else(|| RepairError::new(CODE_PARITY_INVALID, "偏移窗口大小溢出".to_string()))?;
    if window_end > layout.total_symbols {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "偏移后的 CTDB 载荷窗口超出镜像范围".to_string(),
        ));
    }
    let tables = gf16();
    let npar = base_syn.npar as usize;
    let mut values = vec![0u16; base_syn.values.len()];
    for s in 0..stride {
        let raw_start = base_start + s;
        let part = raw_start % stride;
        let block = raw_start / stride;
        match block {
            0 => {
                // offset_pairs > 0：流起点落在第 0 个保护带，末尾数据符号被挤出窗口。
                let dropped = read_symbol(image_pcm, m * stride + part);
                let added = read_symbol(image_pcm, part);
                for i in 0..npar {
                    let exp_lead = ((i as u64) * ((m - 1) as u64)) % u64::from(GF16_ORDER);
                    let syn0 = base_syn.values[i * stride + part];
                    values[i * stride + s] = tables.div_alpha_pow(syn0 ^ dropped, i as i64)
                        ^ tables.mul_alpha_pow(added, exp_lead as i64);
                }
            }
            1 => {
                for i in 0..npar {
                    values[i * stride + s] = base_syn.values[i * stride + part];
                }
            }
            2 => {
                // offset_pairs < 0：流起点越过第 2 个保护带，首个数据符号被挤出窗口。
                let dropped = read_symbol(image_pcm, stride + part);
                let added = read_symbol(image_pcm, (m + 1) * stride + part);
                for i in 0..npar {
                    let exp_lead = ((i as u64) * ((m - 1) as u64)) % u64::from(GF16_ORDER);
                    let syn0 = base_syn.values[i * stride + part];
                    values[i * stride + s] = tables.mul_alpha_pow(
                        syn0 ^ tables.mul_alpha_pow(dropped, exp_lead as i64),
                        i as i64,
                    ) ^ added;
                }
            }
            _ => {
                return Err(RepairError::new(
                    CODE_OFFSET_UNSUPPORTED,
                    format!("流 {s} 的偏移块号 {block} 超出 0..=2（偏移越界）"),
                ));
            }
        }
    }
    Ok(SyndromeMatrix {
        npar: base_syn.npar,
        stride_symbols: layout.stride_symbols,
        values,
    })
}

/// 一次跨压片偏移命中（匹配 `CUETools CDRepair.cs::FindOffset` 的返回值语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CtdbOffsetMatch {
    /// 相对参考压片的偏移（stereo sample-pair；符号方向 = 本地镜像样本下标差）。
    pub offset_pairs: i32,
    /// 流 0（XML `syndrome` 对比列）上的错误数；0 = 该偏移下流 0 完全干净。
    pub stream0_errors: usize,
}

/// 由本地 offset = 0 syndrome + 本地镜像，计算任意偏移下**流 0** 的 Δsyn。
///
/// `delta[i] = shifted_local_syn[i][0] ^ xml_syndrome[i]`。偏移 ≤ 0 时只是列
/// 索引平移（零 GF 乘法）；偏移 > 0 时套用 [`shift_syndrome`] 的 block==0 公式
/// （一次 GF 乘/除，无需扫描整盘）。
fn shifted_column_zero_at(
    base_syn: &SyndromeMatrix,
    image_pcm: &[u8],
    layout: &ImageLayout,
    xml_syndrome: &[u16],
    offset_pairs: i32,
    delta: &mut [u16],
) {
    let stride = layout.stride_symbols as usize;
    if offset_pairs <= 0 {
        let part = (-2 * offset_pairs) as usize;
        for (i, slot) in delta.iter_mut().enumerate() {
            *slot = base_syn.values[i * stride + part] ^ xml_syndrome[i];
        }
        return;
    }
    let tables = gf16();
    let m = layout.stridecount as usize;
    let part = stride - (2 * offset_pairs) as usize;
    let dropped = read_symbol(image_pcm, m * stride + part);
    let added = read_symbol(image_pcm, part);
    for (i, slot) in delta.iter_mut().enumerate() {
        let exp_lead = ((i as u64) * ((m - 1) as u64)) % u64::from(GF16_ORDER);
        let syn0 = base_syn.values[i * stride + part];
        let shifted = tables.div_alpha_pow(syn0 ^ dropped, i as i64)
            ^ tables.mul_alpha_pow(added, exp_lead as i64);
        *slot = shifted ^ xml_syndrome[i];
    }
}

/// 检查候选偏移是否命中：`allowed_errors` 必须与流 0 的 BM 错误数严格相等，
/// 且 Chien 根全部落在码字内、Forney 错误值非 0（拒绝伪根）。
fn match_offset_candidate(
    base_syn: &SyndromeMatrix,
    image_pcm: &[u8],
    layout: &ImageLayout,
    xml_syndrome: &[u16],
    offset_pairs: i32,
    allowed_errors: usize,
    delta: &mut [u16],
) -> Option<CtdbOffsetMatch> {
    shifted_column_zero_at(
        base_syn,
        image_pcm,
        layout,
        xml_syndrome,
        offset_pairs,
        delta,
    );
    if delta.iter().all(|value| *value == 0) {
        return (allowed_errors == 0).then_some(CtdbOffsetMatch {
            offset_pairs,
            stream0_errors: 0,
        });
    }
    if allowed_errors == 0 {
        return None;
    }
    let eff_npar = delta.len();
    let (sigma, jisu) = calc_sigma_mbm(delta)?;
    if jisu == 0 || jisu != allowed_errors {
        return None;
    }
    let omega = mul_poly_omega(&sigma, delta, eff_npar);
    let mut positions = vec![0u16; jisu];
    let m = layout.stridecount as u32;
    if !chien_search(&mut positions, m, jisu, &sigma) {
        return None;
    }
    for &ps in positions.iter().take(jisu) {
        let logged = gf16().log[ps as usize] as u32;
        if ps == 0 || logged >= m {
            return None;
        }
        match do_forney(jisu, ps, &sigma, &omega) {
            Some(diff) if diff != 0 => {}
            _ => return None,
        }
    }
    Some(CtdbOffsetMatch {
        offset_pairs,
        stream0_errors: jisu,
    })
}

/// 在 `|offset| < S/2` 的全部压片偏移中搜索与 CTDB XML `syndrome` 匹配的偏移
///（移植 `CUETools.CDRepair/CDRepair.cs::FindOffset` 的偏移循环）。
///
/// - 每个候选偏移只需 O(npar) 次 GF 运算（由 [`shift_syndrome`] 的代数平移
///   公式直接算流 0，不扫描整盘、不下载/不重算其他流）；
/// - 按 `allowed_errors = 0, 1, …, npar/2 − 1` 递增，每个级别内按 `|offset|`
///   从小到大（`0, +1, −1, +2, −2, …`）搜索；找到即返回；
/// - `stream0_errors > 0` 时只表示流 0 可被 RS 纠正（其余流由调用方下载 parity
///   后统一解码），绝不把「BM 次数相等」当成完整修复成功。
pub fn find_ctdb_offset(
    base_syn: &SyndromeMatrix,
    image_pcm: &[u8],
    layout: &ImageLayout,
    xml_syndrome: &[u16],
    cancel: CancelFn<'_>,
) -> Result<Option<CtdbOffsetMatch>, RepairError> {
    if base_syn.stride_symbols != layout.stride_symbols {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "syndrome stride {} 与布局 stride {} 不一致",
                base_syn.stride_symbols, layout.stride_symbols
            ),
        ));
    }
    let stride = layout.stride_symbols as usize;
    if base_syn.values.len() != base_syn.npar as usize * stride {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "syndrome 矩阵形状非法（values 长度与 npar×stride 不符）".to_string(),
        ));
    }
    if image_pcm.len() < layout.total_symbols * 2 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "整盘镜像长度与布局不符（读取越界）".to_string(),
        ));
    }
    if layout.stridecount == 0 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            "stridecount = 0：没有可搜索的码字数据".to_string(),
        ));
    }
    let eff_npar = xml_syndrome.len().min(base_syn.npar as usize);
    if eff_npar < 2 || eff_npar % 2 != 0 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "可用 XML syndrome 级数 {eff_npar} 非法（需 ≥2 的偶数；XML {} / 本地 npar {}）",
                xml_syndrome.len(),
                base_syn.npar
            ),
        ));
    }
    let half = (layout.stride_symbols / 2) as i32;
    let mut delta = vec![0u16; eff_npar];
    if half <= 1 {
        // 只有 offset 0 合法（极短 stride 的合成测试）；仍需遍历 allowed_errors。
        for allowed_errors in 0..(eff_npar / 2) {
            if cancel() {
                return Err(RepairError::cancelled());
            }
            if let Some(hit) = match_offset_candidate(
                base_syn,
                image_pcm,
                layout,
                &xml_syndrome[..eff_npar],
                0,
                allowed_errors,
                &mut delta,
            ) {
                return Ok(Some(hit));
            }
        }
        return Ok(None);
    }
    let mut checked: u64 = 0;
    for allowed_errors in 0..(eff_npar / 2) {
        // 偏移 0（最小 |offset|）优先。
        checked = checked.saturating_add(1);
        if cancel() {
            return Err(RepairError::cancelled());
        }
        if let Some(hit) = match_offset_candidate(
            base_syn,
            image_pcm,
            layout,
            &xml_syndrome[..eff_npar],
            0,
            allowed_errors,
            &mut delta,
        ) {
            return Ok(Some(hit));
        }
        for distance in 1..half {
            for offset_pairs in [distance, -distance] {
                checked = checked.saturating_add(1);
                if checked % 256 == 0 && cancel() {
                    return Err(RepairError::cancelled());
                }
                if let Some(hit) = match_offset_candidate(
                    base_syn,
                    image_pcm,
                    layout,
                    &xml_syndrome[..eff_npar],
                    offset_pairs,
                    allowed_errors,
                    &mut delta,
                ) {
                    return Ok(Some(hit));
                }
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// RS 解码（BM + Chien + Forney，标准教科书算法自行实现）
// ---------------------------------------------------------------------------

/// 一个符号修复（u16 下标 + 需要 XOR 的差错值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolFix {
    /// 镜像 u16 符号下标（0 基，从 Track 01 INDEX 01 起算）。
    pub symbol_index: usize,
    /// 差错值（GF(2^16) 加法 = 逐位 XOR；直接 `image_u16 ^= xor`）。
    pub xor: u16,
}

impl SymbolFix {
    /// 镜像内字节偏移（16-bit LE sample 的高/低字节各异或 `xor` 对应字节）。
    pub fn byte_offset(&self) -> usize {
        self.symbol_index * 2
    }

    /// 受影响 CD 扇区号（相对镜像起点，0 基 = Track 01 INDEX 01 起算）。
    pub fn sector(&self) -> u32 {
        (self.symbol_index * 2 / BYTES_PER_SECTOR as usize) as u32
    }
}

/// 一条流的解码失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamDecodeError {
    /// 错误数 > npar/2（超出纠错上限）。
    TooManyErrors,
    /// 定位失败（Chien 根数不足/重根、Forney 形式导数为 0）——数据/参考不匹配。
    Unrecoverable,
    /// 计算预算耗尽（Chien/Forney 搜索超出 [`RepairLimits::max_chien_operations`]）。
    BudgetExceeded,
}

// ---------------------------------------------------------------------------
// RS 解码：移植自 CUETools.Parity/RsDecode.cs + Galois.cs
//
// Copyright (C) 2008-2024 Gregory S. Chudov / CUETools contributors
// （GPL-2.0-or-later；RsDecode.cs 原始实现 © Masayuki Miyazaki，
// <http://sourceforge.jp/projects/reedsolomon/>）。
// 移植说明：C# unsafe 指针 / 日志域 int 数组 → Rust Vec / 域元素 u16；
// 分支、索引、迭代顺序与上游保持一致；未移植 `chienFast` 快速优化（用上游
// 注释中的等价朴素循环版本）。详见文件头「许可证与上游代码来源」与 R99 报告。
// ---------------------------------------------------------------------------

/// Modified Berlekamp–Massey（上游 `RsDecode.calcSigmaMBM` 的 Rust 移植）。
///
/// 输入 `syn[0..npar-1]`（Δsyn 域元素）；成功返回 `(sigma, jisu)`：
/// `sigma[0..=jisu]` 为 σ(z) = 1 + σ1·z + … + σ_jisu·z^jisu 的升幂域元素，
/// 数组长度固定 `npar/2+2`；`jisu` 为 σ 次数。上游约定 `sg1[jisu]==0` 视为失败。
fn calc_sigma_mbm(syn: &[u16]) -> Option<(Vec<u16>, usize)> {
    let tables = gf16();
    let npar = syn.len();
    let mut sg0 = vec![0u16; npar + 1];
    let mut sg1 = vec![0u16; npar + 1];
    let mut wk = vec![0u16; npar + 1];
    sg0[1] = 1;
    sg1[0] = 1;
    let mut jisu0: usize = 1;
    let mut jisu1: usize = 0;
    let mut m: i64 = -1;
    for n in 0..npar {
        // 判別式
        let mut d = syn[n];
        for i in 1..=jisu1 {
            d ^= tables.mul(sg1[i], syn[n - i]);
        }
        if d != 0 {
            let logd = tables.log[d as usize] as i64;
            wk.copy_from_slice(&sg1);
            for i in 0..=n {
                wk[i] = sg1[i] ^ tables.mul_alpha_pow(sg0[i], logd);
            }
            let js = n as i64 - m;
            if js > jisu1 as i64 {
                for i in 0..=jisu0 {
                    sg0[i] = tables.div_alpha_pow(sg1[i], logd);
                }
                m = n as i64 - jisu1 as i64;
                jisu1 = js as usize;
                jisu0 = js as usize;
            }
            sg1[..npar].copy_from_slice(&wk[..npar]);
        }
        for i in (1..=jisu0).rev() {
            sg0[i] = sg0[i - 1];
        }
        sg0[0] = 0;
        jisu0 += 1;
    }
    if sg1.get(jisu1).copied().unwrap_or(0) == 0 {
        return None;
    }
    let len = (npar / 2 + 2).min(npar);
    let mut sigma = vec![0u16; npar / 2 + 2];
    sigma[..len].copy_from_slice(&sg1[..len]);
    Some((sigma, jisu1))
}

/// 记录最后一个错误位置（上游 `setLastErrorPos`）：`last` 必须是数据长度内的
/// 错误定位值（`log(last) < n`）。
fn set_last_error_pos(pos: &mut [u16], n: u32, last: u16) -> bool {
    let logged = if last == 0 {
        u32::MAX
    } else {
        gf16().log[last as usize] as u32
    };
    if logged >= n {
        return false;
    }
    pos[0] = last;
    true
}

/// 收尾：最后一个根必须与已找到的根**严格不同**（否则是重根，例如
/// `(1 + α^k z)^2` 会被朴素 Chien 搜索的「σ1 = 所有根之和」捷径误判成两个
/// 不同位置），且必须落在码字范围内（`log(last) < n`）。
fn accept_last_error_pos(pos: &mut [u16], jisu: usize, n: u32, last: u16) -> bool {
    if pos[1..jisu].contains(&last) {
        return false;
    }
    set_last_error_pos(pos, n, last)
}

/// Chien 搜索（上游 `RsDecode.chienSearch` 朴素循环版本的 Rust 移植）。
///
/// `n` = 码字数据长度（= stridecount）；`jisu` = σ 次数；`sigma` 为升幂系数。
/// 成功时 `pos[0..jisu]` 填入错误定位值 `ps = α^i`（`i < n`），
/// 对应数据位置 `to_pos(n, ps) = n−1−log(ps)`；根数不足/重根返回 `false`。
fn chien_search(pos: &mut [u16], n: u32, jisu: usize, sigma: &[u16]) -> bool {
    let tables = gf16();
    // σ1 是所有解之和：找到 jisu−1 个解后，最后一个解 = σ1 ^ 已找到的解。
    let mut last = sigma[1];
    if jisu == 1 {
        return accept_last_error_pos(pos, jisu, n, last);
    }
    let mut sg = vec![0u16; jisu + 1];
    sg[1..=jisu].copy_from_slice(&sigma[1..=jisu]);
    let mut pos_idx = jisu - 1;
    for i in 0..n {
        // σ(α^{-i}) 求值（先取当前项异或和，再把各项乘 α^{-j} 进入下一次迭代）
        let mut wk = 1u16;
        for j in 1..=jisu {
            wk ^= sg[j];
        }
        for j in 1..=jisu {
            sg[j] = tables.div_alpha_pow(sg[j], j as i64);
        }
        if wk == 0 {
            let pv = tables.alpha_pow(i as i64); // σ(z)=0 的解
            last ^= pv;
            pos[pos_idx] = pv;
            if pos_idx == 0 {
                return false; // jisu>1 时不会走到（首次命中 pos_idx≥1 后立即返回）
            }
            pos_idx -= 1;
            if pos_idx == 0 {
                // 只剩一个解：用 σ1 异或已找到的解恢复（必须与已找到的根不同）
                return accept_last_error_pos(pos, jisu, n, last);
            }
        }
    }
    false
}

/// Ω(x) = σ(x)·S(x) 截断（上游 `Galois.mulPoly(omega, sigma, syn, npar/2+1,
/// npar/2+2, npar)` 的 Rust 移植；输入/输出均为域元素，升幂）。
fn mul_poly_omega(sigma: &[u16], syn: &[u16], npar: usize) -> Vec<u16> {
    let tables = gf16();
    let len_s = npar / 2 + 1;
    let len_a = npar / 2 + 2;
    let mut seki = vec![0u16; len_s];
    for (ia, &a) in sigma.iter().enumerate().take(len_a) {
        if ia >= len_s || a == 0 {
            continue;
        }
        let ib2 = syn.len().min(len_s - ia);
        for (ib, &b) in syn.iter().enumerate().take(ib2) {
            if b != 0 {
                seki[ia + ib] ^= tables.mul(a, b);
            }
        }
    }
    seki
}

/// Forney 求错误值（上游 `Galois.doForney` 的 Rust 移植）：
/// `E = ps · ω(z) / σ'(z)`，其中 `z = α^{-log(ps)}`，`ps` 为错误定位值。
///
/// 形式导数 `σ'(z) == 0` 时**返回 `None`**（重根/不可定位）：绝不把 0 当成
/// 「错误值为 0」静默返回（否则会修出看似合法、实际错误的 XOR）。
fn do_forney(jisu: usize, ps: u16, sigma: &[u16], omega: &[u16]) -> Option<u16> {
    if ps == 0 {
        return None;
    }
    let tables = gf16();
    let zlog = GF16_ORDER as i64 - tables.log[ps as usize] as i64;
    // ω(z)
    let mut ov = omega[0];
    for (j, &coefficient) in omega.iter().enumerate().take(jisu).skip(1) {
        ov ^= tables.mul_alpha_pow(coefficient, zlog * j as i64);
    }
    // σ'(z)（char 2 下只有奇次项）
    let mut dv = sigma[1];
    let mut j = 2usize;
    while j < jisu {
        dv ^= tables.mul_alpha_pow(sigma[j + 1], zlog * j as i64);
        j += 2;
    }
    if dv == 0 {
        return None;
    }
    Some(tables.mul(ps, tables.div(ov, dv)))
}

/// 错误定位值 `ps` → 码字内传输顺序位置（上游 `Galois.toPos`）。
#[inline]
fn to_pos(length: u32, ps: u16) -> u32 {
    length - 1 - gf16().log[ps as usize] as u32
}

/// 单条交错流解码：输入 Δsyn（length = npar），输出 `(t, 差错值)` 列表。
///
/// `t` = 码字内传输顺序位置（0 基，= 上游 `toPos(stridecount, ps)`），
/// 调用方换算为镜像符号下标；`差错值` = 上游 `doForney` 结果（XOR 值）。
fn decode_stream(
    delta: &[u16],
    m: u32,
    npar: u32,
    operations: &mut u64,
    max_operations: u64,
) -> Result<Vec<(u32, u16)>, StreamDecodeError> {
    if delta.iter().all(|value| *value == 0) {
        return Ok(Vec::new());
    }
    let npar_usize = npar as usize;
    let (sigma, jisu) = calc_sigma_mbm(delta).ok_or(StreamDecodeError::Unrecoverable)?;
    if jisu == 0 {
        return Err(StreamDecodeError::TooManyErrors);
    }
    // 上游 VerifyParity：errcount > efLen(=npar/2) 即不可恢复
    if jisu > npar_usize / 2 {
        return Err(StreamDecodeError::TooManyErrors);
    }
    // 计算预算（Chien 朴素循环约 m×jisu 次 GF 乘，与旧实现口径一致）
    *operations = operations.saturating_add((m as u64).saturating_mul(jisu as u64));
    if *operations > max_operations {
        return Err(StreamDecodeError::BudgetExceeded);
    }
    let omega = mul_poly_omega(&sigma, delta, npar_usize);
    let mut positions = vec![0u16; jisu];
    if !chien_search(&mut positions, m, jisu, &sigma) {
        return Err(StreamDecodeError::Unrecoverable);
    }
    let mut fixes = Vec::with_capacity(jisu);
    for ps in positions.into_iter().take(jisu) {
        let logged = gf16().log[ps as usize] as u32;
        if logged >= m {
            return Err(StreamDecodeError::Unrecoverable);
        }
        let t = to_pos(m, ps);
        let diff = do_forney(jisu, ps, &sigma, &omega)
            .ok_or(StreamDecodeError::Unrecoverable)?;
        if diff == 0 {
            return Err(StreamDecodeError::Unrecoverable);
        }
        fixes.push((t, diff));
    }
    fixes.sort_by_key(|(t, _)| *t);
    Ok(fixes)
}

fn evaluate_polynomial(coefficients: &[u16], x: u16, tables: &Gf16Tables) -> u16 {
    let mut value = 0u16;
    for coefficient in coefficients.iter().rev() {
        value = tables.mul(value, x) ^ *coefficient;
    }
    value
}

// ---------------------------------------------------------------------------
// 修复计划
// ---------------------------------------------------------------------------

/// 修复参考（来自 CTDB `lookup2.php` 的一条 entry；纯数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairReference {
    /// 提交记录 id（诊断/日志用）。
    pub entry_id: Option<u64>,
    /// CTDBID（整盘镜像 CRC32）。
    pub ctdb_id: u32,
    /// 逐轨 EAC CRC32（空 = 数据库未提供，无法逐轨复核）。
    pub track_crcs: Vec<u32>,
    /// entry 的 npar（4/8/16；下载级别不得超过它）。
    pub npar: u32,
    /// entry 的 XML stride（sample-pair 单位）。
    pub xml_stride: u32,
    /// entry confidence。
    pub confidence: u32,
    /// XML `syndrome`（Base64 解码后的 u16 序列；可空 = 未提供，不校验首列）。
    pub syndrome: Option<Vec<u16>>,
}

impl RepairReference {
    /// 内部 stride（符号数）——XML stride × 2；溢出/非法返回错误。
    pub fn stride_symbols(&self) -> Result<u32, RepairError> {
        let stride = self.xml_stride.checked_mul(2).ok_or_else(|| {
            RepairError::new(
                CODE_PARITY_INVALID,
                format!("XML stride {} 溢出", self.xml_stride),
            )
        })?;
        if stride < 2 || stride % 2 != 0 {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!("XML stride {} 非法（内部 stride {stride}）", self.xml_stride),
            ));
        }
        Ok(stride)
    }

    /// 是否满足 v1 最低条件（npar 4/8/16、stride 合法、有 CTDBID）。
    pub fn is_supported(&self) -> bool {
        NPAR_LEVELS.contains(&self.npar) && self.stride_symbols().is_ok() && self.ctdb_id != 0
    }
}

/// 计算预算（防止病态输入无限占用；超出返回 [`CODE_TOO_COMPLEX`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepairLimits {
    /// Chien/Forney 搜索的最大 GF 乘法次数（单次修复任务）。
    pub max_chien_operations: u64,
    /// 单次修复允许的最大修补符号数（理论上限 `S × npar/2`；再留一倍余量）。
    pub max_patch_symbols: u32,
}

impl Default for RepairLimits {
    fn default() -> Self {
        Self {
            // 11760 条流 × ~27000 候选 × npar/2(≤8) ≈ 2.5e9；给 60 亿预算
            //（release 下秒级~数十秒；debug/慢机上可被取消）。
            max_chien_operations: 6_000_000_000,
            max_patch_symbols: 200_000,
        }
    }
}

/// 一次修复计划：待应用的符号 XOR 列表 + 统计。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairPlan {
    /// 待应用修补（按符号下标升序，严格唯一；重复位置会被拒绝而非静默去重）。
    pub fixes: Vec<SymbolFix>,
    /// 含错误的交错流数。
    pub streams_with_errors: u32,
    /// 修正的 16-bit sample（符号）数。
    pub corrected_symbols: u32,
    /// 受影响 CD 扇区（升序、去重；相对镜像起点 0 基）。
    pub affected_sectors: Vec<u32>,
    /// 本次计划对应的**跨压片偏移**（stereo sample-pair；0 = 本地/参考同压片）。
    ///
    /// patched PCM 仍是**本地压片对齐**（原位置 XOR），不整体平移；该字段只用于
    /// 修后 CTDBID / 逐轨 CRC 的偏移复核（匹配 CUETools `CDRepairFix.Write`）。
    pub offset_pairs: i32,
}

impl RepairPlan {
    /// 受影响扇区是否连续（无非连续间隙）。
    pub fn sectors_are_contiguous(&self) -> bool {
        self.affected_sectors
            .windows(2)
            .all(|pair| pair[1] == pair[0].saturating_add(1))
    }

    /// 受影响扇区的紧凑区间描述（e.g. `[100..=120, 300]`；空 = `[]`）。
    pub fn sector_ranges(&self) -> Vec<(u32, u32)> {
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for sector in &self.affected_sectors {
            match ranges.last_mut() {
                Some((_, end)) if *sector == end.saturating_add(1) => *end = *sector,
                _ => ranges.push((*sector, *sector)),
            }
        }
        ranges
    }
}

/// [`plan_repair_at_offset`] 的 offset = 0 兼容入口。
pub fn plan_repair(
    image_pcm: &[u8],
    layout: &ImageLayout,
    reference: &RepairReference,
    parity: &SyndromeMatrix,
    limits: &RepairLimits,
    cancel: CancelFn<'_>,
) -> Result<RepairPlan, RepairError> {
    plan_repair_at_offset(image_pcm, layout, reference, parity, 0, limits, cancel)
}

/// 校验参考与下载 parity 的对齐/完整性，然后按**跨压片偏移** `offset_pairs`
/// 解出所有流上的差错位置与值。
///
/// - 本地 syndrome 在偏移 `p` 处的数据窗口 = `L[S−2p .. S−2p+m·S]`；
/// - 逐流 `Δsyn = local_shifted ⊕ db`：全 0 = 该流无错；否则 BM/Chien/Forney 解码；
/// - 修补位置 = `base_start + t·S + stream`（**本地镜像坐标**，原地 XOR，
///   不做整体平移；与 CUETools `CDRepairFix.Write` 一致）；
/// - 任何流超出纠错上限/无法定位 → 整体失败（[`CODE_TOO_MANY_ERRORS`]），
///   绝不返回「部分修复」的计划。
pub fn plan_repair_at_offset(
    image_pcm: &[u8],
    layout: &ImageLayout,
    reference: &RepairReference,
    parity: &SyndromeMatrix,
    offset_pairs: i32,
    limits: &RepairLimits,
    cancel: CancelFn<'_>,
) -> Result<RepairPlan, RepairError> {
    plan_repair_impl(
        image_pcm,
        layout,
        reference,
        parity,
        None,
        offset_pairs,
        limits,
        cancel,
    )
}

/// 使用调用方已算好的**偏移对齐**本地 syndrome 生成修复计划。
///
/// 供跨压片 repair 复用同一份 `base_syn` + [`shift_syndrome`]，避免对同一镜像
/// 反复做 O(npar×整盘) 扫描。`local` 必须是 `offset_pairs` 下的完整 npar 行矩阵。
#[allow(clippy::too_many_arguments)]
pub fn plan_repair_with_syndrome(
    image_pcm: &[u8],
    layout: &ImageLayout,
    reference: &RepairReference,
    parity: &SyndromeMatrix,
    local: &SyndromeMatrix,
    offset_pairs: i32,
    limits: &RepairLimits,
    cancel: CancelFn<'_>,
) -> Result<RepairPlan, RepairError> {
    plan_repair_impl(
        image_pcm,
        layout,
        reference,
        parity,
        Some(local),
        offset_pairs,
        limits,
        cancel,
    )
}

/// 修复计划公共实现：先做尺寸/码长/下载对齐校验，再（按需）计算本地 syndrome。
///
/// 校验顺序对错误码稳定性很重要：码长超限等布局错误必须先于任何整盘扫描报出。
#[allow(clippy::too_many_arguments)]
fn plan_repair_impl(
    image_pcm: &[u8],
    layout: &ImageLayout,
    reference: &RepairReference,
    parity: &SyndromeMatrix,
    provided_local: Option<&SyndromeMatrix>,
    offset_pairs: i32,
    limits: &RepairLimits,
    cancel: CancelFn<'_>,
) -> Result<RepairPlan, RepairError> {
    if image_pcm.len() != layout.total_symbols * 2 {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "镜像长度 {} 与布局 total_symbols×2 = {} 不符",
                image_pcm.len(),
                layout.total_symbols * 2
            ),
        ));
    }
    if parity.npar != reference.npar {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "parity npar {} 与参考 npar {} 不一致",
                parity.npar, reference.npar
            ),
        ));
    }
    if parity.stride_symbols != layout.stride_symbols {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "parity stride {} 与布局 stride {} 不一致",
                parity.stride_symbols, layout.stride_symbols
            ),
        ));
    }
    // RS 码长 = 数据符号数 + npar；必须落在 GF(2^16) 乘法群阶内（≤ 65535），
    // 否则错误位置 log 会绕回、解出伪根（上游 CDRepair 构造器同样拒绝）。
    let codeword_len = (layout.stridecount as usize).saturating_add(parity.npar as usize);
    if codeword_len > GF16_ORDER as usize {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "RS 码长 {} + npar {} = {codeword_len} 超过 GF(2^16) 上限 {GF16_ORDER}（镜像过长/stride 过小）",
                layout.stridecount, parity.npar
            ),
        ));
    }
    let expected_values = expected_parity_bytes(parity.npar, parity.stride_symbols)? / 2;
    if parity.values.len() != expected_values {
        return Err(RepairError::new(
            CODE_PARITY_INVALID,
            format!(
                "parity 矩阵形状非法：收到 {} 个值，期望 {expected_values} 个值",
                parity.values.len()
            ),
        ));
    }
    if let Some(local) = provided_local {
        if local.npar != parity.npar
            || local.stride_symbols != layout.stride_symbols
            || local.values.len() != expected_values
        {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!(
                    "本地 syndrome 形状非法（npar={} stride={} values={}；期望 npar={} × stride={}）",
                    local.npar,
                    local.stride_symbols,
                    local.values.len(),
                    parity.npar,
                    layout.stride_symbols
                ),
            ));
        }
    }
    if let Some(syndrome) = &reference.syndrome {
        if !parity.matches_xml_syndrome(syndrome) {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                "parity 首列与 CTDB XML syndrome 不一致（下载损坏/参考不匹配/偏移未对齐）"
                    .to_string(),
            ));
        }
    }
    let base_start = offset_base_start(layout, offset_pairs)?;
    let computed_local;
    let local = match provided_local {
        Some(local) => local,
        None => {
            computed_local = local_syndrome_at_offset(
                image_pcm,
                layout,
                parity.npar,
                offset_pairs,
                cancel,
            )?;
            &computed_local
        }
    };
    let stride = layout.stride_symbols as usize;
    let npar = parity.npar as usize;
    let m = layout.stridecount;
    let mut chien_operations: u64 = 0;
    let mut streams_with_errors: u32 = 0;
    let mut fixes: Vec<SymbolFix> = Vec::new();
    let mut delta = vec![0u16; npar];
    for s in 0..stride {
        if s % 1024 == 0 && cancel() {
            return Err(RepairError::cancelled());
        }
        let mut any = false;
        for i in 0..npar {
            let value = local.values[i * stride + s] ^ parity.values[i * stride + s];
            delta[i] = value;
            any |= value != 0;
        }
        if !any {
            continue;
        }
        streams_with_errors += 1;
        let decoded = decode_stream(
            &delta,
            m,
            parity.npar,
            &mut chien_operations,
            limits.max_chien_operations,
        )
        .map_err(|reason| match reason {
            StreamDecodeError::TooManyErrors => RepairError::new(
                CODE_TOO_MANY_ERRORS,
                format!(
                    "流 {s} 的 syndrome 超出 npar={} 的纠错能力（每流最多 {} 个符号错；首尾保护带不可修）",
                    parity.npar,
                    parity.npar / 2
                ),
            ),
            StreamDecodeError::Unrecoverable => RepairError::new(
                CODE_TOO_MANY_ERRORS,
                format!(
                    "流 {s} 无法定位错误（错误数/位置超出可修范围，重根/Forney 导数不可逆，或 CTDB 参考与本地镜像不对齐）"
                ),
            ),
            StreamDecodeError::BudgetExceeded => RepairError::new(
                CODE_TOO_COMPLEX,
                format!(
                    "流 {s} 的 RS 搜索超出计算预算（max_chien_operations={}）；可改用更大预算重试",
                    limits.max_chien_operations
                ),
            ),
        })?;
        if decoded.is_empty() {
            return Err(RepairError::new(
                CODE_TOO_MANY_ERRORS,
                format!("流 {s} syndrome 非零但未解出差错（参考不匹配）"),
            ));
        }
        for (t, xor) in decoded {
            // 码字内位置 t 映射回**本地镜像** symbol 下标：
            // symbol = base_start + t·S + stream。
            let Some(relative) = (t as usize).checked_mul(stride) else {
                return Err(RepairError::new(
                    CODE_TOO_MANY_ERRORS,
                    format!("流 {s} 位置 t={t} 换算溢出"),
                ));
            };
            let Some(symbol_index) = base_start
                .checked_add(relative)
                .and_then(|value| value.checked_add(s))
            else {
                return Err(RepairError::new(
                    CODE_TOO_MANY_ERRORS,
                    format!("流 {s} 位置 t={t} 换算溢出"),
                ));
            };
            if symbol_index >= layout.total_symbols {
                return Err(RepairError::new(
                    CODE_TOO_MANY_ERRORS,
                    format!("流 {s} 位置 t={t} 超出镜像范围（保护带不可修）"),
                ));
            }
            // offset = 0 时保持旧行为：修复位置必须落在码字内（保护带一律拒绝）。
            if offset_pairs == 0 && layout.is_guard_band_symbol(symbol_index) {
                return Err(RepairError::new(
                    CODE_TOO_MANY_ERRORS,
                    format!("流 {s} 位置 t={t} 落在首尾保护带（不可修复）"),
                ));
            }
            fixes.push(SymbolFix { symbol_index, xor });
        }
    }
    fixes.sort_by_key(|fix| fix.symbol_index);
    reject_duplicate_fixes(&fixes)?;
    if fixes.len() as u32 > limits.max_patch_symbols {
        return Err(RepairError::new(
            CODE_TOO_COMPLEX,
            format!(
                "需修补 {} 个符号，超过单次上限 {}（可能不是坏道而是参考/偏移不匹配）",
                fixes.len(),
                limits.max_patch_symbols
            ),
        ));
    }
    let mut affected_sectors: Vec<u32> = fixes.iter().map(SymbolFix::sector).collect();
    affected_sectors.sort_unstable();
    affected_sectors.dedup();
    Ok(RepairPlan {
        corrected_symbols: fixes.len() as u32,
        fixes,
        streams_with_errors,
        affected_sectors,
        offset_pairs,
    })
}

/// 拒绝重复的符号修补位置（重复 = 两条错误被定位到同一符号，绝不静默去重）。
fn reject_duplicate_fixes(fixes: &[SymbolFix]) -> Result<(), RepairError> {
    if let Some(pair) = fixes
        .windows(2)
        .find(|pair| pair[0].symbol_index == pair[1].symbol_index)
    {
        return Err(RepairError::new(
            CODE_TOO_MANY_ERRORS,
            format!(
                "同一符号 {} 被重复定位为错误（拒绝静默去重；参考/offset 不匹配或解码器重根）",
                pair[0].symbol_index
            ),
        ));
    }
    Ok(())
}

/// 应用 XOR 修补，返回**新**镜像（不修改入参；失败/取消时调用方无需回滚）。
pub fn apply_fixes(image_pcm: &[u8], fixes: &[SymbolFix]) -> Result<Vec<u8>, RepairError> {
    let mut patched = image_pcm.to_vec();
    for fix in fixes {
        let offset = fix.byte_offset();
        if offset + 2 > patched.len() {
            return Err(RepairError::new(
                CODE_PARITY_INVALID,
                format!("修补符号下标 {} 越界", fix.symbol_index),
            ));
        }
        patched[offset] ^= (fix.xor & 0xFF) as u8;
        patched[offset + 1] ^= (fix.xor >> 8) as u8;
    }
    Ok(patched)
}

// ---------------------------------------------------------------------------
// 修后复核（CTDBID + 逐轨 EAC CRC）
// ---------------------------------------------------------------------------

/// 修后复核结果（全部来自新镜像的真实重算，不伪造）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairVerification {
    /// 修补后整盘镜像的 CTDBID（真实重算）。
    pub ctdb_id: u32,
    /// 是否与数据库 entry 的 CTDBID 相等。
    pub ctdb_id_matches: bool,
    /// 修补后逐轨 EAC CRC32（真实重算；数据库未给 trackcrcs 时为空）。
    pub track_crcs: Vec<u32>,
    /// 数据库 trackcrcs 中命中的轨数。
    pub track_crcs_matched: usize,
    /// 参与逐轨比对的轨数（数据库有逐轨记录时等于本地音频轨数）。
    pub track_crcs_checked: usize,
}

/// 用**修补后镜像**（offset = 0 对齐）重算 CTDBID 与逐轨 EAC CRC，并比对。
///
/// offset = 0 兼容入口；跨压片修复使用 [`verify_repaired_image_at_offset`]。
pub fn verify_repaired_image(
    toc: &Toc,
    image_pcm: &[u8],
    layout: &ImageLayout,
    reference: &RepairReference,
    cancel: CancelFn<'_>,
) -> Result<RepairVerification, RepairError> {
    verify_repaired_image_at_offset(toc, image_pcm, layout, reference, 0, cancel)
}

/// 用**修补后镜像**在指定**跨压片偏移**下重算 CTDBID 与逐轨 EAC CRC。
///
/// 关键：patched PCM 保持**本地压片对齐**（原位置 XOR，不整体平移），因此：
/// - CTDBID 必须用 `ctdb_crc32_at_offset(..., offset_pairs)` 的偏移窗口；
/// - 逐轨 CRC 必须用 `local_track_crcs_at_offset(..., offset_pairs)` 的偏移分区。
///
/// 任何不一致都返回 [`CODE_VERIFY_FAILED`]（调用方必须丢弃 patched 结果）。
pub fn verify_repaired_image_at_offset(
    toc: &Toc,
    image_pcm: &[u8],
    layout: &ImageLayout,
    reference: &RepairReference,
    offset_pairs: i32,
    cancel: CancelFn<'_>,
) -> Result<RepairVerification, RepairError> {
    if cancel() {
        return Err(RepairError::cancelled());
    }
    let expected_len = ctdb_image_length_bytes(toc)
        .ok_or_else(|| RepairError::new(CODE_VERIFY_FAILED, "修后 TOC 无法确定连续音频区"))?;
    if image_pcm.len() != expected_len {
        return Err(RepairError::new(
            CODE_VERIFY_FAILED,
            format!(
                "修后镜像长度 {} 与 TOC 音频区长度 {expected_len} 不一致",
                image_pcm.len()
            ),
        ));
    }
    let ctdb_id = ctdb_crc32_at_offset(image_pcm, layout.stride_symbols, offset_pairs)
        .ok_or_else(|| {
            RepairError::new(
                CODE_VERIFY_FAILED,
                format!(
                    "修后 CTDBID 计算失败：镜像长度 {} / stride {} / 压片偏移 {offset_pairs:+} 非法",
                    image_pcm.len(),
                    layout.stride_symbols
                ),
            )
        })?;
    if ctdb_id != reference.ctdb_id {
        return Err(RepairError::new(
            CODE_VERIFY_FAILED,
            format!(
                "修复后 CTDBID 复核失败（本地 {:08X} ≠ 数据库 {:08X}，压片偏移 {offset_pairs:+}）：已回滚，原镜像不变",
                ctdb_id, reference.ctdb_id
            ),
        ));
    }
    let local_crcs = if reference.track_crcs.is_empty() {
        None
    } else {
        local_track_crcs_at_offset(toc, image_pcm, layout.stride_symbols, offset_pairs)
    };
    check_track_crcs(&reference.track_crcs, local_crcs.as_deref()).map_err(|reason| {
        RepairError::new(
            CODE_VERIFY_FAILED,
            format!(
                "修后逐轨 CRC 复核失败（压片偏移 {offset_pairs:+}，{reason}）。已回滚"
            ),
        )
    })?;
    let checked = reference.track_crcs.len();
    Ok(RepairVerification {
        ctdb_id,
        ctdb_id_matches: true,
        track_crcs: local_crcs.unwrap_or_default(),
        track_crcs_matched: checked,
        track_crcs_checked: checked,
    })
}

/// 修补后镜像（成功返回；失败不返回任何 patched 数据）。
#[derive(Debug)]
pub struct RepairedImage {
    /// XOR 修补后的整盘音频镜像（16-bit stereo LE，长度与原镜像一致）。
    pub patched_pcm: Vec<u8>,
    /// 修复计划与统计。
    pub plan: RepairPlan,
    /// 修后复核结果（CTDBID/逐轨 CRC 全部通过）。
    pub verification: RepairVerification,
}

/// 完整修复流程：解计划 → XOR patch（写时复制）→ 重算 CTDBID/逐轨 CRC 复核。
///
/// **不修改入参 `image_pcm`**；任何失败（含复核不一致）都返回错误，调用方保持
/// 原镜像/原产物不变（回滚 = 直接丢弃返回值）。
pub fn repair_image(
    toc: &Toc,
    image_pcm: &[u8],
    layout: &ImageLayout,
    reference: &RepairReference,
    parity: &SyndromeMatrix,
    limits: &RepairLimits,
    cancel: CancelFn<'_>,
) -> Result<RepairedImage, RepairError> {
    let plan = plan_repair(image_pcm, layout, reference, parity, limits, cancel)?;
    let patched = apply_fixes(image_pcm, &plan.fixes)?;
    let verification = verify_repaired_image(toc, &patched, layout, reference, cancel)?;
    Ok(RepairedImage {
        patched_pcm: patched,
        plan,
        verification,
    })
}

/// 跨压片修复：使用调用方已算好的偏移对齐本地 syndrome，避免重复整盘扫描。
///
/// 流程与 [`repair_image`] 相同，但计划按 `offset_pairs` 映射修补位置，修后
/// 复核也按同一偏移重算 CTDBID / 逐轨 CRC。patched PCM 仍保持本地压片对齐。
#[allow(clippy::too_many_arguments)]
pub fn repair_image_with_syndrome(
    toc: &Toc,
    image_pcm: &[u8],
    layout: &ImageLayout,
    reference: &RepairReference,
    parity: &SyndromeMatrix,
    local: &SyndromeMatrix,
    offset_pairs: i32,
    limits: &RepairLimits,
    cancel: CancelFn<'_>,
) -> Result<RepairedImage, RepairError> {
    let plan = plan_repair_with_syndrome(
        image_pcm,
        layout,
        reference,
        parity,
        local,
        offset_pairs,
        limits,
        cancel,
    )?;
    let patched = apply_fixes(image_pcm, &plan.fixes)?;
    let verification =
        verify_repaired_image_at_offset(toc, &patched, layout, reference, offset_pairs, cancel)?;
    Ok(RepairedImage {
        patched_pcm: patched,
        plan,
        verification,
    })
}

// ---------------------------------------------------------------------------
// 错误类型
// ---------------------------------------------------------------------------

/// 修复流程错误（稳定错误码 + 可复制中文原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairError {
    /// 稳定错误码（`CD_CTDB_REPAIR_*`）。
    pub code: &'static str,
    /// 可复制的详细原因。
    pub message: String,
}

impl RepairError {
    /// 构造错误。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// 用户取消。
    pub fn cancelled() -> Self {
        Self::new(CODE_CANCELLED, "CTDB 云端纠错已取消（原镜像/产物不变）")
    }

    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 可复制的一行诊断（`[CODE] message`）。
    pub fn describe(&self) -> String {
        format!("[{}] {}", self.code, self.message)
    }
}

impl std::fmt::Display for RepairError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for RepairError {}

// ---------------------------------------------------------------------------
// 测试（PRNG 合成坏图；不含任何真实音乐/版权数据；零网络/零光驱）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod known_answers;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::crc::ctdb_crc32;
    use crate::cd::online::ctdb::local_track_crcs;
    use crate::cd::toc::Toc;

    /// 确定性 PRNG（xorshift64*；自造，无外部依赖）。
    struct TestPrng(u64);

    impl TestPrng {
        fn new(seed: u64) -> Self {
            Self(seed | 1)
        }

        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn next_u16(&mut self) -> u16 {
            (self.next_u64() >> 32) as u16
        }

        fn range(&mut self, upper: usize) -> usize {
            if upper == 0 {
                0
            } else {
                (self.next_u64() % upper as u64) as usize
            }
        }
    }

    fn synthetic_image(total_symbols: usize, seed: u64) -> Vec<u8> {
        let mut prng = TestPrng::new(seed);
        let mut pcm = Vec::with_capacity(total_symbols * 2);
        for _ in 0..total_symbols {
            let value = prng.next_u16();
            pcm.extend_from_slice(&value.to_le_bytes());
        }
        pcm
    }

    /// 用生产代码的本地 syndrome 作为「数据库参考 syndrome」（即完好镜像的 parity）。
    fn reference_parity(
        image: &[u8],
        layout: &ImageLayout,
        npar: u32,
    ) -> SyndromeMatrix {
        local_syndrome(image, layout, npar, &|| false).expect("本地 syndrome 计算失败")
    }

    fn make_reference(
        image: &[u8],
        layout: &ImageLayout,
        npar: u32,
        syndrome: Option<Vec<u16>>,
    ) -> RepairReference {
        RepairReference {
            entry_id: Some(42),
            ctdb_id: ctdb_crc32(image, layout.stride_symbols).unwrap(),
            track_crcs: Vec::new(),
            npar,
            xml_stride: layout.stride_symbols / 2,
            confidence: 10,
            syndrome,
        }
    }

    /// 一个音频单轨 TOC（frames 帧、从 LBA 0 开始）与对应长度的镜像。
    fn single_track_image(frames: u32, seed: u64) -> (Toc, Vec<u8>) {
        let toc = Toc::from_starts(&[0], frames).expect("TOC");
        let total_symbols = frames as usize * BYTES_PER_SECTOR as usize / 2;
        (toc, synthetic_image(total_symbols, seed))
    }

    /// 损坏若干 (stream, t) 位置的符号（XOR 非零值）。返回实际 XOR 后的镜像。
    fn corrupt_positions(
        image: &[u8],
        layout: &ImageLayout,
        positions: &[(u32, u32)],
        seed: u64,
    ) -> Vec<u8> {
        let mut prng = TestPrng::new(seed);
        let mut corrupted = image.to_vec();
        for (stream, t) in positions {
            let index = layout.symbol_index(*stream, *t).expect("非法位置");
            let value = prng.next_u16() | 1;
            let offset = index * 2;
            corrupted[offset] ^= (value & 0xFF) as u8;
            corrupted[offset + 1] ^= (value >> 8) as u8;
        }
        corrupted
    }

    // ---- GF(2^16) 数学性质 ----

    #[test]
    fn gf16_tables_are_primitive_and_consistent() {
        let tables = gf16();
        assert_eq!(tables.alpha_pow(0), 1);
        assert_eq!(tables.alpha_pow(GF16_ORDER as i64), 1);
        assert_eq!(tables.mul(GF16_ALPHA, tables.alpha_pow(GF16_ORDER as i64 - 1)), 1);
        // α 是 65535 阶本原元：前 65535 次幂必须遍历全部非零元素。
        let mut seen = vec![false; 65_536];
        for exponent in 0..GF16_ORDER as i64 {
            let value = tables.alpha_pow(exponent);
            assert_ne!(value, 0);
            assert!(!seen[value as usize], "α^{exponent} 重复出现");
            seen[value as usize] = true;
        }
        assert_eq!(seen.iter().filter(|seen| **seen).count(), 65_535);
        // 乘/除/逆元互逆。
        for (a, b) in [(0u16, 1u16), (1, 2), (0xFFFF, 0x1234), (0x8000, 0x0001)] {
            if a != 0 {
                assert_eq!(tables.mul(a, tables.inv(a)), 1);
            }
            if b != 0 {
                assert_eq!(tables.div(tables.mul(a, b), b), a);
            }
        }
    }

    #[test]
    fn generator_polynomial_has_expected_roots() {
        // G(x) = Π_{k=0..npar-1}(x + α^k)：直接验证 α^k 都是根。
        let tables = gf16();
        for npar in NPAR_LEVELS {
            let mut generator = vec![1u16];
            for k in 0..npar {
                let root = tables.alpha_pow(k as i64);
                let mut next = vec![0u16; generator.len() + 1];
                for (degree, coefficient) in generator.iter().enumerate() {
                    next[degree] ^= tables.mul(*coefficient, root);
                    next[degree + 1] ^= *coefficient;
                }
                generator = next;
            }
            for k in 0..npar {
                let x = tables.alpha_pow(k as i64);
                assert_eq!(evaluate_polynomial(&generator, x, tables), 0, "npar={npar} k={k}");
            }
        }
    }

    #[test]
    fn local_syndrome_matches_naive_evaluation() {
        let stride = 22u32;
        let total_symbols = stride as usize * 5;
        let image = synthetic_image(total_symbols, 7);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        assert_eq!(layout.stridecount, 3);
        for npar in NPAR_LEVELS {
            let matrix = local_syndrome(&image, &layout, npar, &|| false).unwrap();
            let tables = gf16();
            for stream in 0..stride as usize {
                for i in 0..npar as usize {
                    // 独立朴素实现：syn = Σ_t d_t α^{i(m-1-t)}。
                    let mut expected = 0u16;
                    for t in 0..layout.stridecount as usize {
                        let value = read_symbol(&image, layout.symbol_index(stream as u32, t as u32).unwrap());
                        expected ^= tables.mul(
                            value,
                            tables.alpha_pow(i as i64 * (layout.stridecount as i64 - 1 - t as i64)),
                        );
                    }
                    assert_eq!(
                        matrix.values[i * stride as usize + stream],
                        expected,
                        "npar={npar} stream={stream} i={i}"
                    );
                }
            }
        }
    }

    #[test]
    fn syndrome_column_zero_round_trips_through_parity_bytes() {
        let stride = 22u32;
        let image = synthetic_image(stride as usize * 7, 11);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        let matrix = local_syndrome(&image, &layout, 8, &|| false).unwrap();
        let bytes = matrix.to_parity_bytes();
        assert_eq!(bytes.len(), expected_parity_bytes(8, stride).unwrap());
        let parsed = SyndromeMatrix::parse_parity_bytes(&bytes, 8, stride).unwrap();
        assert_eq!(parsed, matrix);
        assert!(parsed.matches_xml_syndrome(&matrix.column_zero()));
        assert!(!parsed.matches_xml_syndrome(&vec![0u16; 8]));
    }

    #[test]
    fn extend_local_syndrome_only_appends_rows_and_matches_full_computation() {
        let stride = 22u32;
        let total_symbols = stride as usize * 20;
        let image = synthetic_image(total_symbols, 0xE17);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        assert_eq!(layout.stridecount, 18);

        let base4 = local_syndrome(&image, &layout, 4, &|| false).unwrap();
        // 4 → 8：既有 4 行逐位复用，新增行与「直接算 8 行」完全一致。
        let extended8 = extend_local_syndrome(&base4, &image, &layout, 8, &|| false).unwrap();
        let full8 = local_syndrome(&image, &layout, 8, &|| false).unwrap();
        assert_eq!(extended8, full8);
        assert_eq!(
            &extended8.values[..4 * stride as usize],
            &base4.values[..],
            "既有行不得被重算/改写"
        );
        // 8 → 16：两段式扩展 == 一次性 16 行。
        let extended16 = extend_local_syndrome(&extended8, &image, &layout, 16, &|| false).unwrap();
        let full16 = local_syndrome(&image, &layout, 16, &|| false).unwrap();
        assert_eq!(extended16, full16);
        // 目标级别不高于已有级别：原样返回（调用方自行裁剪行）。
        assert_eq!(
            extend_local_syndrome(&extended16, &image, &layout, 4, &|| false).unwrap(),
            extended16
        );
        assert_eq!(extended16.npar, 16);
        assert_eq!(extended16.values.len(), 16 * stride as usize);

        // stride 不一致 / 形状非法必须显式失败（绝不静默重算）。
        let other_layout = ImageLayout::from_image_len(image.len(), stride * 2).unwrap();
        assert_eq!(
            extend_local_syndrome(&base4, &image, &other_layout, 8, &|| false)
                .unwrap_err()
                .code,
            CODE_PARITY_INVALID
        );
        let mut broken = base4.clone();
        broken.values.pop();
        assert_eq!(
            extend_local_syndrome(&broken, &image, &layout, 8, &|| false)
                .unwrap_err()
                .code,
            CODE_PARITY_INVALID
        );
        // 取消闭包恒真：扩展中途立即取消（不返回半成品行）。
        assert_eq!(
            extend_local_syndrome(&base4, &image, &layout, 16, &|| true)
                .unwrap_err()
                .code,
            CODE_CANCELLED
        );
    }

    #[test]
    fn local_syndrome_cancel_is_checked_within_long_rows() {
        // m = 18 ≥ 16：行内 t=16 处也必须检查取消（不是只在每行开头检查）。
        let stride = 22u32;
        let total_symbols = stride as usize * 20;
        let image = synthetic_image(total_symbols, 0xC0DE);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        assert_eq!(layout.stridecount, 18);

        // 对照组：从不取消时，每行应有 1 次「行首」+ ceil(18/16)=2 次「行内」
        // 检查（t=0 与 t=16）；旧实现只有每行 1 次，总次数会明显更少。
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let count = || {
            checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        };
        assert!(local_syndrome(&image, &layout, 4, &count).is_ok());
        assert_eq!(
            checks.load(std::sync::atomic::Ordering::Relaxed),
            4 * (1 + (18 + 15) / 16),
            "取消检查必须按行内 stride 触发（每 16 个 t 一次）"
        );

        // 第 3 次检查时取消：行 0 的 t=16 立即命中并返回 Cancelled。
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let cancel = || checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 2;
        let error = local_syndrome(&image, &layout, 4, &cancel).unwrap_err();
        assert_eq!(error.code, CODE_CANCELLED);
        assert_eq!(checks.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    // ---- 上游 CUETools 黄金交叉验证 ----
    //
    // 以下参考实现按 CUETools（GPL-2.0-or-later）语义写出，用于证明本模块
    // `local_syndrome` == 上游 `GetSyndrome(offset=0)`，且移植的 BM/Chien/Forney
    // 能解码上游 LFSR 生成的 syndrome：
    // - `Galois.makeEncodeGx`（降幂生成多项式系数）；
    // - `AccurateRipVerify.SyndromeCalc16`（LFSR 更新语义）；
    // - `ParityToSyndrome.Parity2Syndrome`（offset=0 变换）。

    fn upstream_make_encode_gx(npar: u32) -> Vec<u16> {
        let tables = gf16();
        let n = npar as usize;
        let mut gx = vec![0u16; n];
        gx[n - 1] = 1;
        for k in 0..npar {
            let ex = tables.alpha_pow(k as i64);
            for j in 0..n - 1 {
                gx[j] = tables.mul(gx[j], ex) ^ gx[j + 1];
            }
            gx[n - 1] = tables.mul(gx[n - 1], ex);
        }
        gx
    }

    fn upstream_encode_parity(symbols: &[u16], gx: &[u16]) -> Vec<u16> {
        let tables = gf16();
        let n = gx.len();
        let mut parity = vec![0u16; n];
        for &dd in symbols {
            let ib = parity[0] ^ dd;
            let mut next = vec![0u16; n];
            for i in 0..n - 1 {
                next[i] = parity[i + 1] ^ tables.mul(ib, gx[i]);
            }
            next[n - 1] = tables.mul(ib, gx[n - 1]);
            parity = next;
        }
        parity
    }

    fn upstream_parity_to_syndrome(parity: &[u16], npar: u32) -> Vec<u16> {
        let tables = gf16();
        let mut syn = vec![0u16; npar as usize];
        for (x, slot) in syn.iter_mut().enumerate() {
            for (x1, &lo) in parity.iter().enumerate() {
                if lo != 0 {
                    *slot ^= tables.mul_alpha_pow(lo, -(((1 + x1 as i64) * x as i64)));
                }
            }
        }
        syn
    }

    #[test]
    fn upstream_lfsr_and_parity_transform_match_local_syndrome() {
        let stride = 22u32;
        let total_symbols = stride as usize * 9;
        let image = synthetic_image(total_symbols, 0xC0DE);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        for npar in NPAR_LEVELS {
            let matrix = local_syndrome(&image, &layout, npar, &|| false).unwrap();
            let gx = upstream_make_encode_gx(npar);
            for stream in 0..stride as usize {
                let symbols: Vec<u16> = (0..layout.stridecount)
                    .map(|t| {
                        read_symbol(
                            &image,
                            layout.symbol_index(stream as u32, t).unwrap(),
                        )
                    })
                    .collect();
                let parity = upstream_encode_parity(&symbols, &gx);
                let syn = upstream_parity_to_syndrome(&parity, npar);
                for i in 0..npar as usize {
                    assert_eq!(
                        matrix.values[i * stride as usize + stream],
                        syn[i],
                        "npar={npar} stream={stream} i={i}：本地 syndrome 必须等于上游 LFSR+变换"
                    );
                }
            }
        }
    }

    #[test]
    fn ported_decoder_recovers_upstream_encoded_errors() {
        let tables = gf16();
        let m = 40u32;
        for npar in NPAR_LEVELS {
            let gx = upstream_make_encode_gx(npar);
            for error_count in 1..=npar / 2 {
                let mut prng = TestPrng::new(0xABCD ^ (npar as u64) << 8 ^ error_count as u64);
                let pristine: Vec<u16> = (0..m).map(|_| prng.next_u16()).collect();
                let mut errors: Vec<(u32, u16)> = Vec::new();
                let mut used = std::collections::HashSet::new();
                while errors.len() < error_count as usize {
                    let t = prng.range(m as usize) as u32;
                    if used.insert(t) {
                        errors.push((t, prng.next_u16() | 1));
                    }
                }
                let mut corrupted = pristine.clone();
                for (t, value) in &errors {
                    corrupted[*t as usize] ^= *value;
                }
                // 上游 LFSR 生成 clean/corrupt 两套 parity → syndrome → Δsyn
                let syn_clean = upstream_parity_to_syndrome(
                    &upstream_encode_parity(&pristine, &gx),
                    npar,
                );
                let syn_corrupt = upstream_parity_to_syndrome(
                    &upstream_encode_parity(&corrupted, &gx),
                    npar,
                );
                let delta: Vec<u16> = syn_clean
                    .iter()
                    .zip(syn_corrupt.iter())
                    .map(|(a, b)| a ^ b)
                    .collect();
                let mut operations = 0u64;
                let decoded = decode_stream(&delta, m, npar, &mut operations, u64::MAX)
                    .unwrap_or_else(|error| panic!("npar={npar} err={error_count}: {error:?}"));
                let mut decoded_sorted = decoded;
                decoded_sorted.sort_by_key(|(t, _)| *t);
                let mut expected = errors;
                expected.sort_by_key(|(t, _)| *t);
                assert_eq!(decoded_sorted, expected, "npar={npar} err={error_count}");
                // 上游 Forney 结果应与 (clean^k] 的 XOR 差错一致
                let _ = tables;
            }
        }
    }

    // ---- RS 解码：单流/多流/上限/超限 ----

    #[test]
    fn decode_stream_recovers_known_errors_at_limit() {
        let m = 40u32;
        for npar in NPAR_LEVELS {
            for error_count in 0..=npar / 2 {
                let mut prng = TestPrng::new(0x1234 + npar as u64 * 17 + error_count as u64);
                let mut errors: Vec<(u32, u16)> = Vec::new();
                let mut used = std::collections::HashSet::new();
                while errors.len() < error_count as usize {
                    let t = prng.range(m as usize) as u32;
                    if used.insert(t) {
                        errors.push((t, prng.next_u16() | 1));
                    }
                }
                let tables = gf16();
                let syndromes: Vec<u16> = (0..npar as usize)
                    .map(|i| {
                        errors.iter().fold(0u16, |sum, (t, value)| {
                            sum ^ tables.mul(
                                *value,
                                tables.alpha_pow(i as i64 * (m as i64 - 1 - *t as i64)),
                            )
                        })
                    })
                    .collect();
                let mut operations = 0u64;
                let decoded = decode_stream(&syndromes, m, npar, &mut operations, u64::MAX)
                    .unwrap_or_else(|error| panic!("npar={npar} err={error_count}: {error:?}"));
                let mut decoded_sorted = decoded;
                decoded_sorted.sort_by_key(|(t, _)| *t);
                let mut expected = errors;
                expected.sort_by_key(|(t, _)| *t);
                assert_eq!(decoded_sorted, expected, "npar={npar} err={error_count}");
            }
        }
    }

    #[test]
    fn decode_stream_rejects_over_limit_errors() {
        let m = 40u32;
        let mut operations = 0u64;
        for npar in NPAR_LEVELS {
            let error_count = npar / 2 + 1;
            let mut prng = TestPrng::new(0x99 + npar as u64);
            let tables = gf16();
            let errors: Vec<(u32, u16)> = (0..error_count)
                .map(|index| (index * 3, prng.next_u16() | 1))
                .collect();
            let syndromes: Vec<u16> = (0..npar as usize)
                .map(|i| {
                    errors.iter().fold(0u16, |sum, (t, value)| {
                        sum ^ tables.mul(
                            *value,
                            tables.alpha_pow(i as i64 * (m as i64 - 1 - *t as i64)),
                        )
                    })
                })
                .collect();
            let result = decode_stream(&syndromes, m, npar, &mut operations, u64::MAX);
            assert!(result.is_err(), "npar={npar} 超限必须失败：{result:?}");
        }
    }

    // ---- 端到端 round-trip（PRNG 合成坏图） ----

    #[test]
    fn repair_round_trip_single_and_multi_stream() {
        let stride = 22u32;
        let (toc, image) = single_track_image(1, 20261129);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        for npar in NPAR_LEVELS {
            let parity = reference_parity(&image, &layout, npar);
            let syndrome = parity.column_zero();
            let reference = make_reference(&image, &layout, npar, Some(syndrome));
            // 单流 1 个错 + 多流（3 条流各 npar/2 个错，恰好在上限）。
            let mut positions: Vec<(u32, u32)> = vec![(3, 5)];
            for (offset, stream) in [7u32, 8, 9].into_iter().enumerate() {
                for t in 0..npar / 2 {
                    positions.push((stream, t + offset as u32));
                }
            }
            let corrupted = corrupt_positions(&image, &layout, &positions, 5);
            assert_ne!(corrupted, image);
            let repaired = repair_image(
                &toc,
                &corrupted,
                &layout,
                &reference,
                &parity,
                &RepairLimits::default(),
                &|| false,
            )
            .unwrap_or_else(|error| panic!("npar={npar}: {error}"));
            assert_eq!(repaired.patched_pcm, image, "npar={npar} 修复后必须逐字节还原");
            assert_eq!(
                repaired.plan.corrected_symbols as usize,
                positions.len(),
                "npar={npar}"
            );
            assert!(repaired.plan.streams_with_errors >= 4);
            assert!(repaired.verification.ctdb_id_matches);
        }
    }

    #[test]
    fn repair_round_trip_default_stride_with_track_crcs() {
        // 30 个扇区的整盘镜像（默认 stride 11760 符号 = 10 扇区；m = 1）。
        let frames = 30u32;
        let (toc, image) = single_track_image(frames, 0xC7DB);
        let layout = ImageLayout::from_image_len(image.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        assert_eq!(layout.stridecount, 1);
        assert_eq!(layout.laststride, DEFAULT_STRIDE_SYMBOLS);
        let track_crcs = local_track_crcs(&toc, &image, DEFAULT_STRIDE_SYMBOLS).unwrap();
        for npar in NPAR_LEVELS {
            let parity = reference_parity(&image, &layout, npar);
            let mut reference = make_reference(&image, &layout, npar, Some(parity.column_zero()));
            reference.track_crcs = track_crcs.clone();
            // m=1：每条流的码字只有一个符号，因此最多损坏 npar/2 条流。
            let positions: Vec<(u32, u32)> = (0..npar / 2)
                .map(|index| (index * 1000 + 1, 0))
                .collect();
            let corrupted = corrupt_positions(&image, &layout, &positions, 7);
            let repaired = repair_image(
                &toc,
                &corrupted,
                &layout,
                &reference,
                &parity,
                &RepairLimits::default(),
                &|| false,
            )
            .unwrap_or_else(|error| panic!("npar={npar}: {error}"));
            assert_eq!(repaired.patched_pcm, image);
            assert_eq!(repaired.verification.track_crcs_matched, track_crcs.len());
            assert_eq!(
                repaired.verification.track_crcs_checked,
                track_crcs.len()
            );
        }
    }

    #[test]
    fn repair_handles_guard_band_semantics_and_catches_payload_corruption() {
        let frames = 30u32;
        let (toc, image) = single_track_image(frames, 0x600D);
        let layout = ImageLayout::from_image_len(image.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        let npar = 8u32;
        let parity = reference_parity(&image, &layout, npar);
        let mut reference = make_reference(&image, &layout, npar, Some(parity.column_zero()));
        reference.track_crcs = local_track_crcs(&toc, &image, DEFAULT_STRIDE_SYMBOLS).unwrap();

        // 真实 CTDB 语义：首/尾保护带既不在 RS 码字内，也被 CTDBID 与 trackcrcs
        // 的双端裁剪排除（不同光驱 offset 的 lead-in/lead-out 样本不同，数据库
        // 不可能要求逐位一致）。因此保护带损坏：
        // 1) 不会产生任何可修位置（不猜）；
        // 2) 不会被 CTDBID/逐轨 CRC 复核误报为失败（这些样本本就不在参考范围）。
        let mut guard_corrupted = image.clone();
        let head = 5usize * 2;
        guard_corrupted[head] ^= 0x5A;
        let tail = guard_corrupted.len() - 2;
        guard_corrupted[tail] ^= 0xA5;
        let plan = plan_repair(
            &guard_corrupted,
            &layout,
            &reference,
            &parity,
            &RepairLimits::default(),
            &|| false,
        )
        .unwrap();
        assert!(plan.fixes.is_empty(), "保护带错误不得被当成可修错误");
        let verification =
            verify_repaired_image(&toc, &guard_corrupted, &layout, &reference, &|| false)
                .expect("保护带不在 CTDB 覆盖范围，复核必须通过（不得伪造失败）");
        assert!(verification.ctdb_id_matches);
        assert_eq!(verification.track_crcs_checked, reference.track_crcs.len());
        assert_eq!(verification.track_crcs_matched, reference.track_crcs.len());

        // 相反，码字内的 payload 损坏必须被 CTDBID + 逐轨 CRC 复核抓到：未修复
        // 的镜像复核必须失败；正常 repair_image 则修回原样。
        let payload_corrupted = corrupt_positions(&image, &layout, &[(5, 0)], 3);
        let error =
            verify_repaired_image(&toc, &payload_corrupted, &layout, &reference, &|| false)
                .unwrap_err();
        assert_eq!(error.code, CODE_VERIFY_FAILED);
        let repaired = repair_image(
            &toc,
            &payload_corrupted,
            &layout,
            &reference,
            &parity,
            &RepairLimits::default(),
            &|| false,
        )
        .unwrap();
        assert_eq!(repaired.patched_pcm, image);
    }

    #[test]
    fn repair_reports_too_many_errors_without_patching() {
        let stride = 22u32;
        let total_symbols = stride as usize * 8; // m = 6
        let image = synthetic_image(total_symbols, 0xDEAD);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        assert_eq!(layout.stridecount, 6);
        let toc = Toc::from_starts(&[0], 1).unwrap();
        let npar = 4u32; // 每流最多 2 个符号错
        let parity = reference_parity(&image, &layout, npar);
        let reference = make_reference(&image, &layout, npar, Some(parity.column_zero()));
        // 同一流 3 个符号错 > npar/2 = 2 → 超限，必须整体失败、不得部分修补。
        let corrupted = corrupt_positions(&image, &layout, &[(5, 0), (5, 2), (5, 4)], 3);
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
        assert_eq!(error.code, CODE_TOO_MANY_ERRORS);
        assert!(error.message.contains("流 5"), "{}", error.message);
    }

    #[test]
    fn repair_rejects_wrong_reference_crc_after_verification() {
        let frames = 30u32;
        let (toc, image) = single_track_image(frames, 0xFEED);
        let layout = ImageLayout::from_image_len(image.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        let npar = 8u32;
        let parity = reference_parity(&image, &layout, npar);
        let mut reference = make_reference(&image, &layout, npar, Some(parity.column_zero()));
        // 模拟「修完后 CTDBID 复核失败」：参考 CRC 被污染（如选错 entry/压片）。
        reference.ctdb_id ^= 0xFFFF_FFFF;
        let corrupted = corrupt_positions(&image, &layout, &[(1, 0)], 9);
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
        assert_eq!(error.code, CODE_VERIFY_FAILED);
        assert!(error.message.contains("已回滚"), "{}", error.message);
    }

    #[test]
    fn repair_rejects_tampered_parity_syndrome() {
        let stride = 22u32;
        let total_symbols = stride as usize * 8;
        let image = synthetic_image(total_symbols, 424242);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        let npar = 4u32;
        let mut parity = reference_parity(&image, &layout, npar);
        let reference = make_reference(&image, &layout, npar, Some(parity.column_zero()));
        // 下载数据被篡改（首列与 XML syndrome 不一致）。
        parity.values[0] ^= 0x7777;
        let error = plan_repair(
            &image,
            &layout,
            &reference,
            &parity,
            &RepairLimits::default(),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.code, CODE_PARITY_INVALID);
        assert!(error.message.contains("syndrome"), "{error}");
    }

    #[test]
    fn parity_size_and_npar_validation() {
        let stride = 22u32;
        assert_eq!(expected_parity_bytes(4, stride).unwrap(), 4 * 22 * 2);
        assert_eq!(expected_parity_bytes(16, 11760).unwrap(), 376_320);
        assert!(expected_parity_bytes(3, stride).is_err());
        assert!(expected_parity_bytes(32, stride).is_err());
        assert!(expected_parity_bytes(4, stride + 1).is_err());
        // 大小不符/被截断必须拒绝。
        let valid = vec![0u8; expected_parity_bytes(4, stride).unwrap()];
        assert!(SyndromeMatrix::parse_parity_bytes(&valid, 4, stride).is_ok());
        assert!(SyndromeMatrix::parse_parity_bytes(&valid[..valid.len() - 2], 4, stride).is_err());
        assert!(SyndromeMatrix::parse_parity_bytes(&[], 4, stride).is_err());
        assert!(SyndromeMatrix::parse_parity_bytes(&valid, 8, stride).is_err());
    }

    #[test]
    fn image_layout_validates_inputs_and_maps_guard_bands() {
        let stride = 22u32;
        // image_bytes = total_symbols × 2：stride×6 个符号 = stride×6×2 字节。
        let layout = ImageLayout::from_image_len(stride as usize * 6 * 2, stride).unwrap();
        assert_eq!(layout.stridecount, 4);
        assert_eq!(layout.total_symbols, stride as usize * 6);
        assert!(layout.is_guard_band_symbol(0));
        assert!(layout.is_guard_band_symbol(stride as usize - 1));
        assert!(!layout.is_guard_band_symbol(stride as usize));
        assert!(layout.is_guard_band_symbol(stride as usize * 5));
        assert_eq!(layout.symbol_index(0, 0), Some(stride as usize));
        assert_eq!(layout.symbol_index(21, 3), Some(21 + 4 * stride as usize));
        assert_eq!(layout.symbol_index(22, 0), None);
        assert_eq!(layout.symbol_index(0, 4), None);
        assert!(ImageLayout::from_image_len(0, stride).is_err());
        assert!(ImageLayout::from_image_len(stride as usize * 2 * 2, stride).is_err()); // 只有 2 个 stride
        assert!(ImageLayout::from_image_len(stride as usize * 2, stride + 1).is_err());
        assert!(ImageLayout::from_image_len(4 * 2 + 1, stride).is_err());
    }

    #[test]
    fn cancellation_and_budget_stop_repair() {
        let stride = 22u32;
        let total_symbols = stride as usize * 8;
        let image = synthetic_image(total_symbols, 0x7777);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        let npar = 4u32;
        let parity = reference_parity(&image, &layout, npar);
        let reference = make_reference(&image, &layout, npar, Some(parity.column_zero()));
        // 取消闭包恒真 → Cancelled（不得返回 patched 结果）。
        let error = plan_repair(
            &image,
            &layout,
            &reference,
            &parity,
            &RepairLimits::default(),
            &|| true,
        )
        .unwrap_err();
        assert_eq!(error.code, CODE_CANCELLED);
        // 计算预算为 0 → 有错的流无法完成 Chien → BudgetExceeded → TOO_COMPLEX。
        let corrupted = corrupt_positions(&image, &layout, &[(1, 0)], 1);
        let limits = RepairLimits {
            max_chien_operations: 0,
            max_patch_symbols: 16,
        };
        let error = plan_repair(&corrupted, &layout, &reference, &parity, &limits, &|| false)
            .unwrap_err();
        assert_eq!(error.code, CODE_TOO_COMPLEX, "预算耗尽必须映射为 TOO_COMPLEX");
    }

    #[test]
    fn repair_plan_sector_ranges_are_compact_and_contiguous() {
        let make = |symbols: &[usize]| {
            let fixes: Vec<SymbolFix> = symbols
                .iter()
                .map(|index| SymbolFix {
                    symbol_index: *index,
                    xor: 1,
                })
                .collect();
            let mut sectors: Vec<u32> = fixes.iter().map(SymbolFix::sector).collect();
            sectors.sort_unstable();
            sectors.dedup();
            RepairPlan {
                corrected_symbols: fixes.len() as u32,
                fixes,
                streams_with_errors: 1,
                affected_sectors: sectors,
                offset_pairs: 0,
            }
        };
        // 1176 符号 = 1 扇区（2352 B）；扇区 10、11、12 连续，扇区 20 独立。
        let plan = make(&[1176 * 10 + 3, 1176 * 11, 1176 * 12 + 5, 1176 * 20]);
        assert_eq!(plan.affected_sectors, vec![10, 11, 12, 20]);
        assert!(!plan.sectors_are_contiguous());
        assert_eq!(plan.sector_ranges(), vec![(10, 12), (20, 20)]);
        assert_eq!(plan.fixes[0].byte_offset(), (1176 * 10 + 3) * 2);
    }

    #[test]
    fn repair_verification_rejects_toc_audio_length_mismatch() {
        let (toc, image) = single_track_image(30, 0xABCD);
        let layout = ImageLayout::from_image_len(image.len(), DEFAULT_STRIDE_SYMBOLS).unwrap();
        let mut reference = make_reference(&image, &layout, 4, None);
        let verification =
            verify_repaired_image(&toc, &image, &layout, &reference, &|| false).unwrap();
        assert!(verification.ctdb_id_matches);
        assert_eq!(verification.track_crcs_checked, 0);
        assert!(verification.track_crcs.is_empty());

        let track_crcs = local_track_crcs(&toc, &image, DEFAULT_STRIDE_SYMBOLS).unwrap();
        for expected in [vec![], track_crcs] {
            reference.track_crcs = expected;
            for frames in [29, 31] {
                let wrong_toc = Toc::from_starts(&[0], frames).unwrap();
                let error =
                    verify_repaired_image(&wrong_toc, &image, &layout, &reference, &|| false)
                        .unwrap_err();
                assert_eq!(error.code, CODE_VERIFY_FAILED);
                assert!(error.message.contains("TOC 音频区长度"), "{error}");
            }
        }
    }

    #[test]
    fn repair_verification_requires_every_supplied_track_crc() {
        let (_, image) = single_track_image(30, 0xCAFE);
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let toc = Toc::from_starts(&[0, 15], 30).unwrap();
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        let track_crcs = local_track_crcs(&toc, &image, stride).unwrap();
        let mut reference = make_reference(&image, &layout, 4, None);
        for expected in [
            vec![track_crcs[0]],
            [track_crcs.as_slice(), &[0]].concat(),
            vec![track_crcs[0], track_crcs[1] ^ 1],
        ] {
            reference.track_crcs = expected;
            let error =
                verify_repaired_image(&toc, &image, &layout, &reference, &|| false).unwrap_err();
            assert_eq!(error.code, CODE_VERIFY_FAILED);
            assert!(error.message.contains("逐轨 CRC 复核失败"), "{error}");
        }

        // 音频长度相同，首轨短于保护带时仍无法重算完整的逐轨 CRC。
        let short_first_track = Toc::from_starts(&[0, 5], 30).unwrap();
        reference.track_crcs = track_crcs;
        let error =
            verify_repaired_image(&short_first_track, &image, &layout, &reference, &|| false)
                .unwrap_err();
        assert_eq!(error.code, CODE_VERIFY_FAILED);
        assert!(error.message.contains("无法按 TOC"), "{error}");
    }

    // ---- C4/Forney：重根与形式导数不可逆必须显式失败 ----

    #[test]
    fn chien_and_forney_reject_double_root() {
        // (1 + α^k z)^2 = 1 + α^{2k} z^2（char 2）：σ 有两个相等根 α^{-k}。
        // 朴素 Chien 的「最后一个根 = σ1 ^ 已找到根」捷径会把它误判为两个不同
        // 位置；这里必须在收尾前拒绝。Forney 的形式导数 σ'(z)=0 也必须返回
        // None，而不是把 0 当成错误值。
        let tables = gf16();
        let n = 40u32;
        for k in [0u32, 7, 39] {
            let double_root = tables.alpha_pow(k as i64);
            let sigma = vec![1u16, 0, tables.mul(double_root, double_root), 0];
            let mut positions = vec![0u16; 2];
            assert!(
                !chien_search(&mut positions, n, 2, &sigma),
                "k={k}: 重根必须被 Chien 搜索拒绝"
            );
            let omega = vec![1u16, double_root];
            assert_eq!(
                do_forney(2, double_root, &sigma, &omega),
                None,
                "k={k}: σ'(z)=0 时 Forney 必须返回 None"
            );
        }
        // 正常一次项 σ 仍可被 Chien 找到（反例不得把合法路径一并废掉）。
        let root = tables.alpha_pow(11);
        let sigma = vec![1u16, root, 0, 0];
        let mut positions = vec![0u16; 1];
        assert!(chien_search(&mut positions, n, 1, &sigma));
        assert_eq!(positions[0], root);
    }

    #[test]
    fn duplicate_symbol_fixes_are_rejected_not_deduplicated() {
        let fixes = vec![
            SymbolFix {
                symbol_index: 1234,
                xor: 0x1111,
            },
            SymbolFix {
                symbol_index: 1234,
                xor: 0x2222,
            },
        ];
        let error = reject_duplicate_fixes(&fixes).unwrap_err();
        assert_eq!(error.code, CODE_TOO_MANY_ERRORS);
        assert_eq!(error.message.contains("重复"), true, "{error}");
        assert!(reject_duplicate_fixes(&fixes[..1]).is_ok());
        assert!(reject_duplicate_fixes(&[]).is_ok());
    }

    #[test]
    fn image_layout_rejects_codeword_longer_than_gf16() {
        // GF(2^16) 码字最长 65535：块数 65530 + MAX_NPAR(16) 超限。
        let image_bytes = 65_530usize * 2 * 2;
        let error = ImageLayout::from_image_len(image_bytes, 2).unwrap_err();
        assert_eq!(error.code, CODE_PARITY_INVALID);
        assert!(
            error.message.contains("65535") || error.message.contains("码长"),
            "{error}"
        );
        // 边界内（65519 + 16 = 65535）仍可用。
        assert!(ImageLayout::from_image_len(65_519usize * 2 * 2, 2).is_ok());
    }

    #[test]
    fn plan_repair_rejects_codeword_overflow() {
        // 手工构造布局：数据符号 65538 + npar 4 > 65535（from_image_len 阶段会被
        // MAX_NPAR 预检挡住；这里直接考验 plan_repair 对实际 npar 的复核）。
        let stride_symbols = 2u32;
        let total_symbols = 65_540usize;
        let layout = ImageLayout {
            stride_symbols,
            total_symbols,
            stridecount: 65_538,
            laststride: stride_symbols,
        };
        let image = synthetic_image(total_symbols, 0x1234);
        let npar = 4u32;
        let parity = SyndromeMatrix {
            npar,
            stride_symbols,
            values: vec![0u16; npar as usize * stride_symbols as usize],
        };
        let reference = RepairReference {
            entry_id: Some(1),
            ctdb_id: 0x1234_5678,
            track_crcs: Vec::new(),
            npar,
            xml_stride: stride_symbols / 2,
            confidence: 1,
            syndrome: None,
        };
        let error = plan_repair(
            &image,
            &layout,
            &reference,
            &parity,
            &RepairLimits::default(),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.code, CODE_PARITY_INVALID);
        assert!(
            error.message.contains("码长") || error.message.contains("65535"),
            "{error}"
        );
    }

    #[test]
    fn budget_exceeded_maps_to_too_complex() {
        let stride = 22u32;
        let image = synthetic_image(stride as usize * 8, 0xBEEF);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        let npar = 4u32;
        let parity = reference_parity(&image, &layout, npar);
        let reference = make_reference(&image, &layout, npar, Some(parity.column_zero()));
        let corrupted = corrupt_positions(&image, &layout, &[(1, 0)], 1);
        let limits = RepairLimits {
            max_chien_operations: 0,
            max_patch_symbols: 16,
        };
        let error = plan_repair(
            &corrupted,
            &layout,
            &reference,
            &parity,
            &limits,
            &|| false,
        )
        .unwrap_err();
        assert_eq!(error.code, CODE_TOO_COMPLEX, "{error}");
        assert!(error.message.contains("预算"), "{error}");
    }

    // ---- R-跨压片：偏移平移 / 偏移搜索 / 偏移修复 ----

    /// 构造「本地压片相对参考压片偏移 `offset_pairs`」的镜像：
    /// `L[j] = R[j + 2·offset_pairs]`；越界样本用确定性 PRNG 填充（模拟
    /// 光驱 lead-in/lead-out 的真实额外样本）。
    fn shifted_pressing_image(reference: &[u8], offset_pairs: i32, seed: u64) -> Vec<u8> {
        let mut prng = TestPrng::new(seed);
        let symbol_count = reference.len() / 2;
        let shift = 2 * offset_pairs as isize;
        let mut image = Vec::with_capacity(reference.len());
        for symbol in 0..symbol_count {
            let source = symbol as isize + shift;
            let value = if (0..symbol_count as isize).contains(&source) {
                let byte = source as usize * 2;
                u16::from_le_bytes([reference[byte], reference[byte + 1]])
            } else {
                prng.next_u16()
            };
            image.extend_from_slice(&value.to_le_bytes());
        }
        image
    }

    /// 偏移坐标下 `(stream, t)` 对应的本地镜像 symbol 下标。
    fn shifted_symbol_index(
        layout: &ImageLayout,
        offset_pairs: i32,
        stream: u32,
        t: u32,
    ) -> usize {
        let base_start = (layout.stride_symbols as isize - 2 * offset_pairs as isize) as usize;
        base_start + t as usize * layout.stride_symbols as usize + stream as usize
    }

    fn xor_symbol(image: &mut [u8], symbol_index: usize, value: u16) {
        image[symbol_index * 2] ^= (value & 0xFF) as u8;
        image[symbol_index * 2 + 1] ^= (value >> 8) as u8;
    }

    #[test]
    fn shift_syndrome_is_bit_exact_vs_local_syndrome_at_offset() {
        // 默认 stride 的真实长度范围：m = 3，覆盖 block 0/1/2 与 ±5879 边界。
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let image = synthetic_image(stride as usize * 5, 0x51F7_2026);
        let layout = ImageLayout::from_image_len(image.len(), stride).unwrap();
        assert_eq!(layout.stridecount, 3);
        let base_by_npar: Vec<(u32, SyndromeMatrix)> = [4u32, 8, 16]
            .into_iter()
            .map(|npar| (npar, local_syndrome(&image, &layout, npar, &|| false).unwrap()))
            .collect();
        for (npar, base) in &base_by_npar {
            for offset in [-5879i32, -102, -37, -1, 0, 1, 48, 5879] {
                let shifted = shift_syndrome(base, &image, &layout, offset)
                    .unwrap_or_else(|error| panic!("npar={npar} offset={offset}: {error}"));
                let direct =
                    local_syndrome_at_offset(&image, &layout, *npar, offset, &|| false).unwrap();
                assert_eq!(
                    shifted, direct,
                    "npar={npar} offset={offset}: shift_syndrome 必须与逐整盘求值逐位一致"
                );
            }
        }
        let base = &base_by_npar[0].1;
        for offset in [-5880i32, 5880] {
            let error = shift_syndrome(base, &image, &layout, offset).unwrap_err();
            assert_eq!(error.code, CODE_OFFSET_UNSUPPORTED, "{error}");
            let error = local_syndrome_at_offset(&image, &layout, 4, offset, &|| false)
                .unwrap_err();
            assert_eq!(error.code, CODE_OFFSET_UNSUPPORTED, "{error}");
        }
    }

    #[test]
    fn find_ctdb_offset_detects_pressing_offset_and_stream0_errors() {
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let reference_image = synthetic_image(stride as usize * 5, 0xA11C_E2026);
        let layout = ImageLayout::from_image_len(reference_image.len(), stride).unwrap();
        assert_eq!(layout.stridecount, 3);
        let npar = 8u32;
        let reference_syndrome = local_syndrome(&reference_image, &layout, npar, &|| false)
            .unwrap()
            .column_zero();
        for offset in [48i32, -102] {
            let local = shifted_pressing_image(&reference_image, offset, 0xBEEF ^ offset as u64);
            let base = local_syndrome(&local, &layout, npar, &|| false).unwrap();
            let hit = find_ctdb_offset(&base, &local, &layout, &reference_syndrome, &|| false)
                .unwrap()
                .unwrap_or_else(|| panic!("offset={offset} 未命中"));
            assert_eq!(
                hit,
                CtdbOffsetMatch {
                    offset_pairs: offset,
                    stream0_errors: 0,
                }
            );

            // 流 0 上 1/2 个符号错：仍必须定位到同一偏移并报告错误数。
            for error_count in [1usize, 2] {
                let mut corrupted = local.clone();
                let mut prng =
                    TestPrng::new(0x1000 + error_count as u64 * 31 + offset.unsigned_abs() as u64);
                let mut used = std::collections::HashSet::new();
                while used.len() < error_count {
                    let t = prng.range(layout.stridecount as usize) as u32;
                    if used.insert(t) {
                        let index = shifted_symbol_index(&layout, offset, 0, t);
                        xor_symbol(&mut corrupted, index, prng.next_u16() | 1);
                    }
                }
                let base = local_syndrome(&corrupted, &layout, npar, &|| false).unwrap();
                let hit =
                    find_ctdb_offset(&base, &corrupted, &layout, &reference_syndrome, &|| false)
                        .unwrap()
                        .unwrap_or_else(|| {
                            panic!("offset={offset} errors={error_count} 未命中")
                        });
                assert_eq!(
                    hit,
                    CtdbOffsetMatch {
                        offset_pairs: offset,
                        stream0_errors: error_count,
                    }
                );
            }
        }

        // 无关的随机 XML syndrome 必须返回 None（不得伪造命中）。
        let local = shifted_pressing_image(&reference_image, 48, 0xDEAD);
        let base = local_syndrome(&local, &layout, npar, &|| false).unwrap();
        let mut prng = TestPrng::new(0x7777);
        let unrelated: Vec<u16> = (0..npar).map(|_| prng.next_u16()).collect();
        assert_eq!(
            find_ctdb_offset(&base, &local, &layout, &unrelated, &|| false).unwrap(),
            None
        );
    }

    #[test]
    fn plan_repair_at_offset_round_trips_all_blocks_and_verifies() {
        let stride = DEFAULT_STRIDE_SYMBOLS;
        let frames = 50u32; // 50 扇区 = 5×S symbols（m = 3）
        let frames_symbols = frames as usize * BYTES_PER_SECTOR as usize / 2;
        let reference_image = synthetic_image(frames_symbols, 0xC0FF_EE26);
        let layout = ImageLayout::from_image_len(reference_image.len(), stride).unwrap();
        assert_eq!(layout.stridecount, 3);
        let toc = Toc::from_starts(&[0], frames).unwrap();
        let reference_track_crcs = local_track_crcs(&toc, &reference_image, stride).unwrap();
        let reference_ctdb_id = ctdb_crc32(&reference_image, stride).unwrap();
        let npar = 8u32;
        let parity = local_syndrome(&reference_image, &layout, npar, &|| false).unwrap();
        let reference = RepairReference {
            entry_id: Some(7),
            ctdb_id: reference_ctdb_id,
            track_crcs: reference_track_crcs.clone(),
            npar,
            xml_stride: stride / 2,
            confidence: 9,
            syndrome: Some(parity.column_zero()),
        };
        for offset in [48i32, -102] {
            let local = shifted_pressing_image(
                &reference_image,
                offset,
                0x1234 + offset.unsigned_abs() as u64,
            );
            // 覆盖 block 0/1/2：+48 用 stream 10（block 0）+ stream 400/7000；
            // −102 用 stream 11600（block 2，s ≥ S−204）+ 普通 block 1。
            let targets: &[(u32, u32)] = if offset > 0 {
                &[(10, 1), (400, 2), (7000, 0)]
            } else {
                &[(5, 1), (11600, 2), (7000, 2)]
            };
            let mut corrupted = local.clone();
            let mut prng = TestPrng::new(0x5A5A ^ offset as u64);
            for (stream, t) in targets {
                let index = shifted_symbol_index(&layout, offset, *stream, *t);
                xor_symbol(&mut corrupted, index, prng.next_u16() | 1);
            }
            assert_ne!(corrupted, local);

            let plan = plan_repair_at_offset(
                &corrupted,
                &layout,
                &reference,
                &parity,
                offset,
                &RepairLimits::default(),
                &|| false,
            )
            .unwrap_or_else(|error| panic!("offset={offset}: {error}"));
            assert_eq!(plan.offset_pairs, offset);
            assert_eq!(plan.corrected_symbols as usize, targets.len());
            let patched = apply_fixes(&corrupted, &plan.fixes).unwrap();
            assert_eq!(
                patched, local,
                "offset={offset}: patched PCM 必须逐字节还原本地压片（不做整体平移）"
            );
            let verification =
                verify_repaired_image_at_offset(&toc, &patched, &layout, &reference, offset, &|| {
                    false
                })
                .unwrap();
            assert!(verification.ctdb_id_matches);
            assert_eq!(
                verification.track_crcs_matched,
                reference_track_crcs.len()
            );

            // 完整路径：复用 base_syn + shift_syndrome（生产 repair_with 的路径）。
            // 注意 base_syn 必须来自**受损镜像**（生产路径同样如此）；边界
            // 样本（block 0/2 的 added/dropped）也由 shift_syndrome 从受损镜像读取。
            let base_syn = local_syndrome(&corrupted, &layout, npar, &|| false).unwrap();
            let shifted = shift_syndrome(&base_syn, &corrupted, &layout, offset).unwrap();
            let direct =
                local_syndrome_at_offset(&corrupted, &layout, npar, offset, &|| false).unwrap();
            assert_eq!(
                shifted, direct,
                "offset={offset}: 受损镜像的 shift_syndrome 也必须与逐整盘求值逐位一致"
            );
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
            .unwrap_or_else(|error| panic!("offset={offset} full: {error}"));
            assert_eq!(repaired.patched_pcm, local);
            assert_eq!(repaired.plan.offset_pairs, offset);
        }
    }
}
