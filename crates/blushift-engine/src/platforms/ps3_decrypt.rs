//! 依据 `docs/PS3-SUPPORT.md` 的公开模型：
//! - 扇区 0 的加密区域表给出「未加密区间」（交替加密/未加密）；
//! - 每个加密扇区独立 AES-128-CBC、无 padding，IV = 扇区号（128 位大端）；
//!
//! 实现边界：
//! - 失败/取消会删除未完成的 `.part`（不会留下可被误用的半成品）；
//! - 校验区分卷读取、SFO 身份和 EBOOT 文件头错误；单凭文件系统失败不判断密钥；
//! - 不处理 SELF/EBOOT 解包（EBOOT 仍是加密容器）。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::Serialize;

use super::crypto::{DiscKey, KeySourceFormat, SectorCipher};
use super::ps3::{PS3_SECTOR_SIZE, parse_disc_header, parse_encryption_map};
use super::ps3_image::GameImage;

/// 解密分块大小（扇区数；2048 扇区 = 4 MiB，便于进度/取消而不占大内存）。
const CHUNK_SECTORS: u64 = 2048;

/// 解密错误（所有变体都映射为稳定 `[CODE] 中文说明`，不含密钥内容）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecryptError {
    /// 输入/输出路径非法（不存在/相对路径/同名/已存在）。
    InvalidInput(String),
    /// 只读文件 IO 失败。
    Io(String),
    /// 不是 PS3 零售 ISO（盘头魔数缺失）。
    NotPs3(String),
    /// ISO 未发现任何加密区间（可能已解密）。
    Unencrypted,
    /// 解密后卷或游戏文件校验失败。
    Verify(String),
    /// 用户取消。
    Cancelled,
}

impl DecryptError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "PS3_DECRYPT_INVALID_INPUT",
            Self::Io(_) => "PS3_DECRYPT_IO",
            Self::NotPs3(_) => "PS3_PROBE_NOT_PS3",
            Self::Unencrypted => "PS3_DECRYPT_UNENCRYPTED",
            Self::Verify(_) => "PS3_DECRYPT_VERIFY_FAILED",
            Self::Cancelled => "PS3_DECRYPT_CANCELLED",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::InvalidInput(message) => message.clone(),
            Self::Io(message) => message.clone(),
            Self::NotPs3(message) => message.clone(),
            Self::Unencrypted => {
                "扇区 0 加密区域表未声明任何加密区间：该 ISO 可能已解密，或不是零售 PS3 盘镜像。"
                    .to_string()
            }
            Self::Verify(message) => message.clone(),
            Self::Cancelled => "已取消；未完成产物已删除（可重新开始）。".to_string(),
        }
    }

    pub fn to_user_message(&self) -> String {
        format!("[{}] {}", self.code(), self.message())
    }
}

impl std::fmt::Display for DecryptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.to_user_message())
    }
}

impl std::error::Error for DecryptError {}

/// 解密后校验结果（ISO9660 路径的 udf_mounted 为 false）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecryptVerification {
    /// 解密后的扇区 1 仍命中 `PlayStation3` 盘头。
    pub header_ok: bool,
    /// UDF 卷可挂载。
    pub udf_mounted: bool,
    /// 找到 `PS3_GAME/PARAM.SFO`。
    pub param_sfo_found: bool,
    /// 已通过 SFO 结构、身份和 EBOOT 头校验。
    pub sfo_magic_ok: bool,
}

/// 解密进度（命令层转成 Tauri 事件；不含路径/密钥）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecryptProgress {
    pub processed_bytes: u64,
    pub total_bytes: u64,
}

/// 解密结果（UI 展示；**不含密钥/密钥路径**）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecryptReport {
    pub input_path: String,
    pub output_path: String,
    /// 密钥格式（`raw16` / `hex32`；不包含密钥内容）。
    pub key_format: String,
    pub title_id: Option<String>,
    pub total_sectors: u64,
    pub encrypted_sectors: u64,
    pub decrypted_bytes: u64,
    pub copied_unencrypted_bytes: u64,
    /// 加密区域表最后一个边界之后、按未加密原样复制的扇区数（通常为 0）。
    pub trailing_sectors_copied: u64,
    pub verification: DecryptVerification,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

/// 临时产物路径：`<output>.part`。
pub fn part_path_for(output: &Path) -> PathBuf {
    let mut name = output
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    output.with_file_name(name)
}

/// 按扇区 0 加密区域表解密 PS3 ISO（流式/分块/可取消）。
///
/// - `cancel` 由命令层在 `ps3_task_cancel` 中置位；每 4 MiB 检查一次；
/// - `progress` 每个分块回调一次（命令层再做节流）；
/// - `verify_udf=true` 时校验 UDF 或 ISO9660 中的 SFO 和 EBOOT。
#[allow(clippy::too_many_arguments)]
pub fn decrypt_iso(
    input: &Path,
    output: &Path,
    key: &DiscKey,
    verify_udf: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(DecryptProgress),
) -> Result<DecryptReport, DecryptError> {
    let started = Instant::now();
    let mut warnings: Vec<String> = Vec::new();

    let input_metadata = std::fs::metadata(input).map_err(|error| {
        DecryptError::InvalidInput(format!(
            "输入 ISO 不存在或不可访问（{}）：{error}",
            input.display()
        ))
    })?;
    if !input_metadata.is_file() {
        return Err(DecryptError::InvalidInput(
            "输入路径不是普通文件（需要 PS3 raw ISO）".to_string(),
        ));
    }
    let input_len = input_metadata.len();
    if input_len < 2 * u64::from(PS3_SECTOR_SIZE) {
        return Err(DecryptError::InvalidInput(
            "输入文件不足 2 个 2048 字节扇区，无法读取 PS3 盘头".to_string(),
        ));
    }
    if input_len % u64::from(PS3_SECTOR_SIZE) != 0 {
        return Err(DecryptError::InvalidInput(format!(
            "输入文件大小 {input_len} 字节不是 2048 的整数倍：不是 PS3 raw ISO 扇区布局"
        )));
    }
    if output.exists() {
        return Err(DecryptError::InvalidInput(format!(
            "输出文件已存在，拒绝覆盖（{}）",
            output.display()
        )));
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            return Err(DecryptError::InvalidInput(format!(
                "输出目录不存在（{}）；请先选择已存在的目录",
                parent.display()
            )));
        }
    }
    let part = part_path_for(output);
    if part.exists() {
        // 上次异常退出留下的半成品：不自动覆盖，交给用户确认/清理。
        return Err(DecryptError::InvalidInput(format!(
            "发现未完成的半成品（{}）；请先删除或改名后重试",
            part.display()
        )));
    }

    let total_sectors = input_len / u64::from(PS3_SECTOR_SIZE);
    let mut input_file = File::open(input)
        .map_err(|error| DecryptError::Io(format!("打开输入 ISO 失败：{error}")))?;
    let mut prefix = vec![0u8; 4096];
    input_file
        .read_exact(&mut prefix)
        .map_err(|error| DecryptError::Io(format!("读取输入 ISO 盘头失败：{error}")))?;
    let header = parse_disc_header(&prefix).map_err(|error| {
        DecryptError::NotPs3(format!(
            "未识别为 PS3 零售 ISO：{}。可能不是 PS3 游戏盘镜像。",
            error.message()
        ))
    })?;
    let map = parse_encryption_map(&prefix[..PS3_SECTOR_SIZE as usize], Some(total_sectors))
        .map_err(|error| {
            DecryptError::InvalidInput(format!(
                "扇区 0 加密区域表解析失败：{}（无法安全解密）",
                error.message()
            ))
        })?;
    // 前缀读取后必须回到文件开头，分块循环从扇区 0 开始读取。
    input_file
        .seek(SeekFrom::Start(0))
        .map_err(|error| DecryptError::Io(format!("输入 ISO 定位失败：{error}")))?;
    let encrypted_regions: Vec<(u64, u64)> = map
        .regions
        .iter()
        .filter(|region| region.encrypted)
        .map(|region| (region.start, region.end))
        .collect();
    let encrypted_sectors: u64 = encrypted_regions
        .iter()
        .map(|(start, end)| end.saturating_sub(*start))
        .sum();
    if encrypted_regions.is_empty() {
        return Err(DecryptError::Unencrypted);
    }
    let last_boundary = map
        .regions
        .last()
        .map(|region| region.end)
        .unwrap_or(total_sectors)
        .min(total_sectors);
    let trailing_sectors_copied = total_sectors.saturating_sub(last_boundary);
    if trailing_sectors_copied > 0 {
        warnings.push(format!(
            "加密区域表最后一个边界之后还有 {trailing_sectors_copied} 个扇区：按未加密原样复制\
             （不猜测其加密状态）。"
        ));
    }

    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|error| DecryptError::Io(format!("创建临时输出失败：{error}")))?;
    let cipher = SectorCipher::new(key);
    let total_bytes = input_len;
    let mut buffer = vec![0u8; CHUNK_SECTORS as usize * PS3_SECTOR_SIZE as usize];
    let mut sector_index: u64 = 0;
    let mut decrypted_sectors: u64 = 0;
    let mut processed_bytes: u64 = 0;
    let mut region_index = 0usize;

    let outcome = (|| -> Result<(), DecryptError> {
        while sector_index < total_sectors {
            if cancel.load(Ordering::Relaxed) {
                return Err(DecryptError::Cancelled);
            }
            let sectors_in_chunk = CHUNK_SECTORS.min(total_sectors - sector_index);
            let chunk_bytes = (sectors_in_chunk * u64::from(PS3_SECTOR_SIZE)) as usize;
            input_file
                .read_exact(&mut buffer[..chunk_bytes])
                .map_err(|error| DecryptError::Io(format!("读取输入 ISO 失败：{error}")))?;
            for sector in buffer[..chunk_bytes].chunks_exact_mut(PS3_SECTOR_SIZE as usize) {
                while region_index < encrypted_regions.len()
                    && sector_index >= encrypted_regions[region_index].1
                {
                    region_index += 1;
                }
                if let Some((start, end)) = encrypted_regions.get(region_index).copied() {
                    if sector_index >= start && sector_index < end {
                        cipher
                            .decrypt_sector(sector_index, sector)
                            .map_err(|error| DecryptError::Io(error.message()))?;
                        decrypted_sectors += 1;
                    }
                }
                sector_index += 1;
            }
            writer
                .write_all(&buffer[..chunk_bytes])
                .map_err(|error| DecryptError::Io(format!("写入临时输出失败：{error}")))?;
            processed_bytes += chunk_bytes as u64;
            progress(DecryptProgress {
                processed_bytes,
                total_bytes,
            });
        }
        writer
            .flush()
            .map_err(|error| DecryptError::Io(format!("刷新临时输出失败：{error}")))?;
        Ok(())
    })();

    if let Err(error) = outcome {
        drop(writer);
        let _ = std::fs::remove_file(&part);
        return Err(error);
    }
    drop(writer);

    let verified = verify_output(&part, verify_udf, cancel);
    let verification = verified.inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })?;
    if !verify_udf {
        warnings.push("仅检查了盘头，未验证游戏文件和解密结果。".into());
    } else if !verification.udf_mounted {
        warnings.push("通过 ISO9660 校验 PARAM.SFO 和 EBOOT.BIN（未使用 UDF）。".into());
    }

    std::fs::hard_link(&part, output).map_err(|error| {
        let _ = std::fs::remove_file(&part);
        DecryptError::Io(format!("保存解密 ISO 失败（不覆盖已有文件）：{error}"))
    })?;
    if let Err(error) = std::fs::remove_file(&part) {
        warnings.push(format!(
            "解密镜像已保存，但未能移除 .part 临时链接：{error}"
        ));
    }

    Ok(DecryptReport {
        input_path: input.display().to_string(),
        output_path: output.display().to_string(),
        key_format: KeySourceFormat::label_zh(key.source_format()).to_string(),
        title_id: header.title_id,
        total_sectors,
        encrypted_sectors,
        decrypted_bytes: decrypted_sectors * u64::from(PS3_SECTOR_SIZE),
        copied_unencrypted_bytes: (total_sectors.saturating_sub(decrypted_sectors))
            * u64::from(PS3_SECTOR_SIZE),
        trailing_sectors_copied,
        verification,
        warnings,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn verify_output(
    path: &Path,
    verify_files: bool,
    cancel: &AtomicBool,
) -> Result<DecryptVerification, DecryptError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(DecryptError::Cancelled);
    }
    let udf_mounted = if verify_files {
        GameImage::verified(path)
            .map_err(|detail| DecryptError::Verify(format!("解密后校验失败：{detail}")))?
            .is_udf()
    } else {
        let mut prefix = [0; super::ps3::ISO_PROBE_BYTES];
        File::open(path)
            .and_then(|mut file| file.read_exact(&mut prefix))
            .map_err(|error| DecryptError::Io(format!("校验时读取盘头失败：{error}")))?;
        parse_disc_header(&prefix)
            .map_err(|error| DecryptError::Verify(format!("解密后盘头无效：{error}")))?;
        false
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(DecryptError::Cancelled);
    }
    Ok(DecryptVerification {
        header_ok: true,
        udf_mounted,
        param_sfo_found: verify_files,
        sfo_magic_ok: verify_files,
    })
}

pub fn validate_decrypted_iso(path: &Path) -> Result<String, String> {
    let image = GameImage::verified(path)?;
    let format = if image.is_udf() { "UDF" } else { "ISO9660" };
    Ok(format!(
        "{format}：PS3_GAME/PARAM.SFO 和 USRDIR/EBOOT.BIN 校验通过"
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试（合成 AES key + 合成 UDF ISO；不提交任何真实密钥/光盘数据）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platforms::test_fixtures::build_synthetic_ps3_udf_iso;
    use crate::platforms::test_support::TempDir;

    fn write_key(temp: &TempDir, name: &str, bytes: &[u8; 16]) -> PathBuf {
        let path = temp.path().join(name);
        std::fs::write(&path, bytes).expect("写入合成密钥文件");
        path
    }

    #[test]
    fn decrypt_synthetic_ps3_iso_and_verify_param_sfo() {
        let fixture = build_synthetic_ps3_udf_iso();
        let temp = TempDir::new("ps3-decrypt-ok");
        let input = temp.path().join("game.iso");
        std::fs::write(&input, &fixture.image).expect("写入合成 ISO");
        let key_path = write_key(&temp, "disc.dkey", &fixture.key);
        let key = crate::platforms::crypto::load_disc_key(&key_path).expect("合成密钥应可解析");
        let output = temp.path().join("game.dec.iso");
        let cancel = AtomicBool::new(false);
        let progress_calls = std::cell::Cell::new(0u32);
        let mut progress =
            |_progress: DecryptProgress| progress_calls.set(progress_calls.get() + 1);
        let report = decrypt_iso(&input, &output, &key, true, &cancel, &mut progress)
            .expect("正确密钥应解密并通过 PARAM.SFO 校验");
        assert_eq!(std::fs::read(&output).expect("读取解密产物"), fixture.plain);
        assert!(progress_calls.get() > 0, "应有进度回调");
        assert_eq!(report.title_id.as_deref(), Some("BCES-01584"));
        assert!(report.encrypted_sectors > 0);
        assert_eq!(report.decrypted_bytes, report.encrypted_sectors * 2048);
        assert!(report.verification.header_ok);
        assert!(report.verification.udf_mounted);
        assert!(report.verification.param_sfo_found);
        assert!(report.verification.sfo_magic_ok);
        assert!(!part_path_for(&output).exists(), "成功后不应残留 .part");
    }

    #[test]
    fn wrong_key_fails_verification_and_removes_products() {
        let fixture = build_synthetic_ps3_udf_iso();
        let temp = TempDir::new("ps3-decrypt-wrong-key");
        let input = temp.path().join("game.iso");
        std::fs::write(&input, &fixture.image).expect("写入合成 ISO");
        // 故意用另一把合成 key（不是 fixture 的 key）。
        let key_path = write_key(&temp, "wrong.dkey", &[0x00u8; 16]);
        let key = crate::platforms::crypto::load_disc_key(&key_path).expect("合成密钥应可解析");
        let output = temp.path().join("game.dec.iso");
        let cancel = AtomicBool::new(false);
        let mut progress = |_progress: DecryptProgress| {};
        let error = decrypt_iso(&input, &output, &key, true, &cancel, &mut progress)
            .expect_err("错误密钥必须在校验阶段失败");
        assert_eq!(error.code(), "PS3_DECRYPT_VERIFY_FAILED");
        assert!(!output.exists(), "校验失败不得留下成品");
        assert!(!part_path_for(&output).exists(), "校验失败应清理半成品");
        assert!(!error.message().contains("00000000"));
    }

    #[test]
    fn cancel_stops_decryption_and_removes_part() {
        let fixture = build_synthetic_ps3_udf_iso();
        let temp = TempDir::new("ps3-decrypt-cancel");
        let input = temp.path().join("game.iso");
        std::fs::write(&input, &fixture.image).expect("写入合成 ISO");
        let key_path = write_key(&temp, "disc.dkey", &fixture.key);
        let key = crate::platforms::crypto::load_disc_key(&key_path).expect("合成密钥应可解析");
        let output = temp.path().join("game.dec.iso");
        let cancel = AtomicBool::new(true);
        let mut progress = |_progress: DecryptProgress| {};
        let error = decrypt_iso(&input, &output, &key, true, &cancel, &mut progress)
            .expect_err("取消应返回错误");
        assert_eq!(error.code(), "PS3_DECRYPT_CANCELLED");
        assert!(!output.exists());
        assert!(!part_path_for(&output).exists());
    }

    #[test]
    fn unencrypted_or_non_ps3_inputs_are_rejected_with_clear_codes() {
        let temp = TempDir::new("ps3-decrypt-invalid");
        let unencrypted = temp.path().join("plain.iso");
        let mut image = vec![0u8; 8 * 2048];
        image[..4].copy_from_slice(&1u32.to_be_bytes());
        image[12..16].copy_from_slice(&7u32.to_be_bytes());
        image[0x800..0x80C].copy_from_slice(b"PlayStation3");
        std::fs::write(&unencrypted, &image).expect("写入未加密合成镜像");
        let key_path = write_key(&temp, "disc.dkey", &[0x11u8; 16]);
        let key = crate::platforms::crypto::load_disc_key(&key_path).expect("合成密钥应可解析");
        let cancel = AtomicBool::new(false);
        let mut progress = |_progress: DecryptProgress| {};
        let output = temp.path().join("plain.dec.iso");
        let error = decrypt_iso(&unencrypted, &output, &key, true, &cancel, &mut progress)
            .expect_err("无加密区间必须拒绝");
        assert_eq!(error.code(), "PS3_DECRYPT_UNENCRYPTED");

        let not_ps3 = temp.path().join("random.iso");
        std::fs::write(&not_ps3, vec![0u8; 8 * 2048]).expect("写入非 PS3 合成镜像");
        let error = decrypt_iso(&not_ps3, &output, &key, true, &cancel, &mut progress)
            .expect_err("非 PS3 必须拒绝");
        assert_eq!(error.code(), "PS3_PROBE_NOT_PS3");
    }

    #[test]
    fn existing_output_and_bad_input_paths_are_rejected_before_writing() {
        let fixture = build_synthetic_ps3_udf_iso();
        let temp = TempDir::new("ps3-decrypt-output-exists");
        let input = temp.path().join("game.iso");
        std::fs::write(&input, &fixture.image).expect("写入合成 ISO");
        let key_path = write_key(&temp, "disc.dkey", &fixture.key);
        let key = crate::platforms::crypto::load_disc_key(&key_path).expect("合成密钥应可解析");
        let output = temp.path().join("game.dec.iso");
        std::fs::write(&output, b"existing").expect("预置已存在输出");
        let cancel = AtomicBool::new(false);
        let mut progress = |_progress: DecryptProgress| {};
        let error = decrypt_iso(&input, &output, &key, true, &cancel, &mut progress)
            .expect_err("输出已存在必须拒绝");
        assert_eq!(error.code(), "PS3_DECRYPT_INVALID_INPUT");
        assert_eq!(
            std::fs::read(&output).expect("既有文件应保持不变"),
            b"existing"
        );

        let missing = temp.path().join("missing.iso");
        let error = decrypt_iso(&missing, &output, &key, true, &cancel, &mut progress)
            .expect_err("输入不存在必须拒绝");
        assert_eq!(error.code(), "PS3_DECRYPT_INVALID_INPUT");
    }
}
