//! CD 目录（TOC）模型。
//!
//! ## 坐标约定
//!
//! 本模块使用 **LBA（逻辑块地址，单位 = 扇区帧，1 frame = 1/75 s = 588 stereo
//! sample-pair）**，并沿用 libcdio / libdiscid 的语义：
//!
//! - 程序区第一个扇区为 `LBA 0`（对应绝对时间 `00:02:00`，即 CD 标准 2 秒
//!   lead-in 之后）；
//! - `start_lba` 是轨道的 **INDEX 01** 位置；
//! - `index00_lba` 是 INDEX 00（pregap 起点）位置（若该轨有 INDEX 00）；
//! - `leadout_lba` 是最后一个轨道之后第一个扇区（exclusive，即
//!   `cdio_get_track_lsn(LEADOUT)`）。注意：对 Enhanced CD，`leadout_lba` 包含
//!   尾部数据 session，`leadout_lba - first.start` 是**程序区**长度而不是音频
//!   镜像长度；音频镜像必须用 [`Toc::audio_leadout_lba`]（见下节）。
//!
//! AccurateRip / MusicBrainz / CDDB 的算法都基于这套坐标（见 `ids.rs`）。
//!
//! ## Track 01 的 pregap 语义（重要）
//!
//! Red Book 规定程序区恒从 LBA 0 起算，所以 **Track 01 的 INDEX 00 必定是
//! LBA 0**：若 Track 01（音频轨）的 INDEX 01 在 `start_lba > 0`，则区间
//! `[0, start_lba)` 就是它的 pregap / HTOA 候选，**不能丢**，否则从 CUE
//! 重建的 TOC 会整体前移 `start_lba` 帧（AR/MB/CDDB DiscID 全错）。
//!
//! Windows `IOCTL_CDROM_READ_TOC` 只报告 INDEX 01（`index00_lba = None`），
//! 因此 [`Toc::new`] 做如下归一化/校验：
//!
//! - Track 01 是音频轨且 `start_lba > 0` 而 `index00_lba = None` → 归一化为
//!   `Some(0)`（等价于 `[0, start_lba)` 的 pregap；CUE `PREGAP` 与 HTOA
//!   候选判定都依赖它，32/150 帧标准 pregap 也完整保留）；
//! - Track 01 的 `index00_lba` 只允许 `Some(0)`（显式 `Some(k > 0)` 会丢失
//!   `[0, k)`，直接拒绝，不做静默改写）；
//! - Track 02+ 的 `index00_lba` 必须**严格大于**上一轨的 `start_lba`（`INDEX 00`
//!   与上一轨 `INDEX 01` 重合会让上一轨正文为 0 帧，属于非法 TOC）。
//!
//! ## 音频区与 session 间隔（Enhanced CD / CD-Extra）
//!
//! 尾随数据轨既可能与末音频轨同属一个 session，也可能位于 CD-Extra 的后续 session。
//! 标准 TOC 的轨道起点无法区分这两种布局。抓轨和校验使用
//! [`Toc::audio_leadout_lba`] / [`Toc::audio_track_length_frames`] 提供的已确认边界。
//!
//! ## HTOA（Hidden Track One Audio）判定
//!
//! LBA 0 已经是绝对 MSF `00:02:00`（标准 2 秒 lead-in 之后），因此 Track 01
//! 的 INDEX 00 区间 `[0, start_lba)` 是程序区 pregap。但 Red Book 标准的 2 秒
//! pregap（`<= STANDARD_PREGAP_FRAMES` = 150 帧）是正常盘面结构，**不是**
//! HTOA 候选——即使其中混入极低电平的 dither/DC 样本。
//!
//! 按产品规则，**只有**同时满足以下两条才认定 HTOA：
//!
//! 1. Track 01 的 INDEX 00 区间长度 **大于** [`STANDARD_PREGAP_FRAMES`]
//!    （> 150 帧）；
//! 2. 该区间的 PCM **非全静音**。
//!
//! 本模块只负责第 1 条（[`Toc::htoa_candidate`]）；第 2 条需要 PCM，由
//! [`crate::cd::cue::classify_htoa`] 完成（cue 模块依赖 toc，避免循环依赖）。

use std::error::Error;
use std::fmt;

/// CD 音轨帧率（帧 / 秒）。
pub const FRAMES_PER_SECOND: u32 = 75;
/// 每个 CD 帧（扇区）的字节数（16-bit stereo 44.1 kHz）。
pub const BYTES_PER_SECTOR: u32 = 2352;
/// 每个 CD 帧的 stereo sample-pair 数量（2352 / 4）。
pub const SAMPLE_PAIRS_PER_SECTOR: u32 = 588;
/// 标准 2 秒 pregap 的帧数（150）。
///
/// LBA 0 已是绝对 MSF `00:02:00`，标准 pregap 的 INDEX 00 区间仍会被
/// [`Toc::new`] 归一化保留（[`Track::pregap_frames`] / CUE `PREGAP` 需要它），
/// 但 [`Toc::htoa_candidate`] 只接受 **严格大于** 本值的区间。
/// 0..=150 帧一律不算 HTOA。
pub const STANDARD_PREGAP_FRAMES: u32 = 150;
/// Enhanced CD / CD-Extra 两个 session 之间的间隔帧数（60 + 90 + 2 秒 × 75）。
///
/// CUETools 查询格式和 cyanrip 0.9.3.1 使用此固定值。
pub const SESSION_GAP_FRAMES: u32 = 152 * 75;
/// 一张 CD 最多 99 个轨道。
pub const MAX_TRACKS: usize = 99;

/// 轨道类型：音频轨（CD-DA）或数据轨（CD-ROM / Mode1 / Mode2 / XA ...）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackKind {
    /// 音频轨（可抓取、参与 AR/MB/CDDB）。
    Audio,
    /// 数据轨（不参与 AccurateRip；MusicBrainz DiscID 忽略尾部数据轨）。
    Data,
}

impl TrackKind {
    /// 是否音频轨。
    pub fn is_audio(self) -> bool {
        matches!(self, TrackKind::Audio)
    }

    /// 文本标签（log / CUE 使用）。
    pub fn label(self) -> &'static str {
        match self {
            TrackKind::Audio => "Audio",
            TrackKind::Data => "Data",
        }
    }
}

/// 一个轨道。字段全部来自 READ TOC（或等价的 TOC 文件）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// TOC 中的轨道号（通常 1..=N，数据轨同样占用编号）。
    pub number: u8,
    /// INDEX 01 的绝对 LBA（见模块文档的坐标约定）。
    pub start_lba: u32,
    /// 轨道类型。
    pub kind: TrackKind,
    /// MMC Q 子通道 Control 低 4 位（bit0 = Pre-Emphasis `0x01`，
    /// bit1 = Digital Copy Permitted `0x02`，bit2 = Data `0x04`，
    /// bit3 = Four-Channel Audio `0x08`）。
    ///
    /// [`Track::audio`] / [`Track::data`] 的默认值分别为 `0x00` / `0x04`；
    /// [`Track::with_control`] 可覆盖并原样保留 PRE/DCP/4CH 标志。
    pub control: u8,
    /// INDEX 00 的绝对 LBA（若该轨存在 INDEX 00；Track 01 的标准 2 秒 lead-in
    /// pregap 通常**不**出现在程序区 TOC 中，此时为 `None`）。
    pub index00_lba: Option<u32>,
}

impl Track {
    /// 创建一个音频轨（默认 Control = `0x00`）。
    pub fn audio(number: u8, start_lba: u32) -> Self {
        Self {
            number,
            start_lba,
            kind: TrackKind::Audio,
            control: 0x00,
            index00_lba: None,
        }
    }

    /// 创建一个数据轨（默认 Control = `0x04`，即 bit2 数据轨标志）。
    pub fn data(number: u8, start_lba: u32) -> Self {
        Self {
            number,
            start_lba,
            kind: TrackKind::Data,
            control: 0x04,
            index00_lba: None,
        }
    }

    /// 设置 INDEX 00 位置（builder 风格；不校验，交给 [`Toc::new`] 校验）。
    pub fn with_index00(mut self, index00_lba: u32) -> Self {
        self.index00_lba = Some(index00_lba);
        self
    }

    /// 设置 MMC Q 子通道 Control 低 4 位（builder 风格；只保留 `control & 0x0F`）。
    ///
    /// bit2（`0x04`）就是数据轨标志，因此同时把 [`TrackKind`] 同步为
    /// [`TrackKind::Data`]（bit2 = 1）或 [`TrackKind::Audio`]（bit2 = 0），
    /// 保证 `control` 与 `kind` 不会互相矛盾；PRE/DCP/4CH 等其余位原样保留。
    pub fn with_control(mut self, control: u8) -> Self {
        self.control = control & 0x0F;
        self.kind = if self.control & 0x04 != 0 {
            TrackKind::Data
        } else {
            TrackKind::Audio
        };
        self
    }

    /// 是否带 Pre-Emphasis（Control bit0；仅音频轨有意义）。
    pub fn has_pre_emphasis(&self) -> bool {
        self.kind.is_audio() && (self.control & 0x01) != 0
    }

    /// 是否允许数字复制（Control bit1；DCP = 1 表示允许）。
    pub fn copy_permitted(&self) -> bool {
        (self.control & 0x02) != 0
    }

    /// 是否四声道音频（Control bit3；仅音频轨有意义）。
    pub fn is_four_channel(&self) -> bool {
        self.kind.is_audio() && (self.control & 0x08) != 0
    }

    /// pregap 长度（INDEX 00 → INDEX 01），无 INDEX 00 时为 0。
    pub fn pregap_frames(&self) -> u32 {
        match self.index00_lba {
            Some(index00) => self.start_lba.saturating_sub(index00),
            None => 0,
        }
    }

    /// INDEX 00 区间 `[index00_lba, start_lba)`（若存在且非空）。
    pub fn index00_region(&self) -> Option<PregapRegion> {
        let index00 = self.index00_lba?;
        let frames = self.start_lba.checked_sub(index00)?;
        if frames == 0 {
            None
        } else {
            Some(PregapRegion {
                start_lba: index00,
                frames,
            })
        }
    }
}

/// 一段 pregap / HTOA 区间（绝对 LBA + 帧数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PregapRegion {
    /// 区间起点（绝对 LBA）。
    pub start_lba: u32,
    /// 区间长度（帧）。
    pub frames: u32,
}

impl PregapRegion {
    /// 区间终点（exclusive）。
    pub fn end_lba(&self) -> u32 {
        self.start_lba.saturating_add(self.frames)
    }
}

/// CD 的完整目录。
///
/// 字段私有：只能经 [`Toc::new`] / [`Toc::from_layout`] / [`Toc::from_starts`]
/// 构造（构造时校验不变量），通过 [`Toc::tracks`] / [`Toc::leadout_lba`]
/// 只读访问。这样外部无法构造出「轨道数 > 99」之类的非法 TOC 去触发
/// `ids.rs` 的数组越界。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toc {
    /// 按 TOC 顺序排列的轨道（音频轨 + 数据轨）。
    tracks: Vec<Track>,
    /// Lead-out 绝对 LBA（exclusive）。
    leadout_lba: u32,
    /// 尾随数据轨光盘已确认的音频区 lead-out，缺少证据时为 `None`。
    audio_leadout_override: Option<u32>,
}

/// TOC 校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TocError {
    /// 没有任何轨道。
    Empty,
    /// 轨道数超过 CD 上限（99）。
    TooManyTracks(usize),
    /// 轨道号不是从 1 开始的连续整数。
    NonConsecutiveTrackNumbers { index: usize, got: u8, expected: u8 },
    /// 轨道起点未严格递增。
    TracksNotAscending {
        index: usize,
        previous: u32,
        start: u32,
    },
    /// 某轨起点不早于 lead-out。
    TrackStartsBeyondLeadout {
        index: usize,
        start: u32,
        leadout: u32,
    },
    /// INDEX 00 非法：不早于本轨 INDEX 01、未严格晚于上一轨 INDEX 01，或
    /// Track 01 的 INDEX 00 不是 LBA 0。
    InvalidIndex00 {
        index: usize,
        index00: u32,
        start: u32,
    },
    /// lead-out 为 0 / 非法。
    InvalidLeadout(u32),
    /// 音频区 lead-out 覆盖值不适用：TOC 没有尾随数据轨（末轨仍是音频轨）。
    AudioLeadoutOverrideWithoutTrailingData,
    /// 音频区 lead-out 覆盖值非法：必须落在
    /// `(末音频轨 INDEX 01, 尾随数据轨 INDEX 01]` 内。
    InvalidAudioLeadoutOverride {
        /// 调用方试图设置的值。
        leadout: u32,
        /// 末音频轨 INDEX 01。
        last_audio_start: u32,
        /// 尾随数据轨 INDEX 01。
        next_data_start: u32,
    },
}

impl fmt::Display for TocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TocError::Empty => write!(f, "TOC 为空：至少需要 1 个轨道"),
            TocError::TooManyTracks(n) => {
                write!(f, "TOC 轨道数 {n} 超过 CD 上限 {MAX_TRACKS}")
            }
            TocError::NonConsecutiveTrackNumbers {
                index,
                got,
                expected,
            } => write!(
                f,
                "TOC 第 {index} 个轨道的轨道号 {got} 不连续（应为 {expected}）"
            ),
            TocError::TracksNotAscending {
                index,
                previous,
                start,
            } => write!(
                f,
                "TOC 第 {index} 个轨道起点 {start} 未严格大于上一轨起点 {previous}"
            ),
            TocError::TrackStartsBeyondLeadout {
                index,
                start,
                leadout,
            } => write!(
                f,
                "TOC 第 {index} 个轨道起点 {start} 不早于 lead-out {leadout}"
            ),
            TocError::InvalidIndex00 {
                index,
                index00,
                start,
            } => write!(
                f,
                "TOC 第 {index} 个轨道的 INDEX 00 {index00} 非法（INDEX 01 = {start}）"
            ),
            TocError::InvalidLeadout(leadout) => write!(f, "TOC lead-out {leadout} 非法"),
            TocError::AudioLeadoutOverrideWithoutTrailingData => {
                write!(f, "TOC 没有尾随数据轨，无法设置音频区 lead-out 覆盖值")
            }
            TocError::InvalidAudioLeadoutOverride {
                leadout,
                last_audio_start,
                next_data_start,
            } => write!(
                f,
                "音频区 lead-out 覆盖值 {leadout} 非法：必须落在 \
                 ({last_audio_start}, {next_data_start}] 内"
            ),
        }
    }
}

impl Error for TocError {}

impl Toc {
    /// 由轨道列表和 lead-out 构造并校验 TOC。
    ///
    /// 校验 / 归一化规则：
    /// - 轨道数 1..=99；
    /// - 轨道号必须从 1 开始连续递增；
    /// - `start_lba` 必须严格递增且全部 `< leadout_lba`；
    /// - Track 01 是音频轨时：`index00_lba` 只允许 `Some(0)`；若 `start_lba > 0`
    ///   且未提供 INDEX 00（Windows READ TOC 的常态），自动归一化为 `Some(0)`，
    ///   即把 `[0, start_lba)` 视为该轨 pregap（HTOA 候选的前置条件，还需
    ///   INDEX 00 长度 > 150 帧）；
    /// - Track 02+ 若有 INDEX 00，必须 `上一轨.start_lba < index00 < start_lba`
    ///   （严格大于下界，避免上一轨 0 帧正文）。
    pub fn new(mut tracks: Vec<Track>, leadout_lba: u32) -> Result<Self, TocError> {
        if tracks.is_empty() {
            return Err(TocError::Empty);
        }
        if tracks.len() > MAX_TRACKS {
            return Err(TocError::TooManyTracks(tracks.len()));
        }
        if leadout_lba == 0 {
            return Err(TocError::InvalidLeadout(leadout_lba));
        }

        let track_count = tracks.len();
        let mut previous_start: Option<u32> = None;
        for (index, track) in tracks.iter_mut().enumerate() {
            let expected_number = 1u8
                .checked_add(index as u8)
                .ok_or(TocError::TooManyTracks(track_count))?;
            if track.number != expected_number {
                return Err(TocError::NonConsecutiveTrackNumbers {
                    index,
                    got: track.number,
                    expected: expected_number,
                });
            }
            if let Some(previous) = previous_start {
                if track.start_lba <= previous {
                    return Err(TocError::TracksNotAscending {
                        index,
                        previous,
                        start: track.start_lba,
                    });
                }
            }
            if track.start_lba >= leadout_lba {
                return Err(TocError::TrackStartsBeyondLeadout {
                    index,
                    start: track.start_lba,
                    leadout: leadout_lba,
                });
            }
            if index == 0 && track.kind.is_audio() {
                // Red Book：Track 01 的 INDEX 00 只能是 LBA 0。Windows READ TOC
                // 不提供 INDEX 00（None）时按 [0, start_lba) 归一化；显式给非零
                // INDEX 00 会丢失 [0, index00)，必须拒绝而不是静默改写。
                match track.index00_lba {
                    Some(0) => {}
                    Some(index00) => {
                        return Err(TocError::InvalidIndex00 {
                            index,
                            index00,
                            start: track.start_lba,
                        });
                    }
                    None if track.start_lba > 0 => track.index00_lba = Some(0),
                    None => {}
                }
            }
            if let Some(index00) = track.index00_lba {
                let lower_bound = previous_start.unwrap_or(0);
                let lower_bound_ok = if index == 0 {
                    // Track 01：INDEX 00 必须落在程序区起点 0。
                    index00 == 0
                } else {
                    // Track 02+：INDEX 00 必须严格晚于上一轨 INDEX 01。
                    index00 > lower_bound
                };
                if !lower_bound_ok || index00 >= track.start_lba {
                    return Err(TocError::InvalidIndex00 {
                        index,
                        index00,
                        start: track.start_lba,
                    });
                }
            }
            previous_start = Some(track.start_lba);
        }

        Ok(Self {
            tracks,
            leadout_lba,
            audio_leadout_override: None,
        })
    }

    /// 离线/测试构造辅助：按顺序生成 1..=N 轨。
    ///
    /// `layout` 中每项为 `(start_lba, kind, index00_lba)`；Track 01 的
    /// `index00_lba = None` 会在 [`Toc::new`] 中按 `start_lba > 0` 归一化为
    /// `Some(0)`（见模块文档「Track 01 的 pregap 语义」）。
    pub fn from_layout(
        layout: &[(u32, TrackKind, Option<u32>)],
        leadout_lba: u32,
    ) -> Result<Self, TocError> {
        if layout.len() > MAX_TRACKS {
            return Err(TocError::TooManyTracks(layout.len()));
        }
        let tracks = layout
            .iter()
            .enumerate()
            .map(|(index, (start, kind, index00))| Track {
                number: index as u8 + 1,
                start_lba: *start,
                kind: *kind,
                // 与 Track::audio / Track::data 的默认 Control 保持一致。
                control: if kind.is_audio() { 0x00 } else { 0x04 },
                index00_lba: *index00,
            })
            .collect();
        Self::new(tracks, leadout_lba)
    }

    /// 全部音频轨的连续构造（测试/离线常用）。
    pub fn from_starts(starts: &[u32], leadout_lba: u32) -> Result<Self, TocError> {
        let layout: Vec<(u32, TrackKind, Option<u32>)> = starts
            .iter()
            .map(|s| (*s, TrackKind::Audio, None))
            .collect();
        Self::from_layout(&layout, leadout_lba)
    }

    /// 轨道数量（含数据轨）。
    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    /// 全部轨道（TOC 顺序，含数据轨占位；只读）。
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Lead-out 绝对 LBA（exclusive，即最后一个轨道之后第一个扇区）。
    pub fn leadout_lba(&self) -> u32 {
        self.leadout_lba
    }

    /// 按 TOC 轨道号返回其在 [`Toc::tracks`] 中的下标。
    pub fn track_index(&self, number: u8) -> Option<usize> {
        self.tracks.iter().position(|track| track.number == number)
    }

    /// TOC 是否为空（按构造规则恒为 false；为 clippy 的 `len` 配套）。
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// 按 TOC 轨道号查找轨道。
    pub fn track(&self, number: u8) -> Option<&Track> {
        self.tracks.iter().find(|track| track.number == number)
    }

    /// 第一个轨道号。
    pub fn first_track_number(&self) -> u8 {
        self.tracks.first().map(|track| track.number).unwrap_or(0)
    }

    /// 最后一个轨道号。
    pub fn last_track_number(&self) -> u8 {
        self.tracks.last().map(|track| track.number).unwrap_or(0)
    }

    /// 音频轨迭代器（TOC 顺序，保留数据轨占位）。
    pub fn audio_tracks(&self) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(|track| track.kind.is_audio())
    }

    /// 数据轨迭代器。
    pub fn data_tracks(&self) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(|track| !track.kind.is_audio())
    }

    /// 音频轨数量。
    pub fn audio_track_count(&self) -> usize {
        self.audio_tracks().count()
    }

    /// 数据轨数量。
    pub fn data_track_count(&self) -> usize {
        self.data_tracks().count()
    }

    /// 是否为混合模式盘（同时含音频轨和数据轨）。
    pub fn is_mixed_mode(&self) -> bool {
        self.audio_track_count() > 0 && self.data_track_count() > 0
    }

    /// 最后一个音频轨在 `tracks` 中的下标（无音频轨返回 `None`）。
    pub fn last_audio_index(&self) -> Option<usize> {
        self.tracks.iter().rposition(|track| track.kind.is_audio())
    }

    /// 某轨 INDEX 01 → 下一轨 INDEX 01（末轨 → lead-out）的帧数。
    ///
    /// 按 EAC/cyanrip 默认的「gap 追加到前轨」语义，这段长度**包含下一轨的
    /// INDEX 00（pregap 追加到前轨）**，**不含本轨自身的 INDEX 00**
    /// （本轨 pregap 在上一轨末尾/已单独处理）。
    ///
    /// 这是物理坐标差，可能包含 session 间隔。音频抓轨和 CRC 使用
    /// [`Toc::audio_track_length_frames`]。
    pub fn track_length_frames(&self, index: usize) -> Option<u32> {
        let track = self.tracks.get(index)?;
        let end = match self.tracks.get(index + 1) {
            Some(next) => next.start_lba,
            None => self.leadout_lba,
        };
        Some(end.saturating_sub(track.start_lba))
    }

    /// 为尾随数据轨光盘设置已确认的音频区 lead-out，例如 Full TOC 的音频
    /// session `0xA2`。
    ///
    /// 仅在 TOC **有尾随数据轨**（`last_audio + 1 < tracks.len()`）且新值落在
    /// `(末音频轨 INDEX 01, 尾随数据轨 INDEX 01]` 内时接受，其余情况返回
    /// [`TocError`]。构造时该边界默认为未知。
    pub fn with_audio_leadout_override(
        mut self,
        audio_leadout_lba: u32,
    ) -> Result<Self, TocError> {
        let Some(last_audio) = self.last_audio_index() else {
            return Err(TocError::AudioLeadoutOverrideWithoutTrailingData);
        };
        let Some(next_data) = self.tracks.get(last_audio + 1) else {
            return Err(TocError::AudioLeadoutOverrideWithoutTrailingData);
        };
        let last_audio_start = self.tracks[last_audio].start_lba;
        let next_data_start = next_data.start_lba;
        if audio_leadout_lba <= last_audio_start || audio_leadout_lba > next_data_start {
            return Err(TocError::InvalidAudioLeadoutOverride {
                leadout: audio_leadout_lba,
                last_audio_start,
                next_data_start,
            });
        }
        self.audio_leadout_override = Some(audio_leadout_lba);
        Ok(self)
    }

    /// 音频区 lead-out（exclusive 的绝对 LBA）。末轨为音频时取整盘 lead-out。
    /// 尾随数据轨需要 [`Toc::with_audio_leadout_override`] 提供边界。
    /// 无音频轨或缺少边界证据时返回 `None`。
    pub fn audio_leadout_lba(&self) -> Option<u32> {
        let last_audio = self.last_audio_index()?;
        if last_audio + 1 < self.tracks.len() {
            self.audio_leadout_override
        } else {
            // Toc::new 保证 leadout_lba > 每一轨 start_lba。
            Some(self.leadout_lba)
        }
    }

    /// 某**音频轨**的真实长度（帧）——镜像抓取 / AccurateRip / CTDB 用。
    ///
    /// - 非末音频轨：`下一轨 INDEX 01 − 本轨 INDEX 01`（含下一轨 pregap）；
    /// - 末音频轨：到 [`Toc::audio_leadout_lba`]，缺少边界证据时返回 `None`。
    ///
    /// 中间数据轨（音频/数据/音频）无法用单段音频镜像表示，调用方应先拒绝
    /// （`cue.rs` 会返回 `CueError::DataTrackInAudioRegion`）；本方法对非音频轨
    /// 返回 `None`。
    pub fn audio_track_length_frames(&self, index: usize) -> Option<u32> {
        let track = self.tracks.get(index)?;
        if !track.kind.is_audio() {
            return None;
        }
        let end = if Some(index) == self.last_audio_index() {
            self.audio_leadout_lba()?
        } else {
            self.tracks.get(index + 1)?.start_lba
        };
        Some(end.saturating_sub(track.start_lba))
    }

    /// 按 **TOC 轨道号**取音频轨真实长度（帧）。
    ///
    /// 等价于 `track_index(number)` + [`Toc::audio_track_length_frames`]；数据轨/
    /// 不存在的轨道号返回 `None`。后端/Mock 用轨道号取长时请用本 API，**不要**
    /// 把 `audio_tracks().enumerate()` 的序号当 TOC 下标（混合模式盘会取错轨）。
    pub fn audio_track_length_frames_by_number(&self, number: u8) -> Option<u32> {
        self.track_index(number)
            .and_then(|index| self.audio_track_length_frames(index))
    }

    /// 某轨 pregap 帧数（无 INDEX 00 时为 0）。
    pub fn pregap_frames(&self, index: usize) -> u32 {
        self.tracks
            .get(index)
            .map(Track::pregap_frames)
            .unwrap_or(0)
    }

    /// 整张盘程序区的帧长：`leadout - first_track.start`（含数据轨/session 间隔）。
    ///
    /// 与 whipper `Table.getFrameLength()` 的整盘物理口径一致（不含 lead-in）；
    /// **音频镜像长度**请用 [`Toc::audio_leadout_lba`] 归零（Enhanced CD 不含
    /// 尾部 session 间隔）。
    pub fn frame_length(&self) -> u32 {
        self.tracks
            .first()
            .map(|track| self.leadout_lba.saturating_sub(track.start_lba))
            .unwrap_or(0)
    }

    /// Track 01 的 HTOA **候选**区间（INDEX 00 长度 **严格大于 150 帧**）。
    ///
    /// LBA 0 已经是绝对 MSF `00:02:00`（标准 2 秒 lead-in 之后），Track 01 的
    /// `[0, start_lba)` 是程序区 pregap；但 Red Book 标准的 2 秒 pregap
    /// （`<= STANDARD_PREGAP_FRAMES` = 150 帧）不是 HTOA，即使
    /// 其中含极低电平 dither/DC 样本。只有 INDEX 00 长度 **严格大于** 150 帧
    /// 才可能是隐藏轨。
    ///
    /// 这是 cyanrip `-p 1=track` 的拆分条件（`research/tmp/cyanrip_main.c`
    /// 的 `index00_region().frames > STANDARD_PREGAP_FRAMES`）。
    ///
    /// 注意：这只是一半判定；是否真的 HTOA 还需要该区间 PCM 非全静音，由
    /// [`crate::cd::cue::classify_htoa`] 完成（`index00_region()` 已保证
    /// `frames > 0`，因此零长区间恒为 `None`）。
    ///
    /// Track 01 的 INDEX 00 语义由 [`Toc::new`] 归一化：Windows READ TOC 只给
    /// INDEX 01 时（`index00_lba = None`、`start_lba > 0`）按 `[0, start_lba)` 视为
    /// pregap；32/150 帧标准 pregap 仍保留供 `PREGAP` 重建，但不进入候选。
    pub fn htoa_candidate(&self) -> Option<PregapRegion> {
        let track1 = self.tracks.first()?;
        if !track1.kind.is_audio() {
            return None;
        }
        // `index00_region()` 只在 `start_lba > index00`（frames > 0）时返回 Some；
        // 再叠加「严格大于标准 150 帧」阈值。
        track1
            .index00_region()
            .filter(|region| region.frames > STANDARD_PREGAP_FRAMES)
    }
}

/// 将帧数格式化为 CUE 的 `MM:SS:FF`（`FF` 为 0..=74 帧）。
///
/// 时长超过 99 分钟时分钟位自然增长（CUE 播放器通常不支持 >99 分钟，但格式化
/// 本身不 panic、不截断）。
pub fn format_msf(frames: u32) -> String {
    let minutes = frames / (FRAMES_PER_SECOND * 60);
    let seconds = (frames / FRAMES_PER_SECOND) % 60;
    let frame = frames % FRAMES_PER_SECOND;
    format!("{minutes:02}:{seconds:02}:{frame:02}")
}

/// 由 `MM:SS:FF` 解析帧数（`FF` 必须 < 75，`SS` 必须 < 60）。
///
/// 严格性要求：
/// - 只允许 ASCII 十进制数字（拒绝 `+01:00:00` / 非 ASCII 数字 / 空段）；
/// - 允许整串外层空白（`" 01:02:03 "`），但**不允许**时间段内部空白
///   （`"01 : 02 : 03"` 拒绝）；
/// - 必须恰好 3 段。
///
/// 使用 `checked_*` 运算：`"999999:00:00"` 之类会溢出 `u32` 的输入返回 `None`
/// （不 panic、不回绕）；正常 CD 时长（< 100 分钟）不可能触发。
pub fn parse_msf(text: &str) -> Option<u32> {
    fn parse_digits(part: &str) -> Option<u32> {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    }

    let text = text.trim();
    let mut parts = text.split(':');
    let minutes = parse_digits(parts.next()?)?;
    let seconds = parse_digits(parts.next()?)?;
    let frames = parse_digits(parts.next()?)?;
    if parts.next().is_some() || seconds >= 60 || frames >= FRAMES_PER_SECOND {
        return None;
    }
    minutes
        .checked_mul(FRAMES_PER_SECOND)?
        .checked_mul(60)?
        .checked_add(seconds.checked_mul(FRAMES_PER_SECOND)?)?
        .checked_add(frames)
}

/// 帧数 → 毫秒（用于日志/UI 时长，向下取整）。
pub fn frames_to_millis(frames: u32) -> u64 {
    (frames as u64 * 1000) / FRAMES_PER_SECOND as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(start: u32, index00: Option<u32>) -> Track {
        let mut track = Track::audio(0, start);
        if let Some(index00) = index00 {
            track = track.with_index00(index00);
        }
        track
    }

    fn build(layout: &[(u32, TrackKind, Option<u32>)], leadout: u32) -> Toc {
        Toc::from_layout(layout, leadout).expect("valid TOC")
    }

    #[test]
    fn from_starts_assigns_consecutive_numbers_and_audio_kind() {
        let toc = Toc::from_starts(&[0, 15_000, 45_000], 67_500).unwrap();
        assert_eq!(toc.len(), 3);
        assert_eq!(toc.first_track_number(), 1);
        assert_eq!(toc.last_track_number(), 3);
        assert_eq!(toc.audio_track_count(), 3);
        assert_eq!(toc.data_track_count(), 0);
        assert!(!toc.is_mixed_mode());
        for track in &toc.tracks {
            assert_eq!(track.kind, TrackKind::Audio);
            assert_eq!(track.control, 0x00);
            assert_eq!(track.index00_lba, None);
            assert_eq!(track.pregap_frames(), 0);
        }
    }

    #[test]
    fn track_lengths_and_frame_length() {
        let toc = Toc::from_starts(&[0, 15_000, 45_000], 67_500).unwrap();
        assert_eq!(toc.track_length_frames(0), Some(15_000));
        assert_eq!(toc.track_length_frames(1), Some(30_000));
        assert_eq!(toc.track_length_frames(2), Some(22_500));
        assert_eq!(toc.track_length_frames(3), None);
        assert_eq!(toc.frame_length(), 67_500);
    }

    #[test]
    fn track_lookup_by_toc_number() {
        let toc = build(
            &[
                (0, TrackKind::Audio, None),
                (30_000, TrackKind::Data, None),
                (60_000, TrackKind::Audio, None),
            ],
            90_000,
        );
        assert_eq!(toc.track(2).map(|t| t.kind), Some(TrackKind::Data));
        assert_eq!(toc.track(2).map(|t| t.control), Some(0x04));
        assert_eq!(toc.track(3).map(|t| t.start_lba), Some(60_000));
        assert_eq!(toc.track(9), None);
        assert!(toc.is_mixed_mode());
        assert_eq!(toc.audio_track_count(), 2);
        assert_eq!(toc.data_track_count(), 1);
        assert_eq!(toc.last_audio_index(), Some(2));
    }

    #[test]
    fn pregap_frames_and_region() {
        let toc = build(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, Some(14_900)),
            ],
            45_000,
        );
        assert_eq!(toc.pregap_frames(1), 100);
        let region = toc.tracks[1].index00_region().unwrap();
        assert_eq!(region.start_lba, 14_900);
        assert_eq!(region.frames, 100);
        assert_eq!(region.end_lba(), 15_000);
        // 该 gap 属于上一轨文件（EAC「追加到前轨」）
        assert_eq!(toc.track_length_frames(0), Some(15_000));
    }

    #[test]
    fn zero_length_index00_is_ignored() {
        let track = audio(15_000, Some(15_000));
        assert_eq!(track.pregap_frames(), 0);
        assert_eq!(track.index00_region(), None);
    }

    #[test]
    fn htoa_candidate_requires_more_than_standard_pregap() {
        // INDEX 00 必须严格 > 150 帧。LBA 0 的 0/32/150 帧 pregap
        // 只是标准盘面结构，即使含非零样本也不进入 HTOA 候选。
        for frames in [0u32, 32, 150] {
            let index00 = (frames > 0).then_some(0);
            let toc = build(
                &[
                    (frames, TrackKind::Audio, index00),
                    (15_000, TrackKind::Audio, None),
                ],
                30_000,
            );
            assert_eq!(
                toc.htoa_candidate(),
                None,
                "{frames} 帧 pregap 不得成为 HTOA 候选"
            );
            // PREGAP 长度仍必须完整保留（CUE 重建 TOC/DiscID 依赖它）。
            assert_eq!(toc.pregap_frames(0), frames);
        }

        // 151 帧（刚超过标准 pregap）与 15220 帧 HTOA 夹具 → 候选。
        for frames in [151u32, 15_220] {
            let toc = build(
                &[
                    (frames, TrackKind::Audio, Some(0)),
                    (34_869, TrackKind::Audio, None),
                ],
                243_216,
            );
            let region = toc
                .htoa_candidate()
                .unwrap_or_else(|| panic!("{frames} 帧 pregap 应为 HTOA 候选"));
            assert_eq!(region.start_lba, 0);
            assert_eq!(region.frames, frames);
            assert_eq!(region.end_lba(), frames);
        }

        // start_lba == 0（无 pregap）→ 不是候选。
        let plain = Toc::from_starts(&[0, 15_000], 30_000).unwrap();
        assert_eq!(plain.htoa_candidate(), None);

        // 数据轨在 Track 01 时不算 HTOA（没有音频可藏）。
        let data_first = build(
            &[
                (151, TrackKind::Data, Some(0)),
                (15_000, TrackKind::Audio, None),
            ],
            30_000,
        );
        assert_eq!(data_first.htoa_candidate(), None);
    }

    #[test]
    fn track_control_bits_are_preserved_and_exposed() {
        let track = Track::audio(1, 0).with_control(0x01 | 0x02 | 0x08);
        assert_eq!(track.control, 0x0B);
        assert_eq!(track.kind, TrackKind::Audio);
        assert!(track.has_pre_emphasis());
        assert!(track.copy_permitted());
        assert!(track.is_four_channel());
        // 高 4 位必须被掩码；bit2 同时决定 TrackKind。
        let masked = Track::audio(1, 0).with_control(0xF6);
        assert_eq!(masked.control, 0x06);
        assert_eq!(masked.kind, TrackKind::Data);
        assert!(!masked.has_pre_emphasis());
        assert!(masked.copy_permitted());
        assert!(!masked.is_four_channel());
        // 默认值保持向后兼容。
        assert_eq!(Track::audio(1, 0).control, 0x00);
        assert_eq!(Track::data(1, 0).control, 0x04);

        // Toc::new 原样保留 control（含 INDEX 00 归一化后）。
        let toc = Toc::new(
            vec![
                Track::audio(1, 33).with_control(0x0B),
                Track::data(2, 15_000).with_control(0x06),
            ],
            30_000,
        )
        .unwrap();
        let first = toc.track(1).unwrap();
        assert_eq!(first.control, 0x0B);
        assert_eq!(first.index00_lba, Some(0));
        assert!(first.has_pre_emphasis());
        assert!(first.copy_permitted());
        assert!(first.is_four_channel());
        let second = toc.track(2).unwrap();
        assert_eq!(second.control, 0x06);
        assert!(!second.has_pre_emphasis());
        assert!(second.copy_permitted());
        assert!(!second.is_four_channel());
    }

    #[test]
    fn msf_formatting_roundtrip() {
        assert_eq!(format_msf(0), "00:00:00");
        assert_eq!(format_msf(150), "00:02:00");
        assert_eq!(format_msf(28_324), "06:17:49");
        assert_eq!(format_msf(210_385), "46:45:10");
        assert_eq!(format_msf(267_599), "59:27:74");
        for frames in [0u32, 1, 74, 75, 150, 28_324, 210_385, 267_599] {
            assert_eq!(parse_msf(&format_msf(frames)), Some(frames));
        }
        assert_eq!(parse_msf("00:60:00"), None);
        assert_eq!(parse_msf("00:00:75"), None);
        assert_eq!(parse_msf("00:00"), None);
        assert_eq!(parse_msf("00:00:00:00"), None);
        // 只接受 ASCII 十进制数字：拒绝符号、内部空白与非 ASCII 数字。
        assert_eq!(parse_msf("+01:00:00"), None);
        assert_eq!(parse_msf("-01:00:00"), None);
        assert_eq!(parse_msf("01 : 02 : 03"), None);
        assert_eq!(parse_msf("01:02 :03"), None);
        assert_eq!(parse_msf("01:+2:03"), None);
        assert_eq!(parse_msf("٠١:٠٢:٠٣"), None);
        assert_eq!(parse_msf(""), None);
        assert_eq!(parse_msf("::"), None);
        assert_eq!(parse_msf("00:00:00x"), None);
        // 允许整串外层空白，但仍按严格分段解析。
        assert_eq!(parse_msf(" 00:02:00 "), Some(150));
        assert_eq!(parse_msf("1:2:3"), Some(4_653));
    }

    #[test]
    fn frames_to_millis_floor() {
        assert_eq!(frames_to_millis(75), 1000);
        assert_eq!(frames_to_millis(1), 13);
        assert_eq!(frames_to_millis(0), 0);
    }

    #[test]
    fn rejects_empty_toc() {
        assert_eq!(Toc::new(Vec::new(), 100), Err(TocError::Empty));
        assert_eq!(Toc::from_layout(&[], 100), Err(TocError::Empty));
    }

    #[test]
    fn rejects_bad_leadout() {
        assert_eq!(
            Toc::from_starts(&[0, 100], 0),
            Err(TocError::InvalidLeadout(0))
        );
        // 轨道起点不早于 lead-out
        assert_eq!(
            Toc::from_starts(&[0, 100], 100),
            Err(TocError::TrackStartsBeyondLeadout {
                index: 1,
                start: 100,
                leadout: 100
            })
        );
    }

    #[test]
    fn rejects_non_ascending_tracks() {
        assert_eq!(
            Toc::from_starts(&[0, 100, 100], 300),
            Err(TocError::TracksNotAscending {
                index: 2,
                previous: 100,
                start: 100
            })
        );
        assert_eq!(
            Toc::from_starts(&[100, 50], 300),
            Err(TocError::TracksNotAscending {
                index: 1,
                previous: 100,
                start: 50
            })
        );
    }

    #[test]
    fn rejects_non_consecutive_track_numbers() {
        let tracks = vec![Track::audio(2, 0), Track::audio(3, 100)];
        assert_eq!(
            Toc::new(tracks, 300),
            Err(TocError::NonConsecutiveTrackNumbers {
                index: 0,
                got: 2,
                expected: 1
            })
        );
    }

    #[test]
    fn rejects_invalid_index00() {
        // INDEX 00 不早于 INDEX 01
        assert_eq!(
            Toc::from_layout(&[(100, TrackKind::Audio, Some(100))], 300),
            Err(TocError::InvalidIndex00 {
                index: 0,
                index00: 100,
                start: 100
            })
        );
        // INDEX 00 落到上一轨起点之前
        assert_eq!(
            Toc::from_layout(
                &[
                    (100, TrackKind::Audio, None),
                    (200, TrackKind::Audio, Some(50)),
                ],
                300
            ),
            Err(TocError::InvalidIndex00 {
                index: 1,
                index00: 50,
                start: 200
            })
        );
        // Track 01 的 INDEX 00 只允许 LBA 0：非零值会丢失 [0, k) 必须拒绝
        assert_eq!(
            Toc::from_layout(&[(200, TrackKind::Audio, Some(50))], 400),
            Err(TocError::InvalidIndex00 {
                index: 0,
                index00: 50,
                start: 200
            })
        );
        // Track 02+ 的 INDEX 00 必须严格晚于上一轨 INDEX 01（相等 → 上一轨 0 帧）
        assert_eq!(
            Toc::from_layout(
                &[
                    (0, TrackKind::Audio, None),
                    (100, TrackKind::Audio, None),
                    (200, TrackKind::Audio, Some(100)),
                ],
                400
            ),
            Err(TocError::InvalidIndex00 {
                index: 2,
                index00: 100,
                start: 200
            })
        );
    }

    #[test]
    fn track01_without_index00_gets_zero_index_normalized() {
        // Windows READ TOC 只报告 INDEX 01：start_lba > 0 时必须归一化为
        // INDEX 00 = LBA 0，PREGAP 不能丢（Major ② 回归）。
        let standard = Toc::from_starts(&[150, 15_000], 30_000).unwrap();
        assert_eq!(standard.tracks()[0].index00_lba, Some(0));
        assert_eq!(standard.pregap_frames(0), 150);
        assert_eq!(standard.tracks()[0].index00_region().unwrap().frames, 150);
        // 150 帧 pregap 保留（CUE PREGAP 不失真），但不是 HTOA 候选。
        assert_eq!(standard.htoa_candidate(), None);

        // 32 帧短 pregap 同样保留，但不是 HTOA 候选。
        let short = Toc::from_starts(&[32, 15_000], 30_000).unwrap();
        assert_eq!(short.tracks()[0].index00_lba, Some(0));
        assert_eq!(short.pregap_frames(0), 32);
        assert_eq!(short.htoa_candidate(), None);

        // 151 帧才超过标准 pregap，进入 HTOA 候选。
        let htoa = Toc::from_starts(&[151, 15_000], 30_000).unwrap();
        assert_eq!(htoa.tracks()[0].index00_lba, Some(0));
        assert_eq!(htoa.pregap_frames(0), 151);
        assert_eq!(htoa.htoa_candidate().map(|region| region.frames), Some(151));

        // start_lba = 0 时保持 None（无 pregap）
        let plain = Toc::from_starts(&[0, 15_000], 30_000).unwrap();
        assert_eq!(plain.tracks()[0].index00_lba, None);
        assert_eq!(plain.pregap_frames(0), 0);
    }

    #[test]
    fn track01_data_track_is_not_normalized_and_empty_index00_is_rejected() {
        // Track 01 是数据轨：不做 `None → Some(0)` 归一化（归一化只针对音频轨）。
        let data_first = build(
            &[(100, TrackKind::Data, None), (200, TrackKind::Audio, None)],
            300,
        );
        assert_eq!(data_first.tracks()[0].index00_lba, None);

        // Track 01 音频轨 `start_lba == 0` 且显式 INDEX 00 == Some(0)：INDEX 00
        // 区间零长（index00 >= start）必须拒绝，而不是静默归一化成无 pregap。
        assert_eq!(
            Toc::from_layout(&[(0, TrackKind::Audio, Some(0))], 300),
            Err(TocError::InvalidIndex00 {
                index: 0,
                index00: 0,
                start: 0
            })
        );
    }

    #[test]
    fn track01_htoa_is_detected_without_explicit_index00() {
        // whipper bloc 夹具的 TOC 形态：Track 01 start = 15220（HTOA），但
        // Windows IOCTL_CDROM_READ_TOC 不提供 INDEX 00 → 归一化后仍应检出。
        let toc = Toc::from_starts(&[15_220, 34_869], 243_216).unwrap();
        let region = toc.htoa_candidate().expect("15220 帧应成为 HTOA 候选");
        assert_eq!(region.start_lba, 0);
        assert_eq!(region.frames, 15_220);
        assert_eq!(toc.pregap_frames(0), 15_220);
    }

    #[test]
    fn copy_protected_trailing_data_gap_does_not_fake_last_audio_track() {
        // 防拷盘夹具：audio(0) / audio(50000) / data(51000)。数据轨 start −
        // 11400 = 39600 <= 末音频轨 start(50000) → 音频区非法，不得伪造 1 帧轨。
        let toc = build(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (51_000, TrackKind::Data, None),
            ],
            80_000,
        );
        assert_eq!(toc.audio_leadout_lba(), None);
        assert_eq!(toc.audio_track_length_frames(1), None);
        // 非末音频轨仍可计算
        assert_eq!(toc.audio_track_length_frames(0), Some(50_000));

        // 边界：next = 末音频轨 start + 11400 → 扣完正好 0 长度 → None
        let zero = build(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (61_400, TrackKind::Data, None),
            ],
            80_000,
        );
        assert_eq!(zero.audio_leadout_lba(), None);
        // 相同起点不足以证明末音频轨长度。已确认的一帧边界仍然有效。
        let one = build(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (61_401, TrackKind::Data, None),
            ],
            80_000,
        );
        assert_eq!(one.audio_leadout_lba(), None);
        let one = one.with_audio_leadout_override(50_001).unwrap();
        assert_eq!(one.audio_leadout_lba(), Some(50_001));
        assert_eq!(one.audio_track_length_frames(1), Some(1));

        // 尾部数据轨 start < 11400（旧 saturating_sub 下溢场景）→ None
        let underflow = build(
            &[(0, TrackKind::Audio, None), (5_000, TrackKind::Data, None)],
            20_000,
        );
        assert_eq!(underflow.audio_leadout_lba(), None);
    }

    #[test]
    fn rejects_too_many_tracks() {
        let tracks: Vec<Track> = (0..100u32)
            .map(|i| Track::audio(i as u8 + 1, i * 100))
            .collect();
        assert_eq!(
            Toc::new(tracks, 100 * 100 + 100),
            Err(TocError::TooManyTracks(100))
        );
    }

    #[test]
    fn parse_msf_rejects_overflow_instead_of_panicking() {
        // 999999 分钟 × 4500 帧/分钟远超 u32::MAX：checked_* 返回 None（旧实现
        // debug 下 panic / release 下回绕）。
        assert_eq!(parse_msf("999999:00:00"), None);
        assert_eq!(parse_msf("4294967295:00:00"), None);
        // 正常的长盘仍可解析（100000 分钟 = 450_000_000 帧，未溢出）。
        assert_eq!(parse_msf("100000:00:00"), Some(450_000_000));
    }

    #[test]
    fn enhanced_cd_last_audio_track_excludes_session_gap() {
        // CD-Extra：2 音频轨 + 尾部 MODE2 数据轨（数据轨 start = 45000）。
        // CUETools CDImageLayout：末音频轨长度 = 45000 - 15000 - 11400 = 18600。
        let toc = build(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Audio, None),
                (45_000, TrackKind::Data, None),
            ],
            50_000,
        )
        .with_audio_leadout_override(33_600)
        .unwrap();
        assert_eq!(toc.audio_leadout_lba(), Some(45_000 - SESSION_GAP_FRAMES));
        assert_eq!(toc.audio_leadout_lba(), Some(33_600));
        assert_eq!(toc.audio_track_length_frames(0), Some(15_000));
        assert_eq!(toc.audio_track_length_frames(1), Some(18_600));
        // 纯物理轨长会把 11400 帧 session 间隔算进去（旧 bug 来源）
        assert_eq!(toc.track_length_frames(1), Some(30_000));
        // 数据轨没有音频长度
        assert_eq!(toc.audio_track_length_frames(2), None);
        assert_eq!(toc.audio_track_length_frames(9), None);
        // 整盘 frame_length 保持物理口径
        assert_eq!(toc.frame_length(), 50_000);
    }

    #[test]
    fn audio_leadout_override_handles_single_session_mixed_and_cd_extra() {
        // 单 session 混合盘：音频轨 1（0）+ 尾随数据轨 2（15000）。两轨同属
        // Session 1 时，数据轨 INDEX 01（15000）是音频区边界。标准 TOC 只有轨道起点。
        let single_session = build(
            &[
                (0, TrackKind::Audio, None),
                (15_000, TrackKind::Data, None),
            ],
            20_000,
        );
        assert_eq!(single_session.audio_leadout_lba(), None);
        assert_eq!(single_session.audio_track_length_frames(0), None);
        let overridden = single_session
            .clone()
            .with_audio_leadout_override(15_000)
            .expect("单 session 尾随数据轨允许覆盖");
        assert_eq!(overridden.audio_leadout_lba(), Some(15_000));
        assert_eq!(overridden.audio_track_length_frames(0), Some(15_000));

        // CD-Extra：Session 1 的 0xA2（15000）优先于 26400 − 11400 的经验回推；
        // 用一个不同的合法值（14500）证明 override 真正生效而不是碰巧相等。
        let cd_extra = build(
            &[
                (0, TrackKind::Audio, None),
                (26_400, TrackKind::Data, None),
            ],
            50_000,
        );
        assert_eq!(cd_extra.audio_leadout_lba(), None);
        let overridden = cd_extra
            .with_audio_leadout_override(14_500)
            .expect("Session 1 0xA2 允许覆盖");
        assert_eq!(overridden.audio_leadout_lba(), Some(14_500));

        // 边界：覆盖值必须严格大于末音频轨起点且不超过尾随数据轨起点。
        let toc = build(
            &[
                (0, TrackKind::Audio, None),
                (50_000, TrackKind::Audio, None),
                (61_400, TrackKind::Data, None),
            ],
            80_000,
        );
        for invalid in [0, 50_000, 61_401] {
            assert_eq!(
                toc.clone().with_audio_leadout_override(invalid),
                Err(TocError::InvalidAudioLeadoutOverride {
                    leadout: invalid,
                    last_audio_start: 50_000,
                    next_data_start: 61_400,
                })
            );
        }
        assert_eq!(
            toc.clone()
                .with_audio_leadout_override(61_400)
                .unwrap()
                .audio_leadout_lba(),
            Some(61_400)
        );
        assert_eq!(
            toc.with_audio_leadout_override(50_001)
                .unwrap()
                .audio_leadout_lba(),
            Some(50_001)
        );

        // 无尾随数据轨（纯音频盘 / 数据轨在音频之前）一律拒绝，不伪造音频区。
        assert_eq!(
            Toc::from_starts(&[0, 15_000], 45_000)
                .unwrap()
                .with_audio_leadout_override(30_000),
            Err(TocError::AudioLeadoutOverrideWithoutTrailingData)
        );
        let audio_after_data = build(
            &[
                (0, TrackKind::Data, None),
                (10_000, TrackKind::Audio, None),
            ],
            20_000,
        );
        assert_eq!(
            audio_after_data.with_audio_leadout_override(15_000),
            Err(TocError::AudioLeadoutOverrideWithoutTrailingData)
        );
        // 错误文案保持稳定（UI/log 可读）。
        assert!(TocError::AudioLeadoutOverrideWithoutTrailingData
            .to_string()
            .contains("尾随数据轨"));
        assert!(TocError::InvalidAudioLeadoutOverride {
            leadout: 1,
            last_audio_start: 2,
            next_data_start: 3,
        }
        .to_string()
        .contains("非法"));
    }

    #[test]
    fn ladyhawke_fixture_track_starts_do_not_prove_the_audio_boundary() {
        // whipper `ladyhawke.toc`：12 音频轨 + 尾部 MODE2 数据轨（start 207106）。
        // 仅保留起点和整盘 lead-out 时，末音频轨的结束位置未知。
        let layout: Vec<(u32, TrackKind, Option<u32>)> = [
            0u32, 15_537, 31_691, 50_866, 66_466, 81_202, 99_409, 115_920, 133_093, 149_847,
            161_560, 177_682,
        ]
        .iter()
        .map(|start| (*start, TrackKind::Audio, None))
        .chain(std::iter::once((207_106, TrackKind::Data, None)))
        .collect();
        let toc = build(&layout, 210_385);
        assert_eq!(toc.audio_leadout_lba(), None);
        assert_eq!(toc.audio_track_length_frames(11), None);
        // 其余音频轨长度 = 下一轨 INDEX 01 - 本轨 INDEX 01
        assert_eq!(toc.audio_track_length_frames(0), Some(15_537));
        assert_eq!(toc.audio_track_length_frames(10), Some(177_682 - 161_560));
    }

    #[test]
    fn pure_audio_disc_audio_leadout_is_real_leadout() {
        let toc = Toc::from_starts(&[0, 15_000, 45_000], 67_500).unwrap();
        assert_eq!(toc.audio_leadout_lba(), Some(67_500));
        assert_eq!(toc.audio_track_length_frames(2), Some(22_500));
        // 无音频轨 → None
        let data_only = build(
            &[(0, TrackKind::Data, None), (30_000, TrackKind::Data, None)],
            60_000,
        );
        assert_eq!(data_only.audio_leadout_lba(), None);
        assert_eq!(data_only.audio_track_length_frames(0), None);
    }

    #[test]
    fn tracks_accessor_and_track_index_are_consistent() {
        let toc = build(
            &[
                (0, TrackKind::Audio, None),
                (30_000, TrackKind::Data, None),
                (60_000, TrackKind::Audio, None),
            ],
            90_000,
        );
        assert_eq!(toc.tracks().len(), 3);
        assert_eq!(toc.leadout_lba(), 90_000);
        assert_eq!(toc.track_index(1), Some(0));
        assert_eq!(toc.track_index(2), Some(1));
        assert_eq!(toc.track_index(3), Some(2));
        assert_eq!(toc.track_index(4), None);
        assert_eq!(toc.track(2).map(|t| t.kind), Some(TrackKind::Data));
    }

    #[test]
    fn audio_track_length_by_number_handles_mixed_mode() {
        let toc = build(
            &[
                (0, TrackKind::Audio, None),
                (30_000, TrackKind::Data, None),
                (60_000, TrackKind::Audio, None),
            ],
            120_000,
        );
        // 轨道号 1 音频：0 → 数据轨 start 30000
        assert_eq!(toc.audio_track_length_frames_by_number(1), Some(30_000));
        // 轨道号 2 是数据轨 → None
        assert_eq!(toc.audio_track_length_frames_by_number(2), None);
        // 轨道号 3 音频（末音频轨）→ 60000 → 120000
        assert_eq!(toc.audio_track_length_frames_by_number(3), Some(60_000));
        assert_eq!(toc.audio_track_length_frames_by_number(9), None);
    }

    #[test]
    fn error_display_is_stable() {
        assert!(TocError::Empty.to_string().contains("至少需要 1 个轨道"));
        assert!(TocError::InvalidLeadout(0).to_string().contains('0'));
        let _: &dyn Error = &TocError::Empty;
    }
}
