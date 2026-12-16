//! **仅测试**：合成 PS3 UDF ISO fixture（不提交任何真实光盘/密钥数据）。
//!
//! 用 `atlas-udf` 的 `test-util` builder 生成一个带 UDF 2.50 metadata partition 的合成
//! 游戏镜像（`PS3_GAME/PARAM.SFO`、`ICON0.PNG`、`USRDIR/EBOOT.BIN`、`PS3_DISC.SFB`），
//! 再叠加上 PS3 盘头与扇区 0 加密区域表，并用**测试内生成的合成 AES key** 加密一段扇区。
//!
//! 这些密钥/镜像只存在于单测内存与临时目录；不是任何真实光盘的 dkey 或内容。

use crate::platforms::crypto::{cbc_encrypt_for_test, iv_for_sector};
use crate::platforms::ps3::{PS3_MAGIC, PS3_SECTOR_SIZE};

/// 合成 UDF 树的加密区间：覆盖 `ICON0.PNG` 尾部、`PARAM.SFO` 与 `EBOOT.BIN` 头部。
/// 目标：错误密钥必须让 `PARAM.SFO` 的 `\0PSF` 校验失败。
pub const ENCRYPTED_START: u64 = 330;
pub const ENCRYPTED_END: u64 = 460;

/// 合成 ISO fixture。
pub struct SyntheticPs3UdfIso {
    /// 加密后的 raw ISO（测试解密输入）。
    pub image: Vec<u8>,
    /// 预期解密结果（含盘头/加密表、文件内容为明文）。
    pub plain: Vec<u8>,
    /// 测试内生成的合成 AES-128 key（非真实 dkey；仅单测使用）。
    pub key: [u8; 16],
    pub icon0: Vec<u8>,
    pub eboot: Vec<u8>,
    pub param_sfo: Vec<u8>,
}

/// 构造合成 PS3 UDF ISO。
pub fn build_synthetic_ps3_udf_iso() -> SyntheticPs3UdfIso {
    let mut eboot = Vec::with_capacity(200 * 1024);
    eboot.extend((0..200 * 1024).map(|index| ((index * 7 + 3) % 256) as u8));
    eboot[..16].copy_from_slice(&[b'S', b'C', b'E', 0, 0, 0, 0, 2, 0, 1, 0, 1, 0, 0, 0, 0]);
    eboot[16..24].copy_from_slice(&0x100u64.to_be_bytes());
    eboot[24..32].copy_from_slice(&(200 * 1024u64 - 0x100).to_be_bytes());
    build_synthetic_ps3_udf_iso_with_boot(eboot)
}

pub fn build_synthetic_ps3_udf_iso_with_boot(eboot: Vec<u8>) -> SyntheticPs3UdfIso {
    use atlas_udf::test_image::{build, Entry, Opts};

    let param_sfo = build_sfo();
    let mut icon0 = Vec::with_capacity(100 * 1024 + 8);
    icon0.extend_from_slice(&crate::platforms::ps3::PNG_MAGIC);
    icon0.extend((0..100 * 1024).map(|index| (index % 251) as u8));
    let sfb = build_sfb();

    let mut tree = vec![
        Entry::dir(
            "PS3_GAME",
            vec![
                Entry::file("ICON0.PNG", &icon0),
                Entry::file("PARAM.SFO", &param_sfo),
                Entry::dir("USRDIR", vec![Entry::file("EBOOT.BIN", &eboot)]),
            ],
        ),
        Entry::file("PS3_DISC.SFB", &sfb),
    ];
    let padding = vec![0; (200 * 1024usize).saturating_sub(eboot.len())];
    if !padding.is_empty() {
        tree.push(Entry::file("PADDING.DAT", &padding));
    }
    let opts = Opts {
        sector: PS3_SECTOR_SIZE as usize,
        // 用 metadata partition（UDF 2.50）覆盖 PS3 常见布局。
        metadata: true,
        ..Opts::default()
    };
    let image = build(&tree, &opts);
    assert!(
        image.len() % PS3_SECTOR_SIZE as usize == 0,
        "合成 UDF 镜像应按扇区对齐"
    );
    let total_sectors = image.len() as u64 / u64::from(PS3_SECTOR_SIZE);
    assert!(
        total_sectors > ENCRYPTED_END + 4,
        "合成镜像太小（{total_sectors} 扇区），无法容纳计划加密区间"
    );

    let mut plain = image;
    // 扇区 1（偏移 0x800）叠加上 PlayStation3 盘头 + Disc ID（UDF builder 不使用该扇区）。
    plain[0x800..0x800 + PS3_MAGIC.len()].copy_from_slice(PS3_MAGIC);
    let title_id = b"BCES-01584";
    plain[0x810..0x810 + title_id.len()].copy_from_slice(title_id);
    for byte in &mut plain[0x810 + title_id.len()..0x830] {
        *byte = b' ';
    }
    // 扇区 0：N=2 → 未加密 [0,330)、加密 [330,460)、未加密 [460,total)。
    let bounds: [u32; 4] = [
        0,
        (ENCRYPTED_START - 1) as u32,
        ENCRYPTED_END as u32,
        (total_sectors - 1) as u32,
    ];
    plain[0..4].copy_from_slice(&2u32.to_be_bytes());
    plain[4..8].fill(0);
    for (index, bound) in bounds.iter().enumerate() {
        let offset = 8 + index * 4;
        plain[offset..offset + 4].copy_from_slice(&bound.to_be_bytes());
    }

    // 合成 key（不是真实光盘密钥；仅用于测试解密链路）。
    let key = [0x5Au8; 16];
    let mut encrypted = plain.clone();
    for sector in ENCRYPTED_START..ENCRYPTED_END {
        let start = sector as usize * PS3_SECTOR_SIZE as usize;
        cbc_encrypt_for_test(
            &key,
            &iv_for_sector(sector),
            &mut encrypted[start..start + PS3_SECTOR_SIZE as usize],
        );
    }
    SyntheticPs3UdfIso {
        image: encrypted,
        plain,
        key,
        icon0,
        eboot,
        param_sfo,
    }
}

/// 最小合法 `PARAM.SFO`（应用版本与盘版本刻意不同）。
fn build_sfo() -> Vec<u8> {
    let fields: [(&str, SfoField<'_>); 5] = [
        ("APP_VER", SfoField::Text("01.01")),
        ("TITLE", SfoField::Text("Synthetic Test Game")),
        ("TITLE_ID", SfoField::Text("BCES-01584")),
        ("VERSION", SfoField::Text("01.00")),
        ("PARENTAL_LEVEL", SfoField::Int(3)),
    ];
    let key_table_start = 20 + fields.len() * 16;
    let mut keys = Vec::new();
    let mut key_offsets = Vec::new();
    for (key, _) in &fields {
        key_offsets.push(keys.len() as u16);
        keys.extend_from_slice(key.as_bytes());
        keys.push(0);
    }
    let data_table_start = key_table_start + keys.len();
    let mut data = Vec::new();
    let mut entries = Vec::new();
    for ((_, field), key_offset) in fields.iter().zip(key_offsets) {
        let (format, payload) = match field {
            SfoField::Text(text) => {
                let mut payload = text.as_bytes().to_vec();
                payload.push(0);
                (0x0204u16, payload)
            }
            SfoField::Int(value) => (0x0404u16, value.to_le_bytes().to_vec()),
        };
        let data_offset = data.len() as u32;
        data.extend_from_slice(&payload);
        entries.extend_from_slice(&key_offset.to_le_bytes());
        entries.extend_from_slice(&format.to_le_bytes());
        entries.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        entries.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        entries.extend_from_slice(&data_offset.to_le_bytes());
    }
    let mut output = Vec::new();
    output.extend_from_slice(b"\0PSF");
    output.extend_from_slice(&0x0000_0101u32.to_le_bytes());
    output.extend_from_slice(&(key_table_start as u32).to_le_bytes());
    output.extend_from_slice(&(data_table_start as u32).to_le_bytes());
    output.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    output.extend_from_slice(&entries);
    output.extend_from_slice(&keys);
    output.extend_from_slice(&data);
    output
}

enum SfoField<'a> {
    Text(&'a str),
    Int(u32),
}

/// 最小 `PS3_DISC.SFB`（导出时原样复制；内容只需通过魔数/偏移边界）。
fn build_sfb() -> Vec<u8> {
    let title_offset = 0x220usize;
    let version_offset = 0x230usize;
    let mut output = vec![0u8; 0x240];
    output[0..4].copy_from_slice(b".SFB");
    output[4..8].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    output[0x20..0x20 + 11].copy_from_slice(b"HYBRID_FLAG");
    output[0x30..0x34].copy_from_slice(&0x200u32.to_be_bytes());
    output[0x34..0x38].copy_from_slice(&0x20u32.to_be_bytes());
    output[0x40..0x48].copy_from_slice(b"TITLE_ID");
    output[0x50..0x54].copy_from_slice(&(title_offset as u32).to_be_bytes());
    output[0x54..0x58].copy_from_slice(&0x10u32.to_be_bytes());
    output[0x60..0x67].copy_from_slice(b"VERSION");
    output[0x70..0x74].copy_from_slice(&(version_offset as u32).to_be_bytes());
    output[0x74..0x78].copy_from_slice(&0x10u32.to_be_bytes());
    let title = b"BCES-01584";
    output[title_offset..title_offset + title.len()].copy_from_slice(title);
    let version = b"01.00";
    output[version_offset..version_offset + version.len()].copy_from_slice(version);
    output
}
