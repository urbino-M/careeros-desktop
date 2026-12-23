import type { InterviewScreenshot, TranscriptItem } from "./types";

/** Native events and command replies can arrive in either order. */
export function applyScreenshot(current: InterviewScreenshot | null, next: InterviewScreenshot, sessionId: string): InterviewScreenshot | null {
  if (next.sessionId !== sessionId || (current?.sessionId === sessionId && current.revision > next.revision)) return current;
  return next;
}

/** Display the latest interviewer turn, including a question already answered aloud. */
export function latestQuestion(messages: TranscriptItem[]): string {
  const group: string[] = [];
  for (let index = messages.length - 1; index >= 0; index--) {
    const item = messages[index];
    if (item.role === "candidate") { if (group.length) break; continue; }
    group.unshift(item.text);
    if (item.source === "manual" || item.source === "mock" || group.length >= 5) break;
  }
  return group.join("\n");
}
