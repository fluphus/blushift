import assert from "node:assert/strict";
import test from "node:test";
import { aiChoice, aiReady, aiTarget, aiOcrResult, readAiChoice, rememberAiChoice, rememberKeyReference, serviceProtocols, withAiModels } from "./chapterAi.ts";
import { buildManualChapterRows, menuSequenceSize, mergeChapterRowsWithOcr, orderedOcrCandidates } from "./chapterOcr.ts";

test("each service starts without credentials and exposes the chosen endpoint", () => {
  for (const [service, protocols] of Object.entries(serviceProtocols)) {
    for (const id of protocols) {
      const choice = aiChoice(service, id);
      assert.equal(choice.provider.protocol, id);
      assert.equal(choice.provider.apiKey, null);
      assert.equal(aiReady(choice), false);
      if (service === "custom") continue;
      assert.equal(aiTarget(choice.provider).local, false);
      if (service === "deepseek") {
        assert.equal(choice.model, "deepseek-flash");
        assert.equal(choice.provider.baseUrl, id === "anthropic" ? "https://api.deepseek.com/anthropic" : "https://api.deepseek.com");
      }
    }
  }
});

test("profile preferences restore per service and protocol without storing inline keys or catalogs", (t) => {
  const records = new Map();
  const storage = {
    getItem: (key) => records.get(key) ?? null,
    setItem: (key, value) => records.set(key, value),
    removeItem: (key) => records.delete(key),
  };
  const oldWindow = globalThis.window;
  t.after(() => { if (oldWindow === undefined) delete globalThis.window; else globalThis.window = oldWindow; });
  globalThis.window = { localStorage: storage };

  const entry = aiChoice("custom", "responses");
  entry.provider.baseUrl = "https://example.invalid/tenant/v1";
  entry.provider.apiKey = "unsaved-example-secret";
  entry.model = "account/vision";
  entry.models = [{ id: "private-catalog-entry", imageInput: true }];
  const ref = "a".repeat(64);
  assert.ok(rememberAiChoice(entry));
  assert.ok(rememberKeyReference(entry, ref));
  const raw = JSON.stringify([...records]);
  assert.doesNotMatch(raw, /unsaved-example-secret|private-catalog-entry|apiKey/);
  assert.equal(rememberKeyReference(entry, "not-a-hash"), false);
  const restored = readAiChoice();
  assert.equal(restored.keyRef, ref);
  assert.equal(restored.provider.apiKey, null);
  assert.equal(restored.provider.baseUrl, entry.provider.baseUrl);
  assert.equal(restored.model, entry.model);
  assert.equal(restored.manual, true);
  assert.deepEqual(restored.models, []);
  assert.equal(aiReady(restored), true);
  assert.equal(readAiChoice("custom", "chat", entry.provider.baseUrl).keyRef, null);
  assert.equal(readAiChoice("custom", "responses", entry.provider.baseUrl + "-other").keyRef, null);
  assert.equal(readAiChoice("openai").keyRef, null);
  assert.equal(rememberAiChoice(aiChoice("openai")), true);
  assert.equal(readAiChoice().service, "openai");
  assert.equal(readAiChoice("custom").keyRef, ref);
  assert.equal(rememberKeyReference(entry, null), true);
  assert.equal(readAiChoice("custom").keyRef, null);
  assert.equal(aiReady(readAiChoice("custom")), false);
  assert.equal(readAiChoice("custom").model, entry.model);

  const unsafe = { ...entry, model: entry.provider.apiKey };
  assert.equal(rememberAiChoice(unsafe), false);
  for (const url of ["http://remote.invalid/v1", "https://host.invalid/v1?token=hidden", "https://host.invalid/unsaved-example-secret"]) {
    const bad = { ...entry, provider: { ...entry.provider, baseUrl: url } };
    assert.equal(rememberAiChoice(bad), false);
    assert.equal(rememberKeyReference(bad, ref), false);
  }
  assert.doesNotMatch(JSON.stringify([...records]), /hidden|unsaved-example-secret/);
  // A corrupted preference cannot change the origin of a built-in service.
  storage.setItem("blushift.chapterOcr.ai.openai.responses", JSON.stringify({
    baseUrl: "https://other.invalid/v1", model: "injected", apiKey: "not-a-real-key",
    keyRef: "b".repeat(64),
  }));
  assert.deepEqual(readAiChoice(), aiChoice("openai"));
  storage.setItem("blushift.chapterOcr.ai.openai.responses", "{");
  assert.deepEqual(readAiChoice("openai"), aiChoice("openai"));
  globalThis.window = { get localStorage() { throw new Error("blocked"); } };
  assert.deepEqual(readAiChoice(), aiChoice("deepseek"));
  assert.equal(rememberAiChoice(entry), false);
  assert.equal(rememberKeyReference(entry, ref), false);
});

test("custom endpoints only allow plain HTTP on loopback", () => {
  for (const baseUrl of [
    "http://127.0.0.1:8081/v1", "http://localhost:9100", "http://[::1]/v1/messages",
  ]) assert.equal(aiTarget({ baseUrl }).local, true);
  assert.deepEqual(aiTarget({ baseUrl: "https://example.com:8081/v1/responses" }), { host: "example.com:8081", local: false });
  for (const baseUrl of [
    "file:///menu", "http://localhost.example/", "https://user@host/", "https://example.com/v1?api_key=a",
    "https://example.com/v1#hidden", "https://example.com/../v1", "https:///example.com", "https://example.com/a//b",
  ]) assert.equal(aiTarget({ baseUrl }), null, baseUrl);
});

test("loading the catalog shows it even when a preset is absent, retaining a private deployment ID", () => {
  const preset = aiChoice("openai");
  const unknown = { id: "unclassified", imageInput: null };
  const text = { id: "text-only", imageInput: false };
  const vision = { id: "vision", imageInput: true };
  const models = [text, unknown, vision];
  const suggested = withAiModels(preset, models);
  assert.equal(suggested.model, "vision");
  assert.equal(suggested.manual, false);
  const noMatch = withAiModels(preset, [unknown]);
  assert.equal(noMatch.model, "");
  assert.equal(noMatch.manual, false);
  const privateModel = withAiModels({ ...preset, model: "private/vision" }, models);
  assert.equal(privateModel.model, "private/vision");
  assert.equal(privateModel.manual, false);
  const local = { ...suggested, provider: { protocol: "chat", apiKey: null, baseUrl: "http://localhost:1188" } };
  assert.equal(aiReady({ ...local, model: text.id }), false);
  assert.equal(aiReady({ ...local, model: unknown.id }), true);
  assert.equal(aiReady({ ...local, model: "odd\nid" }), false);
});

test("unreadable slots and printed gaps stay put across multiple AI pages", () => {
  const scan = {
    chapters: Array.from({ length: 5 }, (_, index) => ({ index, startNs: index * 5e9, durationNs: 5e9 })),
    totalDurationNs: 25e9,
  };
  const first = aiOcrResult({
    kind: "chapters", entries: [{ number: 4, title: "Fourth" }, { number: 1, title: "序章" }],
  }, "vision", "page1", 5);
  const apply = (dto, start, previous) => mergeChapterRowsWithOcr({
    ...scan, previous, candidates: orderedOcrCandidates(dto, "column-rtl", start),
  });
  assert.equal(menuSequenceSize(first, "row-ltr"), 0);
  const previous = apply(first, 2, buildManualChapterRows(scan));
  assert.deepEqual(previous.map((row) => row.name), ["序章", "Chapter 2", "Chapter 3", "Fourth", "Chapter 5"]);
  const second = aiOcrResult({
    kind: "chapters", entries: [{ number: null, title: null }, { number: null, title: "第三章" }],
  }, "vision", "page2", 5);
  assert.equal(menuSequenceSize(second, "row-ltr"), 2);
  assert.deepEqual(second.lines, [{ text: "第三章", words: [] }]);
  const rows = apply(second, 1, previous);
  assert.deepEqual(rows.map((row) => row.name), ["序章", "Chapter 2", "第三章", "Fourth", "Chapter 5"]);
  assert.deepEqual(rows.map((row) => row.startNs), scan.chapters.map((row) => row.startNs));
});
