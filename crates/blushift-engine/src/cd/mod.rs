//! CD 音频抓轨子系统。
//!
//! 流水线：TOC → DiscID（AR/MB/CDDB）→ Drive Offsets 匹配 → paranoid 读取（后端）→
//! 每轨 AR CRC → AR 在线校验 → MusicBrainz/CAA → FLAC/CUE/Log（单次读盘，内存/整轨切分）→
//! CTDB verify（二期）→ CTDB repair（R99 实验性；后端默认不执行、仅显式请求才运行，
//! UI R104 起默认开启；CUETools GPL 移植见 [`repair`]）。
//!
//! 硬性规则：
//! - **单次读盘**：无论「整轨 FLAC+CUE」「分轨 FLAC」如何勾选，物理光盘只读一次；
//!   分轨从同一次抓取的整轨 PCM 切分，禁止二次读盘。
//! - **HTOA 判定**：Track 01 Index 00 长度 > 150 扇区（2 秒）且含非静音 PCM 才认定为 HTOA；
//!   标准 2 秒静音 pre-gap 不得误判。HTOA 不参与 AR；分轨导出时单独输出 `00 - HTOA.flac`，
//!   保证 Track 01 起始与 AR 对齐。
//! - 整轨 FLAC 同时内嵌 CUE（FLAC CUESHEET metadata block）与封面（PICTURE block），
//!   并保留外部 .cue 兼容播放器。
//!
//! 模块划分（全部为纯离线协议层，可在无光驱环境 `cargo test --lib` 下验证）：
//! - [`toc`]     TOC 模型（帧/LBA/INDEX 00/01、轨长、HTOA 阈值候选、MSF 工具）
//! - [`ids`]     AccurateRip disc id v1/v2、CDDB/FreeDB ID、MusicBrainz DiscID
//! - [`crc`]     AR v1/v2 每轨 CRC（+450 帧偏移检测 CRC）、EAC CRC32、CTDB CRC32
//! - [`offsets`] 官方 DriveOffsets.bin 解析、型号规范化匹配（取提交数最高）
//! - [`offset_search`] R102：读偏移检测（fre:ac/CUETools/whipper/cyanrip 算法移植）——
//!   合成/整轨 PCM 的 frame450 窗口扫描、O(1) 前缀和 CRC/CRC450、候选交集与
//!   DriveOffsets tie-break、`|offset|>587` 警告、偏移 0 对齐复核；纯离线，不读盘
//! - [`cue`]     CUE 生成（整轨/分轨、HTOA 真实判定、gap 策略、UTF-8 无 BOM）
//! - [`log`]     EAC 风格文本 log + SHA-256 自校验 + JSON sidecar
//! - [`backend`] `RippingBackend` 抽象（接口 + 错误/进度类型）
//! - [`cyanrip`] 一期后端实现：cyanrip 外部进程（命令构造/进度/取消/错误映射/
//!   `-o flac` 产物 + bundled flac.exe 解码回 WAV/PCM 回读；R83 真机修复）
//! - [`cyanrip_parse`] cyanrip stdout 行解析（进度/诊断/pre-emphasis，fixture 单测）
//! - [`cyanrip_output`] cyanrip 解码产物解析（RIFF/WAVE PCM 提取 + 文件发现）
//! - [`probe_win32`] R53：免管理员 Win32 `IOCTL_CDROM_READ_TOC_EX`（Format 0/2/5）
//!   + `StorageDeviceProperty` 光驱身份探测（asInvoker；单测全部 Mock，不开真实设备）
//! - [`encoder`] R53：Xiph `flac.exe` 编码器（stdin raw PCM、整轨 CUESHEET/PICTURE/
//!   `--verify`、分轨 2–4 并发、HTOA 独立文件、取消/清理；单测只跑 fake runner）
//! - [`pipeline`] R55：命令层编排（探测→单次读盘→HTOA→FLAC→AR/CTDB→CUE/log/产物；
//!   fake backend/encoder/online 全离线单测）
//! - [`job_guard`] R55：Windows Job Object 兜底（cyanrip/flac 子进程宿主崩溃时回收）
//! - [`calibrate`] R94：读偏移校准向导（实验性）——AccurateRip 参考盘半自动校准
//!   （偏移 0 读 1–2 轨 → Frame450CRC 搜索 → 唯一候选 → 整轨 v1/v2 复核 → 用户确认
//!   后写 `<Blushift>/cd-offset-calibration.json`；不自动应用；纯离线可测）
//! - [`eac_reference`] R113：EAC 911 参考盘**离线**读偏移校准（实验性）——CDDB DiscID
//!   查表 + LBA `0x1B1F3` 起 40 扇区窗口的 32 B PCM 指纹扫描 → `offset = pair − 零点`
//!   （默认 11079，可配置）；cyanrip 只读参考段所在音轨（无 SPTI/READ CD），
//!   作为 R94 的离线互补/交叉验证；约与已知偏移一致才 verified，否则 tentative；
//!   不自动应用、纯离线可测
//! - [`repair`] R99/R104：实验性 CTDB parity 云端纠错（GF(2^16) RS 解码/修复流程；
//!   移植自 CUETools GPL-2.0-or-later，上游版权见文件头；后端默认不执行、仅显式请求才运行，
//!   UI 默认开启；成功时最终 FLAC/CUE/log 由修复后 PCM 重编码）
//!
//! 外部参考实现包括 cyanrip、whipper、libdiscid 和 CUETools。具体归属见模块说明与 NOTICE。
//!
//! 说明：协议层先于命令层/UI 接入，部分 API 目前只有测试与后续编排模块使用，
//! 因此在模块入口统一允许 `dead_code`，避免 `cargo check` 噪声。

#![allow(dead_code)]

pub mod backend;
pub mod calibrate;
pub mod crc;
pub mod cue;
pub mod cyanrip;
pub mod cyanrip_output;
pub mod cyanrip_parse;
pub mod eac_reference;
pub mod encoder;
pub mod ids;
pub mod job_guard;
pub mod log;
pub mod offset_search;
pub mod offsets;
pub mod online;
pub mod pipeline;
pub mod probe_win32;
pub mod repair;
pub mod toc;

/// R44：真实 CD 抓轨数据夹具验证（XLD FLAC+CUE+LOG）。仅测试编译，全部
/// `#[ignore]` + env 门禁（`BLUSHIFT_CD_FIXTURE_DIR` / `BLUSHIFT_ONLINE_TEST`），
/// 默认 `cargo test --lib` 离线不跑、不联网。
#[cfg(test)]
mod real_fixture;

/// R57：CD 镜像验收（真实 XLD 抓轨数据 → 官方 flac 解码 PCM → 生产
/// `XiphFlacEncoder` 生成整轨/分轨 FLAC + CUE/log 产物 → 官方 flac/metaflac
/// 逐 block 断言）。仅测试编译，全部 `#[ignore]` + env 门禁
/// （`BLUSHIFT_CD_ACCEPTANCE_DIR` / `BLUSHIFT_CD_ACCEPTANCE_SRC`），
/// 默认 `cargo test --lib` 离线不跑、不联网。
#[cfg(test)]
mod acceptance;

/// 一次抓轨的会话配置。
///
/// [`Default`] 的归档默认值：输出整轨 FLAC + 外部 CUE、保留真实
/// HTOA、不额外导出分轨（分轨是可选附加，仍从同一次读盘的 PCM 切分）。
#[derive(Debug, Clone)]
pub struct RipOptions {
    /// 输出整轨 FLAC + 外部 CUE（归档）。
    pub whole_image: bool,
    /// 另导出分轨 FLAC（从同一份 PCM 切分，不二次读盘）。
    pub split_tracks: bool,
    /// 若存在真实 HTOA（判定规则见模块文档），是否单独输出 `00 - HTOA.flac`。
    pub keep_htoa: bool,
    /// 读取偏移覆盖（None = 自动按 DriveOffsets 匹配）。
    pub read_offset_override: Option<i32>,
}

impl Default for RipOptions {
    fn default() -> Self {
        Self {
            whole_image: true,
            split_tracks: false,
            keep_htoa: true,
            read_offset_override: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_rip_options_archive_the_whole_image() {
        let options = RipOptions::default();
        assert!(options.whole_image, "默认应输出整轨镜像");
        assert!(!options.split_tracks, "默认不额外导出分轨");
        assert!(options.keep_htoa, "真实 HTOA 默认保留");
        assert_eq!(options.read_offset_override, None);
    }
}
