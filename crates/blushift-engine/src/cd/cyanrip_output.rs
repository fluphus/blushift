//! cyanrip 输出产物解析：WAV（RIFF/WAVE）PCM 提取 + 目录产物发现。
//!
//! ## 为什么需要本模块
//!
//! [`crate::cd::backend::RippingBackend`] 的契约要求一次读盘返回**内存 PCM**
//! （单次读盘，见 `cd/mod.rs` 模块文档）。cyanrip 只能把音频编码/封装成文件，
//! 所以当前（R83 起）路线是：cyanrip 读一次盘 → 写 FLAC（R83 后为 `-o flac`）
//! → bundled `flac.exe` 解码回 WAV → 本模块从 RIFF 容器里取出 `data` chunk →
//! 内存 PCM 交给上层（FLAC/CUE/AR 全部由 Rust 侧从这份 PCM 派生，不二次读盘）。
//! 注意：每一步都只搬运同一次读盘的 PCM，不会重新访问光驱。
//!
//! ## WAV 解析要点
//!
//! 解码产物（bundled `flac.exe` 解码出的 WAV，历史上也兼容 FFmpeg `wav` muxer）
//! 除 PCM 外可能写入 `LIST` INFO 等 metadata chunk（标签信息），所以**不能**
//! 假设 `data` 固定从第 44 字节开始。本模块按 RIFF 规范遍历 chunk（含奇数长度
//! chunk 的 1 字节 word padding），只取 `fmt ` / `data`，并校验：
//!
//! - `audio_format` 为 1（PCM）或 0xFFFE（WAVE_FORMAT_EXTENSIBLE）；后者还必须
//!   满足 `fmt ` chunk ≥ 40 字节、`cbSize` ≥ 22、`wValidBitsPerSample == 16` 且
//!   `SubFormat == KSDATAFORMAT_SUBTYPE_PCM`（拒绝 IEEE float/压缩格式的扩展头）；
//! - 双声道 / 44.1 kHz / 16-bit；
//! - `data` 长度为 4 的整数倍（16-bit stereo 每个 sample-pair 4 字节）。
//!
//! RIFF 头部的 `riff_size` 字段被忽略（部分写入器会写 0 或 0xFFFFFFFF，真实长度
//! 以实际文件为准）；`data` chunk 声明长度超过文件实际长度视为截断错误；文件末尾
//! 残留 1..7 字节的残缺 chunk 头也视为截断（不能静默忽略）。
//!
//! ## 内存（单次读盘的回读峰值）
//!
//! [`wav_pcm_from_file`] 走 `File` + `Seek` 的**流式**解析：只把 `data` chunk
//! 直接 `read_exact` 到唯一一份输出 `Vec`（非 `fmt `/`data` chunk 用 seek 跳过），
//! 不再「整文件 `fs::read` + `to_vec`」造成 ~2× 峰值内存（80 分钟盘 ≈750 MB 时
//! 单轨回读峰值从 ~1.5 GB 降到 ~750 MB）。[`wav_pcm_data`] 复用同一解析路径
//! （内存入参无法避免输出拷贝，但语义完全一致）。
//!
//! ## 产物发现
//!
//! 后端用固定目录/文件名方案（`-D pcm -F "{track}" -L cyanrip -M cyanrip`）让
//! 产物可预测；[`discover_products`] 递归扫描输出根目录并按扩展名分类，从文件名
//! 前导数字解析轨道号（`0` 即 `-p 1=track` 拆出的 Track 01 pregap / HTOA 音频）。

use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// 每个 CD 帧（扇区）的字节数（16-bit stereo 44.1 kHz）＝ 2352。
///
/// 与 `cd::toc::BYTES_PER_SECTOR` 保持一致；此处独立常量避免本模块被 toc 的
/// 校验依赖牵连（该值属于 CD-DA 物理常量）。
pub const BYTES_PER_SECTOR: usize = 2352;

/// WAV 解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WavError {
    /// 文件读写失败。
    Io(String),
    /// 不是 RIFF 容器。
    NotRiff,
    /// 是 RIFF 但不是 WAVE。
    NotWave,
    /// 头部过短（连 RIFF/WAVE 头都不完整）。
    TruncatedHeader,
    /// 某 chunk 声明的长度超过文件实际剩余字节。
    TruncatedChunk {
        /// chunk 的 4 字节标识（非 UTF-8 字节用 `?` 代替）。
        chunk: String,
        /// 声明长度。
        declared: u32,
        /// 实际可用字节。
        available: usize,
    },
    /// chunk 头部不完整（不足 8 字节），例如文件末尾残留 1..7 字节。
    TruncatedChunkHeader,
    /// 缺少 `fmt ` chunk。
    MissingFmtChunk,
    /// 缺少 `data` chunk。
    MissingDataChunk,
    /// `fmt ` chunk 过短（PCM 至少 16 字节）。
    TruncatedFmtChunk(usize),
    /// `WAVE_FORMAT_EXTENSIBLE` 的扩展字段不足：`fmt ` chunk 不足 40 字节，或
    /// `cbSize` 小于 22（无法覆盖 `wValidBitsPerSample` + `SubFormat` GUID）。
    TruncatedExtensibleFmt {
        /// `fmt ` chunk 实际长度。
        len: usize,
        /// `cbSize` 字段（不足 18 字节时为 `None`）。
        cb_size: Option<u16>,
    },
    /// 扩展 WAV 的 `wValidBitsPerSample` 不是 16（如 20/24/32）。
    UnsupportedValidBitsPerSample(u16),
    /// 扩展 WAV 的 `SubFormat` GUID 不是 `KSDATAFORMAT_SUBTYPE_PCM`（如 IEEE float）。
    UnsupportedSubFormat([u8; 16]),
    /// 不是 16-bit stereo 44.1 kHz PCM。
    UnsupportedFormat {
        /// WAVE `audio_format` 字段。
        audio_format: u16,
        /// 声道数。
        channels: u16,
        /// 采样率。
        sample_rate: u32,
        /// 位深。
        bits_per_sample: u16,
    },
    /// `data` 长度不是 4 的整数倍（16-bit stereo sample-pair 应为 4 字节）。
    OddDataLength(usize),
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WavError::Io(message) => write!(f, "读取 WAV 失败：{message}"),
            WavError::NotRiff => write!(f, "不是 RIFF 容器（缺少 RIFF 魔数）"),
            WavError::NotWave => write!(f, "RIFF 容器不是 WAVE 类型"),
            WavError::TruncatedHeader => write!(f, "RIFF/WAVE 头部不完整"),
            WavError::TruncatedChunk {
                chunk,
                declared,
                available,
            } => write!(
                f,
                "chunk {chunk:?} 声明 {declared} 字节，但文件只剩 {available} 字节"
            ),
            WavError::TruncatedChunkHeader => {
                write!(f, "chunk 头部不完整（不足 8 字节，文件被截断）")
            }
            WavError::MissingFmtChunk => write!(f, "WAV 缺少 fmt chunk"),
            WavError::MissingDataChunk => write!(f, "WAV 缺少 data chunk"),
            WavError::TruncatedFmtChunk(len) => write!(f, "fmt chunk 仅 {len} 字节，不足 16 字节"),
            WavError::TruncatedExtensibleFmt { len, cb_size } => match cb_size {
                Some(cb_size) => write!(
                    f,
                    "WAVE_FORMAT_EXTENSIBLE 的 fmt chunk 不完整：{len} 字节、cbSize={cb_size}\
                     （要求 ≥40 字节且 cbSize ≥22）"
                ),
                None => write!(
                    f,
                    "WAVE_FORMAT_EXTENSIBLE 的 fmt chunk 不完整：{len} 字节（要求 ≥40 字节）"
                ),
            },
            WavError::UnsupportedValidBitsPerSample(bits) => {
                write!(f, "扩展 WAV 的 wValidBitsPerSample={bits}，要求 16")
            }
            WavError::UnsupportedSubFormat(guid) => write!(
                f,
                "扩展 WAV 的 SubFormat GUID 不是 PCM（{}）",
                format_guid(guid)
            ),
            WavError::UnsupportedFormat {
                audio_format,
                channels,
                sample_rate,
                bits_per_sample,
            } => write!(
                f,
                "不支持的 WAV 音频格式：format={audio_format} channels={channels} \
                 sample_rate={sample_rate} bits={bits_per_sample}（要求 16-bit stereo 44.1 kHz PCM）"
            ),
            WavError::OddDataLength(len) => {
                write!(f, "data 长度 {len} 不是 4 的整数倍（16-bit stereo）")
            }
        }
    }
}

impl Error for WavError {}

/// 标准 PCM 的 WAVE `audio_format`（WAVE_FORMAT_PCM）。
const WAVE_FORMAT_PCM: u16 = 0x0001;
/// `WAVE_FORMAT_EXTENSIBLE`（`fmt ` chunk 扩展为 40 字节 + `SubFormat` GUID）。
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_PCM` 的 GUID 字节（`{00000001-0000-0010-8000-00AA00389B71}`，
/// 前三个字段按小端存储）。
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];
/// `fmt ` chunk 最多缓存的字节数（标准 16 / 扩展 40；更长的畸形头只读前 4 KiB）。
const MAX_FMT_CHUNK_BYTES: usize = 4 * 1024;

/// 从 WAV 文件字节中提取 `data` chunk 的 PCM。
pub fn wav_pcm_data(bytes: &[u8]) -> Result<Vec<u8>, WavError> {
    read_wav_pcm(&mut io::Cursor::new(bytes), bytes.len() as u64)
}

/// 从 WAV 文件读取 PCM（**流式**：不整文件读入，`data` 只保留一份输出 `Vec`）。
pub fn wav_pcm_from_file(path: &Path) -> Result<Vec<u8>, WavError> {
    let mut file = fs::File::open(path)
        .map_err(|error| WavError::Io(format!("{}: {error}", path.display())))?;
    let stream_len = file
        .metadata()
        .map_err(|error| WavError::Io(format!("{}: {error}", path.display())))?
        .len();
    read_wav_pcm(&mut file, stream_len)
}

/// `io::Error` → [`WavError::Io`]（保留 OS 错误文本；不吞诊断）。
fn io_to_wav_error(error: io::Error) -> WavError {
    WavError::Io(error.to_string())
}

/// 通用 RIFF/WAVE 解析：`reader` 需支持 `Seek`，`stream_len` 是可用字节数。
///
/// 顺序读 chunk 头；`fmt ` 缓存头部（≤ [`MAX_FMT_CHUNK_BYTES`]），`data` 直接
/// `read_exact` 到唯一一份输出 `Vec`，其它 chunk 用 seek 跳过。`data` 声明长度
/// 超过 `stream_len` 视为截断；文件末尾残留不足 8 字节的 chunk 头同样报错。
fn read_wav_pcm(reader: &mut (impl Read + Seek), stream_len: u64) -> Result<Vec<u8>, WavError> {
    if stream_len < 12 {
        return Err(WavError::TruncatedHeader);
    }
    reader.seek(SeekFrom::Start(0)).map_err(io_to_wav_error)?;
    let mut header = [0u8; 12];
    reader.read_exact(&mut header).map_err(io_to_wav_error)?;
    if &header[0..4] != b"RIFF" {
        return Err(WavError::NotRiff);
    }
    if &header[8..12] != b"WAVE" {
        return Err(WavError::NotWave);
    }

    let mut fmt_chunk: Option<Vec<u8>> = None;
    let mut data_pcm: Option<Vec<u8>> = None;
    let mut pos: u64 = 12;
    while pos.saturating_add(8) <= stream_len {
        reader.seek(SeekFrom::Start(pos)).map_err(io_to_wav_error)?;
        let mut chunk_header = [0u8; 8];
        reader
            .read_exact(&mut chunk_header)
            .map_err(io_to_wav_error)?;
        let declared = u32::from_le_bytes([
            chunk_header[4],
            chunk_header[5],
            chunk_header[6],
            chunk_header[7],
        ]);
        let body_start = pos + 8;
        let body_end = body_start
            .checked_add(u64::from(declared))
            .ok_or(WavError::TruncatedChunkHeader)?;
        if body_end > stream_len {
            return Err(WavError::TruncatedChunk {
                chunk: chunk_id_string(&chunk_header[0..4]),
                declared,
                available: (stream_len - body_start) as usize,
            });
        }
        // 只取第一个 `fmt `/`data`（规范 WAV 各只有一个；重复时保持确定性）。
        if &chunk_header[0..4] == b"fmt " && fmt_chunk.is_none() {
            let read_len = (declared as usize).min(MAX_FMT_CHUNK_BYTES);
            let mut body = vec![0u8; read_len];
            reader.read_exact(&mut body).map_err(io_to_wav_error)?;
            fmt_chunk = Some(body);
        } else if &chunk_header[0..4] == b"data" && data_pcm.is_none() {
            // 唯一一次 PCM 分配：直接把 `data` 读进来（无二次 to_vec 拷贝）。
            let data_len = declared as usize;
            let mut pcm = vec![0u8; data_len];
            reader.read_exact(&mut pcm).map_err(io_to_wav_error)?;
            data_pcm = Some(pcm);
        }
        // RIFF chunk 按 2 字节对齐：奇数长度后有一个 padding 字节。
        pos = body_end.saturating_add(u64::from(declared) & 1);
        if pos > stream_len {
            // 末尾缺 padding：容忍（不读越界）。
            pos = stream_len;
        }
    }
    if pos < stream_len {
        // 末尾残留 1..7 字节：放不下一个 chunk 头，文件被截断。
        return Err(WavError::TruncatedChunkHeader);
    }

    let fmt_chunk = fmt_chunk.ok_or(WavError::MissingFmtChunk)?;
    let pcm = data_pcm.ok_or(WavError::MissingDataChunk)?;
    validate_pcm_format(&fmt_chunk)?;
    if pcm.len() % 4 != 0 {
        return Err(WavError::OddDataLength(pcm.len()));
    }
    Ok(pcm)
}

/// 校验 `fmt ` chunk 是 16-bit stereo 44.1 kHz PCM（含 EXTENSIBLE SubFormat 校验）。
fn validate_pcm_format(fmt_chunk: &[u8]) -> Result<(), WavError> {
    if fmt_chunk.len() < 16 {
        return Err(WavError::TruncatedFmtChunk(fmt_chunk.len()));
    }
    let audio_format = u16::from_le_bytes([fmt_chunk[0], fmt_chunk[1]]);
    let channels = u16::from_le_bytes([fmt_chunk[2], fmt_chunk[3]]);
    let sample_rate = u32::from_le_bytes([fmt_chunk[4], fmt_chunk[5], fmt_chunk[6], fmt_chunk[7]]);
    let bits_per_sample = u16::from_le_bytes([fmt_chunk[14], fmt_chunk[15]]);
    if audio_format != WAVE_FORMAT_PCM && audio_format != WAVE_FORMAT_EXTENSIBLE {
        return Err(WavError::UnsupportedFormat {
            audio_format,
            channels,
            sample_rate,
            bits_per_sample,
        });
    }
    if channels != 2 || sample_rate != 44_100 || bits_per_sample != 16 {
        return Err(WavError::UnsupportedFormat {
            audio_format,
            channels,
            sample_rate,
            bits_per_sample,
        });
    }
    if audio_format == WAVE_FORMAT_EXTENSIBLE {
        // `fmt ` 扩展头：cbSize(2) + wValidBitsPerSample(2) + dwChannelMask(4) +
        // SubFormat GUID(16) = 24 字节 → fmt body 至少 40 字节、cbSize 至少 22。
        let cb_size = if fmt_chunk.len() >= 18 {
            Some(u16::from_le_bytes([fmt_chunk[16], fmt_chunk[17]]))
        } else {
            None
        };
        if fmt_chunk.len() < 40 || cb_size.unwrap_or(0) < 22 {
            return Err(WavError::TruncatedExtensibleFmt {
                len: fmt_chunk.len(),
                cb_size,
            });
        }
        let valid_bits = u16::from_le_bytes([fmt_chunk[18], fmt_chunk[19]]);
        if valid_bits != 16 {
            return Err(WavError::UnsupportedValidBitsPerSample(valid_bits));
        }
        let guid_bytes: [u8; 16] = match fmt_chunk[24..40].try_into() {
            Ok(guid) => guid,
            Err(_) => {
                return Err(WavError::TruncatedExtensibleFmt {
                    len: fmt_chunk.len(),
                    cb_size,
                });
            }
        };
        if guid_bytes != KSDATAFORMAT_SUBTYPE_PCM {
            return Err(WavError::UnsupportedSubFormat(guid_bytes));
        }
    }
    Ok(())
}

/// 把 16 字节 GUID 格式化成 Windows 习惯的 `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX`。
fn format_guid(guid: &[u8; 16]) -> String {
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect::<String>()
    };
    format!(
        "{:08X}-{:04X}-{:04X}-{}-{}",
        u32::from_le_bytes([guid[0], guid[1], guid[2], guid[3]]),
        u16::from_le_bytes([guid[4], guid[5]]),
        u16::from_le_bytes([guid[6], guid[7]]),
        hex(&guid[8..10]),
        hex(&guid[10..16])
    )
}

fn chunk_id_string(id: &[u8]) -> String {
    id.iter()
        .map(|byte| {
            if byte.is_ascii_graphic() || *byte == b' ' {
                char::from(*byte)
            } else {
                '?'
            }
        })
        .collect()
}

/// cyanrip 产物类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProductKind {
    /// 轨道 WAV（后端解码产物的容器格式：bundled flac.exe 解码后回读的 PCM 来源）。
    ///
    /// 历史注释曾写 `-o wav`；R83 起 cyanrip 实际以 `-o flac` 产出，WAV 只是
    /// 本地解码后的中间容器，本枚举两种扩展名都接受（见 [`ProductKind::from_extension`]）。
    Wav,
    /// 轨道 FLAC（`-o flac`，cyanrip 的原始产物；经 decoder 解为 WAV 后回读）。
    Flac,
    /// CUE sheet。
    Cue,
    /// 抓轨日志。
    Log,
    /// 数据轨 `.bin`（本后端用 `-X` 跳过，正常不会出现）。
    Data,
    /// 其它文件。
    Other,
}

impl ProductKind {
    /// 由扩展名（不区分大小写）分类。
    pub fn from_extension(extension: &str) -> Self {
        match extension.to_ascii_lowercase().as_str() {
            "wav" => ProductKind::Wav,
            "flac" => ProductKind::Flac,
            "cue" => ProductKind::Cue,
            "log" => ProductKind::Log,
            "bin" => ProductKind::Data,
            _ => ProductKind::Other,
        }
    }

    /// 稳定排序权重（WAV → FLAC → CUE → LOG → DATA → OTHER）。
    fn order(self) -> u8 {
        match self {
            ProductKind::Wav => 0,
            ProductKind::Flac => 1,
            ProductKind::Cue => 2,
            ProductKind::Log => 3,
            ProductKind::Data => 4,
            ProductKind::Other => 5,
        }
    }

    /// 展示名（日志/UI）。
    pub fn label(self) -> &'static str {
        match self {
            ProductKind::Wav => "WAV",
            ProductKind::Flac => "FLAC",
            ProductKind::Cue => "CUE",
            ProductKind::Log => "LOG",
            ProductKind::Data => "BIN",
            ProductKind::Other => "OTHER",
        }
    }
}

/// 一个 cyanrip 输出产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CyanripProduct {
    /// 绝对/相对路径（相对发现时的 `root` 递归展开）。
    pub path: PathBuf,
    /// 产物类型。
    pub kind: ProductKind,
    /// 从文件名前导数字解析出的轨道号（`0` = Track 01 pregap/HTOA；
    /// 无法解析时为 `None`）。
    pub track_number: Option<u8>,
}

/// 产物发现最大递归深度（cyanrip 目录方案通常只有 1-2 层）。
const MAX_DISCOVERY_DEPTH: usize = 8;

/// 递归扫描 `root` 下所有产物，按 (类型, 轨道号, 路径) 稳定排序。
///
/// - `root` 不存在/不可读返回 `io::Error`；
/// - 符号链接不跟随（避免环）；
/// - 排序后同类型内按轨道号升序，未解析出轨道号的排在同类型最后。
pub fn discover_products(root: &Path) -> io::Result<Vec<CyanripProduct>> {
    let mut products = Vec::new();
    collect_products(root, 0, &mut products)?;
    products.sort_by(|left, right| {
        left.kind
            .order()
            .cmp(&right.kind.order())
            .then_with(|| {
                left.track_number
                    .unwrap_or(u8::MAX)
                    .cmp(&right.track_number.unwrap_or(u8::MAX))
            })
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(products)
}

fn collect_products(
    dir: &Path,
    depth: usize,
    products: &mut Vec<CyanripProduct>,
) -> io::Result<()> {
    if depth > MAX_DISCOVERY_DEPTH {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_products(&path, depth + 1, products)?;
        } else if file_type.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let extension = path
                .extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or("");
            products.push(CyanripProduct {
                kind: ProductKind::from_extension(extension),
                track_number: track_number_from_file_name(&name),
                path,
            });
        }
        // 符号链接/其它特殊文件忽略（不跟随，避免目录环）。
    }
    Ok(())
}

/// 从文件名解析轨道号：取前导 ASCII 数字，其后必须是结尾或分隔符
/// （` ` / `-` / `_`），以兼容 `-F "{track}"`（纯数字）与 cyanrip 默认
/// `"01 - Title.ext"` 两种命名。
///
/// 只去掉**最后一个**扩展名（`rsplit_once('.')`），因此 `1.2.log` / `01.bak.wav`
/// 这类多段名字不会被误当成轨道 1。
pub fn track_number_from_file_name(name: &str) -> Option<u8> {
    let stem = match name.rsplit_once('.') {
        Some((stem, _extension)) => stem,
        None => name,
    };
    let digit_count = stem.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 {
        return None;
    }
    let rest = &stem[digit_count..];
    if let Some(next) = rest.chars().next() {
        if !matches!(next, ' ' | '-' | '_') {
            return None;
        }
    }
    stem[..digit_count].parse::<u8>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 造一个规范的 44 字节头 WAV（`frames` 帧全填充 `fill`）。
    fn wav_bytes(frames: usize, fill: u8) -> Vec<u8> {
        let data_len = frames * BYTES_PER_SECTOR;
        let mut buffer = Vec::with_capacity(44 + data_len);
        buffer.extend_from_slice(b"RIFF");
        buffer.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
        buffer.extend_from_slice(b"WAVE");
        buffer.extend_from_slice(b"fmt ");
        buffer.extend_from_slice(&16u32.to_le_bytes());
        buffer.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buffer.extend_from_slice(&2u16.to_le_bytes()); // stereo
        buffer.extend_from_slice(&44_100u32.to_le_bytes());
        buffer.extend_from_slice(&176_400u32.to_le_bytes());
        buffer.extend_from_slice(&4u16.to_le_bytes()); // block align
        buffer.extend_from_slice(&16u16.to_le_bytes()); // bits
        buffer.extend_from_slice(b"data");
        buffer.extend_from_slice(&(data_len as u32).to_le_bytes());
        buffer.resize(44 + data_len, fill);
        buffer
    }

    /// 造一个 `WAVE_FORMAT_EXTENSIBLE`（40 字节 `fmt `）的规范 WAV。
    fn extensible_wav_bytes(frames: usize, fill: u8) -> Vec<u8> {
        let data_len = frames * BYTES_PER_SECTOR;
        let mut buffer = Vec::with_capacity(68 + data_len);
        buffer.extend_from_slice(b"RIFF");
        buffer.extend_from_slice(&((68 - 8 + data_len) as u32).to_le_bytes());
        buffer.extend_from_slice(b"WAVE");
        buffer.extend_from_slice(b"fmt ");
        buffer.extend_from_slice(&40u32.to_le_bytes());
        buffer.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
        buffer.extend_from_slice(&2u16.to_le_bytes()); // stereo
        buffer.extend_from_slice(&44_100u32.to_le_bytes());
        buffer.extend_from_slice(&176_400u32.to_le_bytes());
        buffer.extend_from_slice(&4u16.to_le_bytes());
        buffer.extend_from_slice(&16u16.to_le_bytes());
        buffer.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        buffer.extend_from_slice(&16u16.to_le_bytes()); // wValidBitsPerSample
        buffer.extend_from_slice(&3u32.to_le_bytes()); // dwChannelMask
        buffer.extend_from_slice(&KSDATAFORMAT_SUBTYPE_PCM);
        buffer.extend_from_slice(b"data");
        buffer.extend_from_slice(&(data_len as u32).to_le_bytes());
        buffer.resize(68 + data_len, fill);
        buffer
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "blushift-cyanrip-output-test-{}-{tag}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    #[test]
    fn extracts_pcm_from_canonical_wav() {
        let wav = wav_bytes(3, 0x7F);
        let pcm = wav_pcm_data(&wav).unwrap();
        assert_eq!(pcm.len(), 3 * BYTES_PER_SECTOR);
        assert!(pcm.iter().all(|byte| *byte == 0x7F));
    }

    #[test]
    fn skips_metadata_list_chunk_before_data() {
        // FFmpeg wav muxer 在有 metadata 时会写 LIST INFO chunk，data 不在第 44 字节。
        let mut wav = Vec::new();
        let pcm = vec![0x11u8; 2 * BYTES_PER_SECTOR];
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(
            &(4 + 8 + 16 + (8 + 10) + (8 + pcm.len() as u32) as u32).to_le_bytes(),
        );
        wav.extend_from_slice(b"WAVE");
        // fmt chunk
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&176_400u32.to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        // 奇数字节 LIST chunk（含 1 字节 padding）
        wav.extend_from_slice(b"LIST");
        wav.extend_from_slice(&9u32.to_le_bytes());
        wav.extend_from_slice(b"INFOhello");
        wav.push(0); // padding
        // data（声明长度为奇数 → 需要 padding，但 PCM 本身是 4 的倍数，用偶数）
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        let extracted = wav_pcm_data(&wav).unwrap();
        assert_eq!(extracted, pcm);

        // 流式文件版同样要跳过 data 之前的 LIST chunk（不能假设 44 字节头）。
        let dir = temp_dir("list-before-data");
        let path = dir.join("1.wav");
        fs::write(&path, &wav).unwrap();
        assert_eq!(wav_pcm_from_file(&path).unwrap(), pcm);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn accepts_ignored_trailing_chunk_and_padding() {
        let mut wav = wav_bytes(1, 0);
        wav.extend_from_slice(b"junk");
        wav.extend_from_slice(&3u32.to_le_bytes());
        wav.extend_from_slice(b"abc");
        wav.push(0); // odd chunk padding
        assert_eq!(wav_pcm_data(&wav).unwrap().len(), BYTES_PER_SECTOR);
    }

    #[test]
    fn rejects_invalid_containers_and_chunks() {
        assert_eq!(wav_pcm_data(&[]), Err(WavError::TruncatedHeader));
        assert_eq!(
            wav_pcm_data(b"RIFF1234WAVE"),
            Err(WavError::MissingFmtChunk)
        );
        assert_eq!(wav_pcm_data(b"RIFX1234WAVE"), Err(WavError::NotRiff));
        assert_eq!(wav_pcm_data(b"RIFF1234AVI "), Err(WavError::NotWave));

        // data 声明长度超过文件实际长度 → 截断错误（不能读越界）。
        let mut truncated = wav_bytes(1, 0);
        truncated.truncate(44 + 100);
        match wav_pcm_data(&truncated) {
            Err(WavError::TruncatedChunk { chunk, .. }) => assert_eq!(chunk, "data"),
            other => panic!("期望 TruncatedChunk，得到 {other:?}"),
        }
    }

    #[test]
    fn rejects_unsupported_audio_format() {
        // 改成 48 kHz
        let mut wav = wav_bytes(1, 0);
        wav[24..28].copy_from_slice(&48_000u32.to_le_bytes());
        assert!(matches!(
            wav_pcm_data(&wav),
            Err(WavError::UnsupportedFormat {
                sample_rate: 48_000,
                ..
            })
        ));

        // 改成单声道
        let mut mono = wav_bytes(1, 0);
        mono[22..24].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            wav_pcm_data(&mono),
            Err(WavError::UnsupportedFormat { channels: 1, .. })
        ));

        // 改成 24-bit
        let mut deep = wav_bytes(1, 0);
        deep[34..36].copy_from_slice(&24u16.to_le_bytes());
        assert!(matches!(
            wav_pcm_data(&deep),
            Err(WavError::UnsupportedFormat {
                bits_per_sample: 24,
                ..
            })
        ));

        // 非 PCM（IEEE float = 3）
        let mut float = wav_bytes(1, 0);
        float[20..22].copy_from_slice(&3u16.to_le_bytes());
        assert!(matches!(
            wav_pcm_data(&float),
            Err(WavError::UnsupportedFormat {
                audio_format: 3,
                ..
            })
        ));
    }

    #[test]
    fn accepts_extensible_pcm_16bit() {
        let wav = extensible_wav_bytes(2, 0x55);
        assert_eq!(
            wav_pcm_data(&wav).unwrap(),
            vec![0x55u8; 2 * BYTES_PER_SECTOR]
        );

        // 流式文件版走同一校验路径。
        let dir = temp_dir("extensible-file");
        let path = dir.join("1.wav");
        fs::write(&path, &wav).unwrap();
        assert_eq!(
            wav_pcm_from_file(&path).unwrap().len(),
            2 * BYTES_PER_SECTOR
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_extensible_with_non_pcm_subformat() {
        // SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        // {00000003-0000-0010-8000-00AA00389B71}：扩展头合法但音频不是 PCM。
        let ieee_float = [
            0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38,
            0x9B, 0x71,
        ];
        let mut wav = extensible_wav_bytes(1, 0);
        wav[44..60].copy_from_slice(&ieee_float); // fmt body 从 20 起，GUID 偏移 24
        match wav_pcm_data(&wav) {
            Err(WavError::UnsupportedSubFormat(guid)) => assert_eq!(guid, ieee_float),
            other => panic!("期望 UnsupportedSubFormat，得到 {other:?}"),
        }
        assert!(
            WavError::UnsupportedSubFormat(ieee_float)
                .to_string()
                .contains("SubFormat")
        );
    }

    #[test]
    fn rejects_truncated_or_invalid_extensible_fmt() {
        // 仅 16 字节 fmt 却声明 0xFFFE：扩展字段缺失。
        let mut short = wav_bytes(1, 0);
        short[20..22].copy_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
        assert_eq!(
            wav_pcm_data(&short),
            Err(WavError::TruncatedExtensibleFmt {
                len: 16,
                cb_size: None,
            })
        );

        // cbSize 声明过小（< 22）。
        let mut tiny_cb = extensible_wav_bytes(1, 0);
        tiny_cb[36..38].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            wav_pcm_data(&tiny_cb),
            Err(WavError::TruncatedExtensibleFmt {
                len: 40,
                cb_size: Some(2),
            })
        );

        // wValidBitsPerSample = 20（容器 16-bit 但有效位非法）。
        let mut valid_bits = extensible_wav_bytes(1, 0);
        valid_bits[38..40].copy_from_slice(&20u16.to_le_bytes());
        assert_eq!(
            wav_pcm_data(&valid_bits),
            Err(WavError::UnsupportedValidBitsPerSample(20))
        );
    }

    #[test]
    fn rejects_trailing_partial_chunk_header() {
        // chunk 头要求 8 字节；末尾残留 1..7 字节必须报错（旧实现静默忽略）。
        for extra in [&b"x"[..], &b"jun"[..], &b"junkjun"[..]] {
            let mut wav = wav_bytes(1, 0);
            wav.extend_from_slice(extra);
            assert_eq!(
                wav_pcm_data(&wav),
                Err(WavError::TruncatedChunkHeader),
                "尾部 {} 字节应报截断",
                extra.len()
            );
        }

        let dir = temp_dir("trailing-partial");
        let path = dir.join("1.wav");
        let mut wav = wav_bytes(1, 0);
        wav.extend_from_slice(b"jun");
        fs::write(&path, &wav).unwrap();
        assert_eq!(
            wav_pcm_from_file(&path),
            Err(WavError::TruncatedChunkHeader)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_non_pcm_multiple_data_length() {
        let mut wav = wav_bytes(1, 0);
        // 把 data 声明/实际都缩成 3 字节（非 4 倍数）
        let data_start = 44;
        wav.truncate(data_start + 3);
        wav[data_start - 4..data_start].copy_from_slice(&3u32.to_le_bytes());
        let riff_size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&riff_size.to_le_bytes());
        assert_eq!(wav_pcm_data(&wav), Err(WavError::OddDataLength(3)));
    }

    #[test]
    fn wav_pcm_from_file_reads_and_reports_io_errors() {
        let dir = temp_dir("read-file");
        let wav_path = dir.join("1.wav");
        let mut wav = wav_bytes(2, 0x22);
        // data 之后追加完整无关键 chunk：流式解析应 seek 跳过。
        wav.extend_from_slice(b"junk");
        wav.extend_from_slice(&3u32.to_le_bytes());
        wav.extend_from_slice(b"abc");
        wav.push(0); // odd chunk padding
        fs::write(&wav_path, &wav).unwrap();
        let pcm = wav_pcm_from_file(&wav_path).unwrap();
        assert_eq!(pcm.len(), 2 * BYTES_PER_SECTOR);
        assert!(pcm.iter().all(|byte| *byte == 0x22));

        // 截断文件（data 声明长度超过实际文件长度）。
        let truncated_path = dir.join("truncated.wav");
        fs::write(&truncated_path, &wav_bytes(1, 0)[..144]).unwrap();
        match wav_pcm_from_file(&truncated_path) {
            Err(WavError::TruncatedChunk { chunk, .. }) => assert_eq!(chunk, "data"),
            other => panic!("期望 TruncatedChunk，得到 {other:?}"),
        }

        let missing = wav_pcm_from_file(&dir.join("nope.wav")).unwrap_err();
        assert!(matches!(missing, WavError::Io(_)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_track_numbers_from_file_names() {
        assert_eq!(track_number_from_file_name("1.wav"), Some(1));
        assert_eq!(track_number_from_file_name("00.wav"), Some(0));
        assert_eq!(track_number_from_file_name("12"), Some(12));
        assert_eq!(
            track_number_from_file_name("07 - Unknown track.flac"),
            Some(7)
        );
        assert_eq!(track_number_from_file_name("3_HTOA.cue"), Some(3));
        assert_eq!(track_number_from_file_name("cyanrip.log"), None);
        assert_eq!(track_number_from_file_name("album [FLAC].log"), None);
        assert_eq!(track_number_from_file_name("999.wav"), None); // 超出 u8
        assert_eq!(track_number_from_file_name("1a.wav"), None);
        // 多段文件名只去掉最后一个扩展名，不能把 "1" 误当轨道号。
        assert_eq!(track_number_from_file_name("1.2.log"), None);
        assert_eq!(track_number_from_file_name("01.bak.wav"), None);
        assert_eq!(track_number_from_file_name(".wav"), None);
        assert_eq!(track_number_from_file_name(""), None);
    }

    #[test]
    fn discovers_products_recursively_sorted_by_kind_and_track() {
        let dir = temp_dir("discover");
        let pcm_dir = dir.join("pcm");
        fs::create_dir_all(&pcm_dir).unwrap();
        fs::write(pcm_dir.join("10.wav"), b"x").unwrap();
        fs::write(pcm_dir.join("2.wav"), b"x").unwrap();
        fs::write(pcm_dir.join("1.wav"), b"x").unwrap();
        fs::write(pcm_dir.join("00.wav"), b"x").unwrap();
        fs::write(pcm_dir.join("cyanrip.cue"), b"CUE").unwrap();
        fs::write(pcm_dir.join("cyanrip.log"), b"LOG").unwrap();
        fs::write(dir.join("note.txt"), b"whatever").unwrap();
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::write(dir.join("nested").join("1.flac"), b"fLaC").unwrap();

        let products = discover_products(&dir).unwrap();
        let wav_tracks: Vec<_> = products
            .iter()
            .filter(|product| product.kind == ProductKind::Wav)
            .map(|product| product.track_number)
            .collect();
        assert_eq!(wav_tracks, vec![Some(0), Some(1), Some(2), Some(10)]);
        assert!(
            products
                .iter()
                .any(|product| product.kind == ProductKind::Cue && product.track_number.is_none())
        );
        assert!(
            products
                .iter()
                .any(|product| product.kind == ProductKind::Log)
        );
        assert!(
            products
                .iter()
                .any(|product| product.kind == ProductKind::Flac)
        );
        assert!(products.iter().any(
            |product| product.kind == ProductKind::Other && product.path.ends_with("note.txt")
        ));

        // 排序稳定：WAV 在前，其次 FLAC/CUE/LOG/OTHER。
        let kinds: Vec<_> = products.iter().map(|product| product.kind).collect();
        let mut sorted = kinds.clone();
        sorted.sort_by_key(|kind| kind.order());
        assert_eq!(kinds, sorted);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_products_reports_missing_root() {
        let dir = temp_dir("missing");
        let missing = dir.join("does-not-exist");
        assert!(discover_products(&missing).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn product_kind_labels_and_extensions() {
        assert_eq!(ProductKind::from_extension("WAV"), ProductKind::Wav);
        assert_eq!(ProductKind::from_extension("flac"), ProductKind::Flac);
        assert_eq!(ProductKind::from_extension("cue"), ProductKind::Cue);
        assert_eq!(ProductKind::from_extension("LOG"), ProductKind::Log);
        assert_eq!(ProductKind::from_extension("bin"), ProductKind::Data);
        assert_eq!(ProductKind::from_extension("txt"), ProductKind::Other);
        assert_eq!(ProductKind::Wav.label(), "WAV");
    }

    #[test]
    fn wav_error_display_is_stable() {
        assert!(WavError::NotRiff.to_string().contains("RIFF"));
        assert!(WavError::MissingDataChunk.to_string().contains("data"));
        assert!(WavError::OddDataLength(3).to_string().contains('3'));
        assert!(WavError::TruncatedChunkHeader.to_string().contains("截断"));
        assert!(
            WavError::UnsupportedValidBitsPerSample(24)
                .to_string()
                .contains("24")
        );
        assert!(
            WavError::TruncatedExtensibleFmt {
                len: 16,
                cb_size: None
            }
            .to_string()
            .contains("40")
        );
        let _: &dyn Error = &WavError::NotWave;
    }
}
