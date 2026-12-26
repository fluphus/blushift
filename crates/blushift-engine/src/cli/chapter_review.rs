use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use blushift_core::chapter::apply::MAX_CHAPTER_START_NS;
use blushift_core::cli::{chapter_error_code, schema_command_entry, schema_flag};
use image::{ImageReader, Limits};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    CliOutcome, EXIT_OPERATION_FAILED, EXIT_SOURCE, EXIT_TOOL_MISSING, EXIT_USAGE,
    REPORT_SCHEMA_VERSION, args_json_mode, command_failure, ocr, pretty_json, usage_error,
};
use crate::chapter_menu::{self, ChapterCandidateDto, ocr as image_ocr};

mod guide;

pub(super) const USAGE: &str = "chapter review (--source PATH [--mpls ID] | --job ID --file-index N) [--image PATH [--page-start N] ...] [--split-dir DIR [--cut N ...]] [--engine auto|windows|paddle|manual] [--language TAG] [--order row-ltr|row-rtl|column-ltr|column-rtl] [--json]";
const COMMAND: &str = "chapter review";
const MAX_PAGES: usize = 32;
const DESCRIPTION: &str =
    "按实际章点核对内嵌名、截图和抓取记录中的盘表章名。可预览分集切点，绝不改写 MKV 或创建目录。";
const PAGE_START: &str = "指定前一张图的本地第 1 项对应的全片章号（从 1 开始）。全片连续编号无需指定；每页重新编号或后续无编号页请指定。";
const NEXT_STEP: &str = "对照 pages[].imagePath 核对标题，保留 draft 中的 startNs，另组 {\"chapters\":[{\"name\":\"…\",\"startNs\":0},…]}，通过 stdin 交给 chapter apply --mkv TARGET.mkv --chapters - --dry-run --json。";

pub(super) fn schema(program: &str) -> Value {
    let mut image = schema_flag("--image", false, "path", "菜单截图，按页提供，最多 32 张");
    let mut start = schema_flag("--page-start", false, "integer", PAGE_START);
    let mut cut = schema_flag(
        "--cut",
        false,
        "integer",
        "从指定章号开始下一段（1 基，可重复）。须提供 --split-dir。",
    );
    cut["repeatable"] = json!(true);
    image["repeatable"] = json!(true);
    start["repeatable"] = json!(true);
    schema_command_entry(
        COMMAND,
        USAGE,
        DESCRIPTION,
        false,
        false,
        false,
        vec![
            schema_flag(
                "--source",
                false,
                "path",
                "与 chapter scan 相同的 MPLS、BDMV 目录、ISO 或 MKV 来源",
            ),
            schema_flag(
                "--mpls",
                false,
                "string",
                "指定播放列表编号，避免自动选择其他标题",
            ),
            schema_flag(
                "--job",
                false,
                "string",
                "抓取记录 jobId。与 --file-index 一起代替 --source。",
            ),
            schema_flag(
                "--file-index",
                false,
                "integer",
                "history check 返回的文件下标（从 0 开始）。",
            ),
            schema_flag(
                "--split-dir",
                false,
                "path",
                "按 MKV 真实章点构造 split.plan，交给 split --plan - --dry-run 核对。",
            ),
            cut,
            image,
            start,
            schema_flag(
                "--engine",
                false,
                "string",
                "auto（默认）、windows、paddle 或 manual（跳过 OCR）",
            ),
            schema_flag("--language", false, "string", "Windows OCR 语言标签"),
            schema_flag("--order", false, "string", ocr::ORDER_HELP),
            schema_flag(
                "--json",
                false,
                "boolean",
                "输出 pages、draft（candidate / missing / conflict）和 unassigned，不含图片字节",
            ),
            schema_flag("--help", false, "boolean", "显示帮助并退出"),
        ],
        vec![
            format!("{program} chapter review --job bd-42 --file-index 0 --json"),
            format!(
                "{program} chapter review --source /media/show.mkv --split-dir /media/episodes --cut 6 --json"
            ),
            format!(
                "{program} chapter review --source 00001.mpls --image p1.png --image p2.png --json"
            ),
            format!(
                "{program} chapter review --source disc.iso --mpls 00001 --image p1.png --image p2.png --page-start 7 --order column-rtl --json"
            ),
        ],
    )
}

struct PageInput {
    image: String,
    start: Option<usize>,
}

#[derive(Default)]
struct Options {
    source: Option<String>,
    job: Option<String>,
    file_index: Option<usize>,
    split_dir: Option<String>,
    cuts: Vec<usize>,
    mpls: Option<String>,
    pages: Vec<PageInput>,
    engine: Option<String>,
    language: Option<String>,
    order: Option<String>,
    json: bool,
    help: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut index = 0;
    while let Some(token) = args.get(index) {
        match token.as_str() {
            "--json" if !options.json => options.json = true,
            "--help" | "-h" if !options.help => options.help = true,
            "--json" | "--help" | "-h" => return Err(format!("参数 {token} 重复")),
            _ => {
                let flag = token
                    .strip_prefix("--")
                    .ok_or_else(|| format!("未知参数 {token}"))?;
                let (name, inline) = flag
                    .split_once('=')
                    .map_or((flag, None), |(key, value)| (key, Some(value)));
                let mut value = || ocr::take_value(args, &mut index, inline, name);
                match name {
                    "image" => {
                        if options.pages.len() >= MAX_PAGES {
                            return Err(format!("最多可提供 {MAX_PAGES} 张截图"));
                        }
                        options.pages.push(PageInput {
                            image: value()?,
                            start: None,
                        });
                    }
                    "page-start" => {
                        let page = options
                            .pages
                            .last_mut()
                            .ok_or("--page-start 必须放在对应的 --image 之后")?;
                        if page.start.is_some() {
                            return Err("同一张图不能重复指定 --page-start".into());
                        }
                        let start = value()?
                            .parse::<usize>()
                            .ok()
                            .filter(|start| *start > 0)
                            .ok_or("--page-start 必须是从 1 开始的章号")?;
                        page.start = Some(start);
                    }
                    "job" => ocr::set_once(&mut options.job, value()?, name)?,
                    "split-dir" => ocr::set_once(&mut options.split_dir, value()?, name)?,
                    "file-index" => {
                        let id = value()?
                            .parse::<usize>()
                            .map_err(|_| "--file-index 必须是非负整数")?;
                        if options.file_index.replace(id).is_some() {
                            return Err("--file-index 不能重复".into());
                        }
                    }
                    "cut" => {
                        let n = value()?
                            .parse::<usize>()
                            .ok()
                            .filter(|&n| n > 1)
                            .ok_or("--cut 需要大于 1 的起始章号")?;
                        options.cuts.push(n);
                    }
                    "source" => ocr::set_once(&mut options.source, value()?, name)?,
                    "mpls" => ocr::set_once(&mut options.mpls, value()?, name)?,
                    "engine" => ocr::set_once(&mut options.engine, value()?, name)?,
                    "language" => ocr::set_once(&mut options.language, value()?, name)?,
                    "order" => ocr::set_once(&mut options.order, value()?, name)?,
                    _ => return Err(format!("未知参数 {token}")),
                }
            }
        }
        index += 1;
    }
    ocr::validate_order(options.order.as_deref())?;
    Ok(options)
}

pub(super) fn run(program: &str, args: &[String]) -> CliOutcome {
    let invalid = |message: &str| usage_error(program, COMMAND, args_json_mode(args), message);
    let options = match parse(args) {
        Ok(options) => options,
        Err(message) => return invalid(&message),
    };
    if options.help {
        return ocr::help_outcome(
            options.json,
            format!(
                "{program} {USAGE}\n{DESCRIPTION}\n--job 与 --file-index（从 0 开始）一起代替 --source。\n--split-dir 只生成计划。--cut 指定下一集起始章（从 1 开始，可重复）。\n--image 可重复，最多 {MAX_PAGES} 张。\n--page-start {PAGE_START}\n--order {}\n--engine manual 仅核对图片和时间，不执行 OCR。\n{NEXT_STEP}\n",
                ocr::ORDER_HELP
            ),
            COMMAND,
            schema(program),
        );
    }
    match (&options.source, &options.job, options.file_index) {
        (Some(_), None, None) => {}
        (None, Some(_), Some(_)) if options.mpls.is_none() => {}
        _ => return invalid("请提供 --source，或同时指定 --job 与 --file-index"),
    }
    if !options.cuts.is_empty() && options.split_dir.is_none() {
        return invalid("--cut 需要 --split-dir");
    }
    if options.pages.is_empty()
        && (options.engine.is_some() || options.language.is_some() || options.order.is_some())
    {
        return invalid("使用 OCR 选项时还需要 --image");
    }
    let engine = options.engine.as_deref().unwrap_or("auto");
    if !matches!(engine, "auto" | "windows" | "paddle" | "manual") {
        return invalid("--engine 只支持 auto、windows、paddle 或 manual");
    }
    if engine == "manual" && (options.language.is_some() || options.order.is_some()) {
        return invalid("--engine manual 不接受 --language 或 --order");
    }
    match review(engine, &options) {
        Err((code, message)) => command_failure(program, COMMAND, options.json, code, &message),
        Ok(report) if options.json => CliOutcome::ok(pretty_json(&report)),
        Ok(report) => {
            let mut text = format!(
                "{} 页，{} 章，缺失 {}，冲突 {}，未定位 {}\n",
                report["pageCount"],
                report["chapterCount"],
                report["missingCount"],
                report["conflictCount"],
                report["unassignedCount"]
            );
            for page in report["pages"].as_array().into_iter().flatten() {
                text.push_str(&format!(
                    "第 {} 页：{}\n",
                    page["page"],
                    page["imagePath"].as_str().unwrap_or_default()
                ));
                for warning in page["warnings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    text.push_str(&format!("  提示：{warning}\n"));
                }
            }
            for row in report["draft"].as_array().into_iter().flatten() {
                let title = match row["status"].as_str() {
                    Some("conflict") => "[冲突]",
                    Some("missing") => "[缺失]",
                    _ => row["name"].as_str().unwrap_or_default(),
                };
                text.push_str(&format!(
                    "{}  {} ns  {title}\n",
                    row["number"], row["startNs"]
                ));
            }
            if let Some(cuts) = report["split"]["suggestedCuts"].as_array() {
                text.push_str(&format!(
                    "建议从以下章号开始下一集（从 1 开始）：{}\n",
                    json!(cuts)
                ));
            }
            if let Some(parts) = report["split"]["plan"]["segments"].as_array() {
                text.push_str(&format!(
                    "预览分成 {} 段，尚未导出。用 --json 查看 split.plan。\n",
                    parts.len()
                ));
            }
            for warning in report["warnings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                text.push_str(&format!("提示：{warning}\n"));
            }
            CliOutcome::ok(format!(
                "{text}用 --json 查看各项来源和原图坐标。\n{NEXT_STEP}\n"
            ))
        }
    }
}

type Failure = (i32, String);

fn ocr_failure(message: String) -> Failure {
    (ocr::exit_code_for_error(&message), message)
}

fn read_image(path: &Path) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| {
            file.take(image_ocr::MAX_IMAGE_BYTES + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|error| {
            (
                EXIT_SOURCE,
                format!("[OCR_IMAGE_INVALID] 无法读取菜单图片：{error}"),
            )
        })?;
    if bytes.len() as u64 > image_ocr::MAX_IMAGE_BYTES {
        return Err((
            EXIT_SOURCE,
            "[OCR_IMAGE_TOO_LARGE] 菜单图片超过 32 MiB".into(),
        ));
    }
    Ok(bytes)
}

fn dimensions(bytes: &[u8]) -> Result<(u32, u32), Failure> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| {
            (
                EXIT_SOURCE,
                format!("[OCR_IMAGE_INVALID] 图片格式无效：{error}"),
            )
        })?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|error| {
        (
            EXIT_SOURCE,
            format!("[OCR_IMAGE_INVALID] 图片无法解码或尺寸过大：{error}"),
        )
    })?;
    Ok((image.width(), image.height()))
}

#[derive(Serialize)]
struct Evidence {
    page: usize,
    #[serde(flatten)]
    candidate: ChapterCandidateDto,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    page: usize,
    image_path: String,
    width: u32,
    height: u32,
    engine: String,
    reading_order: &'static str,
    page_start: Option<usize>,
    warnings: Vec<String>,
    unassigned: Vec<ChapterCandidateDto>,
}

impl Page {
    fn merge(&mut self, candidates: Vec<ChapterCandidateDto>, slots: &mut [Vec<Evidence>]) {
        if self.page_start.is_none()
            && (self.reading_order == "numbered" || self.page == 1)
            && self.reading_order != "none"
        {
            self.page_start = Some(1);
        }
        for candidate in candidates.into_iter().filter(|candidate| !candidate.padded) {
            let slot = self
                .page_start
                .and_then(|start| slots.get_mut(start - 1 + candidate.index));
            if let Some(slot) = slot {
                slot.push(Evidence {
                    page: self.page,
                    candidate,
                });
            } else {
                self.unassigned.push(candidate);
            }
        }
        if !self.unassigned.is_empty() {
            self.warnings.push(if self.page_start.is_none() {
                "未指定本页起始章，不根据前页识别数量推断。请在本图后指定 --page-start。".into()
            } else {
                "部分候选超出来源章数，已保留在 unassigned，请核对编号及 --page-start。".into()
            });
        }
    }
}

fn read_page(
    input: &PageInput,
    number: usize,
    engine: &str,
    options: &Options,
    slots: &mut [Vec<Evidence>],
) -> Result<Page, Failure> {
    let path = ocr::resolve_image_path(&input.image).map_err(|message| (EXIT_USAGE, message))?;
    let path = image_ocr::validate_image_path(&path.to_string_lossy()).map_err(ocr_failure)?;
    let bytes = read_image(&path)?;
    let (width, height) = dimensions(&bytes)?;
    let mut page = Page {
        page: number,
        image_path: path.to_string_lossy().into_owned(),
        width,
        height,
        engine: "manual".to_owned(),
        reading_order: "none",
        page_start: input.start,
        warnings: Vec::new(),
        unassigned: Vec::new(),
    };
    if engine == "manual" {
        return Ok(page);
    }
    let result = chapter_menu::ocr_dto(
        &page.image_path,
        image_ocr::MAX_OCR_COUNT,
        options.language.as_deref(),
        Some(engine),
    );
    if read_image(&path)? != bytes {
        return Err((
            EXIT_SOURCE,
            "[CHAPTER_REVIEW_IMAGE_CHANGED] 识别期间图片已变更，请重新识别".into(),
        ));
    }
    match result {
        Ok(mut dto) => {
            if let Some(order) = &options.order {
                dto.select_order(order);
            }
            page.engine = dto.engine;
            page.reading_order = dto.reading_order;
            page.warnings = dto.warnings;
            page.merge(dto.candidates, slots);
        }
        Err(message)
            if engine == "auto"
                && matches!(
                    ocr::exit_code_for_error(&message),
                    EXIT_TOOL_MISSING | EXIT_OPERATION_FAILED
                ) =>
        {
            page.warnings
                .push(format!("OCR 不可用，请直接核对原图：{message}"));
        }
        Err(message) => return Err(ocr_failure(message)),
    }
    Ok(page)
}

fn draft_row(index: usize, start: u64, candidates: &[Evidence]) -> Value {
    let (status, name) = match candidates.first() {
        None => ("missing", None),
        Some(first)
            if candidates
                .iter()
                .all(|item| item.candidate.name == first.candidate.name) =>
        {
            ("candidate", Some(&first.candidate.name))
        }
        Some(_) => ("conflict", None),
    };
    json!({"number":index+1, "startNs":start, "status":status, "name":name, "candidates":candidates})
}

fn review(engine: &str, options: &Options) -> Result<Value, Failure> {
    let (source, item) = match (&options.job, options.file_index) {
        (Some(job), Some(index)) => guide::recording(job, index)?,
        _ => (
            options
                .source
                .clone()
                .ok_or_else(|| guide::invalid("缺少 --source"))?,
            None,
        ),
    };
    let scan = super::scan_chapters(&source, options.mpls.as_deref(), false)
        .map_err(|message| (chapter_error_code(&message), message))?;
    let starts: Vec<_> = scan.chapters.iter().map(|mark| mark.start_ns).collect();
    image_ocr::validate_count(starts.len()).map_err(ocr_failure)?;
    if starts.windows(2).any(|pair| pair[0] >= pair[1])
        || starts.iter().any(|start| *start > MAX_CHAPTER_START_NS)
    {
        return Err((
            EXIT_SOURCE,
            "[CHAPTER_REVIEW_INVALID_TIMES] 章节时间必须递增且不超过 100 小时".into(),
        ));
    }
    if let Some(index) = options
        .pages
        .iter()
        .position(|page| page.start.is_some_and(|start| start > starts.len()))
    {
        return Err((
            EXIT_USAGE,
            format!(
                "[CLI_INVALID_ARGUMENT] 第 {} 页 --page-start 超过来源章数 {}",
                index + 1,
                starts.len()
            ),
        ));
    }
    if scan.timestamp_source != "mkv" && options.split_dir.is_some() {
        return Err(guide::invalid("--split-dir 需要本地 MKV"));
    }
    let mut warnings = scan.warnings;
    if scan.auto_selected && scan.candidates.len() > 1 {
        warnings.push("已自动选择播放列表，请核对标题；可用 --mpls 指定。".to_owned());
    }
    let mut slots: Vec<_> = starts.iter().map(|_| Vec::new()).collect();
    let mut pages = Vec::new();
    for (index, input) in options.pages.iter().enumerate() {
        let number = index + 1;
        let page =
            read_page(input, number, engine, options, &mut slots).map_err(|(code, message)| {
                (
                    code,
                    format!("{message}（第 {number} 页：{}）", input.image),
                )
            })?;
        pages.push(page);
    }
    let mut draft: Vec<_> = starts
        .iter()
        .enumerate()
        .map(|(index, &start)| draft_row(index, start, &slots[index]))
        .collect();
    let names = item
        .as_ref()
        .map(|m| m.chapter_names.as_slice())
        .unwrap_or_default();
    guide::fill_names(&mut draft, &scan.embedded_names, names);
    let split = if scan.timestamp_source == "mkv" {
        guide::split_suggestions(
            &scan.playlist_path,
            &starts,
            scan.total_duration_ns,
            item.as_ref(),
            options,
            &mut warnings,
        )?
    } else {
        Value::Null
    };
    Ok(json!({
        "ok":true, "schema_version":REPORT_SCHEMA_VERSION, "command":COMMAND,
        "jobId":options.job, "fileIndex":options.file_index, "guide":item, "split":split,
        "playlistId":scan.playlist_id, "playlistPath":scan.playlist_path, "timestampSource":scan.timestamp_source,
        "embeddedNames":scan.embedded_names,
        "chapterCount":draft.len(), "pageCount":pages.len(), "requiresConfirmation":true,
        "missingCount":draft.iter().filter(|item| item["status"] == "missing").count(),
        "conflictCount":draft.iter().filter(|item| item["status"] == "conflict").count(),
        "unassignedCount":pages.iter().map(|page| page.unassigned.len()).sum::<usize>(),
        "pages":pages, "draft":draft, "warnings":warnings, "nextStep":NEXT_STEP
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(number: usize, start: Option<usize>, order: &'static str) -> Page {
        Page {
            page: number,
            image_path: format!("page-{number}.png"),
            width: 720,
            height: 480,
            engine: "windows".into(),
            reading_order: order,
            page_start: start,
            warnings: Vec::new(),
            unassigned: Vec::new(),
        }
    }

    fn candidate(number: usize, name: &str) -> ChapterCandidateDto {
        ChapterCandidateDto {
            index: number - 1,
            name: name.into(),
            source: "number_label".into(),
            label: Some(number as u32),
            line_text: Some(format!("{number} {name}")),
            x: 20.0,
            y: 70.0,
            width: 60.0,
            height: 20.0,
            padded: false,
        }
    }

    #[test]
    fn numbered_pages_preserve_gaps_and_absolute_chapter_positions_in_any_page_order() {
        let mut slots = [Vec::new(), Vec::new(), Vec::new()];
        let gap = ChapterCandidateDto {
            label: None,
            padded: true,
            source: "fallback".into(),
            ..candidate(2, "Chapter 2")
        };
        page(1, None, "numbered").merge(vec![gap, candidate(3, "Theme")], &mut slots);
        page(2, None, "numbered").merge(vec![candidate(1, "Theme")], &mut slots);
        assert_eq!(draft_row(0, 0, &slots[0])["candidates"][0]["page"], 2);
        let missing = draft_row(1, 123, &slots[1]);
        assert_eq!(missing["status"], "missing");
        assert_eq!(missing["startNs"], 123);
        assert!(missing["name"].is_null());
        assert!(slots[1].is_empty());
        let last = draft_row(2, 456, &slots[2]);
        assert_eq!(last["name"], "Theme");
        assert_eq!(last["candidates"][0]["page"], 1);
        assert_eq!(last["candidates"][0]["x"], 20.0);
    }

    #[test]
    fn overlaps_retain_each_source_but_only_disagreements_are_conflicts() {
        let mut slots = [Vec::new()];
        for number in 1..=2 {
            page(number, None, "numbered").merge(vec![candidate(1, "Title")], &mut slots);
        }
        let agreed = draft_row(0, 12, &slots[0]);
        assert_eq!(agreed["status"], "candidate");
        assert_eq!(agreed["name"], "Title");
        assert_eq!(slots[0].len(), 2);
        page(3, None, "numbered").merge(vec![candidate(1, "Other")], &mut slots);
        let conflict = draft_row(0, 12, &slots[0]);
        assert_eq!(conflict["status"], "conflict");
        assert!(conflict["name"].is_null());
        assert_eq!(conflict["candidates"][0]["name"], "Title");
        assert_eq!(conflict["candidates"][2]["name"], "Other");
    }

    #[test]
    fn globally_numbered_extra_titles_stay_on_the_source_page() {
        let mut slots = [Vec::new(), Vec::new(), Vec::new()];
        let mut first = page(1, None, "numbered");
        first.merge(
            vec![candidate(1, "Intro"), candidate(4, "Extra")],
            &mut slots,
        );
        assert_eq!(slots[0][0].candidate.name, "Intro");
        assert!(slots[1].is_empty() && slots[2].is_empty());
        assert_eq!(first.unassigned, [candidate(4, "Extra")]);
    }

    #[test]
    fn local_numbering_keeps_local_gaps_and_exposes_overflow() {
        let mut slots = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        let mut second = page(2, Some(2), "numbered");
        second.merge(
            vec![
                candidate(1, "Intro"),
                candidate(3, "End"),
                candidate(4, "Extra"),
            ],
            &mut slots,
        );
        assert!(slots[0].is_empty() && slots[2].is_empty());
        assert_eq!(slots[1][0].candidate.name, "Intro");
        assert_eq!(slots[3][0].candidate.name, "End");
        assert_eq!(second.unassigned[0].name, "Extra");
        assert!(!second.warnings.is_empty());
    }

    #[test]
    fn later_unnumbered_pages_never_guess_from_the_number_of_previous_hits() {
        let mut slots = [Vec::new(), Vec::new(), Vec::new()];
        let cell = ChapterCandidateDto {
            label: None,
            source: "ocr_line".into(),
            ..candidate(1, "Reprise")
        };
        page(1, None, "row-rtl").merge(vec![cell.clone()], &mut slots);
        let mut second = page(2, None, "row-rtl");
        second.merge(vec![cell.clone()], &mut slots);
        assert!(second.page_start.is_none());
        assert_eq!(second.unassigned, [cell.clone()]);
        assert!(second.warnings[0].contains("--page-start"));
        page(2, Some(3), "row-rtl").merge(vec![cell], &mut slots);
        assert_eq!(slots[0].len(), 1);
        assert!(slots[1].is_empty());
        assert_eq!(slots[2][0].page, 2);
    }

    #[test]
    fn starts_bind_to_the_latest_image_and_reject_invalid_arguments() {
        let parsed = parse(
            &[
                "--image=a.png",
                "--image",
                "b.png",
                "--page-start=7",
                "--image=c.png",
                "--page-start",
                "12",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(
            parsed
                .pages
                .iter()
                .map(|page| page.start)
                .collect::<Vec<_>>(),
            [None, Some(7), Some(12)]
        );
        for flags in [
            "--page-start=2 --image=a.png",
            "--image=a.png --page-start=2 --page-start=3",
            "--image=a.png --page-start=0",
            "--image=a.png --page-start=-1",
            "--image=a.png --page-start=text",
            "--image=a.png --image",
            "--image=a.png --output=ignored",
            "--image=a.png --order=rtl",
            "--image=a.png --engine=manual --language=en-US",
            "--image=a.png --engine=manual --order=row-ltr",
        ] {
            let args: Vec<_> = ["--source=00001.mpls", "--json"]
                .into_iter()
                .chain(flags.split_whitespace())
                .map(str::to_owned)
                .collect();
            let outcome = run("blushift", &args);
            assert_eq!(outcome.exit_code, EXIT_USAGE, "{flags}");
            let response: Value = serde_json::from_str(&outcome.stdout).unwrap();
            assert_eq!(response["error"]["code"], "CLI_INVALID_ARGUMENT");
        }
        assert!(parse(&vec!["--image=a.png".into(); MAX_PAGES]).is_ok());
        assert!(parse(&vec!["--image=a.png".into(); MAX_PAGES + 1]).is_err());
    }
}
