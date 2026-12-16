export type Language = "zh-CN" | "en" | "ja";
export type LanguageChoice = "system" | Language;

const key = "blushift.language";
const listeners = new Set<() => void>();

declare global {
  interface Window {
    /** The desktop shell supplies a supported tag, never a raw environment string. */
    __BLUSHIFT_SYSTEM_LANGUAGE__?: Language;
  }
}

function valid(value: string | null): LanguageChoice {
  return value === "en" || value === "ja" || value === "zh-CN" ? value : "system";
}

export function matchLanguages(tags: readonly string[]): Language {
  for (const tag of tags) {
    switch (tag.trim().split(/[-_.@]/, 1)[0].toLowerCase()) {
      case "zh": return "zh-CN";
      case "ja": return "ja";
      case "en": return "en";
    }
  }
  return "en";
}

function systemLanguage(): Language {
  // Outside a view (e.g. a Node import of a formatter) use the source strings.
  if (typeof window === "undefined") return "zh-CN";
  if (window.__BLUSHIFT_SYSTEM_LANGUAGE__) return matchLanguages([window.__BLUSHIFT_SYSTEM_LANGUAGE__]);
  const browser = window.navigator;
  return matchLanguages(browser?.languages?.length ? browser.languages : [browser?.language ?? ""]);
}

function readChoice(): LanguageChoice {
  try {
    return valid(window.localStorage.getItem(key));
  } catch {
    return "system";
  }
}

function resolve(choice: LanguageChoice) {
  return { choice, language: choice === "system" ? systemLanguage() : choice } as const;
}

let current = resolve(readChoice());

export function languageSnapshot() {
  return current;
}

export function uiLanguage(): Language {
  return current.language;
}

function refresh(choice: LanguageChoice) {
  const next = resolve(choice);
  if (next.choice === current.choice && next.language === current.language) return;
  current = next;
  if (typeof document !== "undefined") document.documentElement.lang = next.language;
  for (const listener of listeners) listener();
}

export function chooseLanguage(choice: LanguageChoice) {
  try {
    if (choice === "system") window.localStorage.removeItem(key);
    else window.localStorage.setItem(key, choice);
  } catch {
    // The choice still works in this window if storage is disabled.
  }
  refresh(choice);
}

function onLanguageChange() {
  if (current.choice === "system") refresh("system");
}

function onStorage(event: StorageEvent) {
  if (event.key === key || event.key === null) refresh(readChoice());
}

export function subscribeLanguage(listener: () => void) {
  if (!listeners.size) {
    window.addEventListener("languagechange", onLanguageChange);
    window.addEventListener("storage", onStorage);
  }
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
    if (!listeners.size) {
      window.removeEventListener("languagechange", onLanguageChange);
      window.removeEventListener("storage", onStorage);
    }
  };
}

if (typeof document !== "undefined") document.documentElement.lang = uiLanguage();
