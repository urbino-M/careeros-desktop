import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it } from "vitest";
import { parseHash, routeHash } from "../App";
import { setUiPreferences } from "../uiPreferences";
import { InterviewSetup } from "./InterviewSetup";
import { InterviewLive } from "./InterviewLive";
import type { useInterviewSession } from "./useInterviewSession";
import { applyScreenshot, latestQuestion } from "./sessionLogic";
import { interviewLanguages } from "./languages";
import type { InterviewSession, TranscriptItem } from "./types";

afterEach(() => setUiPreferences({ locale: "zh" }));

describe("interview context and entry points", () => {
  it("ignores older screenshot replies after removal and screenshots from another session", () => {
    const selected = { sessionId: "first", revision: 2, image: "selected-image" };
    const removed = { sessionId: "first", revision: 3, image: null };
    expect(applyScreenshot(selected, removed, "first")).toEqual(removed);
    expect(applyScreenshot(removed, selected, "first")).toEqual(removed);
    expect(applyScreenshot(removed, { sessionId: "second", revision: 10, image: "another-image" }, "first")).toEqual(removed);
    expect(applyScreenshot(null, selected, "first")).toEqual(selected);
  });
  it("round-trips saved and floating session routes without leaking into applications", () => {
    const route = { page: "interview" as const, sessionId: "session-1", overlay: true };
    expect(parseHash(routeHash(route))).toMatchObject(route);
    expect(parseHash("#/interview")).toMatchObject({ page: "interview", sessionId: undefined });
  });

  it("keeps question fragments together after a candidate answer, but separates earlier turns", () => {
    const item = (role: TranscriptItem["role"], text: string, source: TranscriptItem["source"] = "system"): TranscriptItem => ({ id: text, role, text, source, at: "2026-10-16T10:00:00Z" });
    const messages = [item("interviewer", "Earlier question"), item("candidate", "Earlier answer", "microphone"), item("interviewer", "How did you"), item("interviewer", "validate the robot controller?"), item("candidate", "With force measurements", "microphone")];
    expect(latestQuestion(messages)).toBe("How did you\nvalidate the robot controller?");
    expect(latestQuestion([...messages, item("interviewer", "Explain the failure modes", "manual")])).toBe("Explain the failure modes");
    expect(latestQuestion([])).toBe("");
  });

  it("shows real missing-context guidance and blocks launch with no saved profile or provider", () => {
    setUiPreferences({ locale: "en" });
    const html = renderToStaticMarkup(<InterviewSetup workspace={{ profiles: [], documents: [], sessions: [] }} providers={[]} onStart={async () => {}} onRefresh={async () => {}} onNotice={() => {}} onError={() => {}} busy={false} />);
    expect(html).toContain("New interview profile");
    expect(html).toContain("Save before starting a session");
    expect(html).toContain("Knowledge library");
    expect(html).toContain("How would you like to practice?");
    expect(html).toContain("Materials and practice");
    expect(html.indexOf("Start Copilot session")).toBeLessThan(html.indexOf("Knowledge library"));
    expect(html).toContain("Open interview profile");
    expect(html).toContain("Conversational · Intent first");
    expect(html).toContain("Apply preset");
    expect(html).not.toContain("gpt-6.1-sol");
    expect(html).toMatch(/disabled=""[^>]*>[\s\S]*?Start Copilot/);
  });

  it("labels an earlier answer and never presents a cancelled or report stream as its saved answer", () => {
    setUiPreferences({ locale: "en" });
    const session: InterviewSession = {
      id: "session-1", title: "Interview", createdAt: "2026-10-16T10:00:00Z",
      profile: { id: "profile-1", title: "Profile", role: "Engineer", company: "", companyContext: "", jobDescription: "", resume: "Controller research", instructions: "", createdAt: "", updatedAt: "" },
      config: { profileId: "profile-1", mode: "copilot", language: "en-US", domain: "research", providerId: "fixture", model: "fixture", reasoning: "", knowledgeEnabled: true, autoAnswer: false, pauseMs: 1200, assistance: false, systemPrompt: "", userPrompt: "" },
      messages: [{ id: "q2", role: "interviewer", text: "What failed during validation?", source: "manual", at: "2026-10-16T10:00:00Z" }],
      answers: [{ id: "a1", question: "How did you tune damping?", answer: "Saved answer about damping.", citations: [], at: "", model: "fixture" }],
    };
    const noop = async () => {};
    const controller: ReturnType<typeof useInterviewSession> = {
      session, error: "", setError: () => {}, audio: undefined, partial: {}, stream: "Cancelled unsaved text", busy: false,
      generationKind: "answer", generationQuestion: "How did you tune damping?", refresh: async () => session,
      generate: noop, append: noop, startAudio: noop, stopAudio: noop, finish: noop, settings: noop, cancel: noop,
      desktop: undefined, attachment: null, captureScreenshot: noop, clearAttachment: noop, scrollAction: undefined,
      delivery: noop, saveDesktop: noop, saveCoding: noop,
    };
    const render = () => renderToStaticMarkup(<InterviewLive controller={controller} onNew={() => {}} onNotice={() => {}} />);
    for (const [code] of interviewLanguages) {
      session.config.language = code;
      const html = render();
      expect(html).toContain(`value="${code}" selected=""`);
    }
    session.config.language = "en-US";
    const saved = render();
    expect(saved).toContain("Answer to:");
    expect(saved).toContain("How did you tune damping?");
    expect(saved).toContain("Saved answer about damping.");
    expect(saved).not.toContain("Cancelled unsaved text");
    expect(saved).toContain("Test microphone");
    expect(saved).toContain("Test system audio");
    expect(saved).toContain("The test stops automatically after 20 seconds.");
    controller.busy = true; controller.generationKind = "report"; controller.stream = "Report stream only";
    expect(render()).not.toContain("Report stream only");
    controller.generationKind = "answer"; controller.stream = "Live answer stream";
    expect(render()).toContain("Live answer stream");
    expect(render()).not.toContain("Saved answer about damping.");
    session.messages = []; controller.busy = false; controller.attachment = "data:image/png;base64,iVBORw0KGgo=";
    const overlayHtml = renderToStaticMarkup(<InterviewLive controller={controller} overlay onNew={() => {}} onNotice={() => {}} />);
    expect(overlayHtml).not.toMatch(/<button[^>]*disabled=""[^>]*>[\s\S]*?Answer<\/button>/);
  });
});
