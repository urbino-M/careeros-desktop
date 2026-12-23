import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { PlaygroundPanel, addPlaygroundRun, applyPlaygroundEvent, playgroundPromptChanged, type PlaygroundRun } from "./PlaygroundPanel";
import type { InterviewCitation } from "./types";

function run(id: string, question = "Why this role?"): PlaygroundRun {
  return {
    id, question, profileTitle: "Research profile", knowledgeLabel: "Project notes",
    providerId: "provider", model: `model-${id}`, reasoning: "medium", status: "running",
    answer: "", prompt: "", citations: [],
  };
}

describe("interview model playground", () => {
  it("keeps at most three results for the same question and resets comparison for a new question", () => {
    const runs = [run("one"), run("two"), run("three")];
    expect(addPlaygroundRun(runs, run("four")).map((item) => item.id)).toEqual(["two", "three", "four"]);
    expect(addPlaygroundRun(runs, run("different", "What did you build?")).map((item) => item.id)).toEqual(["different"]);
  });

  it("applies only the matching streamed preparation, text and error", () => {
    const citation: InterviewCitation = { documentId: "doc", title: "Project notes", chunkIndex: 2, excerpt: "Shipped a validation study", score: 0.8 };
    let state = [run("first"), run("second")];
    state = applyPlaygroundEvent(state, { requestId: "second", kind: "prepared", text: "", prompt: "System and user prompt", citations: [citation] });
    state = applyPlaygroundEvent(state, { requestId: "second", kind: "delta", text: "I built " });
    state = applyPlaygroundEvent(state, { requestId: "second", kind: "delta", text: "a study." });
    expect(state[0]).toEqual(run("first"));
    expect(state[1]).toMatchObject({ answer: "I built a study.", prompt: "System and user prompt", citations: [citation] });
    expect(applyPlaygroundEvent(state, { requestId: "unknown", kind: "delta", text: "stray" })).toEqual(state);
    state = applyPlaygroundEvent(state, { requestId: "second", kind: "error", text: "Provider unavailable" });
    expect(state[1]).toMatchObject({ status: "error", error: "Provider unavailable" });
    expect(applyPlaygroundEvent(state, { requestId: "second", kind: "delta", text: "late" })[1].answer).toBe("I built a study.");
  });

  it("marks a comparison when the actual prompt changes", () => {
    const first = { ...run("first"), prompt: "Question with profile A" };
    const same = { ...run("same"), prompt: first.prompt };
    const changed = { ...run("changed"), prompt: "Question with profile B" };
    expect(playgroundPromptChanged([first, same], same)).toBe(false);
    expect(playgroundPromptChanged([first, changed], changed)).toBe(true);
  });

  it("explains missing configuration and cannot start a model call without it", () => {
    const html = renderToStaticMarkup(<PlaygroundPanel id="playground" config={null} disabledReason="Connect a model first" locked={false} profileTitle="" knowledgeLabel="Knowledge off" text={(_zh, en) => en} />);
    expect(html).toContain("Model playground");
    expect(html).toContain("No interview session");
    expect(html).toContain("Connect a model first");
    expect(html).toMatch(/disabled=""[^>]*>[^<]*<svg[^>]*>[\s\S]*?Generate test answer/);
  });
});
