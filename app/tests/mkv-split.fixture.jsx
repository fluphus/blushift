import { act } from "react";
import { createRoot } from "react-dom/client";
import { chooseLanguage } from "../src/i18n/locale";
import { HostCapabilitiesProvider } from "../src/lib/hostCapabilities";
import { MkvSplitCard } from "../src/components/MkvSplitCard";
import { DepsPanel } from "../src/components/DepsPanel";
import { ToastProvider } from "../src/components/Toast";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const web = window.__BLUSHIFT_WEBUI__;
const root = createRoot(document.querySelector("main"));
const one = (selector) => document.querySelector(selector);
const check = (ok, message) => { if (!ok) throw new Error(message); };
const calls = [];
const requests = (cmd) => calls.filter(({ command }) => command === cmd).map(({ args }) => args);
const path = "/rips/Series.mkv";
let platform = "windows-x86_64";
let tools = { available: false, mkvmergeAvailable: true, mkvextractAvailable: false, flacAvailable: false };
let managedDirectory = null;
let pickedDirectory = null;
let flacDamaged = false;
let dryRun = false;
let trackHints = {};
let split, install, progress;
const desktopCommands = ["deps_install", "deps_cancel_install", "deps_check_updates", "deps_install_latest",
  "chapter_set_tool_directory", "dialog_pick_folder"];
const commands = ["chapter_scan", "chapter_tool_status", "chapter_mkv_split", "chapter_mkv_split_cancel",
  ...(web ? [] : desktopCommands)];

window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
window.__TAURI_INTERNALS__ = {
  transformCallback: (fn) => fn,
  async invoke(command, args) {
    calls.push({ command, args });
    switch (command) {
      case "plugin:event|listen":
        if (args.event === "mkvsplit://progress") progress = args.handler;
        return calls.length;
      case "plugin:event|unlisten": return;
      case "host_capabilities": return {
        host: web ? "webui" : "desktop_gui",
        features: { depsInstall: !web, nativeDialog: !web, mkvSplit: !dryRun,
          mkvSplitFlac: !dryRun, mkvSplitSubtitles: !dryRun },
        commands: Object.fromEntries(commands.map((name) =>
          [name, { available: !dryRun || !name.startsWith("chapter_mkv_split") }])),
      };
      case "chapter_tool_status": return tools;
      case "dialog_pick_folder": return pickedDirectory;
      case "chapter_set_tool_directory":
        if (args.directory !== managedDirectory) throw "[MKVTOOLNIX_DIRECTORY_INVALID] diagnostic";
        tools = { ...tools, mkvextractAvailable: true, configuredDirectory: args.directory };
        return tools;
      case "chapter_scan": return {
        ...trackHints,
        source: path, playlistId: null, playlistPath: path, timestampSource: "mkv",
        chapters: [0, 15e9].map((startNs, index) => ({ index, startNs, durationNs: 15e9 })),
        embeddedNames: ["", ""], playitems: [], totalDurationNs: 30e9, candidates: [], warnings: [],
      };
      case "app_info": return { platform };
      case "resolve_mpv_path":
      case "resolve_jre_home":
      case "deps_keydb_status":
      case "chapter_ocr_engine_status": return null;
      case "vendor_links": return [];
      case "deps_check_updates": return {
        checkedAt: "2026-01-01T00:00:00Z", notes: [], error: null,
        items: ["flac", "mpv"].map((id) => ({ componentId: id, displayName: "update-" + id, notes: "", error: null })),
      };
      case "deps_status": return { components: [
        { id: "mkvtoolnix", state: "installed", healthy: !!managedDirectory || tools.mkvextractAvailable,
          installedPath: managedDirectory, installable: true },
        { id: "flac", label: "Windows FLAC", state: flacDamaged ? "installed" : "missing",
          healthy: flacDamaged ? false : null, installable: true,
          sourceUrls: [], error: null, source: "none", acquisition: "online-archive", version: "1.5.0" },
      ] };
      case "deps_install":
        if (args.componentId === "flac") {
          install = Promise.withResolvers();
          await install.promise;
          tools = { ...tools, flacAvailable: true };
        } else if (args.componentId === "mkvtoolnix") {
          tools = { ...tools, mkvextractAvailable: true };
        }
        return {};
      case "chapter_mkv_split":
        split = Promise.withResolvers();
        return split.promise;
      default: throw new Error("未模拟的 IPC " + command);
    }
  },
};

const show = (key = "split") => act(() => root.render(
  <HostCapabilitiesProvider key={String(dryRun)}><ToastProvider>
    <MkvSplitCard key={key} mkvPath={path} mkvFileName="Series.mkv" source={path}
      sourceReason={null} titles={null} selected={new Set()} busy={false} />
  </ToastProvider></HostCapabilitiesProvider>,
));
const submit = () => one(".mkv-split-export");
const setup = () => one(".mkv-tool-setup");
const click = (element) => act(() => element.click());
const chooseEach = () => click(one(".mkv-split-each"));
const expand = async (tool = "flac") => {
  const details = one(".mkv-split-helpers");
  check(details?.textContent.includes(tool), "状态应提示所缺辅助工具");
  await act(async () => {
    const opened = new Promise((resolve) => details.addEventListener("toggle", resolve, { once: true }));
    details.querySelector("summary").click();
    await opened;
  });
};
const event = (phase, percent) => act(() => progress({
  payload: { jobId: "split", phase, percent, message: "raw diagnostic" },
}));
const complete = (counts) => act(() => {
  const { request } = requests("chapter_mkv_split").at(-1);
  split.resolve({
    ...request, ...counts, jobId: "split", toolPath: "mkvmerge", toolSource: "path",
    partsSpec: "parts:test", elapsedMs: 1000, warnings: [], message: "raw result",
    outputs: request.segments.map(({ fileName, ranges }, index) => ({
      index, fileName, path: "/rips/" + fileName, ...ranges[0], durationNs: 15e9, sizeBytes: 512,
    })),
  });
});

async function run() {
  await show();
  await chooseEach();
  const planNote = () => one(".mkv-split-table-head").textContent;
  check(planNote().includes("无损重编码") && planNote().includes("下一集接续"), "输出计划说明 FLAC 与跨集字幕处理");
  check(!submit().disabled && !requests("deps_status").length, "普通拆分只需要 mkvmerge，不能自行查询安装包");
  await expand();
  check(!submit().disabled && !requests("deps_install").length, "展开提示不能阻塞拆分或触发安装");
  if (web) {
    check(setup().textContent.includes("服务器") && setup().textContent.includes("PATH") &&
      !setup().querySelector(".primary") && !setup().textContent.includes("选择已有目录"), "WebUI 应提示服务器安装");
  } else {
    check(setup().textContent.includes("修复 MKVToolNix") && setup().textContent.includes("安装 flac"),
      "损坏组件应提供修复，缺少的编码器应提供安装");
  }
  await click(submit());
  await act(() => { split.reject("[MKVEXTRACT_NOT_FOUND] diagnostic"); });
  check(one(".mkv-split-error-hint").textContent.includes("同一目录") && !submit().disabled, "应可按缺失工具提示修复并重试");
  if (web) {
    check(one(".mkv-split-error-hint").textContent.includes("服务器"), "WebUI 失败后仍应指向服务器");
    check(![...desktopCommands, "deps_status", "app_info"].some((id) => requests(id).length), "WebUI 不调用安装、选择目录或本机探测");
    tools = { ...tools, mkvextractAvailable: true, flacAvailable: true };
    await click(setup().querySelector(".ghost"));
    check(!setup() && !one(".mkv-split-error") && !submit().disabled, "服务器修复后允许只读重检");
  } else {
    await click(setup().querySelector(".primary"));
    await click(setup().querySelector(".primary"));
    const installs = requests("deps_install");
    check(installs.map((x) => x.componentId).join() === "mkvtoolnix,flac" &&
      installs.every((x) => x.offlineZip === null && x.overrideSha256 === null), "使用既有安装契约");
    check(!submit().disabled, "安装 flac 时已有的 mkvmerge 仍可用");
    await act(() => { install.resolve(); });
    check(!setup() && !submit().disabled && !one(".mkv-split-error"), "重新检测后应清除已修复的工具错误并保留拆分计划");
  }
  await click(submit());
  const [first, retry] = requests("chapter_mkv_split");
  check(JSON.stringify(first) === JSON.stringify(retry) && retry.request.segments.length === 2, "重试不得更改请求");
  await act(() => chooseLanguage("en"));
  await show();
  check(planNote().includes("re-encoded losslessly") && planNote().includes("continue in the next episode"),
    "英文计划说明应与实际处理一致");
  await event("future_stage", -1);
  check(one(".mkv-split-progress-head").textContent.includes("Splitting…") &&
    one(".mkv-split-progress-track").getAttribute("aria-valuenow") === "0", "未知阶段使用本地化兜底，进度不得越界");
  for (const [phase, percent, label] of [
    ["analyzing", 3, "Analyzing"], ["extracting", 12, "Extracting FLAC"], ["audio", 24, "FLAC"],
    ["subtitles", 42, "subtitle"], ["splitting", 60, "Splitting"], ["remuxing", 80, "Remuxing"],
    ["verifying", 94, "Verifying"],
  ]) {
    await event(phase, percent);
    const heading = one(".mkv-split-progress-head").textContent;
    check(heading.includes(label) && heading.includes(percent + "%") && !heading.includes("raw diagnostic") &&
      one(".mkv-split-progress-track").getAttribute("aria-valuenow") === String(percent), "进度应使用 phase 与 percent " + phase);
  }
  await act(() => chooseLanguage("ja"));
  await show();
  check(planNote().includes("再エンコード") && planNote().includes("引き継ぎ"), "日文计划说明应与实际处理一致");
  check(one(".mkv-split-progress-head").textContent.includes("検証中"), "已有进度应随语言切换");
  await complete({ flacTrackCount: 1, subtitleTrackCount: 3 });
  const summary = () => one(".mkv-split-result-title .mkv-split-note")?.textContent;
  check(summary().includes("1 トラック") && summary().includes("3 トラック"), "显示实际重建轨数");
  await act(() => chooseLanguage("en"));
  await show();
  check(summary().includes("1 FLAC track ·") && summary().includes("3 subtitle tracks"), "轨数应使用英语单复数");
  await act(() => chooseLanguage("zh-CN"));
  await show();
  check(summary().includes("1 条 FLAC 音轨") && summary().includes("3 条字幕轨"), "结果应跟随界面语言");

  tools = { available: true, mkvmergeAvailable: true };
  await show("legacy");
  await chooseEach();
  check(!one(".mkv-split-helpers") && !submit().disabled, "旧后端没有辅助状态时不能报缺失");
  await click(submit());
  await complete({ flacTrackCount: 0 });
  check(!summary(), "零值或省略的计数不应显示重建说明");

  tools = { ...tools, mkvextractAvailable: true, flacAvailable: true };
  await show("stale");
  await chooseEach();
  await click(submit());
  tools = { ...tools, flacAvailable: false };
  flacDamaged = true;
  await act(() => { split.reject("[FLAC_NOT_FOUND] diagnostic"); });
  check(one(".mkv-split-error-hint").textContent.includes("PATH") && !submit().disabled,
    "导出时工具已丢失，应重新检测并保留当前计划");
  check(web ? setup().textContent.includes("服务器") : setup().textContent.includes("修复 flac"),
    "失效的 flac 安装应提示修复，WebUI 应提示在服务器上操作");
  flacDamaged = false;
  tools = { ...tools, flacAvailable: true };
  await click(setup().querySelector(".ghost"));
  check(!one(".mkv-split-error") && !setup(), "重新检测到 flac 应清除错误");

  const previousTools = tools;
  const submitted = requests("chapter_mkv_split").length;
  const installed = requests("deps_install").length;
  tools = { ...tools, mkvextractAvailable: false, flacAvailable: false };
  trackHints = { flacTrackIds: [], subtitleTrackIds: [] };
  await show("plain-header");
  await chooseEach();
  check(!one(".mkv-split-helpers") && !planNote().includes("FLAC") && !planNote().includes("跨集字幕") &&
    !submit().disabled, "已确认不需要重建的轨道时不展示辅助工具提示");
  trackHints = { flacTrackIds: [1], subtitleTrackIds: [2] };
  await show("flac-header");
  await chooseEach();
  check(one(".mkv-split-helpers")?.open && setup() && submit().disabled &&
    planNote().includes("FLAC"), "已识别 FLAC 时应在导出前展开修复提示");
  check(setup().querySelectorAll(".primary").length === (web ? 0 : 1), "同一工具提示仅保留一个主要操作");
  await click(submit());
  check(requests("chapter_mkv_split").length === submitted && requests("deps_install").length === installed,
    "轨道预检不能启动拆分或自行安装");
  tools = previousTools;
  await click(setup().querySelector("button.ghost:last-of-type"));
  check(!setup() && !submit().disabled, "重新检测工具后直接使用已编辑的计划");
  trackHints = {};
  if (web) {
    dryRun = true;
    tools = { ...tools, flacAvailable: false, mkvextractAvailable: false };
    const before = requests("chapter_mkv_split").length;
    await show("dry-run");
    await chooseEach();
    check(submit().disabled && one(".mkv-split-apply-info").textContent.includes("仅可预览") &&
      !one(".mkv-split-helpers") && !setup() && !planNote().includes("FLAC"), "只读时应保留计划预览，隐藏安装引导和导出承诺");
    await click(submit());
    check(requests("chapter_mkv_split").length === before, "只读 WebUI 不得提交拆分");
    dryRun = false;
  } else {
    managedDirectory = "D:/Managed/MKVToolNix";
    tools = { ...tools, mkvextractAvailable: false, mkvmergeSource: "configured_directory",
      configuredDirectory: "D:/Other" };
    await show("custom");
    await chooseEach();
    await expand("mkvextract");
    check(!setup().querySelector(".primary") && setup().textContent.includes("完整 MKVToolNix"),
      "已安装完整包时应引导切换目录，避免重复安装");
    pickedDirectory = "D:/Invalid";
    await click(setup().querySelector("button"));
    const { options } = requests("dialog_pick_folder").at(-1);
    check(options.defaultPath === managedDirectory && options.title.includes("mkvextract"),
      "手选目录应定位完整的托管包，并提示所需文件");
    check(setup().querySelector('[role="alert"]').textContent.includes("目录无效") && !submit().disabled,
      "选错目录应给出本地化提示，普通拆分仍可用");
    pickedDirectory = managedDirectory;
    await click(setup().querySelector("button"));
    check(!setup() && !submit().disabled && requests("deps_install").length === 2, "切换成功后应直接复用已有工具");

    tools = { ...tools, mkvextractAvailable: false, mkvmergeSource: "env_override" };
    await show("override");
    await expand("mkvextract");
    check(setup().textContent.includes("环境变量") && setup().querySelectorAll("button").length === 1,
      "环境变量覆盖时应提示修正实际路径，只保留重新检测");
    managedDirectory = null;
    platform = "linux-x86_64";
    tools = { ...tools, mkvextractAvailable: true, flacAvailable: false };
    await show("linux");
    await expand();
    check(setup().textContent.includes("PATH") && !setup().querySelector(".primary"),
      "非 Windows 平台即使报告可安装也不能推荐 Windows 编码器包");
  }
  tools = { available: true, mkvmergeAvailable: true, mkvextractAvailable: true,
    mkvextractPath: "/test/mkvextract", flacAvailable: false };
  for (const host of ["linux-x86_64", "windows-x86_64"]) {
    const windows = host === "windows-x86_64";
    await act(() => root.render(
      <HostCapabilitiesProvider><ToastProvider>
        <DepsPanel key={host} platform={host} probe={[]} probeAt={null} busy={false} onRefresh={() => {}} />
      </ToastProvider></HostCapabilitiesProvider>,
    ));
    check(one(".deps-ext-item").textContent.includes("/test/mkvextract"), "运行环境列出实际工具路径");
    check(!!one(".deps-card-grid") === windows, "只在支持的平台展示托管 flac 组件卡");
    if (web) {
      check(!one(".deps-updates") && !setup().querySelector(".primary") && setup().textContent.includes("服务器"),
        "WebUI 运行环境只提示服务器处理");
    } else {
      check((setup().querySelector(".primary")?.textContent === "安装 flac") === windows, "运行环境和拆分卡的托管安装条件应一致");
      await click(one(".deps-updates .card-head button"));
      const updates = one(".deps-update-list").textContent;
      check(updates.includes("update-mpv") && updates.includes("update-flac") === windows,
        "不支持的平台不推荐 Windows 编码器更新，不影响其他组件");
    }
  }
  if (web) check(!desktopCommands.some((cmd) => requests(cmd).length), "WebUI 不执行桌面操作");
  document.querySelector("#result").textContent = "PASS";
}

run().catch((error) => { document.querySelector("#result").textContent = error.stack ?? String(error); });
