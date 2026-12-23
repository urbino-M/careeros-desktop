import { getCurrentWindow } from "@tauri-apps/api/window";
import { Copy, Download, FileText, ImagePlus, Maximize2, Mic, MicOff, Play, Send, Sparkles, Square, Volume2, X } from "lucide-react";
import { lazy, Suspense, useEffect, useRef, useState, type CSSProperties } from "react";
import { openPath } from "@tauri-apps/plugin-opener";
import { DesktopControls } from "./DesktopControls";
import { AudioTestPanel } from "./AudioTestPanel";
import { DeliveryControls } from "./DeliveryControls";
import { SmartTurns } from "./SmartTurns";
const CodingPanel = lazy(() => import("./CodingPanel"));
import ReactMarkdown from "react-markdown";
import { errorMessage, interviewApi } from "../api";
import { useUiPreferences } from "../uiPreferences";
import { latestQuestion } from "./sessionLogic";
import { defaultSpeechLocale, speechLanguages } from "./languages";
import type { InterviewAudioStart, InterviewCitation, TranscriptItem } from "./types";
import type { useInterviewSession } from "./useInterviewSession";

type Controller = ReturnType<typeof useInterviewSession>;
interface Props { controller: Controller; overlay?: boolean; onNew: () => void; onNotice: (text: string) => void }

export function InterviewLive({ controller: c, overlay = false, onNew, onNotice }: Props) {
  const { locale } = useUiPreferences();
  const text = (zh: string, en: string) => locale === "en" ? en : zh;
  const [draft, setDraft] = useState("");
  const [role, setRole] = useState<TranscriptItem["role"]>("interviewer");
  const [source, setSource] = useState<InterviewAudioStart["source"]>("microphone");
  const [speechLocale, setSpeechLocale] = useState(() => defaultSpeechLocale(c.session?.config.language));
  const [microphoneRole, setMicrophoneRole] = useState<InterviewAudioStart["microphoneRole"]>("candidate");
  const [localOnly, setLocalOnly] = useState(true);
  const [audioPending, setAudioPending] = useState(false);
  const [audioTestActive, setAudioTestActive] = useState(false);
  const [savingMessage, setSavingMessage] = useState(false);
  const screenshot = c.attachment;
  const [tab, setTab] = useState<"conversation" | "coding">("conversation");
  const [prompterPlaying, setPrompterPlaying] = useState(false);
  const [exportedPath, setExportedPath] = useState("");
  const [exporting, setExporting] = useState(false);
  const answerScroll = useRef<HTMLDivElement>(null);
  const layout = c.desktop?.layout || "classic";
  const [capturePending, setCapturePending] = useState(false);
  const [selectedAnswer, setSelectedAnswer] = useState<string>();
  const [showReport, setShowReport] = useState(false);
  const transcriptEnd = useRef<HTMLDivElement>(null);
  const session = c.session;

  useEffect(() => {
    if (session?.config.domain === "coding" || session?.config.domain === "system-design") setTab("coding");
    if (session?.config.mode === "mock") { setRole("candidate"); setSource("microphone"); }
    if (session) setSpeechLocale(defaultSpeechLocale(session.config.language));
    return () => { window.speechSynthesis?.cancel(); };
  }, [session?.id]);
  useEffect(() => { transcriptEnd.current?.scrollIntoView({ block: "nearest" }); }, [session?.messages.length, c.partial]);
  useEffect(() => { if (c.scrollAction) answerScroll.current?.scrollBy({ top: c.scrollAction.direction === "up" ? -180 : 180, behavior: "smooth" }); }, [c.scrollAction]);
  useEffect(() => {
    if (!overlay || layout !== "prompter" || !prompterPlaying) return;
    let frame = 0; let previous = 0;
    const tick = (at: number) => { if (previous && answerScroll.current) answerScroll.current.scrollTop += (at - previous) * (c.desktop?.prompterSpeed || 24) / 1000; previous = at; frame = requestAnimationFrame(tick); };
    frame = requestAnimationFrame(tick); return () => cancelAnimationFrame(frame);
  }, [overlay, layout, prompterPlaying, c.desktop?.prompterSpeed]);
  if (!session) return <div className="state-panel">{text("正在读取会话…", "Loading interview…")}</div>;
  const question = latestQuestion(session.messages);
  const ended = Boolean(session.endedAt);
  const running = c.audio?.sessionId === session.id && c.audio.running && !c.audio.diagnostic;
  const answer = session.answers.find((item) => item.id === selectedAnswer) || session.answers.at(-1);
  const streamingAnswer = c.generationKind === "answer" && c.busy;
  const displayText = streamingAnswer ? c.stream : answer?.answer;
  const displayedQuestion = streamingAnswer ? c.generationQuestion : answer?.question;
  const answerQuestionLabel = displayedQuestion && displayedQuestion !== question
    ? <p className="answer-question-label"><b>{text("此回答对应：", "Answer to: ")}</b>{displayedQuestion}</p>
    : null;
  const mock = session.config.mode === "mock";
  const allowedAssistance = !mock || session.config.assistance;
  const guarded = async (action: () => Promise<unknown>) => { try { c.setError(""); await action(); } catch (value) { c.setError(errorMessage(value)); } };
  const send = async () => {
    if (!draft.trim() || savingMessage || ended) return;
    setSavingMessage(true);
    try { await c.append(role, draft); setDraft(""); }
    catch (value) { c.setError(errorMessage(value)); }
    finally { setSavingMessage(false); }
  };
  const answerQuestion = async (value = question) => {
    setSelectedAnswer(undefined); setShowReport(false);
    await c.generate("answer", value || text("请解释截图中的面试题并给出回答。", "Answer the interview question in the attached screenshot."), screenshot);
  };
  const toggleAudio = async () => {
    if (running || audioPending) { await guarded(c.stopAudio); setAudioPending(false); return; }
    if (audioTestActive) return;
    setAudioPending(true);
    await guarded(() => c.startAudio({ source, locale: speechLocale, localOnly, microphoneRole }));
    setAudioPending(false);
  };
  const capture = async () => {
    setCapturePending(true);
    try { await c.captureScreenshot(); }
    catch (value) { if (!/cancel|取消|未选择|没有选择/i.test(errorMessage(value))) c.setError(errorMessage(value)); }
    finally { setCapturePending(false); }
  };
  const exportSession = () => guarded(async () => { const path = await interviewApi.exportSession(session.id); setExportedPath(path); onNotice(`${text("已导出：", "Exported: ")}${path}`); });
  const exportPdf = async (full: boolean) => { setExporting(true); try { const path = await interviewApi.exportPdf(session.id, full, full); setExportedPath(path); onNotice(`${text("已导出：", "Exported: ")}${path}`); } catch (value) { c.setError(errorMessage(value)); } finally { setExporting(false); } };
  const readQuestion = () => {
    if (!window.speechSynthesis) { c.setError(text("当前系统不支持朗读；问题已显示在转录中。", "Speech playback is unavailable; read the question in the transcript.")); return; }
    window.speechSynthesis.cancel();
    const speech = new SpeechSynthesisUtterance(question); speech.lang = speechLocale; speech.rate = 0.95; window.speechSynthesis.speak(speech);
  };

  if (overlay) {
    const codingOutput = c.busy && (c.generationKind === "coding_solution" || c.generationKind === "coding_review") ? c.stream : c.generationKind === "coding_review" ? session.coding?.review : session.config.domain === "coding" || session.config.domain === "system-design" ? session.coding?.solution : undefined;
    const overlayText = allowedAssistance ? codingOutput || displayText : text("Assistance 已关闭，请独立作答。", "Assistance is off. Answer independently.");
    return <div className={`interview-overlay layout-${layout}`} style={{"--interview-answer-scale": c.desktop?.fontScale || 1} as CSSProperties}>
      <header onMouseDown={(event) => { if (!(event.target as HTMLElement).closest("button")) void getCurrentWindow().startDragging(); }}><span className={`audio-state ${running ? "on" : ""}`}><i /> {running ? "LIVE" : "READY"}</span><span>CAREEROS / {layout.toUpperCase()}</span><button aria-label={text("关闭悬浮窗", "Close floating window")} onClick={() => void getCurrentWindow().close()}><X size={16}/></button></header>
      {c.error && <p className="interview-error" role="alert">{c.error}</p>}
      <div className="overlay-question">{codingOutput ? session.coding?.problem || question : question || text("等待面试问题…", "Waiting for a question…")}</div>
      {layout === "split" && <div className="overlay-transcript">{session.messages.slice(-10).map(message => <article key={message.id}><b>{message.role === "candidate" ? text("候选人", "Candidate") : text("面试官", "Interviewer")}</b><p>{message.text}</p></article>)}</div>}
      {answerQuestionLabel}
      <div ref={answerScroll} className="overlay-answer markdown-document"><ReactMarkdown>{overlayText || text("开启转录或在主窗口输入问题。", "Start transcription or enter a question in the main window.")}</ReactMarkdown></div>
      <div className="overlay-actions"><button className="button primary small" disabled={ended || (!question && !screenshot) || c.busy || !allowedAssistance} onClick={() => void answerQuestion()}><Sparkles size={14}/>{text("回答", "Answer")}</button>{c.busy && <button className="button ghost small" onClick={() => void guarded(c.cancel)}>{text("停止生成", "Stop")}</button>}
      {layout === "prompter" && <button className="button ghost small" onClick={() => setPrompterPlaying(!prompterPlaying)}>{prompterPlaying ? text("暂停滚动", "Pause scroll") : text("自动滚动", "Auto-scroll")}</button>}
      {layout === "chip" && c.desktop && <button className="button ghost small" onClick={() => void guarded(() => c.saveDesktop({...c.desktop!, layout: "classic"}))}>{text("展开", "Expand")}</button>}
      <button className="button ghost small" onClick={() => void guarded(c.stopAudio)}><MicOff size={14}/>{text("停录", "Pause")}</button></div>
      {c.desktop?.clickThrough && <small className="click-through-hint">{text("点击穿透已开启；恢复交互：", "Click-through on; restore interaction: ")}{c.desktop.shortcuts.toggleClickThrough}</small>}
    </div>;
  }

  return <div className="interview-live">
    <div className="live-toolbar"><div><span className="section-kicker">{ended ? "SAVED SESSION" : "LIVE WORKSPACE"} / {mock ? "AI MOCK" : "COPILOT"}</span><h2>{session.title}</h2><p>{session.profile.role || session.config.domain} {session.profile.company && `· ${session.profile.company}`}<span className="model-tag">{session.config.model}</span></p></div><div className="live-toolbar-actions"><details className="interview-export-menu"><summary className="button ghost small"><Download size={15}/>{text(exporting ? "导出中…" : "导出", exporting ? "Exporting…" : "Export")}</summary><div><button disabled={exporting} onClick={() => void exportSession()}>Markdown</button><button disabled={exporting} onClick={() => void exportPdf(false)}>{text("PDF 复盘报告", "PDF review")}</button><button disabled={exporting} onClick={() => void exportPdf(true)}>{text("PDF 完整记录", "PDF full record")}</button></div></details><button className="button ghost small" onClick={() => void guarded(() => interviewApi.overlay(session.id))}><Maximize2 size={15} />{text("悬浮回答", "Float answers")}</button>{ended ? <button className="button primary small" onClick={onNew}><Play size={15} />{text("新建面试", "New interview")}</button> : <button className="button secondary small" onClick={() => void guarded(c.finish)}><Square size={14} />{text("结束会话", "End session")}</button>}</div></div>
    {exportedPath && <div className="interview-export-result" role="status"><span>{text("文件已导出：", "Exported: ")}{exportedPath}</span><button className="button ghost small" onClick={() => void guarded(() => openPath(exportedPath))}>{text("打开文件", "Open file")}</button></div>}
    {!ended && <DeliveryControls session={session} onChange={c.delivery} onError={value => c.setError(errorMessage(value))} text={text}/>}
    <DesktopControls value={c.desktop} onSave={c.saveDesktop} onError={value => c.setError(errorMessage(value))} text={text}/>
    <div className="workspace-tabs"><button className={tab === "conversation" ? "active" : ""} onClick={() => setTab("conversation")}>{text("对话与复盘", "Conversation and review")}</button><button className={tab === "coding" ? "active" : ""} onClick={() => setTab("coding")}>{text("编程 / 技术工作区", "Coding / technical workspace")}</button></div>
    {tab === "coding" && <Suspense fallback={<p>{text("正在打开代码编辑器…", "Loading code editor…")}</p>}><CodingPanel controller={c} text={text}/></Suspense>}
    <div className="live-grid" style={{display: tab === "coding" ? "none" : undefined}}>
      <section className="panel transcript-panel"><div className="panel-title"><div><span className="section-kicker">01 / CONVERSATION</span><h3>{text("现场转录", "Live transcript")}</h3></div><span className={`audio-state ${running ? "on" : ""}`}><i />{running ? "Listening" : ended ? "Saved" : "Paused"}</span></div>
        {!ended && <details className="audio-settings"><summary>{text("音频来源与识别语言", "Audio source and language")}</summary><div className="audio-controls"><label>{text("来源", "Source")}<select value={source} disabled={running || audioTestActive} onChange={(event) => setSource(event.target.value as typeof source)}><option value="both">{text("系统 + 麦克风", "System + microphone")}</option><option value="system">{text("系统音频（面试官）", "System audio (interviewer)")}</option><option value="microphone">{text("麦克风", "Microphone")}</option></select></label><label>{text("语音语言", "Speech language")}<select value={speechLocale} disabled={running || audioTestActive} onChange={(event) => setSpeechLocale(event.target.value)}>{speechLanguages.map(([code, zh, en]) => <option key={code} value={code}>{text(zh, en)}</option>)}</select></label><label>{text("麦克风说话人", "Microphone speaker")}<select value={microphoneRole} disabled={running || audioTestActive} onChange={(event) => setMicrophoneRole(event.target.value as typeof microphoneRole)}><option value="candidate">{text("候选人（自己）", "Candidate (you)")}</option><option value="interviewer">{text("面试官 / 播放的练习题", "Interviewer / practice audio")}</option></select></label><label className="local-speech"><input type="checkbox" checked={localOnly} disabled={running || audioTestActive} onChange={(event) => setLocalOnly(event.target.checked)} />{text("仅使用设备端语音识别", "On-device recognition only")}</label></div><p>{localOnly ? text("某些语言需要先下载系统语音资源；不支持时会提示你。", "Some languages require downloaded speech resources; unsupported local recognition reports an error.") : text("当前允许 Apple 在线语音识别处理音频。", "Apple online speech recognition may process this audio.")}</p></details>}
        {!ended && <AudioTestPanel sessionId={session.id} locale={speechLocale} localOnly={localOnly} normalCaptureActive={Boolean(c.audio?.running && !c.audio.diagnostic) || audioPending} supported={c.audio?.supported !== false} onActiveChange={setAudioTestActive} text={text}/>}
        {!ended && <button className={`button ${running ? "secondary" : "primary"} record-button`} disabled={c.audio?.supported === false || audioTestActive || Boolean(c.audio?.diagnostic)} onClick={() => void toggleAudio()}>{running || audioPending ? <MicOff size={16} /> : <Mic size={16} />}{running ? text("暂停转录", "Pause transcription") : audioPending ? text("取消启动", "Cancel startup") : text("开始转录", "Start transcription")}</button>}
        {c.audio && <small className="audio-message">{c.audio.sessionId && c.audio.sessionId !== session.id && c.audio.running ? text("另一场面试正在使用音频；开始会切换到本场。", "Another interview is using audio; starting switches to this session.") : c.audio.message}</small>}
        <SmartTurns turns={session.turns || []} onAnswer={value => void answerQuestion(value)} disabled={c.busy || ended || !allowedAssistance} text={text}/><div className="transcript-scroll">{!session.messages.length && <div className="empty-transcript"><Mic size={28} /><h4>{text("从第一句开始", "Start with the first question")}</h4><p>{text("开启转录，或在下方输入。系统音频是面试官，麦克风是候选人。", "Start transcription or type below. System audio is the interviewer; microphone is the candidate.")}</p></div>}{session.messages.map((message) => <article key={message.id} className={`transcript-line ${message.role}`}><span className="speaker-dot" /><div><div className="transcript-meta"><b>{message.role === "interviewer" ? text("面试官", "INTERVIEWER") : text("候选人", "CANDIDATE")}</b><span>{new Date(message.at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })} · {message.source}</span></div><p>{message.text}</p>{message.role === "interviewer" && allowedAssistance && !ended && <button className="text-action" disabled={c.busy} onClick={() => void answerQuestion(message.text)}>{text("回答这条", "Answer this")}</button>}</div></article>)}{Object.values(c.partial).map((event) => <article className={`transcript-line partial ${event.role}`} key={`${event.runId}:${event.source}`}><span className="speaker-dot" /><div><div className="transcript-meta">{event.role === "candidate" ? text("候选人", "CANDIDATE") : text("面试官", "INTERVIEWER")} · LIVE</div><p>{event.text}<span className="typing-cursor" /></p></div></article>)}<div ref={transcriptEnd} /></div>
        {!ended && <div className="manual-composer"><div className="composer-top"><div className="speaker-segment"><button className={role === "interviewer" ? "active" : ""} onClick={() => setRole("interviewer")}>{text("面试官", "Interviewer")}</button><button className={role === "candidate" ? "active" : ""} onClick={() => setRole("candidate")}>{text("候选人", "Candidate")}</button></div><span>⌘ / Ctrl + Enter</span></div><textarea aria-label={text("手动转录", "Manual transcript")} value={draft} onChange={(event) => setDraft(event.target.value)} onKeyDown={(event) => { if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) { event.preventDefault(); void send(); } }} placeholder={text("输入问题、回答，或补充转录纠正…", "Enter a question, answer, or transcript correction…")} /><button className="button secondary small" disabled={savingMessage || !draft.trim()} onClick={() => void send()}><Send size={14} />{text("记录到本场", "Add to transcript")}</button></div>}
      </section>
      <div className="answer-column"><section className="panel answer-card"><div className="panel-title"><div><span className="section-kicker">02 / {mock ? "PRACTICE" : "RESPONSE"}</span><h3>{text(mock ? "模拟面试与提示" : "回答建议", mock ? "Practice and assistance" : "Suggested answer")}</h3></div><Sparkles size={20} /></div><div className="question-preview"><span>{text("当前问题", "CURRENT QUESTION")}</span><p>{question || text("等待面试官问题…", "Waiting for a question…")}</p></div>
        {mock && !ended && <div className="mock-controls"><button className="button secondary small" disabled={c.busy} onClick={() => { setSelectedAnswer(undefined); void c.generate("mock_question", ""); }}><Play size={14} />{session.messages.length ? text("下一题 / 追问", "Next question / follow-up") : text("生成首题", "First question")}</button><button className="button ghost small" disabled={!question} onClick={readQuestion}><Volume2 size={15} />{text("朗读问题", "Read question")}</button></div>}
        {allowedAssistance ? <><div className="answer-actions"><button className="button primary" disabled={ended || c.busy || (!question && !screenshot)} onClick={() => void answerQuestion()}><Sparkles size={15} />{c.busy ? text("生成中…", "Generating…") : text("生成回答", "Generate answer")}</button>{c.busy && <button className="button ghost small" onClick={() => void guarded(c.cancel)}><Square size={13} />{text("停止", "Stop")}</button>}<button className="button ghost small" disabled={!displayText} onClick={() => void guarded(async () => { await navigator.clipboard.writeText(displayText || ""); onNotice(text("回答已复制", "Answer copied")); })}><Copy size={14} />{text("复制", "Copy")}</button></div>{c.generationKind === "answer" && c.busy && <small className="stream-status" role="status">{c.stream ? text("正在输出回答", "Streaming answer") : text("正在检索上下文并等待模型…", "Retrieving context and waiting for the model…")}</small>}{answerQuestionLabel}<div ref={answerScroll} className="answer-body markdown-document">{displayText ? <ReactMarkdown>{displayText}</ReactMarkdown> : <p className="muted">{text("答案会流式出现在这里。先给直接结论，再给与你经历相关的解释。", "Answers stream here, leading with a direct response and relevant experience.")}</p>}</div>{!c.busy && answer && <SourceCitations citations={answer.citations} text={text} />}</> : <p className="assistance-off">{text("Assistance 已关闭。先独立作答，完成后可生成复盘；也可在上方开启提示。", "Assistance is off. Answer independently, then review your performance, or enable assistance above.")}</p>}
        {!ended && allowedAssistance && <div className="capture-control"><button className="button ghost small" disabled={capturePending || c.busy} onClick={() => void capture()}><ImagePlus size={15} />{capturePending ? text("等待选择区域…", "Select a screen region…") : text("截图问答", "Screenshot question")}</button>{screenshot && <div className="screenshot-preview"><img src={screenshot} alt={text("待发送截图", "Screenshot to include")} /><span>{text("下一次回答会发送这张截图给所选模型", "The next answer sends this screenshot to your model")}</span><button aria-label={text("移除截图", "Remove screenshot")} onClick={() => void guarded(c.clearAttachment)}><X size={14} /></button></div>}</div>}
        {session.answers.length > 1 && <label className="answer-history">{text("回答历史", "Answer history")}<select value={selectedAnswer || ""} onChange={(event) => { setSelectedAnswer(event.target.value || undefined); }}><option value="">{text("最新回答", "Latest answer")}</option>{session.answers.slice().reverse().map((item, index) => <option key={item.id} value={item.id}>{session.answers.length - index}. {item.question.slice(0, 65)}</option>)}</select></label>}
      </section><section className="panel report-card"><div className="panel-title"><div><span className="section-kicker">03 / REVIEW</span><h3>{text("面试复盘", "Interview review")}</h3></div><FileText size={19} /></div><p>{text("评估候选人实际说过的回答，区分 AI 建议。保留引用、改进点和下一轮练习。", "Evaluates the candidate’s actual words, separately from AI suggestions, with evidence and next practice steps.")}</p><div className="report-actions"><button className="button secondary small" disabled={c.busy || !session.messages.length} onClick={() => { setShowReport(true); void c.generate("report", ""); }}><FileText size={14} />{session.report ? text("重新复盘", "Regenerate review") : text("生成复盘", "Generate review")}</button>{session.report && <button className="button ghost small" onClick={() => setShowReport(!showReport)}>{showReport ? text("收起", "Collapse") : text("查看报告", "View review")}</button>}</div>{showReport && <div className="markdown-document interview-report"><ReactMarkdown>{c.busy && c.generationKind === "report" ? c.stream || text("正在评估本场记录…", "Reviewing this session…") : session.report || ""}</ReactMarkdown></div>}</section></div>
    </div>
  </div>;
}

function SourceCitations({ citations, text }: { citations: InterviewCitation[]; text: (zh: string, en: string) => string }) {
  return <div className="answer-sources"><div className="section-kicker">CONTEXT SOURCES · {citations.length}</div>{!citations.length ? <p>{text("本次没有检索到相关知识库片段；回答仍可使用会话档案和通用知识。", "No relevant knowledge passages were retrieved; profile context and general knowledge remain available.")}</p> : citations.map((citation) => <details key={`${citation.documentId}:${citation.chunkIndex}`}><summary><FileText size={13} />{citation.title}<span>#{citation.chunkIndex + 1}</span></summary><p>{citation.excerpt}</p></details>)}<small>{text("这里显示提供给模型的来源；核对具体个人事实时请展开原文。", "These are passages supplied to the model. Expand them to verify specific personal claims.")}</small></div>;
}
