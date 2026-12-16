import type { ChapterAiModel, ChapterAiPage, ChapterAiProtocol, ChapterAiProvider, ChapterOcrDto } from "./types";

// The password input stays in this editor until the user makes an explicit request.
// Never serialize a whole choice: it may also include a private model catalog.
export type AiService = "deepseek" | "openai" | "anthropic" | "custom";
export interface AiChoice {
  service: AiService;
  provider: ChapterAiProvider;
  model: string;
  keyRef: string | null;
  models: ChapterAiModel[];
  manual: boolean;
}

export const aiProtocols = {
  responses: "OpenAI Responses",
  chat: "OpenAI Chat Completions",
  anthropic: "Anthropic Messages",
} as const;
export const serviceProtocols: Record<AiService, ChapterAiProtocol[]> = {
  deepseek: ["chat", "responses", "anthropic"],
  openai: ["responses", "chat"],
  anthropic: ["anthropic"],
  custom: ["chat", "responses", "anthropic"],
};

export function aiChoice(service: AiService, protocol = serviceProtocols[service][0]): AiChoice {
  const [baseUrl, model] = {
    openai: ["https://api.openai.com/v1", "gpt-5.4-mini"],
    anthropic: ["https://api.anthropic.com", "claude-haiku-5-5"],
    deepseek: [
      protocol === "anthropic" ? "https://api.deepseek.com/anthropic" : "https://api.deepseek.com",
      "deepseek-flash",
    ],
    custom: ["", ""],
  }[service];
  return { service, provider: { protocol, baseUrl, apiKey: null }, model, keyRef: null, models: [], manual: true };
}

export function aiTarget(provider: ChapterAiProvider): { host: string; local: boolean } | null {
  const value = provider.baseUrl.trim();
  if (value.length > 2048 || !/^https?:\/\/[!-~]+$/i.test(value) || /[@\\?#%]/.test(value)) return null;
  const path = value.slice(value.indexOf("://") + 3).replace(/\/+$/, "");
  if (path.startsWith("/") || path.includes("//") || path.split("/").some((part) => part === ".." || part === ".")) {
    return null;
  }
  try {
    const url = new URL(value);
    const local = /^(?:localhost|127\.\d+\.\d+\.\d+|\[::1\])$/i.test(url.hostname);
    if (!local && url.protocol !== "https:") return null;
    return { host: url.host, local };
  } catch {
    return null;
  }
}

const preferences = "blushift.chapterOcr.ai.";
const referencePattern = /^[a-f0-9]{64}$/;
const services = Object.keys(serviceProtocols) as AiService[];

// A URL may contain an accidentally pasted credential in its path. Never persist it
// as a setting. Real authentication belongs in the separate password field.
function canRemember(value: string, key: string | null): boolean {
  return !/sk-[a-z0-9_-]{16,}/i.test(value) && !(key && key.length >= 8 && value.includes(key));
}

function referenceSlot({ service, provider }: AiChoice): string {
  return preferences + "key." + [service, provider.protocol, provider.baseUrl.trim().replace(/\/+$/, "")].join(".");
}

/** Restore only validated public fields. Preset origins always come from the app. */
export function readAiChoice(service?: AiService, protocol?: ChapterAiProtocol, customUrl?: string): AiChoice {
  try {
    const store = window.localStorage;
    const selected = service ?? services.find((id) => id === store.getItem(preferences + "service")) ?? "deepseek";
    const last = store.getItem(preferences + selected);
    const active = protocol ?? serviceProtocols[selected].find((id) => id === last);
    const choice = aiChoice(selected, active);
    const raw = store.getItem(preferences + selected + "." + choice.provider.protocol);
    const saved = raw ? JSON.parse(raw) : null;
    if (selected === "custom") {
      const url = typeof saved?.baseUrl === "string" ? saved.baseUrl : "";
      choice.provider.baseUrl = customUrl ?? url;
      if (!aiTarget(choice.provider) || !canRemember(choice.provider.baseUrl, null)) {
        if (customUrl === undefined) choice.provider.baseUrl = "";
        return choice;
      }
    }
    if (saved?.baseUrl === choice.provider.baseUrl.trim() && typeof saved?.model === "string" &&
      /^[!-~]{1,200}$/.test(saved.model) && canRemember(saved.model, null)) {
      choice.model = saved.model;
    }
    const ref = store.getItem(referenceSlot(choice));
    choice.keyRef = ref && referencePattern.test(ref) ? ref : null;
    return choice;
  } catch {
    const choice = aiChoice(service ?? "deepseek", protocol);
    if (service === "custom") choice.provider.baseUrl = customUrl ?? "";
    return choice;
  }
}

/** Never serialize an AiChoice, provider, untrusted catalog, or draft password. */
export function rememberAiChoice(choice: AiChoice): boolean {
  const { service, provider } = choice;
  const { protocol, apiKey } = provider;
  const baseUrl = provider.baseUrl.trim();
  const selected = choice.model.trim();
  const model = choice.models.some((item) => item.id === selected && item.imageInput === false) ? "" : selected;
  if (!aiTarget(provider) || !canRemember(baseUrl, apiKey) || !canRemember(model, apiKey)) return false;
  try {
    const store = window.localStorage;
    store.setItem(preferences + "service", service);
    store.setItem(preferences + service, protocol);
    store.setItem(preferences + service + "." + protocol, JSON.stringify({ baseUrl, model }));
    return true;
  } catch {
    return false;
  }
}

export function rememberKeyReference(choice: AiChoice, keyRef: string | null): boolean {
  if (!aiTarget(choice.provider) || !canRemember(choice.provider.baseUrl, choice.provider.apiKey)) return false;
  try {
    if (keyRef === null) window.localStorage.removeItem(referenceSlot(choice));
    else if (referencePattern.test(keyRef)) window.localStorage.setItem(referenceSlot(choice), keyRef);
    else return false;
    return true;
  } catch {
    return false;
  }
}

/** Only a definitive "not found" can clear a reference. A locked vault may be unlocked later. */
export function withoutSavedKey(choice: AiChoice): AiChoice {
  rememberKeyReference(choice, null);
  return { ...choice, keyRef: null, models: [], manual: true };
}

export function aiReady(choice: AiChoice): boolean {
  const { provider, model, models } = choice;
  const target = aiTarget(provider);
  return !!target && (target.local || !!provider.apiKey || !!choice.keyRef) &&
    /^[!-~]{1,200}$/.test(model.trim()) &&
    !models.some((item) => item.id === model.trim() && item.imageInput === false);
}

export function withAiModels(choice: AiChoice, models: ChapterAiModel[]): AiChoice {
  // Always show the fetched catalog. A preset can be unavailable for this account,
  // whereas a typed deployment ID may be valid even when the service omits it.
  const model = choice.model.trim();
  const current = models.find((entry) => entry.id === model);
  const preset = aiChoice(choice.service, choice.provider.protocol).model;
  const replace = !model || (!current && model === preset) || current?.imageInput === false;
  const selected = replace ? models.find((entry) => entry.imageInput === true)?.id ?? "" : model;
  return { ...choice, model: selected, models, manual: false };
}

/** Keep only names and printed chapter labels. No synthetic timeline or layout. */
export function aiOcrResult(page: ChapterAiPage, model: string, imagePath: string, count: number): ChapterOcrDto {
  const lines = page.entries.flatMap(({ title }) => title === null ? [] : [{ text: title, words: [] }]);
  const candidates = page.entries.map(({ number, title }, position) => ({
    index: number === null ? position : number - 1,
    name: title ?? "",
    source: "ai",
    label: number,
    lineText: title,
    x: 0, y: 0, width: 0, height: 0,
    padded: title === null,
  }));
  return {
    imagePath, count, engine: "ai", engineDetail: model, language: "multilingual",
    width: 0, height: 0, lineCount: lines.length, lines, candidates, warnings: [],
    menuKind: page.kind, readingOrder: candidates.some((item) => item.label !== null) ? "numbered" : "sequence",
  };
}
