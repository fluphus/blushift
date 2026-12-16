//! Checks static resource references in the generated Vite index before embedding dist.

use std::fs;
use std::path::{Path, PathBuf};

const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const ASSET_LINK_RELS: &str = "stylesheet icon apple-touch-icon apple-touch-icon-precomposed \
                              mask-icon manifest preload modulepreload";

/// Normalized relative path, source path, and embedded MIME type.
type Entry = (String, PathBuf, &'static str);

pub(crate) fn collect_and_validate(dist_dir: &Path) -> Result<Vec<Entry>, String> {
    if !dist_dir.is_dir() {
        return Err(format!("目录不存在：{}", dist_dir.display()));
    }
    let mut entries = Vec::new();
    collect_files(dist_dir, dist_dir, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    validate_index(dist_dir, &entries)?;
    Ok(entries)
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<Entry>) -> Result<(), String> {
    let read_dir =
        fs::read_dir(dir).map_err(|error| format!("无法读取目录 {}：{error}", dir.display()))?;
    for entry in read_dir {
        let entry =
            entry.map_err(|error| format!("无法读取目录 {} 的条目：{error}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|error| format!("无法计算相对路径 {}：{error}", path.display()))?;
            let rel_posix = rel
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let mime = mime_for_path(&rel_posix);
            out.push((rel_posix, path, mime));
        }
    }
    Ok(())
}

fn validate_index(dist_dir: &Path, entries: &[Entry]) -> Result<(), String> {
    let index_path = dist_dir.join("index.html");
    let index = fs::read_to_string(&index_path).map_err(|error| {
        format!(
            "index.html 缺失或不是可读的 UTF-8 文本（{}）：{error}",
            index_path.display()
        )
    })?;
    if index.trim().is_empty() {
        return Err("index.html 为空".to_string());
    }

    let tags = active_tags(&index);
    let base = tags
        .iter()
        .filter(|tag| tag.name == "base")
        .find_map(|tag| tag.attr("href"))
        .unwrap_or_default()
        .trim_ascii();
    if is_external_url(base) {
        return Err(format!("index.html 的 <base href> 指向外部地址：{base}"));
    }
    let base_path = local_path(base, "")?.unwrap_or_default();
    let base_dir = base_path.rsplit_once('/').map_or("", |(dir, _)| dir);

    let check = |url: &str| -> Result<Option<&'static str>, String> {
        let Some(path) = local_path(url, base_dir)? else {
            return Ok(None);
        };
        let i = entries
            .binary_search_by(|(rel, _, _)| rel.cmp(&path))
            .map_err(|_| format!("index.html 引用的本地资源不存在：{path}"))?;
        let (_, file, mime) = &entries[i];
        let metadata = fs::File::open(file)
            .and_then(|file| file.metadata())
            .map_err(|error| format!("index.html 引用的本地资源无法读取：{path}：{error}"))?;
        if metadata.len() == 0 {
            return Err(format!("index.html 引用的本地资源为空：{path}"));
        }
        Ok(Some(*mime))
    };

    let mut startup = false;
    let mut stylesheet = false;
    for tag in tags {
        match tag.name.as_str() {
            "script" if executable_script(&tag) => {
                startup |= check(tag.attr("src").unwrap_or_default())? == Some(JAVASCRIPT);
            }
            "link" => {
                let rel = tag.attr("rel").unwrap_or_default();
                if rel.split_ascii_whitespace().any(|token| {
                    ASSET_LINK_RELS
                        .split_ascii_whitespace()
                        .any(|kind| token.eq_ignore_ascii_case(kind))
                }) {
                    let mime = check(tag.attr("href").unwrap_or_default())?;
                    stylesheet |= mime == Some(CSS)
                        && rel
                            .split_ascii_whitespace()
                            .any(|token| token.eq_ignore_ascii_case("stylesheet"));
                }
            }
            "img" | "image" | "source" | "iframe" | "embed" | "audio" | "video" | "track"
            | "input" => {
                check(tag.attr("src").unwrap_or_default())?;
            }
            _ => {}
        }
        check(tag.attr("data-src").unwrap_or_default())?;
        for attr in ["srcset", "imagesrcset", "data-srcset"] {
            for url in srcset_urls(tag.attr(attr).unwrap_or_default()) {
                check(url)?;
            }
        }
    }

    if !startup {
        return Err("index.html 未引用有效的本地 .js/.mjs 启动脚本".to_string());
    }
    if !stylesheet {
        return Err("index.html 未引用本地 .css 样式".to_string());
    }
    Ok(())
}

fn executable_script(tag: &Tag<'_>) -> bool {
    const CLASSIC_TYPES: &str = "application/ecmascript application/javascript \
        application/x-ecmascript application/x-javascript text/ecmascript text/javascript \
        text/javascript1.0 text/javascript1.1 text/javascript1.2 text/javascript1.3 \
        text/javascript1.4 text/javascript1.5 text/jscript text/livescript \
        text/x-ecmascript text/x-javascript";
    let script_type = tag.attr("type").map(str::trim_ascii);
    if script_type.is_some_and(|kind| kind.eq_ignore_ascii_case("module")) {
        return true;
    }
    if tag.attr("nomodule").is_some() {
        return false;
    }
    let (kind, mime_prefix) = match script_type {
        Some(kind) => (kind, ""),
        None => (tag.attr("language").unwrap_or_default(), "text/"),
    };
    kind.is_empty()
        || CLASSIC_TYPES
            .split_ascii_whitespace()
            .filter_map(|mime| mime.strip_prefix(mime_prefix))
            .any(|mime| mime.eq_ignore_ascii_case(kind))
}

/// Resolve a URL to the same relative name used by the embedded asset router.
fn local_path(url: &str, base_dir: &str) -> Result<Option<String>, String> {
    let url = url.trim_ascii();
    let path = url.split(['?', '#']).next().unwrap_or_default();
    if path.is_empty() || is_external_url(url) {
        return Ok(None);
    }

    let (dir, path) = match path.strip_prefix('/') {
        Some(path) => ("", path),
        None => (base_dir, path),
    };
    let unsupported = || format!("index.html 的资源引用无法被内嵌 WebUI 提供：{url}");
    let mut segments: Vec<_> = dir.split_terminator('/').collect();
    for segment in path.split_terminator('/') {
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            name if !name.is_empty()
                && name.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
                }) =>
            {
                segments.push(name)
            }
            _ => return Err(unsupported()),
        }
    }
    if segments.is_empty()
        || path.ends_with('/')
        || matches!(path.rsplit('/').next(), Some("." | ".."))
    {
        segments.push("index.html");
    }
    let normalized = segments.join("/");
    if normalized.len() > 512 || normalized.contains("..") {
        return Err(unsupported());
    }
    Ok(Some(normalized))
}

fn is_external_url(url: &str) -> bool {
    url.starts_with("//")
        || url.split_once(':').is_some_and(|(scheme, _)| {
            let mut bytes = scheme.bytes();
            bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
                && bytes
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        })
}

struct Tag<'a> {
    name: String,
    attrs: Vec<(&'a str, &'a str)>,
}

impl<'a> Tag<'a> {
    fn attr(&self, wanted: &str) -> Option<&'a str> {
        self.attrs
            .iter()
            .find_map(|&(name, value)| name.eq_ignore_ascii_case(wanted).then_some(value))
    }
}

/// Scan the active start tags in a Vite entry, skipping comments and inert contents.
fn active_tags(mut html: &str) -> Vec<Tag<'_>> {
    const RAW_TEXT_TAGS: &str = "script style title textarea noscript xmp iframe noembed noframes";
    let mut tags = Vec::new();
    let mut template_depth = 0usize;
    while let Some((_, markup)) = html.split_once('<') {
        html = markup;
        if let Some(comment) = markup.strip_prefix("!--") {
            html = comment.split_once("-->").map_or("", |(_, rest)| rest);
            continue;
        }
        if markup.starts_with(['!', '?']) {
            html = markup.split_once('>').map_or("", |(_, rest)| rest);
            continue;
        }

        let closing = markup.starts_with('/');
        let markup = markup.strip_prefix('/').unwrap_or(markup);
        if !markup.starts_with(|ch: char| ch.is_ascii_alphabetic()) {
            continue;
        }
        let Some((tag, rest)) = read_tag(markup) else {
            break;
        };
        html = rest;
        if tag.name == "template" {
            if closing {
                template_depth = template_depth.saturating_sub(1);
            } else {
                template_depth += 1;
            }
            continue;
        }
        if closing {
            continue;
        }
        if RAW_TEXT_TAGS
            .split_ascii_whitespace()
            .any(|name| name == tag.name)
        {
            html = after_raw_text(html, &tag.name);
        }
        if template_depth == 0 {
            tags.push(tag);
        }
    }
    tags
}

fn tag_delimiter(ch: char) -> bool {
    ch.is_ascii_whitespace() || matches!(ch, '/' | '>')
}

fn read_tag(mut rest: &str) -> Option<(Tag<'_>, &str)> {
    let (name, tail) = rest.split_at(rest.find(tag_delimiter)?);
    let mut tag = Tag {
        name: name.to_ascii_lowercase(),
        attrs: Vec::new(),
    };
    rest = tail;
    loop {
        rest = rest.trim_start_matches(|ch: char| ch.is_ascii_whitespace() || ch == '/');
        if let Some(tail) = rest.strip_prefix('>') {
            return Some((tag, tail));
        }

        let (attr, tail) = rest.split_at(rest.find(|ch| tag_delimiter(ch) || ch == '=')?);
        rest = tail.trim_ascii_start();
        let mut value = "";
        if let Some(tail) = rest.strip_prefix('=') {
            let tail = tail.trim_ascii_start();
            (value, rest) = match tail.as_bytes().first() {
                Some(&quote @ (b'\'' | b'"')) => tail[1..].split_once(quote as char)?,
                _ => tail.split_at(tail.find(|ch: char| ch.is_ascii_whitespace() || ch == '>')?),
            };
        }
        tag.attrs.push((attr, value));
    }
}

fn after_raw_text<'a>(mut html: &'a str, name: &str) -> &'a str {
    while let Some((_, closing)) = html.split_once("</") {
        html = closing;
        if closing
            .split(tag_delimiter)
            .next()
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(name))
        {
            return read_tag(closing).map_or("", |(_, rest)| rest);
        }
    }
    ""
}

fn srcset_urls(mut rest: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        rest = rest.trim_start_matches(|ch: char| ch == ',' || ch.is_ascii_whitespace());
        if rest.is_empty() {
            return None;
        }
        // A URL token may contain commas (e.g. data URLs). Only trailing commas
        // and commas after a descriptor separate candidates.
        let end = rest
            .find(|ch: char| ch.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let (token, tail) = rest.split_at(end);
        let url = token.trim_end_matches(',');
        rest = if url.len() < token.len() {
            tail
        } else {
            tail.split_once(',').map_or("", |(_, tail)| tail)
        };
        Some(url)
    })
}

fn mime_for_path(path: &str) -> &'static str {
    let ext = path
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => JAVASCRIPT,
        "css" => CSS,
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "json" | "map" => "application/json; charset=utf-8",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "blushift-dist-guard-{}-{}-{label}",
                process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("创建隔离测试目录失败");
            Self { root }
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("创建测试子目录失败");
            }
            fs::write(path, contents).expect("写入测试文件失败");
        }

        fn validate(&self) -> Result<(), String> {
            collect_and_validate(&self.root).map(|_| ())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn page(body: &str) -> String {
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\">{body}</head>\
             <body><div id=\"root\"></div></body></html>"
        )
    }

    /// A minimal healthy dist plus an extra snippet appended to the page body.
    fn write_shell(fixture: &Fixture, extra: &str) {
        fixture.write(
            "index.html",
            &page(&format!(
                "<link rel=\"icon\" type=\"image/svg+xml\" href=\"/favicon.svg\">\
                 <link rel=\"stylesheet\" href=\"/assets/app.css\">\
                 <script type=\"module\" src=\"/assets/app.js\"></script>{extra}"
            )),
        );
        fixture.write("favicon.svg", "<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
        fixture.write("assets/app.css", "body{}");
        fixture.write("assets/app.js", "console.log(1)");
    }

    fn assert_pass(fixture: &Fixture) {
        if let Err(error) = fixture.validate() {
            panic!("期望校验通过，实际失败：{error}");
        }
    }

    fn assert_error(fixture: &Fixture, needle: &str) {
        match fixture.validate() {
            Ok(()) => panic!("期望校验失败，实际通过"),
            Err(error) => {
                assert!(
                    error.contains(needle),
                    "错误应包含 {needle:?}，实际：{error}"
                );
            }
        }
    }

    #[test]
    fn complete_vite_like_dist_accepts_dot_unquoted_srcset_data_src_and_ignores_external() {
        let fixture = Fixture::new("vite-like");
        fixture.write(
            "index.html",
            &page(
                r#"<!--
                    <script type="module" src="./assets/commented-missing.js"></script>
                    <link rel=stylesheet href=assets/commented-missing.css>
                -->
                <meta http-equiv="Content-Security-Policy" content="default-src 'self'; img-src 'self'">
                <link rel="icon" type="image/svg+xml" href="/favicon.svg?rev=1#icon">
                <link rel="canonical" href="/assets/not-a-fetched-resource.html">
                <link rel = "stylesheet" href = './assets/app.css?build=1%20x&v=2'>
                <script type = "module" src = ./assets/app.js?v=1%20x></script>
                <script src="https://cdn.example/analytics.js"></script>
                <link rel="preload" href="https://cdn.example/font.woff2" as="font">
                <link rel="modulepreload" crossorigin href="/assets/chunk.js">
                <img srcset="data:image/png;base64,AAAA 1x, /assets/hero.png 2x" data-src="./assets/lazy.png">
                <a href="/assets/not-a-fetched-resource.html">docs</a>
                <script>const sample = '<img src="assets/from-script-string.png">';</script>
                <style>@import url("/assets/not-scanned.css");</style>"#,
            ),
        );
        fixture.write("favicon.svg", "<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
        fixture.write("assets/app.css", "body{}");
        fixture.write("assets/app.js", "console.log(1)");
        fixture.write("assets/chunk.js", "export const chunk = 1;");
        fixture.write("assets/hero.png", "png");
        fixture.write("assets/lazy.png", "png");

        assert_pass(&fixture);
    }

    #[test]
    fn dot_prefixed_missing_asset_fails() {
        let fixture = Fixture::new("dot-missing");
        write_shell(&fixture, r#"<img src="./assets/missing.png">"#);
        assert_error(&fixture, "assets/missing.png");
    }

    #[test]
    fn unquoted_missing_script_is_parsed() {
        let fixture = Fixture::new("unquoted-missing");
        write_shell(
            &fixture,
            r#"<script src=assets/missing-unquoted.js></script>"#,
        );
        assert_error(&fixture, "assets/missing-unquoted.js");
    }

    #[test]
    fn spaces_around_equals_and_quoted_values_are_parsed() {
        let fixture = Fixture::new("spaced-attributes");
        write_shell(
            &fixture,
            r#"<link rel = "preload" href = "/assets/missing-spaced.js" as = "script">"#,
        );
        assert_error(&fixture, "assets/missing-spaced.js");
    }

    #[test]
    fn missing_srcset_candidate_fails() {
        let fixture = Fixture::new("srcset-missing");
        fixture.write("assets/hero-1.png", "png");
        write_shell(
            &fixture,
            r#"<img srcset="/assets/hero-1.png 1x, /assets/hero-2.png 2x">"#,
        );
        assert_error(&fixture, "assets/hero-2.png");
    }

    #[test]
    fn missing_data_src_fails() {
        let fixture = Fixture::new("data-src-missing");
        write_shell(&fixture, r#"<img data-src="./assets/lazy-missing.png">"#);
        assert_error(&fixture, "assets/lazy-missing.png");
    }

    #[test]
    fn external_only_index_with_unrelated_assets_fails() {
        let fixture = Fixture::new("external-only");
        fixture.write(
            "index.html",
            &page(
                r#"<script src="https://cdn.example/app.js"></script>
                   <link rel="stylesheet" href="https://cdn.example/app.css">
                   <img src="//cdn.example/hero.png">"#,
            ),
        );
        fixture.write("assets/app.js", "console.log(1)");
        fixture.write("assets/app.css", "body{}");
        assert_error(&fixture, "启动脚本");
    }

    #[test]
    fn unreferenced_assets_do_not_count() {
        let fixture = Fixture::new("unreferenced");
        fixture.write("index.html", &page("<div id=\"root\"></div>"));
        fixture.write("assets/app.js", "console.log(1)");
        fixture.write("assets/app.css", "body{}");
        assert_error(&fixture, "启动脚本");
    }

    #[test]
    fn commented_out_assets_do_not_create_startup_or_missing_refs() {
        let fixture = Fixture::new("commented-out");
        fixture.write(
            "index.html",
            &page(
                r#"<!--
                    <script src="assets/commented.js"></script>
                    <link rel="stylesheet" href="assets/commented.css">
                -->"#,
            ),
        );
        fixture.write("assets/app.js", "console.log(1)");
        fixture.write("assets/app.css", "body{}");
        assert_error(&fixture, "启动脚本");
    }

    #[test]
    fn empty_referenced_startup_script_fails() {
        let fixture = Fixture::new("empty-script");
        write_shell(&fixture, "");
        fixture.write("assets/app.js", "");
        assert_error(&fixture, "assets/app.js");
    }

    #[test]
    fn empty_referenced_stylesheet_fails() {
        let fixture = Fixture::new("empty-stylesheet");
        write_shell(&fixture, "");
        fixture.write("assets/app.css", "");
        assert_error(&fixture, "assets/app.css");
    }

    #[test]
    fn empty_referenced_icon_fails() {
        let fixture = Fixture::new("empty-icon");
        write_shell(&fixture, "");
        fixture.write("favicon.svg", "");
        assert_error(&fixture, "favicon.svg");
    }

    #[test]
    fn query_and_fragment_are_stripped_before_lookup() {
        let fixture = Fixture::new("query-fragment");
        write_shell(&fixture, r#"<img src="./assets/missing.png?v=1#fragment">"#);
        assert_error(&fixture, "assets/missing.png");
    }

    #[test]
    fn percent_encoded_paths_fail_closed_like_the_embedded_server() {
        let fixture = Fixture::new("percent-path");
        write_shell(&fixture, r#"<script src="/assets/app%2Ejs"></script>"#);
        assert_error(&fixture, "无法被内嵌 WebUI 提供");
    }

    #[test]
    fn literal_double_dots_fail_closed_like_the_http_router() {
        let fixture = Fixture::new("double-dot-path");
        write_shell(&fixture, r#"<img src="/assets/app..png">"#);
        fixture.write("assets/app..png", "png");
        assert_error(&fixture, "无法被内嵌 WebUI 提供");
    }

    #[test]
    fn external_stylesheet_does_not_satisfy_local_css_requirement() {
        let fixture = Fixture::new("external-css");
        fixture.write(
            "index.html",
            &page(
                "<link rel=\"icon\" href=\"/favicon.svg\">\
                 <link rel=\"stylesheet\" href=\"https://cdn.example/app.css\">\
                 <script type=\"module\" src=\"/assets/app.js\"></script>",
            ),
        );
        fixture.write("favicon.svg", "<svg/>");
        fixture.write("assets/app.css", "body{}");
        fixture.write("assets/app.js", "console.log(1)");
        assert_error(&fixture, "本地 .css 样式");
    }

    #[test]
    fn data_and_protocol_relative_urls_are_external() {
        let fixture = Fixture::new("external-srcset");
        write_shell(
            &fixture,
            r#"<img src="data:image/png;base64,AAAA" srcset="//cdn.example/hero.png 2x">"#,
        );
        assert_pass(&fixture);
    }

    #[test]
    fn non_executable_scripts_do_not_satisfy_startup_requirement() {
        let fixture = Fixture::new("inert-scripts");
        write_shell(&fixture, "");
        for attrs in [
            "type=application/json",
            "type=importmap",
            "nomodule",
            "language=vbscript",
        ] {
            fixture.write(
                "index.html",
                &page(&format!(
                    "<script {attrs} src=/assets/app.js></script>\
                     <link rel=stylesheet href=/assets/app.css>"
                )),
            );
            assert_error(&fixture, "启动脚本");
        }
    }

    #[test]
    fn nested_templates_do_not_supply_startup_scripts() {
        let fixture = Fixture::new("template-script");
        write_shell(&fixture, "");
        fixture.write(
            "index.html",
            &page(
                "<template><template><script src=/assets/app.js></script></template>\
                 <script src=/assets/app.js></script></template>\
                 <link rel=stylesheet href=/assets/app.css>",
            ),
        );
        assert_error(&fixture, "启动脚本");
    }

    #[test]
    fn inert_content_does_not_require_assets_or_set_base() {
        let fixture = Fixture::new("inert-assets");
        write_shell(
            &fixture,
            r#"<script type=application/json src=missing.js>
                 {"sample":"<script src=missing-from-data-block.js>"}
               </script>
               <template><base href="https://cdn.example/"><img src=missing.png></template>"#,
        );
        assert_pass(&fixture);
    }

    #[test]
    fn external_base_cannot_make_assets_count_as_local() {
        let fixture = Fixture::new("external-base");
        write_shell(&fixture, "");
        for base in ["https://cdn.example/web/", "//cdn.example/web/"] {
            fixture.write(
                "index.html",
                &page(&format!(
                    "<base href=\"{base}\"><script type=module src=/assets/app.js></script>\
                     <link rel=stylesheet href=./assets/app.css>"
                )),
            );
            assert_error(&fixture, "<base href> 指向外部地址");
        }
    }

    #[test]
    fn first_base_href_resolves_relative_but_not_root_relative_assets() {
        let fixture = Fixture::new("local-base");
        fixture.write("static/app.mjs", "console.log(1)");
        fixture.write("styles/app.css", "body{}");
        fixture.write(
            "index.html",
            &page(
                r#"<base target=_blank><base href="/static/nested/">
                   <base href="https://cdn.example/">
                   <script type="text/javascript" src="../app.mjs?v=1"></script>
                   <link rel=stylesheet href="/styles/app.css">"#,
            ),
        );
        assert_pass(&fixture);
    }
}
