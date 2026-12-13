import type { Language } from "../../lib/i18n/language.ts";
import { en } from "./en.ts";
import { zh } from "./zh.ts";

export function lookupCodingHubTranslation(language: Language, key: string): string | undefined {
  return language === "zh" ? zh[key] : en[key];
}
