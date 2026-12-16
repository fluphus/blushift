//! Compile-time embedded React frontend assets (`app/dist/`).

include!(concat!(env!("OUT_DIR"), "/embedded_dist.rs"));

/// Look up a normalized relative asset path (e.g. `"index.html"` or `"assets/index-xxx.js"`).
pub fn get_asset(normalized_path: &str) -> Option<(&'static [u8], &'static str)> {
    EMBEDDED_DIST_ASSETS
        .binary_search_by_key(&normalized_path, |(path, _, _)| *path)
        .ok()
        .map(|idx| {
            let (_, bytes, mime) = EMBEDDED_DIST_ASSETS[idx];
            (bytes, mime)
        })
}

/// Returns `true` when at least `index.html` was embedded at compile time.
pub fn has_assets() -> bool {
    get_asset("index.html").is_some()
}
