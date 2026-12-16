//! 光盘 ID（Disc ID）算法：AccurateRip v1/v2、CDDB/FreeDB、MusicBrainz DiscID。
//!
//! 所有算法只依赖 [`Toc`]（纯离线、无需光驱），实现依据：
//!
//! - AccurateRip disc ID / URL / 响应格式：cyanrip `src/accurip.c`
//!   （LGPL-2.1，只参考算法）与 CUETools `AccurateRip.cs`；
//! - CDDB/FreeDB ID：freedb 规范（`freedb.org` 的 discid 算法）与 cyanrip
//!   `crip_get_accurip_ids()`；
//! - MusicBrainz DiscID：官方文档 `Disc_ID_Calculation` 与 libdiscid
//!   `src/disc.c` / `src/toc.c`（`mb_disc_load_toc()` + `create_disc_id()`）。
//!
//! ## 三个 ID 的差异（重要，混用会导致查库失败）
//!
//! | ID | 音频/数据轨规则 | lead-out 规则 |
//! |---|---|---|
//! | AccurateRip id1/id2 | 丢弃全部数据轨，音频轨**连续重编号**（乘数用音频序号） | 用整盘真实 lead-out |
//! | AccurateRip URL 里的 CDDB | **全 TOC**（含数据轨） | 真实 lead-out |
//! | MusicBrainz DiscID | MusicBrainz 不包含尾部数据轨；**保留**首部/中间的数据轨占位 | 尾部数据轨时 = 数据轨 start − 11400（多 session gap +150 偏移） |
//!
//! 注意：whipper 的 AR id2 用 **TOC 原轨道号** 作乘数，在混合模式盘上与
//! AccurateRip 数据库不一致；本实现按 r8 结论采用 cyanrip/CUETools 的音频轨
//! 重编号语义（纯音频盘两者结果相同）。
//!
//! ## 32 位截断
//!
//! id1/id2 累加使用 u64 计算后按 `& 0xFFFF_FFFF` 截断（等价于 C 语言 uint32
//! 溢出回绕；避免 Rust debug 构建的整数溢出 panic）。

use std::error::Error;
use std::fmt;

use base64::Engine as _;
use sha1::{Digest, Sha1};

use crate::cd::toc::{Toc, TrackKind};

/// libdiscid 的 `XA_INTERVAL`：多 session 盘尾部数据轨前的 lead-out/lead-in
/// 间隔（60+90+2 秒 × 75 帧 = 11400 帧）。MusicBrainz DiscID 用它把尾部数据轨
/// 的起点折算成音频部分的 lead-out。
pub const MUSICBRAINZ_XA_INTERVAL: u32 = (60 + 90 + 2) * 75;

/// 一次计算得到的 AccurateRip 校验收据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccurateRipIds {
    /// AR disc id（type 1）：`Σ 音频轨 start + leadout`（32 位截断）。
    pub id1: u32,
    /// AR disc id（type 2）：`Σ max(start,1) × 音频序号 + leadout × (N+1)`。
    pub id2: u32,
    /// AR 查询 URL 第三段使用的 CDDB/FreeDB ID（**全 TOC** 算法；由
    /// [`cddb_id`] 计算，TOC 时长超出 CDDB 16 位字段时整体返回 `InvalidToc`）。
    pub cddb: u32,
    /// 音频轨数量 N（同时是 URL 的 `dBAR-%03d` 字段）。
    pub audio_tracks: u8,
}

impl AccurateRipIds {
    /// 生成 AccurateRip 数据库相对路径：
    /// `{a}/{b}/{c}/dBAR-{NNN}-{id1:08x}-{id2:08x}-{cddb:08x}.bin`
    ///
    /// 其中 `a,b,c` = id1 的最低 3 个半字节（低 4 位 → 次低 4 位 → 再次低 4 位）。
    /// 例：id1 = `0010e284` → `4/8/2`（与 cyanrip / whipper / CUETools 一致）。
    pub fn db_path(&self) -> String {
        format!(
            "{:x}/{:x}/{:x}/dBAR-{:03}-{:08x}-{:08x}-{:08x}.bin",
            self.id1 & 0xF,
            (self.id1 >> 4) & 0xF,
            (self.id1 >> 8) & 0xF,
            self.audio_tracks,
            self.id1,
            self.id2,
            self.cddb
        )
    }

    /// AccurateRip 查询 URL（不含 User-Agent；网络层由调用方负责）。
    /// 官方同时支持 `http://` 与 `https://`，建议先 HTTPS、失败回退 HTTP。
    pub fn db_url(&self) -> String {
        format!("https://www.accuraterip.com/accuraterip/{}", self.db_path())
    }
}

/// MusicBrainz DiscID 的 TOC 偏移表（与 libdiscid `mb_disc_private` 同构）。
///
/// `offsets[0]` = lead-out 偏移（+150 帧），`offsets[n]` = 轨道 n 的 INDEX 01
/// 偏移（+150 帧）；索引即 TOC 轨道号，最多 99 轨，未使用项为 0。
///
/// 字段私有：只能通过 [`MbTocOffsets::new`]（会校验 `first/last ∈ 1..=99` 且
/// `first <= last`）或 [`mb_toc_offsets`] 构造，外部无法伪造出越界索引去触发
/// `mb_toc_string` 的数组访问 panic；读取用访问器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MbTocOffsets {
    /// 第一个轨道号（libdiscid：保留 TOC 的首轨号，数据轨在首部时不跳过）。
    first_track: u8,
    /// 最后一个**音频**轨道号（尾部数据轨被排除）。
    last_track: u8,
    /// lead-out + 各轨偏移（每个值 = `LBA + 150`）。
    offsets: [u32; 100],
}

impl MbTocOffsets {
    /// 由偏移表构造并校验 `first_track`/`last_track` 落在 `1..=99` 且
    /// `first_track <= last_track`（与 100 项 `offsets` 数组边界一致）。
    pub fn new(first_track: u8, last_track: u8, offsets: [u32; 100]) -> Option<Self> {
        if !(1..=99).contains(&first_track) || !(1..=99).contains(&last_track) {
            return None;
        }
        if first_track > last_track {
            return None;
        }
        Some(Self {
            first_track,
            last_track,
            offsets,
        })
    }

    /// 第一个轨道号。
    pub fn first_track(&self) -> u8 {
        self.first_track
    }

    /// 最后一个音频轨道号。
    pub fn last_track(&self) -> u8 {
        self.last_track
    }

    /// 100 项原始偏移表（`[0]` = lead-out）。
    pub fn offsets(&self) -> &[u32; 100] {
        &self.offsets
    }

    /// lead-out 偏移（`LBA + 150`）。
    pub fn leadout_offset(&self) -> u32 {
        self.offsets[0]
    }

    /// 指定轨道号的偏移（越界或未设置返回 `None`）。
    pub fn track_offset(&self, number: u8) -> Option<u32> {
        if number >= self.first_track && number <= self.last_track {
            Some(self.offsets[number as usize])
        } else {
            None
        }
    }
}

/// Disc ID 计算错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdError {
    /// 盘上没有音频轨（纯数据盘），无法计算任何音频 Disc ID。
    NoAudioTracks,
    /// TOC 为「防拷盘说谎」且无法按 libdiscid 规则修正（lead-out 落到最后一轨
    /// 之前，只能丢弃轨道直至无轨可丢）。
    InvalidToc { reason: String },
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdError::NoAudioTracks => write!(f, "光盘没有音频轨，无法计算 Disc ID"),
            IdError::InvalidToc { reason } => write!(f, "TOC 无法用于 Disc ID：{reason}"),
        }
    }
}

impl Error for IdError {}

/// 计算 AccurateRip disc id v1/v2（以及 URL 第三段要用的全 TOC CDDB ID）。
///
/// - 数据轨被丢弃，音频轨按 TOC 顺序重新编号 1..N；
/// - `id1 = Σ start + leadout`；
/// - `id2 = Σ max(start,1) × 音频序号 + max(leadout,1) × (N+1)`；
/// - 均按 32 位截断；`leadout` 用整盘真实 lead-out（尾部数据轨之前也不重算）。
pub fn accurate_rip_ids(toc: &Toc) -> Result<AccurateRipIds, IdError> {
    let mut audio_tracks: u64 = 0;
    let mut id1: u64 = 0;
    let mut id2: u64 = 0;

    for track in toc.audio_tracks() {
        audio_tracks += 1;
        let start = track.start_lba as u64;
        id1 += start;
        // AccurateRip 对 start == 0 的轨道使用 1（避免整项为 0）
        id2 += start.max(1) * audio_tracks;
    }

    if audio_tracks == 0 {
        return Err(IdError::NoAudioTracks);
    }

    let leadout = toc.leadout_lba() as u64;
    id1 = (id1 + leadout) & 0xFFFF_FFFF;
    id2 = (id2 + leadout.max(1) * (audio_tracks + 1)) & 0xFFFF_FFFF;

    Ok(AccurateRipIds {
        id1: id1 as u32,
        id2: id2 as u32,
        cddb: cddb_id(toc)?,
        audio_tracks: audio_tracks as u8,
    })
}

/// CDDB / FreeDB disc ID（**全 TOC** 算法，AccurateRip 查询 URL 的第三段用）。
///
/// ```text
/// n = Σ digit_sum((start + 150) / 75)     # 全部轨道（含数据轨）
/// t = (leadout + 150) / 75 − (first_track.start + 150) / 75
/// id = ((n % 255) << 24) | (t << 8) | track_count
/// ```
///
/// 注意：libdiscid 给 MusicBrainz 用的 freedb ID 对尾部数据轨会调整 lead-out，
/// 与本函数（EAC / whipper / AccurateRip 语义）不同；两者不可混用。
///
/// **溢出安全（Major ①）**：`Toc` 允许 `leadout_lba = u32::MAX`、`start_lba` 高达
/// `u32::MAX - 1`，因此 `LBA + 150` 必须用 `u64` 计算（旧实现在 debug 构建会
/// arithmetic overflow panic、release 下回绕产出错误 ID）。CDDB 的 `t` 字段只有
/// 16 位，真实光盘（< 18 小时）不可能超出；若伪造 TOC 算出 `t > u16::MAX`
/// 返回 [`IdError::InvalidToc`]，绝不截断成假 ID。
pub fn cddb_id(toc: &Toc) -> Result<u32, IdError> {
    if toc.tracks().is_empty() {
        return Ok(0);
    }

    let mut digit_sum_total: u64 = 0;
    for track in toc.tracks() {
        let start_seconds = (track.start_lba as u64 + 150) / 75;
        digit_sum_total += decimal_digit_sum(start_seconds);
    }

    let leadout_seconds = (toc.leadout_lba() as u64 + 150) / 75;
    let first_start_seconds = (toc.tracks()[0].start_lba as u64 + 150) / 75;
    let length_seconds = leadout_seconds.saturating_sub(first_start_seconds);
    if length_seconds > u16::MAX as u64 {
        return Err(IdError::InvalidToc {
            reason: format!("CDDB 长度字段 {length_seconds} 秒超出 16 位上限（TOC 时长异常/伪造）"),
        });
    }

    Ok(((digit_sum_total % 0xFF) as u32) << 24
        | ((length_seconds as u32) << 8)
        | (toc.len() as u32 & 0xFF))
}

fn decimal_digit_sum(mut value: u64) -> u64 {
    let mut sum = 0;
    while value > 0 {
        sum += value % 10;
        value /= 10;
    }
    sum
}

fn next_track_start_lba(toc: &Toc, number: u8) -> Result<u32, IdError> {
    number
        .checked_add(1)
        .and_then(|next| toc.track(next))
        .map(|track| track.start_lba)
        .ok_or_else(|| IdError::InvalidToc {
            reason: format!("TOC 缺少轨道 {number} 之后的轨道"),
        })
}

/// 按 libdiscid `mb_disc_load_toc()` 构造 MusicBrainz 偏移表。
///
/// 规则：
/// 1. `first_track` = TOC 首轨号（首部数据轨不跳过，MusicBrainz 要求 release 从
///    track 1 开始，libdiscid 用数据轨占位）；
/// 2. `last_track` = 最后一个**音频**轨（尾部数据轨被排除）；
/// 3. 首轨到末音频轨之间所有轨道（含中间数据轨）写入 `track.start + 150`，
///    start 为 0 时按 libdiscid 用 150；`start + 150` 用 `checked_add`，超出 u32
///    时返回 [`IdError::InvalidToc`]（绝不 panic / 回绕）；
/// 4. 若末音频轨不是 TOC 末轨：lead-out 偏移 = 下一轨（数据轨）start − 11400 + 150；
///    否则 = 真实 lead-out + 150；
/// 5. 「防拷盘 TOC 说谎」修正：lead-out 偏移必须**严格大于**末音频轨偏移
///    （libdiscid 用有符号整型比较）。若 `next < 11400`，u32 饱和减法会把
///    lead-out 钳成 150 并绕过校验（旧 bug），因此本实现用 `i64` 计算；
///    收缩时**跳过数据轨**，绝不把数据轨当成新的末轨；无音频轨可丢时返回
///    [`IdError::InvalidToc`]，绝不返回假 DiscID。
pub fn mb_toc_offsets(toc: &Toc) -> Result<MbTocOffsets, IdError> {
    let first_track = toc.first_track_number();
    let last_track_number = toc.last_track_number();
    let mut last_track = toc
        .tracks()
        .iter()
        .rev()
        .find(|track| track.kind == TrackKind::Audio)
        .map(|track| track.number)
        .ok_or(IdError::NoAudioTracks)?;

    let mut offsets = [0u32; 100];
    for track in toc.tracks() {
        if track.number < first_track || track.number > last_track {
            continue;
        }
        // Toc 不变量保证轨道号 1..=99；仍做防御判断避免数组越界。
        if track.number as usize >= offsets.len() {
            continue;
        }
        offsets[track.number as usize] = if track.start_lba > 0 {
            // Major ①：u32 + 150 必须 checked_add（Toc 允许 start_lba = u32::MAX - 1）；
            // 旧实现 debug 下 panic / release 下回绕成错误偏移。
            track
                .start_lba
                .checked_add(150)
                .ok_or_else(|| IdError::InvalidToc {
                    reason: format!(
                        "轨道 {} 的 start_lba {} + 150 超出 u32 范围",
                        track.number, track.start_lba
                    ),
                })?
        } else {
            // libdiscid: copy-protected TOC 可能把首轨地址报成 0
            150
        };
    }

    // 尾部数据轨：把下一轨（数据轨）起点折算成音频区 lead-out。
    //
    // 必须用 i64：libdiscid 用有符号整型；`next < 11400` 时 u32 saturating_sub
    // 会钳到 150，恰好等于首轨偏移而绕过「严格大于」校验 → 0 长度假 DiscID。
    let mut leadout_offset: i64 = if last_track < last_track_number {
        let next = next_track_start_lba(toc, last_track)?;
        next as i64 - MUSICBRAINZ_XA_INTERVAL as i64 + 150
    } else {
        toc.leadout_lba() as i64 + 150
    };

    // libdiscid 的「防拷盘」修正循环：lead-out 必须严格大于末音频轨偏移。
    loop {
        let last_offset = offsets[last_track as usize] as i64;
        if leadout_offset > last_offset {
            break;
        }
        // 丢弃末音频轨：跳到**上一个音频轨**（跳过中间数据轨）。
        let previous = toc
            .tracks()
            .iter()
            .rev()
            .find(|track| track.number < last_track && track.kind.is_audio())
            .map(|track| track.number);
        let Some(previous) = previous else {
            return Err(IdError::InvalidToc {
                reason: format!(
                    "lead-out 偏移 {leadout_offset} 不大于末音频轨偏移 {last_offset}，已无更早的音频轨可丢弃"
                ),
            });
        };
        // 丢弃 (previous, last_track] 的所有轨道占位（含中间数据轨）。
        for number in (previous as usize + 1)..=(last_track as usize) {
            offsets[number] = 0;
        }
        // 新音频区 lead-out = 新末音频轨的下一 TOC 轨道起点 − 11400 + 150。
        let next = next_track_start_lba(toc, previous)?;
        leadout_offset = next as i64 - MUSICBRAINZ_XA_INTERVAL as i64 + 150;
        last_track = previous;
    }

    // DiscID 偏移以 u32 写入；负数/超界说明 TOC 彻底不可用。
    if leadout_offset <= 0 || leadout_offset > u32::MAX as i64 {
        return Err(IdError::InvalidToc {
            reason: format!("lead-out 偏移 {leadout_offset} 超出 u32 范围"),
        });
    }
    offsets[0] = leadout_offset as u32;

    Ok(MbTocOffsets {
        first_track,
        last_track,
        offsets,
    })
}

/// 由偏移表计算 MusicBrainz DiscID（28 字符，MB 变体 Base64）。
///
/// SHA-1 输入为 ASCII 大写十六进制字符串：
/// `%02X first_track` + `%02X last_track` + 100 × `%08X offsets[i]`
/// （`offsets[0]` 为 lead-out，其余为各轨偏移，未用项为 0）。
/// 输出 20 字节 SHA-1 先做标准 Base64，再把 `+`→`.`、`/`→`_`、`=`→`-`。
pub fn mb_discid_from_offsets(offsets: &MbTocOffsets) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("{:02X}", offsets.first_track).as_bytes());
    hasher.update(format!("{:02X}", offsets.last_track).as_bytes());
    for value in &offsets.offsets {
        hasher.update(format!("{value:08X}").as_bytes());
    }
    let digest = hasher.finalize();
    let encoded = base64::engine::general_purpose::STANDARD.encode(digest);
    encoded
        .chars()
        .map(|ch| match ch {
            '+' => '.',
            '/' => '_',
            '=' => '-',
            other => other,
        })
        .collect()
}

/// 计算 MusicBrainz DiscID（组合 [`mb_toc_offsets`] 与
/// [`mb_discid_from_offsets`]）。
pub fn mb_discid(toc: &Toc) -> Result<String, IdError> {
    let offsets = mb_toc_offsets(toc)?;
    Ok(mb_discid_from_offsets(&offsets))
}

/// 生成 MusicBrainz `cdtoc/attach` 提交 URL 里的 `toc=` 值（调试 / 人工核对用）：
/// `first+last+leadout+offset1+offset2+...`。
pub fn mb_toc_string(offsets: &MbTocOffsets) -> String {
    let mut out = format!(
        "{}+{}+{}",
        offsets.first_track,
        offsets.last_track,
        offsets.leadout_offset()
    );
    for number in offsets.first_track..=offsets.last_track {
        out.push('+');
        out.push_str(&offsets.offsets[number as usize].to_string());
    }
    out
}

/// 生成 MusicBrainz 查询/提交页面 URL（人工核对 DiscID 用）。
pub fn mb_cdtoc_url(toc: &Toc) -> Result<String, IdError> {
    let offsets = mb_toc_offsets(toc)?;
    let discid = mb_discid_from_offsets(&offsets);
    Ok(format!(
        "https://musicbrainz.org/cdtoc/attach?toc={}&tracks={}&id={}",
        mb_toc_string(&offsets),
        offsets.last_track,
        discid
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::toc::TrackKind;

    /// whipper 测试夹具 `test/cure.toc`：13 个纯音频轨，含大量 INDEX 00 pregap。
    /// 期望值来自 whipper `whipper/test/test_image_toc.py::CureTestCase`。
    fn toc_cure() -> Toc {
        let starts = [
            0, 28_324, 46_110, 66_767, 78_047, 88_735, 109_991, 130_209, 147_045, 162_154, 180_653,
            198_027, 218_771,
        ];
        Toc::from_starts(&starts, 238_034).expect("cure toc")
    }

    /// whipper 测试夹具 `test/bloc.toc`：Bloc Party - Silent Alarm，含 15220 帧 HTOA。
    fn toc_bloc() -> Toc {
        // (INDEX 01 start, INDEX 00 可选)
        let layout: [(u32, Option<u32>); 13] = [
            (15_220, Some(0)),
            (34_869, None),
            (51_382, None),
            (69_040, None),
            (84_142, Some(84_070)),
            (96_676, Some(96_635)),
            (112_377, Some(112_360)),
            (132_298, Some(132_294)),
            (148_445, Some(148_434)),
            (167_922, None),
            (185_389, Some(185_346)),
            (203_181, Some(203_065)),
            (221_953, Some(221_931)),
        ];
        let layout: Vec<(u32, TrackKind, Option<u32>)> = layout
            .iter()
            .map(|(start, index00)| (*start, TrackKind::Audio, *index00))
            .collect();
        Toc::from_layout(&layout, 243_216).expect("bloc toc")
    }

    /// whipper 测试夹具 `test/ladyhawke.toc`：12 音频轨 + 尾部 MODE2 数据轨。
    fn toc_ladyhawke() -> Toc {
        let mut layout: Vec<(u32, TrackKind, Option<u32>)> = [
            0u32, 15_537, 31_691, 50_866, 66_466, 81_202, 99_409, 115_920, 133_093, 149_847,
            161_560, 177_682,
        ]
        .iter()
        .map(|start| (*start, TrackKind::Audio, None))
        .collect();
        layout.push((207_106, TrackKind::Data, None));
        Toc::from_layout(&layout, 210_385).expect("ladyhawke toc")
    }

    fn synthetic_simple() -> Toc {
        Toc::from_starts(&[0, 15_000, 45_000], 67_500).unwrap()
    }

    fn synthetic_data_last() -> Toc {
        Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (30_000, TrackKind::Audio, None),
                (60_000, TrackKind::Data, None),
            ],
            80_000,
        )
        .unwrap()
    }

    fn synthetic_mixed_middle() -> Toc {
        Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (30_000, TrackKind::Data, None),
                (60_000, TrackKind::Audio, None),
                (90_000, TrackKind::Audio, None),
            ],
            120_000,
        )
        .unwrap()
    }

    fn synthetic_htoa() -> Toc {
        Toc::from_layout(
            &[
                (15_320, TrackKind::Audio, Some(0)),
                (45_000, TrackKind::Audio, None),
            ],
            60_000,
        )
        .unwrap()
    }

    fn synthetic_single() -> Toc {
        Toc::from_starts(&[0], 60_000).unwrap()
    }

    // ------------------------------------------------------------------
    // AccurateRip（真实夹具：期望值来自 whipper 测试断言，与参考实现独立）
    // ------------------------------------------------------------------

    #[test]
    fn accuraterip_ids_match_whipper_cure_fixture() {
        let ids = accurate_rip_ids(&toc_cure()).unwrap();
        assert_eq!(ids.audio_tracks, 13);
        assert_eq!(ids.id1, 0x0019_d4c3);
        assert_eq!(ids.id2, 0x00fe_8924);
        assert_eq!(ids.cddb, 0xb90c_650d);
        // whipper: table.accuraterip_path()
        assert_eq!(
            ids.db_path(),
            "3/c/4/dBAR-013-0019d4c3-00fe8924-b90c650d.bin"
        );
    }

    #[test]
    fn accuraterip_ids_match_whipper_bloc_htoa_fixture() {
        let toc = toc_bloc();
        // 前置确认 HTOA 候选（15220 帧 > 150）
        assert_eq!(toc.htoa_candidate().unwrap().frames, 15_220);
        let ids = accurate_rip_ids(&toc).unwrap();
        assert_eq!(ids.audio_tracks, 13);
        assert_eq!(ids.id1, 0x001a_f2de);
        assert_eq!(ids.id2, 0x0105_994e);
        assert_eq!(ids.cddb, 0xad0b_e00d);
        assert_eq!(
            ids.db_path(),
            "e/d/2/dBAR-013-001af2de-0105994e-ad0be00d.bin"
        );
    }

    #[test]
    fn accuraterip_ids_match_whipper_ladyhawke_data_last_fixture() {
        let toc = toc_ladyhawke();
        let ids = accurate_rip_ids(&toc).unwrap();
        assert_eq!(ids.audio_tracks, 12);
        assert_eq!(ids.id1, 0x0013_bd5a);
        assert_eq!(ids.id2, 0x00b8_d489);
        // 全 TOC CDDB（含尾部数据轨、真实 lead-out）与 whipper CDDB 断言一致
        assert_eq!(ids.cddb, 0xc60a_f50d);
        assert_eq!(
            ids.db_path(),
            "a/5/d/dBAR-012-0013bd5a-00b8d489-c60af50d.bin"
        );
    }

    #[test]
    fn cddb_full_toc_matches_whipper_cure_and_bloc() {
        assert_eq!(cddb_id(&toc_cure()).unwrap(), 0xb90c_650d);
        assert_eq!(cddb_id(&toc_bloc()).unwrap(), 0xad0b_e00d);
    }

    #[test]
    fn cddb_id_and_ar_ids_are_overflow_safe_on_extreme_tocs() {
        // Major ① 回归：leadout_lba = u32::MAX，旧实现 `(u32 + 150)` 在 debug
        // 构建 arithmetic overflow panic / release 回绕。现在 u64 计算，且 CDDB
        // 长度字段超出 16 位 → 显式 InvalidToc，绝不返回假 ID。
        let extreme = Toc::from_starts(&[0], u32::MAX).unwrap();
        assert!(matches!(cddb_id(&extreme), Err(IdError::InvalidToc { .. })));
        assert!(matches!(
            accurate_rip_ids(&extreme),
            Err(IdError::InvalidToc { .. })
        ));

        // start_lba = u32::MAX - 100、leadout = u32::MAX：AR id1/id2 本身用 u64
        // 计算后按 32 位截断（C 语义），不 panic 且结果确定。
        let high_start = Toc::from_starts(&[u32::MAX - 100], u32::MAX).unwrap();
        let ids = accurate_rip_ids(&high_start).unwrap();
        assert_eq!(ids.audio_tracks, 1);
        let start = (u32::MAX - 100) as u64;
        let leadout = u32::MAX as u64;
        assert_eq!(ids.id1, ((start + leadout) & 0xFFFF_FFFF) as u32);
        assert_eq!(
            ids.id2,
            ((start.max(1) + leadout.max(1) * 2) & 0xFFFF_FFFF) as u32
        );
        // Track 偏移 +150 溢出 u32（u32::MAX - 100 + 150）→ MB 路径必须报错
        assert!(matches!(
            mb_toc_offsets(&high_start),
            Err(IdError::InvalidToc { .. })
        ));
        assert!(mb_discid(&high_start).is_err());
    }

    #[test]
    fn accurate_rip_ids_synthetic_vectors() {
        // 期望值由独立 Python 参考实现（镜像 cyanrip accurip.c）计算。
        let cases = [
            (
                synthetic_simple(),
                3u8,
                0x0001_f20c,
                0x0006_a339,
                0x0e03_8403,
            ),
            (
                synthetic_mixed_middle(),
                3,
                0x0004_1eb0,
                0x000d_4671,
                0x1706_4004,
            ),
            (
                synthetic_data_last(),
                2,
                0x0001_adb0,
                0x0004_93e1,
                0x1204_2a03,
            ),
            (synthetic_htoa(), 2, 0x0001_d600, 0x0004_5a88, 0x1002_5402),
            (synthetic_single(), 1, 0x0000_ea60, 0x0001_d4c1, 0x0203_2001),
        ];
        for (toc, audio, id1, id2, cddb) in cases {
            let ids = accurate_rip_ids(&toc).unwrap();
            assert_eq!(ids.audio_tracks, audio);
            assert_eq!(ids.id1, id1);
            assert_eq!(ids.id2, id2);
            assert_eq!(ids.cddb, cddb);
        }
    }

    #[test]
    fn ar_id2_uses_audio_renumbering_not_toc_numbers() {
        // 中间数据轨：音频轨 .number 为 1/3/4，但 AR 乘数必须是 1/2/3。
        // id2 = 1*1 + 60000*2 + 90000*3 + 120000*(3+1) = 870001 = 0x000D4671
        let toc = synthetic_mixed_middle();
        assert_eq!(
            toc.audio_tracks().map(|t| t.number).collect::<Vec<_>>(),
            vec![1, 3, 4]
        );
        let ids = accurate_rip_ids(&toc).unwrap();
        assert_eq!(ids.id2, 0x000d_4671);
        assert_eq!(ids.audio_tracks, 3);
    }

    #[test]
    fn accurate_rip_ids_requires_audio_track() {
        let toc = Toc::from_layout(
            &[(0, TrackKind::Data, None), (30_000, TrackKind::Data, None)],
            60_000,
        )
        .unwrap();
        assert_eq!(accurate_rip_ids(&toc), Err(IdError::NoAudioTracks));
        assert_eq!(mb_toc_offsets(&toc), Err(IdError::NoAudioTracks));
        assert_eq!(mb_discid(&toc), Err(IdError::NoAudioTracks));
    }

    #[test]
    fn ar_url_and_path_are_consistent() {
        let ids = accurate_rip_ids(&toc_bloc()).unwrap();
        assert_eq!(
            ids.db_url(),
            "https://www.accuraterip.com/accuraterip/e/d/2/dBAR-013-001af2de-0105994e-ad0be00d.bin"
        );
        // id1 低 3 个半字节倒序 → 路径前 3 段
        assert!(ids.db_path().starts_with("e/d/2/"));
    }

    // ------------------------------------------------------------------
    // MusicBrainz DiscID（期望值来自 whipper 测试断言 = libdiscid 结果）
    // ------------------------------------------------------------------

    #[test]
    fn musicbrainz_discid_matches_whipper_ladyhawke_fixture() {
        let toc = toc_ladyhawke();
        assert_eq!(mb_discid(&toc).unwrap(), "KnpGsLhvH.lPrNc1PBL21lb9Bg4-");
        let offsets = mb_toc_offsets(&toc).unwrap();
        assert_eq!(offsets.first_track, 1);
        assert_eq!(offsets.last_track, 12);
        // 尾部数据轨：lead-out = 数据轨 start(207106) - 11400 + 150 = 195856
        assert_eq!(offsets.leadout_offset(), 195_856);
        assert_eq!(offsets.track_offset(1), Some(150));
        assert_eq!(offsets.track_offset(12), Some(177_832));
        assert_eq!(offsets.track_offset(13), None); // 数据轨被排除
        // whipper `getMusicBrainzSubmitURL()` 的 toc= 值
        assert_eq!(
            mb_toc_string(&offsets),
            "1+12+195856+150+15687+31841+51016+66616+81352+99559+116070+133243+149997+161710+177832"
        );
        assert_eq!(
            mb_cdtoc_url(&toc).unwrap(),
            "https://musicbrainz.org/cdtoc/attach?toc=1+12+195856+150+15687+31841+51016+66616+81352+99559+116070+133243+149997+161710+177832&tracks=12&id=KnpGsLhvH.lPrNc1PBL21lb9Bg4-"
        );
    }

    #[test]
    fn musicbrainz_discid_matches_python_reference_for_synthetic_tocs() {
        // 期望值来自独立 Python 参考实现（镜像 libdiscid toc.c/disc.c）。
        let cases = [
            (synthetic_simple(), "MeaOy30W2_3mYVhr.CuFJKKmw4w-"),
            (synthetic_mixed_middle(), "RRp6TV6jHlT827YErEvefHF0Jwg-"),
            (synthetic_data_last(), "CC2Q6I6Dnze5i2B0ZFRgMSblRnU-"),
            (synthetic_htoa(), "WHcR9WzwPHO28AXeqoq.SEOaf3w-"),
            (synthetic_single(), "6xjKc3JXAKQ0OWQdkrzuIl63UfM-"),
        ];
        for (toc, expected) in cases {
            let discid = mb_discid(&toc).unwrap();
            assert_eq!(discid.len(), 28, "MB DiscID 恒为 28 字符：{discid}");
            assert_eq!(discid, expected);
            assert!(
                discid.contains('.') || discid.contains('_') || discid.contains('-'),
                "MB 变体 Base64 应出现 . _ - 之一：{discid}"
            );
        }
    }

    #[test]
    fn musicbrainz_keeps_leading_data_track_placeholder() {
        // 首部数据轨：first_track = 1（数据轨占位），last_track = 3（音频）.
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Data, None),
                (10_000, TrackKind::Audio, None),
                (20_000, TrackKind::Audio, None),
            ],
            30_000,
        )
        .unwrap();
        let offsets = mb_toc_offsets(&toc).unwrap();
        assert_eq!(offsets.first_track, 1);
        assert_eq!(offsets.last_track, 3);
        // start 为 0 的首部数据轨按 libdiscid 记为 150
        assert_eq!(offsets.track_offset(1), Some(150));
        assert_eq!(offsets.track_offset(2), Some(10_150));
        assert_eq!(offsets.leadout_offset(), 30_150);
        assert_eq!(mb_discid(&toc).unwrap().len(), 28);
    }

    #[test]
    fn musicbrainz_copy_protection_toc_can_shrink() {
        // lead-out 偏移 < 末轨偏移 → libdiscid 丢轨修正。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (51_000, TrackKind::Data, None),
            ],
            80_000,
        )
        .unwrap();
        let offsets = mb_toc_offsets(&toc).unwrap();
        assert_eq!(offsets.first_track, 1);
        assert_eq!(offsets.last_track, 1);
        assert_eq!(offsets.offsets[2], 0);
    }

    #[test]
    fn musicbrainz_unrecoverable_copy_protection_toc_errors() {
        // 单音频轨 + 紧邻数据轨：lead-out 调整后早于音频轨，丢轨循环到无轨可丢。
        let toc = Toc::from_layout(
            &[
                (100_000, TrackKind::Audio, None),
                (101_000, TrackKind::Data, None),
            ],
            200_000,
        )
        .unwrap();
        assert!(matches!(
            mb_toc_offsets(&toc),
            Err(IdError::InvalidToc { .. })
        ));
    }

    #[test]
    fn base64_mb_variant_replaces_standard_chars() {
        // 构造一个必然出现 . / _ / - 的偏移表，验证替换规则。
        let offsets = MbTocOffsets {
            first_track: 1,
            last_track: 99,
            offsets: std::array::from_fn(|i| (i as u32).wrapping_mul(0x9e37_79b9)),
        };
        let discid = mb_discid_from_offsets(&offsets);
        assert_eq!(discid.len(), 28);
        assert!(!discid.contains('+'));
        assert!(!discid.contains('/'));
        assert!(!discid.contains('='));
    }

    #[test]
    fn musicbrainz_data_track_underflow_does_not_fake_discid() {
        // Blocking ① 回归：尾部数据轨 start(100) < 11400，旧实现在
        // saturating_sub 后得到 lead-out 偏移 150 == 首轨偏移 150，绕过
        // `>=` 校验并返回 0 长度假 DiscID。现在 i64 计算 → 负数 → 无更早音频轨
        // → InvalidToc。
        let toc = Toc::from_layout(
            &[(0, TrackKind::Audio, None), (100, TrackKind::Data, None)],
            5_000,
        )
        .unwrap();
        assert!(matches!(
            mb_toc_offsets(&toc),
            Err(IdError::InvalidToc { .. })
        ));
        assert!(mb_discid(&toc).is_err());

        // 边界相等：数据轨 start = 11400 时 lead-out 偏移 = 150 = 首轨偏移，
        // 必须严格大于才算有效 → 同样报错而不是返回假 DiscID。
        let boundary = Toc::from_layout(
            &[(0, TrackKind::Audio, None), (11_400, TrackKind::Data, None)],
            20_000,
        )
        .unwrap();
        assert!(matches!(
            mb_toc_offsets(&boundary),
            Err(IdError::InvalidToc { .. })
        ));
    }

    #[test]
    fn musicbrainz_shrink_skips_data_tracks_and_never_lands_on_data() {
        // 中间含数据轨的防拷盘：audio(0) / data(45000) / audio(50000) / data(51000)。
        // 初始 lead-out = 51000-11400+150 = 39750 < 末音频轨偏移 50150 → 丢轨；
        // 必须跳过 data(45000)，落到 audio(0)，新 lead-out = 45000-11400+150 = 33750。
        let toc = Toc::from_layout(
            &[
                (0, TrackKind::Audio, None),
                (45_000, TrackKind::Data, None),
                (50_000, TrackKind::Audio, None),
                (51_000, TrackKind::Data, None),
            ],
            250_000,
        )
        .unwrap();
        let offsets = mb_toc_offsets(&toc).unwrap();
        assert_eq!(offsets.first_track, 1);
        assert_eq!(offsets.last_track, 1);
        // 被丢弃的音频轨与中间数据轨占位都清零
        assert_eq!(offsets.offsets[2], 0);
        assert_eq!(offsets.offsets[3], 0);
        assert_eq!(offsets.leadout_offset(), 33_750);
        assert_eq!(offsets.track_offset(1), Some(150));
        assert_eq!(offsets.track_offset(2), None);
        // 可以生成 28 字符 DiscID（不再 panic / 假 ID）
        assert_eq!(mb_discid(&toc).unwrap().len(), 28);
    }

    #[test]
    fn mb_toc_offsets_constructor_validates_index_range() {
        // first/last 必须在 1..=99 且 first <= last，否则拒绝构造（防越界 panic）。
        assert!(MbTocOffsets::new(1, 99, [0; 100]).is_some());
        assert!(MbTocOffsets::new(0, 2, [0; 100]).is_none());
        assert!(MbTocOffsets::new(1, 100, [0; 100]).is_none());
        assert!(MbTocOffsets::new(3, 2, [0; 100]).is_none());
        let offsets = MbTocOffsets::new(2, 4, [0; 100]).unwrap();
        assert_eq!(offsets.first_track(), 2);
        assert_eq!(offsets.last_track(), 4);
        assert_eq!(offsets.offsets().len(), 100);
    }

    #[test]
    fn error_display_is_stable() {
        assert!(IdError::NoAudioTracks.to_string().contains("没有音频轨"));
        let error = IdError::InvalidToc { reason: "x".into() };
        assert!(error.to_string().contains('x'));
    }
}
