//! - **只实现解密**：不实现加密命令行/密文伪造；AES 分组用 RustCrypto `aes`（纯 Rust，
//!   MIT/Apache-2.0）；CBC 链按 `docs/PS3-SUPPORT.md` 的「每扇区独立、IV=扇区号
//!   大端 16 字节、无 padding」实现。
//! - 解析/解密失败只返回稳定错误码，不泄露密钥字节；[`DiscKey`] 在 Drop 时尽力清零。

use std::fmt;
use std::path::Path;

use aes::cipher::{Array, BlockCipherDecrypt, KeyInit};
use aes::{Aes128, Block};

/// PS3 BD 逻辑扇区大小（与 `ps3::PS3_SECTOR_SIZE` 一致；解密按整扇区进行）。
pub const SECTOR_BYTES: usize = 2048;

/// dkey 文件大小上限（防止把大文件误当密钥读入；16/32 字节足够）。
pub const MAX_DKEY_FILE_BYTES: u64 = 4096;

/// - `Drop` 时清零内存（尽力而为；Rust 不保证编译器不复制栈上临时值）。
pub struct DiscKey {
    bytes: [u8; 16],
    source_format: KeySourceFormat,
}

/// 密钥文件格式（仅用于 UI 展示「按哪种格式解析成功」，不含任何密钥内容）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySourceFormat {
    /// 16 字节二进制原始 dkey。
    Raw16,
    /// 32 个十六进制字符（可带 ASCII 空白/换行）。
    Hex32,
}

impl KeySourceFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Raw16 => "raw16",
            Self::Hex32 => "hex32",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Raw16 => "16 字节原始 .dkey",
            Self::Hex32 => "32 位十六进制文本 dkey",
        }
    }
}

impl DiscKey {
    pub(super) fn from_raw(bytes: [u8; 16]) -> Self {
        Self {
            bytes,
            source_format: KeySourceFormat::Raw16,
        }
    }

    /// 16 字节 AES 密钥（仅供本模块与 [`SectorCipher`] 使用）。
    fn as_bytes(&self) -> &[u8; 16] {
        &self.bytes
    }

    pub fn source_format(&self) -> KeySourceFormat {
        self.source_format
    }
}

impl fmt::Debug for DiscKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 绝不输出密钥字节。
        write!(
            formatter,
            "DiscKey(<redacted>, {})",
            self.source_format.as_str()
        )
    }
}

impl Drop for DiscKey {
    fn drop(&mut self) {
        self.bytes.fill(0);
    }
}

/// dkey 文件解析错误（错误文本不含文件内容；只含长度/格式信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyFileError {
    /// 文件不存在/不可读/不是普通文件。
    Unreadable(String),
    /// 空文件。
    Empty,
    /// 文件超过上限（字节数）。
    TooLarge(u64),
    /// 长度不是 16（原始）或 32（hex）字节。
    InvalidLength(usize),
    /// 长度为 32 但含非十六进制字符。
    InvalidHex,
}

impl KeyFileError {
    /// 稳定错误码（UI 可直接展示）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unreadable(_) => "PS3_DKEY_UNREADABLE",
            Self::Empty | Self::TooLarge(_) | Self::InvalidLength(_) | Self::InvalidHex => {
                "PS3_DKEY_INVALID"
            }
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Unreadable(error) => {
                format!("无法读取指定的本地密钥文件：{error}")
            }
            Self::Empty => "密钥文件为空。".to_string(),
            Self::TooLarge(bytes) => format!(
                "密钥文件过大（{bytes} 字节；仅接受 16 字节原始 dkey 或 32 个十六进制字符）。"
            ),
            Self::InvalidLength(bytes) => format!(
                "密钥文件长度非法（{bytes} 字节）：只接受 16 字节原始 dkey 或 32 个十六进制字符文本。"
            ),
            Self::InvalidHex => "密钥文件是 32 字节文本，但含非十六进制字符。".to_string(),
        }
    }

    pub fn to_user_message(&self) -> String {
        format!("[{}] {}", self.code(), self.message())
    }
}

impl fmt::Display for KeyFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.to_user_message())
    }
}

impl std::error::Error for KeyFileError {}

/// 读取并校验用户自备 dkey 文件。
///
/// 支持两种格式：
/// 1. 恰好 16 字节二进制（原始 dkey）；
/// 2. 32 个十六进制字符（可含首尾 ASCII 空白/换行）→ 16 字节。
///
/// 其它长度/字符一律拒绝；错误信息只报告长度/格式，不泄露内容。
pub fn load_disc_key(path: &Path) -> Result<DiscKey, KeyFileError> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| KeyFileError::Unreadable(format!("读取文件元数据失败：{error}")))?;
    if !metadata.is_file() {
        return Err(KeyFileError::Unreadable(
            "路径不是普通文件（请选择用户自备的 .dkey 文件）".to_string(),
        ));
    }
    if metadata.len() > MAX_DKEY_FILE_BYTES {
        return Err(KeyFileError::TooLarge(metadata.len()));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| KeyFileError::Unreadable(format!("读取文件失败：{error}")))?;
    parse_disc_key(bytes)
}

pub(super) fn parse_disc_key(mut bytes: Vec<u8>) -> Result<DiscKey, KeyFileError> {
    let result = parse_key_bytes(&bytes);
    bytes.fill(0);
    result
}

fn parse_key_bytes(bytes: &[u8]) -> Result<DiscKey, KeyFileError> {
    if bytes.is_empty() {
        return Err(KeyFileError::Empty);
    }
    if bytes.len() == 16 {
        let mut key = [0u8; 16];
        key.copy_from_slice(bytes);
        return Ok(DiscKey::from_raw(key));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| KeyFileError::InvalidLength(bytes.len()))?;
    let trimmed = text.trim();
    let hex_bytes = trimmed.as_bytes();
    if hex_bytes.len() != 32 {
        return Err(KeyFileError::InvalidLength(bytes.len()));
    }
    let mut key = [0u8; 16];
    for (index, pair) in hex_bytes.chunks_exact(2).enumerate() {
        let high = hex_value(pair[0]).ok_or(KeyFileError::InvalidHex)?;
        let low = hex_value(pair[1]).ok_or(KeyFileError::InvalidHex)?;
        key[index] = (high << 4) | low;
    }
    Ok(DiscKey {
        bytes: key,
        source_format: KeySourceFormat::Hex32,
    })
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 每个加密扇区独立解密用的 IV：扇区号按 128 位大端展开为 16 字节（高位补零）。
///
/// 依据 `docs/PS3-SUPPORT.md` 公开描述；该值只依赖扇区号，不包含任何密钥。
pub fn iv_for_sector(sector_index: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..16].copy_from_slice(&sector_index.to_be_bytes());
    iv
}

/// 复用 AES 密钥调度的扇区解密器（避免每个扇区重复 key schedule）。
pub struct SectorCipher {
    cipher: Aes128,
}

impl SectorCipher {
    pub fn new(key: &DiscKey) -> Self {
        let key_array = Array::from(*key.as_bytes());
        Self {
            cipher: Aes128::new(&key_array),
        }
    }

    /// 解密一个 2048 字节加密扇区（原地；无 padding，CBC 链按 128 位分组）。
    ///
    /// `sector_index` 为该扇区在盘内的 LBA；IV 由 [`iv_for_sector`] 生成。
    pub fn decrypt_sector(&self, sector_index: u64, sector: &mut [u8]) -> Result<(), CryptoError> {
        if sector.len() != SECTOR_BYTES {
            return Err(CryptoError::InvalidLength(sector.len()));
        }
        let iv = iv_for_sector(sector_index);
        self.decrypt_cbc_in_place(&iv, sector);
        Ok(())
    }

    /// AES-128-CBC 原地解密（无 padding；`data.len()` 必须是 16 的倍数）。
    fn decrypt_cbc_in_place(&self, iv: &[u8; 16], data: &mut [u8]) {
        debug_assert_eq!(data.len() % 16, 0);
        let mut previous = *iv;
        for chunk in data.chunks_exact_mut(16) {
            let mut cipher_block = [0u8; 16];
            let mut block_bytes = [0u8; 16];
            cipher_block.copy_from_slice(chunk);
            block_bytes.copy_from_slice(chunk);
            let mut block = Block::from(block_bytes);
            self.cipher.decrypt_block(&mut block);
            let plain = block.as_slice();
            for index in 0..16 {
                chunk[index] = plain[index] ^ previous[index];
            }
            previous = cipher_block;
        }
    }
}

/// 密码学部件错误（正常路径不应出现）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CryptoError {
    /// 数据长度不是整扇区/整分组。
    InvalidLength(usize),
}

impl CryptoError {
    pub fn message(&self) -> String {
        match self {
            Self::InvalidLength(length) => {
                format!("数据长度 {length} 字节不是 2048 字节扇区/16 字节分组的整数倍")
            }
        }
    }
}

impl std::fmt::Display for CryptoError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message())
    }
}

impl std::error::Error for CryptoError {}

/// **仅测试**：AES-128-CBC 加密（用于构造合成密文 fixture；生产构建不包含）。
#[cfg(test)]
pub(crate) fn cbc_encrypt_for_test(key: &[u8; 16], iv: &[u8; 16], data: &mut [u8]) {
    use aes::cipher::BlockCipherEncrypt;
    let cipher = Aes128::new(&Array::from(*key));
    let mut previous = *iv;
    for chunk in data.chunks_exact_mut(16) {
        let mut block_bytes = [0u8; 16];
        block_bytes.copy_from_slice(chunk);
        let mut block = Block::from(block_bytes);
        for index in 0..16 {
            block[index] ^= previous[index];
        }
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(block.as_slice());
        previous.copy_from_slice(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platforms::test_support::TempDir;

    fn hex(text: &str) -> Vec<u8> {
        assert!(text.len() % 2 == 0);
        text.as_bytes()
            .chunks_exact(2)
            .map(|pair| (hex_value(pair[0]).unwrap() << 4) | hex_value(pair[1]).unwrap())
            .collect()
    }

    #[test]
    fn aes128_cbc_decrypt_matches_nist_sp800_38a_vector() {
        // NIST SP 800-38A F.2.1 (CBC-AES128.Decrypt) 前两个分组。
        let key: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let mut ciphertext = hex("7649abac8119b246cee98e9b12e9197d\
             5086cb9b507219ee95db113a917678b2");
        let disc_key = DiscKey {
            bytes: key,
            source_format: KeySourceFormat::Raw16,
        };
        let cipher = SectorCipher::new(&disc_key);
        cipher.decrypt_cbc_in_place(&iv, &mut ciphertext);
        assert_eq!(
            ciphertext,
            hex("6bc1bee22e409f96e93d7e117393172a\
                 ae2d8a571e03ac9c9eb76fac45af8e51")
        );
    }

    #[test]
    fn synthetic_encrypted_sector_roundtrips_with_cbc_iv() {
        let key = [0x42u8; 16]; // 合成测试密钥，非真实光盘密钥
        let mut plaintext = vec![0u8; SECTOR_BYTES];
        plaintext[..12].copy_from_slice(b"PlayStation3");
        for (index, byte) in plaintext.iter_mut().enumerate() {
            *byte = byte.wrapping_add((index % 251) as u8);
        }
        let mut ciphertext = plaintext.clone();
        let sector_index = 0x1234u64;
        cbc_encrypt_for_test(&key, &iv_for_sector(sector_index), &mut ciphertext);
        assert_ne!(ciphertext, plaintext, "加密 fixture 不应等于明文");

        let disc_key = DiscKey {
            bytes: key,
            source_format: KeySourceFormat::Raw16,
        };
        let cipher = SectorCipher::new(&disc_key);
        cipher
            .decrypt_sector(sector_index, &mut ciphertext)
            .expect("整扇区解密应成功");
        assert_eq!(ciphertext, plaintext);

        // 换扇区号（IV 不同）不应还原明文：证明 IV 与扇区号绑定。
        let mut wrong_iv = plaintext.clone();
        cbc_encrypt_for_test(&key, &iv_for_sector(0x1235), &mut wrong_iv);
        cipher
            .decrypt_sector(sector_index, &mut wrong_iv)
            .expect("解密不应失败");
        assert_ne!(wrong_iv, plaintext);
    }

    #[test]
    fn iv_is_128_bit_big_endian_sector_number() {
        let iv = iv_for_sector(1);
        assert_eq!(&iv[..8], &[0u8; 8]);
        assert_eq!(&iv[8..], &[0, 0, 0, 0, 0, 0, 0, 1]);
        let iv = iv_for_sector(0x0123_4567_89ab_cdef);
        assert_eq!(&iv[8..], &[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]);
    }

    #[test]
    fn dkey_parser_accepts_raw16_and_hex32() {
        let temp = TempDir::new("ps3-dkey-formats");
        let raw_path = temp.path().join("disc.dkey");
        let raw = [0u8; 16];
        std::fs::write(&raw_path, raw).expect("写入 raw dkey");
        let key = load_disc_key(&raw_path).expect("16 字节原始密钥应接受");
        assert_eq!(key.source_format(), KeySourceFormat::Raw16);
        assert_eq!(key.as_bytes(), &[0u8; 16]);

        let hex_path = temp.path().join("disc-hex.dkey");
        std::fs::write(&hex_path, b"00112233445566778899aabbccddeeff\n").expect("写入 hex dkey");
        let key = load_disc_key(&hex_path).expect("32 位 hex 文本应接受");
        assert_eq!(key.source_format(), KeySourceFormat::Hex32);
        assert_eq!(
            key.as_bytes(),
            &[
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff
            ]
        );
    }

    #[test]
    fn dkey_parser_rejects_invalid_files_without_leaking_content() {
        let temp = TempDir::new("ps3-dkey-invalid");
        let empty = temp.path().join("empty.dkey");
        std::fs::write(&empty, b"").expect("写入空文件");
        assert_eq!(
            load_disc_key(&empty).expect_err("空文件必须拒绝").code(),
            "PS3_DKEY_INVALID"
        );

        let short = temp.path().join("short.dkey");
        std::fs::write(&short, b"short").expect("写入短文件");
        let error = load_disc_key(&short).expect_err("短文件必须拒绝");
        assert_eq!(error.code(), "PS3_DKEY_INVALID");
        assert!(!error.message().contains("short"), "错误不得包含文件内容");

        let bad_hex = temp.path().join("bad-hex.dkey");
        std::fs::write(&bad_hex, b"zz112233445566778899aabbccddeeff").expect("写入非法 hex");
        let error = load_disc_key(&bad_hex).expect_err("非 hex 必须拒绝");
        assert_eq!(error.code(), "PS3_DKEY_INVALID");
        assert!(!error.message().contains("zz"), "错误不得包含文件内容");

        let missing = temp.path().join("missing.dkey");
        assert_eq!(
            load_disc_key(&missing).expect_err("不存在必须拒绝").code(),
            "PS3_DKEY_UNREADABLE"
        );
    }

    #[test]
    fn disc_key_debug_is_redacted() {
        let key = DiscKey {
            bytes: [0xAB; 16],
            source_format: KeySourceFormat::Raw16,
        };
        let debug = format!("{key:?}");
        assert!(!debug.contains("171") && !debug.contains("ab"), "{debug}");
        assert!(debug.contains("redacted"));
    }
}
