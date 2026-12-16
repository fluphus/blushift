import { useSyncExternalStore } from "react";
import { languageSnapshot, subscribeLanguage } from "./locale.ts";

/** Change text in place. The active page, unsaved drafts and device sessions stay mounted. */
export function useLanguage() {
  return useSyncExternalStore(subscribeLanguage, languageSnapshot, languageSnapshot);
}
