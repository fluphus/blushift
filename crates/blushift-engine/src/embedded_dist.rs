//! Compile-time embedded React frontend assets (`app/dist/`).

use std::io::Read;
use std::sync::{LazyLock, OnceLock};

struct EmbeddedFile {
    path: &'static str,
    bytes: &'static [u8],
    mime: &'static str,
    plain_len: usize,
    decoded: OnceLock<Option<Vec<u8>>>,
}

impl EmbeddedFile {
    const fn new(
        path: &'static str,
        bytes: &'static [u8],
        mime: &'static str,
        plain_len: usize,
    ) -> Self {
        Self {
            path,
            bytes,
            mime,
            plain_len,
            decoded: OnceLock::new(),
        }
    }

    fn identity(&'static self) -> Option<&'static [u8]> {
        if self.plain_len == 0 {
            return Some(self.bytes);
        }
        // Browsers receive the build-time gzip bytes directly. Only callers
        // requesting the original representation pay for one shared decode.
        self.decoded
            .get_or_init(|| {
                let mut bytes = Vec::with_capacity(self.plain_len);
                flate2::read::GzDecoder::new(self.bytes)
                    .take(self.plain_len as u64 + 1)
                    .read_to_end(&mut bytes)
                    .ok()?;
                (bytes.len() == self.plain_len).then_some(bytes)
            })
            .as_deref()
    }
}

include!(concat!(env!("OUT_DIR"), "/embedded_dist.rs"));

type Asset = (&'static str, &'static [u8], &'static str);

/// Enumerate original assets lazily, without inflating scripts on startup.
pub static EMBEDDED_DIST_ASSETS: LazyLock<Vec<Asset>> = LazyLock::new(|| {
    FILES
        .iter()
        .filter_map(|file| Some((file.path, file.identity()?, file.mime)))
        .collect()
});

fn lookup(path: &str) -> Option<&'static EmbeddedFile> {
    FILES
        .binary_search_by_key(&path, |file| file.path)
        .ok()
        .map(|i| &FILES[i])
}

/// Look up a normalized relative asset path (e.g. `"index.html"` or `"assets/index-xxx.js"`).
pub fn get_asset(normalized_path: &str) -> Option<(&'static [u8], &'static str)> {
    let file = lookup(normalized_path)?;
    Some((file.identity()?, file.mime))
}

pub(crate) fn get_gzip(normalized_path: &str) -> Option<(&'static [u8], &'static str)> {
    let file = lookup(normalized_path)?;
    (file.plain_len != 0).then_some((file.bytes, file.mime))
}

/// Returns `true` when at least `index.html` was embedded at compile time.
pub fn has_assets() -> bool {
    get_asset("index.html").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_assets_roundtrip_and_reuse_plain_bytes() {
        assert_eq!(EMBEDDED_DIST_ASSETS.len(), FILES.len());
        for &(path, plain, mime) in EMBEDDED_DIST_ASSETS.iter() {
            let (again, ty) = get_asset(path).unwrap();
            assert!(std::ptr::eq(plain, again));
            assert_eq!(ty, mime);
            if let Some((gzip, wire_type)) = get_gzip(path) {
                assert!(matches!(
                    path.rsplit('.').next(),
                    Some("js" | "mjs" | "css")
                ));
                assert_eq!(wire_type, mime);
                assert!(gzip.len() < plain.len());
                assert_eq!(gzip[..2], [0x1f, 0x8b]);
            }
        }
        assert!(get_gzip("index.html").is_none());
        assert!(get_gzip("../missing.js").is_none());
        static BAD: EmbeddedFile = EmbeddedFile::new("x.js", b"invalid", "text/javascript", 12);
        assert!(BAD.identity().is_none());
    }
}
