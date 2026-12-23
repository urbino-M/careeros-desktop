import { History, Plus, RefreshCw } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { api, errorMessage, interviewApi } from "../api";
import type { AppRoute, ProviderInfo } from "../types";
import { useUiPreferences } from "../uiPreferences";
import { InterviewSetup } from "./InterviewSetup";
import { InterviewLive } from "./InterviewLive";
import type { InterviewConfig, InterviewWorkspace } from "./types";
import { useInterviewSession } from "./useInterviewSession";
import "./interview.css";
import "./advanced.css";

export function InterviewPage({ sessionId, overlay = false, onNavigate }: { sessionId?: string; overlay?: boolean; onNavigate: (route: AppRoute) => void }) {
  const { locale } = useUiPreferences();
  const text = (zh: string, en: string) => locale === "en" ? en : zh;
  const [workspace, setWorkspace] = useState<InterviewWorkspace>();
  const [providers, setProviders] = useState<ProviderInfo[]>([]);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [launching, setLaunching] = useState(false);
  const [showHistory, setShowHistory] = useState(false);
  const [loading, setLoading] = useState(true);
  const controller = useInterviewSession(sessionId, overlay);
  const mounted = useRef(true);

  const refresh = useCallback(async () => {
    const [nextWorkspace, nextProviders] = await Promise.all([interviewApi.workspace(), api.providers()]);
    if (mounted.current) { setWorkspace(nextWorkspace); setProviders(nextProviders); }
  }, []);
  useEffect(() => {
    mounted.current = true;
    if (!overlay) void refresh().catch((value) => setError(errorMessage(value))).finally(() => setLoading(false));
    return () => { mounted.current = false; };
  }, [refresh, overlay]);
  const start = async (config: InterviewConfig) => {
    setLaunching(true); setError("");
    try { const session = await interviewApi.createSession(config); onNavigate({ page: "interview", sessionId: session.id }); }
    catch (value) { setError(errorMessage(value)); }
    finally { setLaunching(false); }
  };
  const newInterview = () => { setNotice(""); setError(""); onNavigate({ page: "interview" }); void refresh().catch((value) => setError(errorMessage(value))); };

  if (overlay) return controller.session ? <InterviewLive key={sessionId} controller={controller} overlay onNew={newInterview} onNotice={setNotice} /> : <div className="interview-overlay"><p>{controller.error || text("正在读取面试…", "Loading interview…")}</p></div>;
  return <div className={`page interview-page${sessionId ? "" : " is-setup"}`}>
    <header className="page-header interview-header"><div><div className="eyebrow">INTERVIEW / YOUR EXPERIENCE, IN FOCUS</div><h1>{text("面试工作台", "Interview studio")}</h1><p>{text("用你的经历和资料准备回答，或直接开始练习。", "Prepare with your experience and references, or start practicing.")}</p></div><div className="interview-header-actions"><button className="button ghost small" onClick={() => { setShowHistory(!showHistory); if (!showHistory) void refresh().catch((value) => setError(errorMessage(value))); }}><History size={15} />{text("历史会话", "History")}<span className="count-badge">{workspace?.sessions.length ?? 0}</span></button>{sessionId && <button className="button secondary small" onClick={newInterview}><Plus size={15} />{text("新建", "New")}</button>}</div></header>
    {(error || controller.error) && <div className="interview-error" role="alert">{error || controller.error}<button onClick={() => { setError(""); controller.setError(""); }} aria-label={text("关闭错误提示", "Dismiss error")}>×</button></div>}
    {notice && <div className="inline-notice" role="status">{notice}</div>}
    {showHistory && <section className="panel interview-history"><div className="panel-title"><h3>{text("历史会话", "Interview history")}</h3><button className="button ghost small" onClick={() => setShowHistory(false)}>{text("收起", "Close")}</button></div>{workspace?.sessions.length ? workspace.sessions.map((item) => <button className={`history-session ${sessionId === item.id ? "selected" : ""}`} key={item.id} onClick={() => { onNavigate({ page: "interview", sessionId: item.id }); setShowHistory(false); }}><div><strong>{item.title}</strong><span>{item.mode === "mock" ? "AI Mock" : "Copilot"} · {new Date(item.createdAt).toLocaleString(locale === "en" ? "en-US" : "zh-CN")}</span></div><small>{item.messageCount} {text("条转录", "messages")} / {item.answerCount} {text("条建议", "suggestions")} · {item.endedAt ? text("已结束", "Ended") : text("可继续", "Open")}</small></button>) : <p className="muted">{text("还没有面试记录。开始第一场，之后会保存在这里。", "No interviews yet. Your sessions will be saved here.")}</p>}</section>}
    {sessionId ? <InterviewLive key={sessionId} controller={controller} onNew={newInterview} onNotice={setNotice} /> : loading ? <div className="state-panel"><RefreshCw className="spinning" size={18} />{text("正在读取本机资料…", "Loading your workspace…")}</div> : workspace ? <InterviewSetup workspace={workspace} providers={providers} onStart={start} onRefresh={refresh} onNotice={setNotice} onError={(value) => setError(errorMessage(value))} busy={launching} /> : <div className="state-panel"><button className="button secondary" onClick={() => { setLoading(true); void refresh().catch((value) => setError(errorMessage(value))).finally(() => setLoading(false)); }}>{text("重新读取工作区", "Reload workspace")}</button></div>}
  </div>;
}
