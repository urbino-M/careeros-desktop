import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useRef, useState } from "react";
import { errorMessage, interviewApi } from "../api";
import type { InterviewAudioEvent, InterviewAudioStart, InterviewAudioStatus, InterviewGenerationEvent, InterviewGenerationRequest, InterviewSession, TranscriptItem } from "./types";
import type { InterviewDesktop, InterviewScreenshot, DeliverySettings, CodingWorkspace } from "./types";
import { applyScreenshot, latestQuestion } from "./sessionLogic";

export function useInterviewSession(sessionId?: string, overlay = false) {
  const [session, setSession] = useState<InterviewSession>();
  const [error, setError] = useState("");
  const [audio, setAudio] = useState<InterviewAudioStatus>();
  const [partial, setPartial] = useState<Record<string, InterviewAudioEvent>>({});
  const [stream, setStream] = useState("");
  const [busy, setBusy] = useState(false);
  const [generationKind, setGenerationKind] = useState<InterviewGenerationRequest["kind"]>("answer");
  const [generationQuestion, setGenerationQuestion] = useState("");
  const [desktop, setDesktop] = useState<InterviewDesktop>();
  const [screenshotState, setScreenshotState] = useState<InterviewScreenshot | null>(null);
  const attachment = screenshotState && screenshotState.sessionId === sessionId ? screenshotState.image : null;
  const [scrollAction, setScrollAction] = useState<{ direction: "up" | "down"; at: number }>();
  const activeRequest = useRef("");
  const current = useRef(session);
  current.current = session;

  const refresh = useCallback(async () => {
    if (!sessionId) return;
    const value = await interviewApi.session(sessionId);
    setSession(value);
    return value;
  }, [sessionId]);

  useEffect(() => {
    setSession(undefined); setError(""); setStream(""); setBusy(false); setPartial({}); setGenerationQuestion("");
    activeRequest.current = "";
    setScreenshotState(null); setScrollAction(undefined);
    if (!sessionId) return;
    let active = true;
    let revision = 0;
    const unsubscribers: Array<() => void> = [];
    const update = async () => {
      const ticket = ++revision;
      try { const value = await interviewApi.session(sessionId); if (active && ticket === revision) setSession(value); }
      catch (value) { if (active) setError(errorMessage(value)); }
    };
    void update();
    // Only the main workspace owns the shortcut target. A late-loading floating
    // renderer must not switch it back to a previous interview.
    void (overlay ? interviewApi.desktop() : interviewApi.activateDesktop(sessionId)).then((value) => { if (active) setDesktop(value); }).catch((value) => { if (active) setError(errorMessage(value)); });
    void interviewApi.audioStatus().then((value) => { if (active) setAudio(value); }).catch((value) => { if (active) setError(errorMessage(value)); });
    const subscribe = async () => {
      const registrations = await Promise.all([
        listen<InterviewAudioEvent>("careeros://interview-audio", ({ payload }) => {
          if (!active || payload.sessionId !== sessionId) return;
          if (payload.kind === "partial") setPartial((old) => ({ ...old, [payload.source]: payload }));
          else if (payload.kind === "final") {
            setPartial((old) => { const next = { ...old }; if (next[payload.source]?.runId === payload.runId) delete next[payload.source]; return next; });
            void update();
          } else if (payload.kind === "error") {
            setError(payload.message || payload.text);
            setAudio((old) => old ? { ...old, message: payload.message || payload.text } : old);
          } else if (payload.kind === "status") {
            setAudio((old) => ({ supported: old?.supported ?? true, running: payload.text === "stopped" ? false : payload.text === "started" || payload.text === "retrying" || Boolean(old?.running), diagnostic: false, sessionId, message: payload.message || payload.text }));
            if (payload.text === "stopped") setPartial({});
          }
        }),
        listen<InterviewGenerationEvent>("careeros://interview-generation", ({ payload }) => {
          if (!active || payload.sessionId !== sessionId) return;
          if (payload.kind === "started") {
            activeRequest.current = payload.requestId; setStream(""); setBusy(true); setError("");
            setGenerationQuestion(payload.question || "");
            if (["answer", "mock_question", "report", "coding_solution", "coding_review"].includes(payload.text)) setGenerationKind(payload.text as InterviewGenerationRequest["kind"]);
          }
          if (payload.kind === "delta") {
            if (!activeRequest.current) { activeRequest.current = payload.requestId; setBusy(true); }
            if (activeRequest.current === payload.requestId) setStream((old) => old + payload.text);
          }
          if (payload.requestId !== activeRequest.current) return;
          if (payload.kind === "completed") { setStream(payload.text); setBusy(false); activeRequest.current = ""; void update(); }
          if (payload.kind === "error") { setError(payload.text); setBusy(false); activeRequest.current = ""; }
        }),
        listen<{ sessionId: string }>("careeros://interview-updated", ({ payload }) => { if (active && payload.sessionId === sessionId) void update(); }),
        listen<InterviewDesktop>("careeros://interview-desktop", ({ payload }) => { if (active) setDesktop(payload); }),
        listen<InterviewScreenshot>("careeros://interview-screenshot", ({ payload }) => {
          if (active) setScreenshotState(previous => applyScreenshot(previous,payload,sessionId));
        }),
        listen<{ sessionId: string; action: string; text: string }>("careeros://interview-action", ({ payload }) => {
          if (!active || payload.sessionId !== sessionId) return;
          if (payload.action === "error") setError(payload.text);
          if (payload.action === "scrollUp" || payload.action === "scrollDown") setScrollAction({ direction: payload.action === "scrollUp" ? "up" : "down", at: Date.now() });
        }),
      ]);
      if (active) {
        unsubscribers.push(...registrations);
        const pending = await interviewApi.pendingScreenshot(sessionId);
        if (active) setScreenshotState(previous => applyScreenshot(previous,pending,sessionId));
      } else registrations.forEach((unsubscribe) => unsubscribe());
    };
    void subscribe().catch((value) => { if (active) setError(errorMessage(value)); });
    return () => { active = false; unsubscribers.forEach((unsubscribe) => unsubscribe()); };
  }, [sessionId, overlay]);

  const generate = async (kind: InterviewGenerationRequest["kind"], question?: string, screenshot?: string | null) => {
    const value = current.current;
    if (!value || busy) return;
    const requestId = crypto.randomUUID();
    activeRequest.current = requestId; setBusy(true); setGenerationKind(kind); setStream(""); setError("");
    const requestedQuestion = question ?? latestQuestion(value.messages);
    setGenerationQuestion(requestedQuestion);
    try {
      const next = await interviewApi.generate({ sessionId: value.id, kind, question: requestedQuestion, screenshot }, requestId);
      if (current.current?.id === value.id) setSession(next);
    } catch (value) { setError(errorMessage(value)); }
    finally { if (activeRequest.current === requestId || !activeRequest.current) { setBusy(false); activeRequest.current = ""; } }
  };
  const append = async (role: TranscriptItem["role"], text: string) => {
    if (!current.current || !text.trim()) return;
    const next = await interviewApi.appendTranscript(current.current.id, role, text.trim(), "manual");
    setSession(next);
  };
  const startAudio = async (options: Omit<InterviewAudioStart, "sessionId">) => {
    if (!current.current) return;
    setError("");
    setAudio(await interviewApi.startAudio({ ...options, sessionId: current.current.id }));
  };
  const stopAudio = async () => { setAudio(await interviewApi.stopAudio()); setPartial({}); };
  const finish = async () => {
    if (!current.current) return;
    const next = await interviewApi.endSession(current.current.id);
    setSession(next); setBusy(false); setPartial({}); setAudio((old) => old ? { ...old, running: false } : old);
  };
  const settings = async (autoAnswer: boolean, assistance: boolean, pauseMs: number) => {
    if (!current.current) return;
    setSession(await interviewApi.settings(current.current.id, autoAnswer, pauseMs, assistance));
  };
  const cancel = async () => { if (current.current) await interviewApi.cancel(current.current.id); };
  const delivery = async (settings: DeliverySettings) => { if (current.current) setSession(await interviewApi.delivery(current.current.id, settings)); };
  const saveDesktop = async (preferences: InterviewDesktop) => { setDesktop(await interviewApi.saveDesktop(preferences)); };
  const saveCoding = async (coding: Pick<CodingWorkspace,"problem"|"language"|"code"|"testCases">) => { if (current.current) setSession(await interviewApi.coding(current.current.id,coding)); };
  const captureScreenshot = async () => {
    const id = current.current?.id;
    if (!id) return;
    const next = await interviewApi.screenshot(id);
    if (current.current?.id === id) setScreenshotState(previous => applyScreenshot(previous,next,id));
  };
  const clearAttachment = async () => {
    const id = current.current?.id;
    if (!id || screenshotState?.sessionId !== id) return;
    const next = await interviewApi.clearScreenshot(id,screenshotState.revision);
    if (current.current?.id === id) setScreenshotState(previous => applyScreenshot(previous,next,id));
  };
  return { session, error, setError, audio, partial, stream, busy, generationKind, generationQuestion, desktop, attachment, captureScreenshot, clearAttachment, scrollAction, refresh, generate, append, startAudio, stopAudio, finish, settings, delivery, saveDesktop, saveCoding, cancel };
}
