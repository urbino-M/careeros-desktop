import { describe, expect, it } from "vitest";
import { defaultSpeechLocale, interviewLanguages, speechLanguages } from "./languages";

describe("interview recognition language", () => {
  it.each(interviewLanguages)("keeps the %s interview locale available for speech", (code, zh, en) => {
    expect(defaultSpeechLocale(code)).toBe(code);
    expect(defaultSpeechLocale(zh)).toBe(code);
    expect(defaultSpeechLocale(en)).toBe(code);
    expect(speechLanguages.some(([speechCode]) => speechCode === code)).toBe(true);
  });

  it("preserves regional models and supports legacy language names", () => {
    expect(defaultSpeechLocale(" zh_HK ")).toBe("zh-HK");
    expect(defaultSpeechLocale("yue-Hant-HK")).toBe("zh-HK");
    expect(defaultSpeechLocale("粵語")).toBe("zh-HK");
    expect(defaultSpeechLocale("zh-Hant")).toBe("zh-TW");
    expect(defaultSpeechLocale("繁体中文")).toBe("zh-TW");
    expect(defaultSpeechLocale("中文")).toBe("zh-CN");
    expect(defaultSpeechLocale("en-GB")).toBe("en-GB");
    expect(defaultSpeechLocale("ja")).toBe("ja-JP");
    expect(defaultSpeechLocale("unknown")).toBe("en-US");
  });
});
