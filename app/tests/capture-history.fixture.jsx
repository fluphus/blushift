import { act, StrictMode, useState, useSyncExternalStore } from "react";
import { createRoot } from "react-dom/client";
import { chooseLanguage } from "../src/i18n/locale";
import { HostCapabilitiesProvider } from "../src/lib/hostCapabilities";
import { CaptureHintsActive, ExistingCaptureHint, OpenCaptureContext } from "../src/components/ExistingCaptureHint";
import { notifyCaptureHistoryChanged } from "../src/hooks/useCaptureHistoryRevision";
import { DiscMetadata } from "../src/components/DiscMetadata";
import { guidedTargets } from "../src/lib/episodeMetadata";
import { CaptureHistoryPanel } from "../src/components/CaptureHistoryPanel";
import { HeadlessReviews } from "../src/components/HeadlessReviews";
import { automation } from "../src/components/useDriveAutomation";
import { ToastProvider } from "../src/components/Toast";
import "../src/App.css";
import "../src/FlatTheme.css";
import "../src/Controls.css";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const main = document.querySelector("main");
const root = createRoot(main);
const calls = [];
let removed = false;
let removedAlbum = false;
let web = false;
let writable = false;
const files = [18, 17, 19].map((number) => ({
  path: "/media/vol2/episode" + number + ".mkv", titleId: number + 10, mpls: number,
  metadata: {
    titleId: number + 10, kind: "Episode", season: 1, episode: number, endEpisode: null,
    name: "Episode " + number, chapterNames: ["Title", "Interlude", "Ending"],
  },
}));
const record = {
  jobId: "bd-1", mode: "mkv", outcome: "success", name: "Vol 2", titleIds: [27, 28, 29],
  finishedAt: "2026-12-21T00:00:00Z", edition: { name: "Series" }, destination: "/media/vol2", files,
};
const available = [true, true, false];
const duplicate = {
  drive: "F", reason: "duplicate", reviewId: "pending-1", duplicateJobId: record.jobId,
  titles: {
    drive: "F", disc: { name: "DISC_2" },
    guide: {
      labels: [{ name: "光盘标题", language: "zho", number: 2, total: 4 }], matches: files.map(f => f.metadata),
      recommendedIds: [28], needsReview: false,
    },
    titles: files.map(f => ({ id: f.titleId, durationSeconds: 1472, segmentMap: "11,12,13,14,15,16,17,18,19,20" })),
  },
};
const album = {
  ...record, jobId: "cd-2", mode: "cd", name: "Encore", edition: null, destination: "/media/cd",
  files: [{ path: "/media/cd/01.flac" }, { path: "/media/cd/02.flac" }],
};

window.__TAURI_INTERNALS__ = {
  async invoke(command, args) {
    calls.push({ command, args });
    switch (command) {
      case "headless_status": return { active: false, phase: "review", reviews: [duplicate], settings: {} };
      case "capture_history_list": return removed ? [] : [record];
      case "capture_history_check": return args.query?.jobId === album.jobId || args.query?.kind === "cd"
        ? removedAlbum ? null : { record: album, available: [true, false] } : { record, available };
      case "capture_history_forget":
        if (args.jobId === album.jobId) removedAlbum = true;
        else removed = true;
        return;
      case "capture_history_write_nfos":
        return args.entries.map((entry) => record.files[entry.fileIndex].path + ".nfo");
      case "episode_write_nfos": return args.entries.map((entry) => entry.path + ".nfo");
      case "dialog_pick_file": return "/video/independent.mkv";
      case "chapter_tool_status": return { available: true, mkvmergeAvailable: true, message: "", downloadUrl: "" };
      case "chapter_ocr_engine_status": return { available: true, source: "portable", modelDir: "/test", installDir: "/test", version: "test", expectedDownloadBytes: 0, installedBytes: 0, warnings: [], files: [], missingFiles: [], invalidFiles: [] };
      case "chapter_scan": return {
        source: args.source, playlistPath: args.source, playlistId: null, timestampSource: "mkv",
        autoSelected: false, candidates: [], warnings: [], playitems: [], embeddedNames: ["Intro", "", ""],
        totalDurationNs: 90e9, chapters: [0, 30, 60].map((s, index) => ({ index, startNs: s * 1e9, durationNs: 30e9 })),
      };
      case "host_capabilities": return {
        host: web ? "webui" : "desktop_gui", smbBaseUrl: "",
        features: { chapterTools: true, mkvSplit: true, nativeDialog: !web, metadataScrape: true },
        commands: Object.fromEntries(["capture_history_list","capture_history_check","chapter_scan",
          ...writable ? ["capture_history_write_nfos", "capture_history_forget"] : [],
          ...web ? [] : ["capture_history_forget", "dialog_pick_file"]].map((key) => [key,{ available: true }])),
      };
      default: throw new Error("Unexpected IPC " + command);
    }
  },
};

const all = (selector) => [...main.querySelectorAll(selector)].filter((el) => !el.closest("[hidden]"));
const one = (selector) => all(selector)[0];
const seen = (command) => calls.filter((call) => call.command === command);
const last = (command) => seen(command).at(-1)?.args;
function check(value, message) {
  if (!value) throw new Error(message + "\n" + main.innerText.slice(0, 740));
}
async function click(selector, text = "") {
  const target = all(selector).find((item) => !item.disabled && item.textContent.includes(text));
  check(target, "Missing button " + selector + text);
  await act(() => target.click());
}
async function render(active) {
  await act(() => root.render(<StrictMode><ToastProvider><HostCapabilitiesProvider key={String(web) + String(writable)}>
    <CaptureHistoryPanel active={active} onMedia={() => { throw new Error("Unexpected disc access"); }} />
  </HostCapabilitiesProvider></ToastProvider></StrictMode>));
}

function LinkedHistory({ active = true }) {
  const [job, setJob] = useState(null);
  const snapshot = useSyncExternalStore(automation.subscribe, automation.getSnapshot);
  return (
    <OpenCaptureContext.Provider value={setJob}>
      <HeadlessReviews state={{ ...snapshot, canResolve: true }} />
      <CaptureHintsActive.Provider value={active}>
        <ExistingCaptureHint query={{ kind: "cd", toc: { tracks: [] } }} />
      </CaptureHintsActive.Provider>
      <CaptureHistoryPanel active={true} requestedJobId={job} onRequestHandled={() => setJob(null)} />
    </OpenCaptureContext.Provider>
  );
}

async function verify() {
  await render(false);
  check(!seen("capture_history_list").length, "An inactive page must not enumerate history");
  await render(true);
  check(one(".history-entry") && !seen("capture_history_check").length, "Listing should not stat media");
  await click(".history-entry");
  check(last("capture_history_check").query.jobId === "bd-1" && all(".history-file").length === 2,
    "Only checked files should be available");
  check(!seen("chapter_scan").length && !seen("episode_write_nfos").length, "Opening a receipt is passive");
  await click(".metadata-toggle");
  check(all(".episode-match").length === 2 && one(".episode-match").textContent.includes("Episode 17"),
    "Offline assignments should use the issue order");
  await click(".episode-confirm button");
  check(last("episode_write_nfos").entries.map((item) => item.episode).join() === "17,18", "Wrong catalog binding");
  await click(".history-file button", "章节命名");
  await click('[data-chapter-action="manual-scan"]');
  check(last("chapter_scan").source === files[0].path && last("chapter_scan").mplsId == null,
    "After eject, scan only the selected local file");
  await click('[data-chapter-action="fill-guide-names"]');
  check(one('[data-chapter-row-input="0"]').value === "Intro" &&
    one('[data-chapter-row-input="1"]').value === "Interlude", "Only fill blank rows");
  await render(false);
  await render(true);
  check(one('[data-chapter-row-input="1"]').value === "Interlude", "Navigation discarded an edit");
  await click(".history-file button", "无损拆分");
  check(one(".mkv-split") && !seen("chapter_apply").length && !seen("chapter_mkv_split").length,
    "Switching tools must not start writing");
  await click(".history-actions button", "移除记录");
  check(!seen("capture_history_forget").length, "History must be confirmed");
  await click(".history-actions button", "确认移除");
  check(last("capture_history_forget").jobId === record.jobId && !one(".history-entry"), "Removed the wrong entry");
  await click(".history-heading button", "打开 MKV");
  check(main.innerText.includes("independent.mkv"), "Open an unrelated MKV directly");
  removed = false;
  web = true;
  await render(true);
  await click(".history-entry");
  check(!one(".history-actions") && !main.innerText.includes("打开目录"), "Read-only WebUI leaked host controls");
  await click(".metadata-toggle");
  check(!one(".episode-confirm button"), "Read-only WebUI exposed a write");
  await click(".history-file button", "章节命名");
  await click('[data-chapter-action="manual-scan"]');
  await click('[data-chapter-action="fill-guide-names"]');
  const write = one('[data-chapter-action="apply"]');
  check(write.disabled && write.title.includes("无法写入"), "Chapter preview requires separate write permission");
  await click(".history-file button", "无损拆分");
  await click(".mkv-split-each");
  const split = one(".mkv-split-export");
  check(split.disabled && split.title.includes("仅可预览"), "The split feature cannot override a read-only command");
  check(!seen("chapter_apply").length && !seen("chapter_mkv_split").length, "Read-only tools submitted a write");
  for (const language of ["en", "ja", "zh-CN"]) {
    await act(() => chooseLanguage(language));
    await render(true);
    check(main.scrollWidth <= main.clientWidth + 1, "Page overflow in " + language);
  }
  writable = true;
  await render(true);
  await click(".history-entry");
  await click(".metadata-toggle");
  await click(".episode-title-edit");
  const input = one(".episode-title-input");
  await act(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(input, "Corrected Title");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(() => input.blur());
  check(one(".episode-title-edit").textContent === "Corrected Title", "Manual correction lost");
  await click(".episode-confirm button");
  const batch = last("capture_history_write_nfos");
  check(batch.jobId === record.jobId && batch.entries.length === 2 &&
    batch.entries.map((item) => item.fileIndex).join() === "1,0" &&
    batch.entries[0].title === "Corrected Title" && batch.entries.every((item) => !("path" in item)),
    "The server should receive only checked receipt positions and edited details");
  await act(() => root.render(<StrictMode><ToastProvider><HostCapabilitiesProvider>
    <LinkedHistory />
  </HostCapabilitiesProvider></ToastProvider></StrictMode>));
  await act(() => new Promise(resolve => setTimeout(resolve, 350)));
  await click(".existing-capture button");
  check(last("capture_history_check").query.jobId === album.jobId, "Duplicate link opened the wrong record");
  check(all(".history-file").length === 2 && all(".external-play-btn").length === 1
    && all(".history-file")[1].textContent.includes("已移动"), "Missing audio cannot be played");
  await click(".history-heading button", "抓取记录");
  await click(".history-entry");
  await click(".history-file button", "章节命名");
  await click('[data-chapter-action="manual-scan"]');
  await click('[data-chapter-action="fill-guide-names"]');
  await click(".existing-capture button");
  check(one('[data-chapter-row-input="1"]').value === "Interlude", "A duplicate link discarded edits");
  await click(".history-page .hint-line button", "取消");
  check(one('[data-chapter-row-input="1"]').value === "Interlude", "Dismissing navigation discarded edits");
  await click(".existing-capture button");
  await click(".history-page .hint-line button", "切换记录");
  check(one(".history-heading").textContent.includes("Encore"), "Explicit history switch did not open the album");
  await click(".history-actions button", "移除记录");
  check(!one(".existing-capture") && removedAlbum, "A forgotten record remained linked");
  await act(() => new Promise(resolve => setTimeout(resolve, 350)));
  check(!one(".existing-capture"), "Forgotten link resurfaced after the new check");
  const setVisible = (active) => act(() => root.render(<StrictMode><ToastProvider><HostCapabilitiesProvider>
    <LinkedHistory active={active} />
  </HostCapabilitiesProvider></ToastProvider></StrictMode>));
  await setVisible(false);
  const checks = seen("capture_history_check").length;
  const lists = seen("capture_history_list").length;
  removedAlbum = false;
  await act(() => notifyCaptureHistoryChanged());
  await act(() => new Promise(resolve => setTimeout(resolve, 350)));
  check(seen("capture_history_check").length === checks && seen("capture_history_list").length === lists + 1,
    "A completed job should refresh the visible list only");
  await setVisible(true);
  await act(() => new Promise(resolve => setTimeout(resolve, 350)));
  check(one(".existing-capture"), "Revisiting a drive should recheck the current media");
  removedAlbum = true;
  await click(".existing-capture button");
  check(one(".history-page [role=alert]")?.textContent.includes("已移除") && one(".history-entry"),
    "A stale link should keep the explanation alongside the refreshed history");
  await click(".history-heading button", "刷新");
  check(!one(".history-page [role=alert]"), "An explicit refresh should clear the stale link notice");
  removedAlbum = false;
  await act(() => notifyCaptureHistoryChanged());
  await act(() => new Promise(resolve => setTimeout(resolve, 350)));
  check(one(".existing-capture"), "The matching receipt should be visible again");
  removedAlbum = true;
  await act(() => window.dispatchEvent(new Event("focus")));
  await act(() => new Promise(resolve => setTimeout(resolve, 350)));
  check(!one(".existing-capture"), "External deletion still visible on window focus");
  await act(() => automation.refresh());
  check(one(".automation-review-heading")?.textContent.includes("光盘标题") &&
    one(".automation-review-heading").textContent.includes("2 / 4"), "The pending disc must use local labels");
  await click(".automation-review-reason button", "展开片段顺序");
  check(getComputedStyle(one(".automation-title-segments")).whiteSpace === "normal", "Segment order remained clipped");
  await click(".automation-title input");
  await click(".automation-review-reason button", "查看记录");
  check(last("capture_history_check").query.jobId === duplicate.duplicateJobId &&
    one(".history-heading")?.textContent.includes("Vol 2"), "The pending task linked to the wrong record");
  await click(".history-heading button", "抓取记录");
  check(one(".automation-title input").checked && !seen("headless_resolve_review").length,
    "Looking up a duplicate must not submit or change the pending selection");
  const targets = guidedTargets(files.map((file, slot) => ({ path: file.path, titleId: file.titleId,
    slot, fileName: file.path.split("/").pop() })), [
    files[0].metadata, files[1].metadata, { ...files[2].metadata, episode: 1, season: 0, name: "Bonus" },
  ]);
  web = false;
  await act(() => root.render(<StrictMode><ToastProvider><HostCapabilitiesProvider key="desktop-seasons">
    <DiscMetadata targets={targets} keyword="Series" disabled={false} catalogName="Series" />
  </HostCapabilitiesProvider></ToastProvider></StrictMode>));
  await click(".metadata-toggle");
  check(all(".episode-match").length === 2, "Special mixed into normal episodes");
  await click(".episode-title-edit");
  const edit = one(".episode-title-input");
  await act(() => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(edit, "Corrected #17");
    edit.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(() => edit.blur());
  const selectSeason = (value) => act(() => {
    const select = one("select[aria-label=盘内分集]");
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await selectSeason("0");
  check(all(".episode-match").length === 1 && one(".episode-match").textContent.includes("S00E01"),
    "Specials must keep their own numbering");
  await click(".episode-confirm button");
  const bonus = last("episode_write_nfos").entries;
  check(bonus.length === 1 && bonus[0].season === 0 && bonus[0].path === files[2].path, "Wrong bonus target");
  await selectSeason("1");
  check(one(".episode-title-edit").textContent === "Corrected #17", "Switching seasons discarded the correction");
  await click(".episode-confirm button");
  const regular = last("episode_write_nfos").entries;
  check(regular.length === 2 && regular[0].title === "Corrected #17" && regular.every((e) => e.season === 1),
    "Regular assignments mixed with specials");
  check(!calls.some(({command}) => /^(disc_|makemkv_|cd_|tmdb_|bgm_)/.test(command)),
    "Opening a saved file unexpectedly touched a drive or network source");
  await act(() => root.unmount());
}
verify().then(
  () => { document.querySelector("#result").textContent = "PASS"; },
  (error) => { document.querySelector("#result").textContent = error.stack ?? String(error); },
);
