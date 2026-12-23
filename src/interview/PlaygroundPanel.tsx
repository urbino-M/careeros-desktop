import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useEffect, useRef, useState } from "react";
import ReactMarkdown from "react-markdown";
import { ArrowRight, BookOpen, CircleStop, Clock3, Cpu, Eraser, FlaskConical, Loader2 } from "lucide-react";
import { interviewApi } from "../api";
import type { InterviewCitation, InterviewConfig, InterviewPlaygroundEvent, InterviewPlaygroundResult } from "./types";

type Text = (zh: string, en: string) => string;

export interface PlaygroundRun {
  id: string;
  question: string;
  profileTitle: string;
  knowledgeLabel: string;
  providerId: string;
  model: string;
  reasoning: string;
  language?: string;
  customStyle?: boolean;
  status: "running" | "done" | "error" | "cancelled";
  answer: string;
  prompt: string;
  citations: InterviewCitation[];
  elapsedMs?: number;
  firstTokenMs?: number | null;
  error?: string;
}

export function addPlaygroundRun(runs: PlaygroundRun[], run: PlaygroundRun): PlaygroundRun[] {
  const sameQuestion = runs.filter((item) => item.question === run.question);
  return [...sameQuestion.slice(-2), run];
}

export function applyPlaygroundEvent(runs: PlaygroundRun[], event: InterviewPlaygroundEvent): PlaygroundRun[] {
  return runs.map((run) => {
    if (run.id !== event.requestId || run.status !== "running") return run;
    if (event.kind === "prepared") return { ...run, prompt: event.prompt ?? run.prompt, citations: event.citations ?? run.citations };
    if (event.kind === "delta") return { ...run, answer: run.answer + event.text };
    return { ...run, status: "error", error: event.text };
  });
}

export function playgroundPromptChanged(runs: PlaygroundRun[], run: PlaygroundRun): boolean {
  return Boolean(runs[0]?.prompt && run.prompt && runs[0].prompt !== run.prompt);
}

interface PlaygroundPanelProps {
  id: string;
  config: InterviewConfig | null;
  disabledReason: string;
  locked: boolean;
  profileTitle: string;
  knowledgeLabel: string;
  text: Text;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : typeof error === "string" ? error : String(error);
}

function formatTime(ms: number): string {
  return `${(ms / 1000).toFixed(2)}s`;
}

export function PlaygroundPanel({ id, config, disabledReason, locked, profileTitle, knowledgeLabel, text: txt }: PlaygroundPanelProps) {
  const [question, setQuestion] = useState("");
  const [runs, setRuns] = useState<PlaygroundRun[]>([]);
  const [activeId, setActiveId] = useState<string | null>(null);
  const [cancelling, setCancelling] = useState(false);
  const [panelError, setPanelError] = useState("");
  const activeRef = useRef<string | null>(null);
  const cancelledRef = useRef(new Set<string>());
  const invokedRef = useRef(new Set<string>());
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (activeRef.current) void interviewApi.cancelPlayground(activeRef.current).catch(() => {});
      activeRef.current = null;
    };
  }, []);

  async function run() {
    const currentQuestion = question.trim();
    if (!config || disabledReason || locked || activeRef.current || !currentQuestion) return;
    setPanelError("");
    const requestId = crypto.randomUUID();
    const snapshot: InterviewConfig = { ...config, mode: "copilot" };
    const initial: PlaygroundRun = {
      id: requestId, question: currentQuestion, profileTitle, knowledgeLabel,
      providerId: snapshot.providerId, model: snapshot.model, reasoning: snapshot.reasoning,
      language: snapshot.language, customStyle: Boolean(snapshot.systemPrompt.trim() || snapshot.userPrompt.trim()),
      status: "running", answer: "", prompt: "", citations: [],
    };
    activeRef.current = requestId;
    setActiveId(requestId);
    setRuns((current) => addPlaygroundRun(current, initial));
    let unlisten: UnlistenFn | undefined;
    try {
      unlisten = await listen<InterviewPlaygroundEvent>("careeros://interview-playground", ({ payload }) => {
        if (mountedRef.current && activeRef.current === payload.requestId && !cancelledRef.current.has(requestId)) {
          setRuns((current) => applyPlaygroundEvent(current, payload));
        }
      });
      if (!mountedRef.current || activeRef.current !== requestId || cancelledRef.current.has(requestId)) return;
      invokedRef.current.add(requestId);
      const result: InterviewPlaygroundResult = await interviewApi.runPlayground({ config: snapshot, question: currentQuestion }, requestId);
      if (mountedRef.current && activeRef.current === requestId && !cancelledRef.current.has(requestId)) {
        setRuns((current) => current.map((item) => item.id === requestId ? {
          ...item, status: "done", answer: result.answer, prompt: result.prompt,
          citations: result.citations, providerId: result.providerId, model: result.model,
          reasoning: result.reasoning, elapsedMs: result.elapsedMs, firstTokenMs: result.firstTokenMs,
          error: undefined,
        } : item));
      }
    } catch (error) {
      if (mountedRef.current && activeRef.current === requestId && !cancelledRef.current.has(requestId)) {
        setRuns((current) => current.map((item) => item.id === requestId ? { ...item, status: "error", error: errorText(error) } : item));
      }
    } finally {
      unlisten?.();
      if (mountedRef.current && activeRef.current === requestId) {
        activeRef.current = null;
        setActiveId(null);
        setCancelling(false);
      }
      cancelledRef.current.delete(requestId);
      invokedRef.current.delete(requestId);
    }
  }

  async function cancel() {
    const requestId = activeRef.current;
    if (!requestId || cancelledRef.current.has(requestId)) return;
    cancelledRef.current.add(requestId);
    setCancelling(true);
    setRuns((current) => current.map((item) => item.id === requestId ? { ...item, status: "cancelled" } : item));
    if (!invokedRef.current.has(requestId)) return;
    try {
      await interviewApi.cancelPlayground(requestId);
    } catch (error) {
      if (mountedRef.current) {
        setPanelError(txt(`取消失败：${errorText(error)}`, `Could not cancel: ${errorText(error)}`));
      }
    }
  }

  function clear() {
    if (activeRef.current) return;
    setRuns([]);
    setPanelError("");
  }

  const comparisonQuestion = runs[0]?.question;
  const questionChanged = Boolean(comparisonQuestion && comparisonQuestion !== question.trim());

  return <section id={id} className="ivs-card ivp-panel" aria-labelledby={`${id}-heading`}>
    <header className="ivs-card-heading">
      <div className="ivs-heading-icon"><FlaskConical size={19} /></div>
      <div><span className="ivs-eyebrow">04 / PLAYGROUND</span><h3 id={`${id}-heading`}>{txt("模型调试", "Model playground")}</h3></div>
      <span className="ivs-badge">{txt("不会建立面试会话", "No interview session")}</span>
    </header>
    <p className="ivs-card-copy">{txt("用当前档案、模型、语言、回答风格和知识库范围，试答同一道问题。换模型后再运行，可并列比较最近三次结果。", "Try one question with the current profile, model, language, answer style, and knowledge scope. Change the model and run again to compare up to three answers.")}</p>
    <div className="ivp-context"><span><Cpu size={14} />{config?.model || txt("未选择模型", "No model selected")}</span><span><BookOpen size={14} />{profileTitle || txt("未选择档案", "No profile selected")}</span><span>{knowledgeLabel}</span></div>
    <label className="ivs-field ivp-question"><span>{txt("测试问题", "Test question")}</span><textarea value={question} onChange={(event) => setQuestion(event.target.value)} rows={3} maxLength={5000} disabled={Boolean(activeId)} placeholder={txt("例如：请介绍一个你用数据改进项目结果的经历。", "e.g. Tell me about a time you used data to improve a project outcome.")} /></label>
    {questionChanged && <p className="ivp-note">{txt("运行新问题会清空下方的旧问题比较。", "Running a new question will replace the comparison below.")}</p>}
    <div className="ivp-actions">
      <button type="button" className="ivs-button is-primary" onClick={() => void run()} disabled={Boolean(activeId) || locked || Boolean(disabledReason) || !question.trim()}>{activeId ? <Loader2 size={15} className="ivs-spin" /> : <ArrowRight size={15} />}{activeId ? txt(cancelling ? "正在取消…" : "正在生成…", cancelling ? "Cancelling…" : "Generating…") : txt("生成测试回答", "Generate test answer")}</button>
      {activeId && <button type="button" className="ivs-button" onClick={() => void cancel()} disabled={cancelling}><CircleStop size={15} />{txt(cancelling ? "正在取消" : "取消", cancelling ? "Cancelling" : "Cancel")}</button>}
      {runs.length > 0 && <button type="button" className="ivs-button ivp-clear" onClick={clear} disabled={Boolean(activeId)}><Eraser size={14} />{txt("清空比较", "Clear comparison")}</button>}
    </div>
    {disabledReason && <p className="ivp-blocked" role="status">{disabledReason}</p>}
    {panelError && <p className="ivp-error" role="alert">{panelError}</p>}
    {runs.length === 0 ? <div className="ivp-empty">{txt("这里会显示试运行答案、引用资料、实际提示词和耗时。", "Test answers, reference passages, the actual prompt, and timing appear here.")}</div> : <>
      <div className="ivp-comparison-heading"><strong>{txt("同题比较", "Same-question comparison")}</strong><small>{runs.length} / 3</small><span>{comparisonQuestion}</span></div>
      <div className="ivp-results" aria-live="polite">{runs.map((item, index) => <article className="ivp-result" key={item.id}>
        <header><span className="ivs-eyebrow">{txt(`第 ${index + 1} 次`, `Run ${index + 1}`)}</span><strong>{item.model}</strong><small>{item.providerId}{item.reasoning ? ` · ${item.reasoning}` : ""}</small></header>
        <div className="ivp-result-context"><span>{item.profileTitle}</span><span>{item.knowledgeLabel}</span>{item.language && <span>{item.language}</span>}<span>{item.customStyle ? txt("自定义风格", "Custom style") : txt("默认风格", "Default style")}</span></div>
        {index > 0 && playgroundPromptChanged(runs, item) && <p className="ivp-note">{txt("本次实际提示词与第 1 次不同，比较答案时请一并考虑语言、资料或风格的变化。", "The actual prompt differs from run 1. Account for changed language, context or style when comparing answers.")}</p>}
        {item.status === "running" && <span className="ivp-status"><Loader2 size={13} className="ivs-spin" />{txt("正在生成…", "Generating…")}</span>}
        {item.status === "error" && <p className="ivp-error" role="alert">{item.error || txt("生成失败", "Generation failed")}</p>}
        {item.status === "cancelled" && <span className="ivp-status">{txt("已取消；临时文字不算完整答案。", "Cancelled; partial text is not a complete answer.")}</span>}
        {item.status === "done" && <span className="ivp-status">{txt("生成完成", "Completed")}</span>}
        {item.answer && <div className="ivp-answer"><ReactMarkdown>{item.answer}</ReactMarkdown></div>}
        {item.status === "done" && !item.answer && <p className="ivp-note">{txt("模型没有返回文字。", "The model returned no text.")}</p>}
        <div className="ivp-metrics"><span><Clock3 size={13} />{txt("总耗时", "Total")} {item.elapsedMs === undefined ? "—" : formatTime(item.elapsedMs)}</span><span>{txt("首字", "First word")} {item.firstTokenMs == null ? "—" : formatTime(item.firstTokenMs)}</span></div>
        <details className="ivp-detail"><summary>{txt(`参考片段 (${item.citations.length})`, `Reference passages (${item.citations.length})`)}</summary>{item.citations.length ? <ol>{item.citations.map((citation, citationIndex) => <li key={`${citation.documentId}:${citation.chunkIndex}:${citationIndex}`}><strong>{citation.title}</strong><p>{citation.excerpt}</p></li>)}</ol> : <p>{txt("本次没有提供知识库片段。", "No knowledge passages were supplied for this run.")}</p>}</details>
        <details className="ivp-detail"><summary>{txt("实际提示词", "Actual prompt")}</summary>{item.prompt ? <pre>{item.prompt}</pre> : <p>{txt("提示词尚未生成。", "The prompt is not available yet.")}</p>}</details>
      </article>)}</div>
      <p className="ivp-note">{txt("参考片段是提供给模型的资料；请核对答案中的事实。结果仅保留在当前窗口。", "Reference passages are supplied to the model; check factual claims in the answer. Results stay in this window only.")}</p>
    </>}
  </section>;
}
