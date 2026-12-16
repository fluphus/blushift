//! 只读 UDF 访问薄封装（`atlas-udf` / `atlas-fs-core`）。
//!
//! 仅用于**解密后 ISO** 的元数据校验与 `PS3_GAME` 导出：
//! - 只读；不写源镜像、不修改任何盘内数据；
//! - 所有错误转成中文摘要（不含镜像内容）；
//! - 上层必须自行做路径/名称安全校验，本模块只负责「按名查找 + 读文件」。

use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeId, NodeKind, Stream};
use atlas_fs_core::io::block::BlockSource;
use atlas_fs_core::io::file::FileSource;
use atlas_udf::Udf;
/// 挂载 UDF 卷（只读；失败返回中文摘要，不含二进制内容）。
pub fn mount(path: &Path) -> Result<Udf, String> {
    let source = FileSource::open(path)
        .map_err(|error| format!("无法打开镜像（{}）：{error}", path.display()))?;
    let source: Arc<dyn BlockSource> = Arc::new(source);
    atlas_udf::mount(source).map_err(|error| format!("UDF 挂载/解析失败：{error}"))
}

/// 判断镜像是否为含 `BDMV` 目录的蓝光 UDF ISO（只读；无法挂载或不含 BDMV 均返回 `false`）。
pub(crate) fn is_bluray_iso(path: &Path) -> bool {
    let Ok(fs) = mount(path) else {
        return false;
    };
    matches!(resolve_ci(&fs, &["BDMV"]), Ok(Some(node)) if matches!(is_dir(&fs, node), Ok(true)))
}

/// 按相对路径逐级查找节点（`path` 为普通名称，不含 `/`；调用方负责校验）。
pub fn resolve(fs: &Udf, path: &[&str]) -> Result<Option<NodeId>, String> {
    let mut current = fs.root();
    for name in path {
        let Some(next) = fs
            .lookup(current, name)
            .map_err(|error| format!("UDF 查找 {name:?} 失败：{error}"))?
        else {
            return Ok(None);
        };
        current = next;
    }
    Ok(Some(current))
}

/// 读取节点数据流的前 `max` 字节（有界；用于校验魔数/SFO 头）。
pub fn read_prefix(fs: &Udf, node: NodeId, max: usize) -> Result<Vec<u8>, String> {
    let metadata = fs
        .metadata(node)
        .map_err(|error| format!("UDF 读取元数据失败：{error}"))?;
    let size = metadata
        .size
        .ok_or_else(|| "UDF 节点没有数据流大小".to_string())?;
    if size == 0 {
        return Ok(Vec::new());
    }
    let length = size.min(max as u64) as usize;
    let source = fs
        .open(node, Stream::Data)
        .map_err(|error| format!("UDF 打开文件失败：{error}"))?;
    let mut buffer = vec![0u8; length];
    source
        .read_at(0, &mut buffer)
        .map_err(|error| format!("UDF 读取文件失败：{error}"))?;
    Ok(buffer)
}

/// 节点是否为普通文件（目录/符号链接/其它都返回 `false`）。
pub fn is_file(fs: &Udf, node: NodeId) -> Result<bool, String> {
    let metadata = fs
        .metadata(node)
        .map_err(|error| format!("UDF 读取元数据失败：{error}"))?;
    Ok(metadata.kind == NodeKind::File)
}

/// 节点是否为目录。
pub fn is_dir(fs: &Udf, node: NodeId) -> Result<bool, String> {
    let metadata = fs
        .metadata(node)
        .map_err(|error| format!("UDF 读取元数据失败：{error}"))?;
    Ok(metadata.kind == NodeKind::Directory)
}

/// 节点数据流大小（字节）。
pub fn data_size(fs: &Udf, node: NodeId) -> Result<u64, String> {
    fs.metadata(node)
        .map_err(|error| format!("UDF 读取元数据失败：{error}"))?
        .size
        .ok_or_else(|| "UDF 节点没有数据流大小".to_string())
}

// ─── 大小写不敏感路径访问（章节名 OCR 从 ISO 读 BDMV/PLAYLIST 用）────────────────
//
// 蓝光规范文件名通常大写，但镜像制作工具/备份工具可能改写大小写；UDF 的名称比较语义由
// 具体卷实现决定。这里先精确查找，未命中再列一次父目录做 ASCII 大小写不敏感匹配（有界）。

/// 逐级查找（大小写不敏感回退）。
fn resolve_ci(fs: &Udf, path: &[&str]) -> Result<Option<NodeId>, String> {
    let mut current = fs.root();
    for name in path {
        let Some(next) = lookup_ci(fs, current, name)? else {
            return Ok(None);
        };
        current = next;
    }
    Ok(Some(current))
}

fn lookup_ci(fs: &Udf, dir: NodeId, name: &str) -> Result<Option<NodeId>, String> {
    if let Some(node) = fs
        .lookup(dir, name)
        .map_err(|error| format!("UDF 查找 {name:?} 失败：{error}"))?
    {
        return Ok(Some(node));
    }
    let mut stream = fs
        .read_dir(dir)
        .map_err(|error| format!("UDF 读取目录失败：{error}"))?;
    let mut batch = DirBatch::new();
    let mut matched: Option<String> = None;
    loop {
        batch.clear();
        let progress = stream
            .next_batch(&mut batch, 128)
            .map_err(|error| format!("UDF 读取目录项失败：{error}"))?;
        for entry in batch.iter() {
            if entry.name.eq_ignore_ascii_case(name) {
                matched = Some(entry.name.to_string());
                break;
            }
        }
        if matched.is_some() || progress != DirProgress::More {
            break;
        }
    }
    let Some(found) = matched else {
        return Ok(None);
    };
    fs.lookup(dir, &found)
        .map_err(|error| format!("UDF 查找 {found:?} 失败：{error}"))
}

/// 读取 ISO 内文件（路径大小写不敏感、有界）。路径不存在返回 `Ok(None)`。
pub(crate) fn read_file_ci(fs: &Udf, path: &[&str], max: usize) -> Result<Option<Vec<u8>>, String> {
    let joined = path.join("/");
    let Some(node) = resolve_ci(fs, path)? else {
        return Ok(None);
    };
    if !is_file(fs, node).map_err(|error| format!("{joined}：{error}"))? {
        return Err(format!("UDF 路径不是普通文件：{joined}"));
    }
    let size = data_size(fs, node).map_err(|error| format!("{joined}：{error}"))?;
    if size > max as u64 {
        return Err(format!("UDF 文件过大：{joined}（{size} 字节，上限 {max}）"));
    }
    read_prefix(fs, node, max)
        .map(Some)
        .map_err(|error| format!("{joined}：{error}"))
}

/// 列出 ISO 目录项名称（路径大小写不敏感；目录不存在返回 `Ok(None)`）。
///
/// 最多返回 `max` 个名称（防御超大目录）；结果已排序，`.`/`..` 由底层格式实现过滤。
pub(crate) fn list_dir_ci(
    fs: &Udf,
    path: &[&str],
    max: usize,
) -> Result<Option<Vec<String>>, String> {
    let joined = path.join("/");
    let Some(node) = resolve_ci(fs, path)? else {
        return Ok(None);
    };
    if !is_dir(fs, node).map_err(|error| format!("{joined}：{error}"))? {
        return Err(format!("UDF 路径不是目录：{joined}"));
    }
    let mut stream = fs
        .read_dir(node)
        .map_err(|error| format!("UDF 读取目录失败（{joined}）：{error}"))?;
    let mut batch = DirBatch::new();
    let mut names = Vec::new();
    loop {
        batch.clear();
        let progress = stream
            .next_batch(&mut batch, 128)
            .map_err(|error| format!("UDF 读取目录项失败（{joined}）：{error}"))?;
        for entry in batch.iter() {
            names.push(entry.name.to_string());
            if names.len() >= max {
                names.sort();
                names.dedup();
                return Ok(Some(names));
            }
        }
        if progress != DirProgress::More {
            break;
        }
    }
    names.sort();
    names.dedup();
    Ok(Some(names))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::test_support::TempDir;
    use atlas_udf::test_image::{Entry, Opts, build};

    fn synthetic_iso(tree: &[Entry]) -> Vec<u8> {
        // metadata=true → UDF 2.50 metadata partition，贴近蓝光镜像布局。
        build(
            tree,
            &Opts {
                sector: 2048,
                metadata: true,
                ..Opts::default()
            },
        )
    }

    #[test]
    fn is_bluray_iso_requires_bdmv_directory() {
        let root = TempDir::new("udf-bluray-iso");
        let bluray = synthetic_iso(&[Entry::dir("BDMV", vec![Entry::dir("PLAYLIST", vec![])])]);
        let iso = root.write("disc.iso", &bluray);
        assert!(is_bluray_iso(&iso), "含 BDMV 目录的 UDF ISO 应识别为蓝光");

        let data = synthetic_iso(&[Entry::file("README.TXT", b"not a blu-ray")]);
        let data_iso = root.write("data.iso", &data);
        assert!(!is_bluray_iso(&data_iso), "不含 BDMV 的 UDF 不是蓝光 ISO");

        let empty = root.write("empty.iso", b"");
        assert!(!is_bluray_iso(&empty), "空镜像不应 panic/误判");
        assert!(
            !is_bluray_iso(&root.path().join("missing.iso")),
            "不存在的镜像返回 false"
        );
    }
}
