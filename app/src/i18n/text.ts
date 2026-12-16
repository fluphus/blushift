import messages from "./messages.json" with { type: "json" };
import { uiLanguage } from "./locale.ts";

// The key is also the Chinese copy. Values are [English, Japanese, optional English singular].
// The singular form, when present, always refers to the first argument.
const catalog: Readonly<Record<string, readonly string[]>> = messages;

/** Static status codes stay stable. Their labels resolve when read, including after a switch. */
export function labels<K extends string | number>(source: Record<K, string>): Record<K, string> {
  const result = {} as Record<K, string>;
  for (const key of Object.keys(source) as K[]) {
    Object.defineProperty(result, key, { enumerable: true, get: () => tr(source[key]) });
  }
  return result;
}

/** Only literal interface copy goes through this function. Insert user data verbatim, once. */
export function tr(source: string, ...values: unknown[]): string {
  const language = uiLanguage();
  const row = language === "zh-CN" || !Object.prototype.hasOwnProperty.call(catalog, source)
    ? undefined
    : catalog[source];
  const singular = values[0] === 1 || values[0] === "1";
  const text = row?.[language === "ja" ? 1 : singular ? 2 : 0] ?? row?.[0] ?? source;
  if (!values.length) return text;
  return text.replace(/\{(\d+)\}/g, (token, index: string) => {
    if (Number(index) >= values.length) return token;
    const value = values[Number(index)];
    return value == null || typeof value === "boolean" ? "" : String(value);
  });
}
