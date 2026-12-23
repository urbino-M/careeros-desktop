export const interviewLanguages = [
  ["zh-CN", "简体中文", "Chinese (Simplified)"],
  ["en-US", "英语", "English"],
  ["zh-TW", "繁體中文", "Chinese (Traditional)"],
  ["zh-HK", "粤语", "Cantonese"],
  ["ja-JP", "日语", "Japanese"],
  ["ko-KR", "韩语", "Korean"],
  ["de-DE", "德语", "German"],
  ["fr-FR", "法语", "French"],
  ["es-ES", "西班牙语", "Spanish"],
] as const;

export const speechLanguages = [...interviewLanguages, ["en-GB", "英语（英国）", "English (UK)"]] as const;

/** Keep regional speech models distinct and accept labels in older sessions. */
export function defaultSpeechLocale(language = "en-US"): string {
  const value = language.trim().replaceAll("_", "-").toLowerCase();
  const exact = speechLanguages.find(option => option.some(label => label.toLowerCase() === value));
  if (exact) return exact[0];
  if (value.startsWith("yue") || value.includes("粵語")) return "zh-HK";
  if (value.startsWith("zh-hant") || value.includes("繁体")) return "zh-TW";
  if (value.includes("中文")) return "zh-CN";
  return speechLanguages.find(([code]) => code.split("-")[0] === value.split("-")[0])?.[0] ?? "en-US";
}
