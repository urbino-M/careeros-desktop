import { listen } from "@tauri-apps/api/event";
import { Mic, Square, Volume2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { errorMessage, interviewApi } from "../api";
import type { InterviewAudioEvent, InterviewAudioStart } from "./types";

type TestSource = "microphone" | "system";
type TestPhase = "idle" | "starting" | "running" | "stopping";

interface Props {
  sessionId: string;
  locale: string;
  localOnly: boolean;
  normalCaptureActive: boolean;
  supported: boolean;
  onActiveChange: (active: boolean) => void;
  text: (zh: string, en: string) => string;
}

export function AudioTestPanel({ sessionId, locale, localOnly, normalCaptureActive, supported, onActiveChange, text }: Props) {
  const [phase, setPhase] = useState<TestPhase>("idle");
  const [source, setSource] = useState<TestSource | null>(null);
  const [ready, setReady] = useState(false);
  const [level, setLevel] = useState(0);
  const [peakLevel, setPeakLevel] = useState(0);
  const [receivedFrames, setReceivedFrames] = useState(0);
  const [partial, setPartial] = useState("");
  const [recognized, setRecognized] = useState<string[]>([]);
  const [message, setMessage] = useState("");
  const [error, setError] = useState("");
  const [elapsed, setElapsed] = useState(0);
  const mounted = useRef(false);
  const ownsTest = useRef(false);
  const acceptEvents = useRef(false);
  const frameCount = useRef(0);
  const peak = useRef(0);
  const lastMeterUpdate = useRef(0);
  const runId = useRef("");

  useEffect(() => { onActiveChange(phase !== "idle"); }, [phase, onActiveChange]);
  useEffect(() => {
    if (phase !== "running") return;
    const started = Date.now();
    const timer = window.setInterval(() => setElapsed(Math.floor((Date.now() - started) / 1000)), 1000);
    return () => window.clearInterval(timer);
  }, [phase]);

  useEffect(() => {
    mounted.current = true;
    let unlisten: (() => void) | undefined;
    void listen<InterviewAudioEvent>("careeros://interview-audio-test", ({ payload }) => {
      if (!mounted.current || !acceptEvents.current || payload.sessionId !== sessionId || payload.runId !== runId.current) return;
      if (payload.kind === "level") {
        frameCount.current += 1;
        const value = Math.max(0, Math.min(1, payload.level ?? 0));
        peak.current = Math.max(peak.current, value);
        const now = Date.now();
        if (frameCount.current === 1 || now - lastMeterUpdate.current >= 150) {
          setReceivedFrames(frameCount.current);
          setLevel(value);
          setPeakLevel(peak.current);
          lastMeterUpdate.current = now;
        }
      } else if (payload.kind === "partial") {
        setPartial(payload.text);
      } else if (payload.kind === "final") {
        setPartial("");
        if (payload.text.trim()) setRecognized((old) => [...old, payload.text.trim()].slice(-5));
      } else if (payload.kind === "error") {
        setError((previous) => previous || payload.message || payload.text);
        if (payload.text === "stopped") {
          setPhase("idle"); ownsTest.current = false; acceptEvents.current = false;
          setLevel(0); setPartial(""); setPeakLevel(peak.current); setReceivedFrames(frameCount.current);
        }
      } else if (payload.kind === "status") {
        setMessage(payload.message || payload.text);
        if (payload.text === "started") setPhase("running");
        if (payload.text === "stopped") {
          setPhase("idle"); ownsTest.current = false; acceptEvents.current = false;
          setLevel(0); setPartial(""); setPeakLevel(peak.current); setReceivedFrames(frameCount.current);
        }
      }
    }).then((dispose) => {
      if (!mounted.current) { dispose(); return; }
      unlisten = dispose;
      setReady(true);
      void interviewApi.audioStatus().then((status) => {
        if (!mounted.current || !status.diagnostic || status.sessionId !== sessionId || !status.runId) return;
        acceptEvents.current = true;
        runId.current = status.runId;
        setPhase(status.running ? "running" : "stopping");
        setMessage(status.message);
      }).catch((value) => { if (mounted.current) setError(errorMessage(value)); });
    }).catch((value) => { if (mounted.current) setError(errorMessage(value)); });
    return () => {
      mounted.current = false;
      acceptEvents.current = false;
      unlisten?.();
      if (ownsTest.current) void interviewApi.stopAudioTest().catch(() => {});
    };
  }, [sessionId]);

  const start = async (testSource: TestSource) => {
    if (!ready || !supported || normalCaptureActive || phase !== "idle") return;
    const request: InterviewAudioStart = { sessionId, source: testSource, locale, localOnly, microphoneRole: "candidate" };
    setSource(testSource); setPhase("starting"); setError(""); setMessage(""); setLevel(0); setPeakLevel(0);
    setReceivedFrames(0); setPartial(""); setRecognized([]); setElapsed(0);
    frameCount.current = 0; peak.current = 0; lastMeterUpdate.current = 0; runId.current = "";
    ownsTest.current = true; acceptEvents.current = false;
    try {
      const status = await interviewApi.startAudioTest(request);
      if (!mounted.current) return;
      setMessage(status.message);
      if (status.diagnostic && status.running && status.runId) {
        runId.current = status.runId;
        acceptEvents.current = true;
        setPhase("running");
      } else {
        ownsTest.current = false;
        setPhase("idle");
        setError(text("音频测试在就绪前结束；请检查权限后重试。", "Audio test ended before it was ready. Check permissions and try again."));
      }
    } catch (value) {
      if (mounted.current) { setError(errorMessage(value)); setPhase("idle"); }
      ownsTest.current = false; acceptEvents.current = false;
    }
  };
  const stop = async () => {
    if (phase === "idle" || phase === "stopping") return;
    setPhase("stopping");
    try {
      const status = await interviewApi.stopAudioTest();
      if (mounted.current) {
        setMessage(status.message); setPhase("idle"); setLevel(0); setPartial("");
        setPeakLevel(peak.current); setReceivedFrames(frameCount.current);
      }
      ownsTest.current = false; acceptEvents.current = false;
    } catch (value) {
      if (mounted.current) { setError(errorMessage(value)); setPhase("running"); }
    }
  };

  const testing = phase !== "idle";
  const hasWords = Boolean(partial || recognized.length);
  const diagnosis = !testing
    ? error ? text("测试失败，请查看下方错误。", "Test failed. See the error below.")
      : recognized.length ? text("测试结束，已收到识别文字。", "Test finished. Speech was recognized.")
      : !receivedFrames ? text("测试结束，没有收到音频数据。", "Test finished. No audio data was received.")
      : peakLevel < 0.01 ? text("测试结束，收到音频数据，但声音电平很低。", "Test finished. Audio arrived, but the sound level was very low.")
      : text("测试结束，收到音频但没有最终识别文字。", "Test finished. Audio arrived, but no final words were recognized.")
    : phase === "starting" ? text("正在启动测试，等待系统授权…", "Starting the test and waiting for system permission…")
      : phase === "stopping" ? text("正在结束测试…", "Stopping the test…")
      : error ? text("音频测试出错，请查看下方错误。", "Audio test encountered an error. See below.")
      : recognized.length ? text("已收到音频和最终识别文字。", "Audio and final recognized words received.")
      : partial ? text("已收到临时识别文字，等待最终结果…", "Temporary recognized words received; waiting for a final result…")
      : receivedFrames === 0 && elapsed >= 3 ? text("尚未收到音频数据，请检查输入设备或播放声音。", "No audio data yet. Check the input device or play audio.")
      : receivedFrames > 0 && peakLevel < 0.01 && elapsed >= 3 ? text("收到音频数据，但声音电平很低。", "Audio is arriving, but the sound level is very low.")
      : receivedFrames > 0 && elapsed >= 5 ? text("已收到声音，尚未识别出文字；请持续说话或播放清晰语音。", "Sound is arriving, but no words yet. Keep speaking or play clear speech.")
      : text("正在等待声音…", "Waiting for sound…");

  return <div className="audio-test-panel" aria-label={text("音频测试", "Audio test")}>
    <div className="audio-test-heading"><strong>{text("先测试音频", "Test audio first")}</strong><span>{text("试录不会写入面试记录", "Tests are not saved to the interview")}</span></div>
    <div className="audio-test-actions">
      <button className="button secondary small" disabled={!ready || !supported || normalCaptureActive || testing} onClick={() => void start("microphone")}><Mic size={14}/>{text("测试麦克风", "Test microphone")}</button>
      <button className="button secondary small" disabled={!ready || !supported || normalCaptureActive || testing} onClick={() => void start("system")}><Volume2 size={14}/>{text("测试系统音", "Test system audio")}</button>
      {testing && <button className="button ghost small" disabled={phase === "stopping"} onClick={() => void stop()}><Square size={13}/>{text("停止测试", "Stop test")}</button>}
    </div>
    <p className="audio-test-instruction">{source === "microphone" ? text("对着麦克风连续说一句话；下方应有电平变化和识别文字。", "Speak a full sentence into the microphone; the meter and words should update.") : source === "system" ? text("用其他应用播放一段带人声的视频或会议音频；CareerOS 自己的声音不会被采集。", "Play a video or meeting audio with speech in another app; CareerOS audio is excluded.") : text("分别点按钮：说话测试麦克风，用其他应用播放人声测试系统音。", "Test the microphone by speaking, and system audio by playing speech in another app.")} {text("测试会在 20 秒后自动停止。", "The test stops automatically after 20 seconds.")}</p>
    {(source || testing || receivedFrames > 0 || hasWords) && <div className="audio-test-results" aria-live="polite">
      <div className="audio-test-meter-line"><span>{text("声音电平", "Sound level")}</span><div className="audio-test-meter" role="progressbar" aria-label={text("声音电平", "Sound level")} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(level * 100)}><i style={{ width: `${Math.max(0, level * 100)}%` }}/></div><span>{Math.round(level * 100)}%</span></div>
      <small>{text("音频数据更新", "Audio signal updates")}: {receivedFrames}</small>
      <p>{diagnosis}</p>
      {recognized.map((line, index) => <p className="audio-test-words" key={`${index}:${line}`}>{line}</p>)}
      {partial && <p className="audio-test-words partial">{partial}…</p>}
    </div>}
    {normalCaptureActive && <small className="audio-test-note">{text("请先暂停现场转录，再测试音频。", "Pause live transcription before testing audio.")}</small>}
    {message && <small className="audio-test-note">{message}</small>}
    {error && <p className="audio-test-error" role="alert">{error}</p>}
  </div>;
}
