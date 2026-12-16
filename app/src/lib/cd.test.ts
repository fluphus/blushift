// 运行：node app/src/lib/cd.test.ts
import {
  arVerificationPresentation, cdArchiveVerificationSummary, cdTrackCopyPresentation,
  ctdbArchiveTag, ctdbRepairBadgeClass, ctdbRepairDetailText,
  ctdbRepairOutcomeKind, ctdbRepairStatusLabel, ctdbVerificationPresentation,
} from "./cd.ts";
import type { CdArResultDto, CdCtdbRepairResultDto, CdCtdbResultDto } from "./types.ts";

type Presentation = ReturnType<typeof arVerificationPresentation>;

function equal(actual: unknown, expected: unknown, name: string): void {
  if (actual !== expected) {
    throw new Error(`${name}，预期 ${JSON.stringify(expected)}，实际 ${JSON.stringify(actual)}`);
  }
}

function expectRow(name: string, actual: Presentation, expected: Omit<Presentation, "title">): void {
  equal(actual.tone, expected.tone, `${name}颜色`);
  equal(actual.label, expected.label, `${name}徽标`);
  equal(actual.detail, expected.detail, `${name}详情`);
}

const arBase: CdArResultDto = {
  status: "notChecked",
  outcome: "not_checked",
  outcomeBadge: "gray",
  summary: "AccurateRip: not checked",
  totalTracks: 8,
  verifiedTracks: 0,
  maxConfidence: 0,
  recordCount: 0,
  message: null,
};

const ctdbBase: CdCtdbResultDto = {
  status: "unavailable",
  outcome: "server_error",
  outcomeBadge: "yellow",
  summary: "CTDB 未校验",
  confidence: null,
  trackCrcsAvailable: false,
};

const unverifiedOutcomes = [
  [
    "network_failure", "offline", "yellow", "warn", "未校验",
    "网络连接失败，无法据此判断抓轨质量",
  ],
  ["rate_limited", "error", "yellow", "warn", "未校验", "服务器限流"],
  ["unverified_offline", "offline", "yellow", "warn", "未实时校验", "离线或缓存结果"],
  ["server_error", "error", "yellow", "warn", "未校验", "服务器错误"],
  ["redirect_rejected", "error", "yellow", "warn", "未校验", "重定向被拒绝"],
  ["not_in_database", "notListed", "gray", "neutral", "数据库未收录", "无法校验"],
  ["cancelled", "offline", "gray", "neutral", "未校验", "已取消或查询预算耗尽"],
  ["not_checked", "notChecked", "gray", "neutral", "未校验", undefined],
] as const;

for (const [outcome, status, outcomeBadge, tone, label, detail] of unverifiedOutcomes) {
  const ar = arVerificationPresentation({ ...arBase, status, outcome, outcomeBadge }, true);
  expectRow(`AR ${outcome}`, ar, { tone, label, detail });
  const ctdbStatus = outcome === "not_in_database" ? "unknown" : "unavailable";
  const ctdb = ctdbVerificationPresentation(
    { ...ctdbBase, status: ctdbStatus, outcome, outcomeBadge },
    true,
  );
  expectRow(`CTDB ${outcome}`, ctdb, { tone, label, detail });
}

const arExact: CdArResultDto = {
  ...arBase,
  status: "verified",
  outcome: "verified",
  outcomeBadge: "green",
  verifiedTracks: 8,
  maxConfidence: 18,
  recordCount: 2,
  summary: "AccurateRip: Accurately ripped (confidence 18) [8/8 tracks, 2 pressings, v1/v2 8/2]",
};
const exactAr = arVerificationPresentation(arExact, false);
expectRow("AR 全部命中", exactAr, {
  tone: "ok", label: "精确匹配", detail: "8/8 轨匹配 · confidence 18",
});
equal(exactAr.title, arExact.summary, "AR 保留压片数和 v1/v2 命中数");

for (const offsetVerified of [true, false]) {
  const partial = arVerificationPresentation(
    {
      ...arExact,
      status: "partial",
      outcome: "partial",
      outcomeBadge: "yellow",
      verifiedTracks: 3,
      summary: "AccurateRip: Partially accurate ripped (3/8 tracks, confidence 18)",
    },
    offsetVerified,
  );
  expectRow(`AR 部分命中，偏移验证=${offsetVerified}`, partial, {
    tone: "warn", label: "部分轨道匹配", detail: "3/8 轨匹配 · confidence 18",
  });
}

const staleNote = "[stale-cache-fallback] 网络/服务器失败，回退 25.5 小时前的过期缓存结果";
const cachedSummary = `${arExact.summary} — ${staleNote}`;
const cachedAr = arVerificationPresentation({ ...arExact, summary: cachedSummary, message: staleNote }, true);
equal(cachedAr.detail, "8/8 轨匹配 · confidence 18 · 过期缓存", "AR 保留缓存提示");
equal(cachedAr.title, cachedSummary, "AR 摘要已含缓存诊断");

const arMiss: CdArResultDto = {
  ...arBase,
  status: "notVerified",
  outcome: "checksum_mismatch",
  outcomeBadge: "red",
  summary: "AccurateRip: Cannot be verified as accurate (0/8 tracks matched)",
};
const ctdbMiss: CdCtdbResultDto = {
  ...ctdbBase,
  status: "mismatch",
  outcome: "checksum_mismatch",
  outcomeBadge: "red",
  summary: "CTDB mismatch（本地 1234ABCD ≠ 数据库 8765FEDC，confidence 21）",
};
const arMismatch = arVerificationPresentation(arMiss, true);
expectRow("AR 校验不通过", arMismatch, { tone: "error", label: "校验不通过", detail: "0/8 轨匹配" });
const ctdbMismatch = ctdbVerificationPresentation(ctdbMiss, true);
expectRow("CTDB 校验不通过", ctdbMismatch, { tone: "error", label: "校验不通过" });
equal(ctdbMismatch.title, ctdbMiss.summary, "CTDB 保留本地和数据库 CTDBID");

const offsetNote = "偏移未验证，校验结论不可靠";
const arOffsetMiss = arVerificationPresentation(
  { ...arMiss, outcomeBadge: "yellow", message: offsetNote },
  false,
);
expectRow("AR 偏移未验证", arOffsetMiss, {
  tone: "warn", label: "无法判定（偏移未验证）", detail: "0/8 轨匹配",
});
equal(arOffsetMiss.title, `${arMiss.summary}\n${offsetNote}`, "AR 保留偏移诊断");
const ctdbOffsetMiss = ctdbVerificationPresentation(
  { ...ctdbMiss, outcomeBadge: "yellow", summary: `${ctdbMiss.summary}；${offsetNote}` },
  false,
);
expectRow("CTDB 偏移未验证", ctdbOffsetMiss, { tone: "warn", label: "无法判定（偏移未验证）" });

equal(arVerificationPresentation(arMiss, false).tone, "warn", "红色徽标仍须验证读偏移");
equal(arVerificationPresentation({ ...arMiss, status: "error" }, true).label, "无法判定", "AR 错误状态");
equal(ctdbVerificationPresentation(
  { ...ctdbBase, outcome: "network_failure", outcomeBadge: "red" },
  true,
).tone, "warn", "CTDB 网络错误");

const failedTrackCheck: CdCtdbResultDto = {
  ...ctdbBase,
  outcome: "not_checked",
  outcomeBadge: "gray",
  code: "CD_ONLINE_CTDB_TRACK_CRC_VERIFY_FAILED",
  diagnostics: "轨数不符",
};
for (const verified of [true, false]) {
  const row = ctdbVerificationPresentation(failedTrackCheck, verified);
  expectRow("CTDB 逐轨复核失败", row, {
    tone: "warn", label: "逐轨 CRC 复核未通过", detail: "整盘 CTDBID 命中，但无法确认全部音轨一致",
  });
  equal(row.title, failedTrackCheck.diagnostics, "保留逐轨诊断");
}
equal(ctdbArchiveTag(failedTrackCheck), "CTDB track_crc_verify_failed", "档案保留逐轨复核失败");

const ctdbExact: CdCtdbResultDto = {
  ...ctdbBase,
  status: "verified",
  outcome: "verified",
  outcomeBadge: "green",
  confidence: 12,
  summary: "CTDB verified OK, confidence 12 [89ABCDEF]",
};
const exactDisc = ctdbVerificationPresentation(ctdbExact, true);
expectRow("CTDB 仅整盘精确命中", exactDisc, {
  tone: "ok", label: "精确匹配", detail: "偏移 0 · 未比对逐轨 CRC · confidence 12",
});
equal(exactDisc.title, ctdbExact.summary, "CTDB 摘要的 confidence 与 CTDBID 原样保留");

const trackStats = { trackCrcsAvailable: true, trackCrcsChecked: 8, trackCrcMismatches: 0 };
const exactWithTracks = ctdbVerificationPresentation({ ...ctdbExact, ...trackStats }, true);
expectRow("CTDB 整盘和逐轨均命中", exactWithTracks, {
  tone: "ok", label: "精确匹配", detail: "偏移 0 · 8 轨 CRC 一致 · confidence 12",
});

const withWarnings = ctdbVerificationPresentation(
  {
    ...ctdbExact, ...trackStats,
    status: "verified_with_warnings", outcome: "verified_with_warnings", outcomeBadge: "yellow",
    trackCrcMismatches: 2,
  },
  true,
);
expectRow("CTDB 整盘命中，逐轨有差异", withWarnings, {
  tone: "warn", label: "整盘匹配", detail: "偏移 0 · 2/8 轨 CRC 有差异 · confidence 12",
});

const offsetMatch = {
  ...ctdbExact,
  status: "verified_offset",
  outcome: "verified_offset",
  outcomeBadge: "yellow",
  matchedOffset: 12,
} satisfies CdCtdbResultDto;
const offsetOnly = ctdbVerificationPresentation(offsetMatch, false);
expectRow("CTDB 跨压片命中", offsetOnly, {
  tone: "warn", label: "跨压片匹配", detail: "压片偏移 +12 采样对 · 未比对逐轨 CRC · confidence 12",
});
equal(offsetOnly.title.includes("符号可能与 AccurateRip 相反"), true, "保留压片偏移说明");
equal(offsetOnly.title.includes("光驱读偏移仍待验证"), true, "保留读偏移状态");

const offsetWithWarnings = ctdbVerificationPresentation(
  { ...offsetMatch, ...trackStats, matchedOffset: -24, trackCrcMismatches: 1 },
  true,
);
expectRow("CTDB 跨压片命中，逐轨有差异", offsetWithWarnings, {
  tone: "warn", label: "跨压片匹配", detail: "压片偏移 -24 采样对 · 1/8 轨 CRC 有差异 · confidence 12",
});

const fallback: CdCtdbRepairResultDto = {
  status: "applied", usedForEncoding: false, code: null, message: "", entryId: 1,
  confidence: 15, npar: 4, strideSymbols: null, parityUrl: null, offset: 6, matchedOffset: 0,
  correctedSymbols: 1, streamsWithErrors: 1, affectedSectors: [3], sectorRanges: [[3, 3]],
  ctdbIdBefore: null, ctdbIdAfter: null, trackCrcsMatched: 2, trackCrcsChecked: 2,
  arRecheck: {
    beforeSummary: null, afterSummary: "未收录", afterOutcome: "not_in_database",
    afterVerifiedTracks: 0, afterTotalTracks: 2,
  },
  attempts: [], patchedFiles: [], elapsedMs: 3,
};
equal(ctdbRepairBadgeClass(fallback), "warn", "回退原始 PCM 不显示绿标");
equal(ctdbRepairOutcomeKind(fallback), "attempted", "回退时不展示成功横幅");
equal(ctdbRepairStatusLabel(fallback.status, fallback.usedForEncoding).includes("回退"), true, "回退标签");
const details = ctdbRepairDetailText(fallback);
equal(details.includes("matchedOffset: 0 (stereo sample pairs)"), true, "明确零偏移");
equal(details.includes("afterOutcome: not_in_database"), true, "复核未收录");
equal(details.includes("usedForEncoding: false"), true, "修复音频未用于最终编码");
equal(details.includes("原始读盘音频"), true, "最终编码来源");
const repaired = { ...fallback, usedForEncoding: true, matchedOffset: 6 };
equal(ctdbRepairBadgeClass(repaired), "ok", "修复 PCM 实际采用才显示绿标");
equal(ctdbRepairDetailText(repaired).includes("matchedOffset: +6 (stereo sample pairs)"), true, "采样对偏移");
equal(ctdbRepairDetailText({ ...fallback, matchedOffset: null }).includes("matchedOffset: not matched"), true, "未命中不等于零");

const noCopyEvidence = { copyOk: false, errors: 0 };
expectRow("修复后 FLAC", cdTrackCopyPresentation(noCopyEvidence, "ctdbRepairedPcm"), {
  tone: "neutral", label: "Test & Copy 不适用",
});
expectRow("修复后保留原始读盘错误", cdTrackCopyPresentation({ copyOk: false, errors: 2 }, "ctdbRepairedPcm"), {
  tone: "neutral", label: "Test & Copy 不适用", detail: "原始读盘 2 个错误",
});
expectRow("回退原始 PCM 的校验失败", cdTrackCopyPresentation(noCopyEvidence, "originalReadPcm"), {
  tone: "warn", label: "Copy 未通过",
});
expectRow("原始 PCM 无错误", cdTrackCopyPresentation({ copyOk: true, errors: 0 }, "originalReadPcm"), {
  tone: "ok", label: "无错误",
});
expectRow("原始 PCM 有读盘错误", cdTrackCopyPresentation({ copyOk: false, errors: 2 }, "originalReadPcm"), {
  tone: "warn", label: "2 个错误",
});
const archiveChecks = { accurateRip: arBase, ctdb: ctdbMiss };
equal(
  cdArchiveVerificationSummary({ ...archiveChecks, encodingSource: "ctdbRepairedPcm" }),
  "CTDB 修复后 PCM · Test & Copy 不适用 · AR notChecked 0/8 · 原始读盘 CTDB mismatch",
  "归档摘要记录实际编码源和原始 CTDB 差异",
);
equal(
  cdArchiveVerificationSummary({ ...archiveChecks, encodingSource: "originalReadPcm" }),
  "AR notChecked 0/8 · CTDB mismatch",
  "回退原始 PCM 的归档摘要",
);

console.log("CD 校验结果展示测试通过");
