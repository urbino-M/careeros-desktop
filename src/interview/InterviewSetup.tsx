import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { useEffect, useId, useMemo, useRef, useState, type FormEvent, type ReactNode } from "react";
import {
  ArrowRight, BookOpen, Check, ChevronRight, Cpu, FilePlus2, FileText,
  FlaskConical, FolderOpen, Image, Loader2, PenLine, Plus, Radio, Save, Search,
  Settings2, Sparkles, Upload, UserRound,
} from "lucide-react";
import { interviewApi } from "../api";
import type { ProviderInfo, ProviderModelInfo } from "../types";
import { useUiPreferences } from "../uiPreferences";
import type {
  InterviewConfig, InterviewProfile, InterviewWorkspace, KnowledgeDocument,
  SaveInterviewProfile, SaveKnowledgeDocument,
} from "./types";
import "./setup.css";
import { PracticeLibrary, bankLabel, bankLabels } from "./PracticeLibrary";
import { SemanticControls } from "./SemanticControls";
import { PlaygroundPanel } from "./PlaygroundPanel";
import { intentFirstAnswerPreset } from "./answerStylePresets";
import { interviewLanguages as languages } from "./languages";

export interface InterviewSetupProps {
  workspace: InterviewWorkspace;
  providers: ProviderInfo[];
  initialMode?: "copilot" | "mock";
  onStart: (config: InterviewConfig) => Promise<void>;
  onRefresh: () => Promise<void>;
  onNotice: (message: string) => void;
  onError: (error: unknown) => void;
  busy: boolean;
}

type Text = (zh: string, en: string) => string;
type ModelChoice = { providerId: string; modelId: string; reasoning: string };

const domains = [
  ["general", "综合面试", "General interview"],
  ["behavioral", "行为面试", "Behavioral"],
  ["technical", "技术面试", "Technical"],
  ["coding", "编程面试", "Coding"],
  ["research", "研究与学术", "Research & academic"],
  ["phone", "电话面试", "Phone interview"],
  ["meeting", "专业会议", "Professional meeting"],
  ["software", "软件工程", "Software engineering"],
  ["data", "数据分析", "Data analytics"],
  ["cloud", "云与基础设施", "Cloud & infrastructure"],
  ["system-design", "系统设计", "System design"],
  ["ai-security", "AI 安全", "AI security"],
  ["cybersecurity", "网络安全", "Cybersecurity"],
  ["sales", "销售", "Sales"],
  ["marketing", "市场营销", "Marketing"],
  ["product", "产品管理", "Product management"],
  ["finance", "金融", "Finance"],
  ["consulting", "咨询", "Consulting"],
  ["healthcare", "医疗健康", "Healthcare"],
  ["college", "升学与学术申请", "College admission"],
  ["supply-chain", "供应链", "Supply chain"],
  ["legal", "法律与合规", "Legal & compliance"],
  ["custom", "自定义领域", "Custom domain"],
] as const;

const templateVariables = [
  "persona.resume", "persona.role", "persona.company", "persona.jobDescription",
  "interview.currentQuestion", "interview.conversationHistory",
  "interview.language", "interview.knowledgeBase",
];

function blankProfile(): SaveInterviewProfile {
  return { title: "", role: "", company: "", companyContext: "", jobDescription: "", resume: "", instructions: "" };
}

function profileRequest(profile: InterviewProfile): SaveInterviewProfile {
  return {
    id: profile.id, title: profile.title, role: profile.role, company: profile.company,
    companyContext: profile.companyContext, jobDescription: profile.jobDescription,
    resume: profile.resume, instructions: profile.instructions,
  };
}

function documentRequest(document: KnowledgeDocument): SaveKnowledgeDocument {
  return { id: document.id, title: document.title, folder: document.folder, enabled: document.enabled, text: document.text };
}

function mergeNewest<T extends { id: string; updatedAt: string }>(saved: T[], recent: T[]): T[] {
  const merged = new Map(saved.map((item) => [item.id, item]));
  for (const item of recent) {
    const previous = merged.get(item.id);
    if (!previous || item.updatedAt >= previous.updatedAt) merged.set(item.id, item);
  }
  return Array.from(merged.values());
}

function reasoningFor(model: ProviderModelInfo | undefined, previous = ""): string {
  if (!model?.supportsReasoning) return "";
  return model.reasoningLevels.includes(previous) ? previous : model.reasoningLevels[0] ?? "";
}

function firstModel(providers: ProviderInfo[]): ModelChoice {
  const available = providers.filter((provider) => provider.enabled && provider.models.some((model) => model.enabled));
  const provider = available.find((item) => item.configured) ?? available[0];
  const model = provider?.models.find((item) => item.enabled);
  return { providerId: provider?.id ?? "", modelId: model?.id ?? "", reasoning: reasoningFor(model) };
}

function reasoningLabel(value: string, txt: Text): string {
  const labels: Record<string, [string, string]> = {
    none: ["关闭推理", "No reasoning"], minimal: ["最少", "Minimal"], low: ["低", "Low"],
    medium: ["中", "Medium"], high: ["高", "High"], xhigh: ["很高", "Extra high"],
    max: ["最高", "Maximum"], ultra: ["极致", "Ultra"],
  };
  const label = labels[value];
  return label ? txt(...label) : value;
}

function Field({ label, hint, children, className = "" }: {
  label: string; hint?: string; children: ReactNode; className?: string;
}) {
  return <label className={`ivs-field ${className}`}><span>{label}</span>{children}{hint && <small>{hint}</small>}</label>;
}

function Toggle({ checked, onChange, label, hint, disabled = false }: {
  checked: boolean; onChange: (value: boolean) => void; label: string; hint?: string; disabled?: boolean;
}) {
  return <label className={`ivs-toggle-row${disabled ? " is-disabled" : ""}`}>
    <span><strong>{label}</strong>{hint && <small>{hint}</small>}</span>
    <input type="checkbox" role="switch" checked={checked} onChange={(event) => onChange(event.target.checked)} disabled={disabled} />
    <span className="ivs-toggle" aria-hidden="true"><span /></span>
  </label>;
}

export function InterviewSetup({ workspace, providers, initialMode = "copilot", onStart, onRefresh, onNotice, onError, busy }: InterviewSetupProps) {
  const { locale } = useUiPreferences();
  const txt: Text = (zh, en) => locale === "zh" ? zh : en;
  const id = useId();
  const [mode, setMode] = useState<InterviewConfig["mode"]>(initialMode);
  const [recentProfiles, setRecentProfiles] = useState<InterviewProfile[]>([]);
  const [recentDocuments, setRecentDocuments] = useState<KnowledgeDocument[]>([]);
  const profiles = useMemo(() => mergeNewest(workspace.profiles, recentProfiles), [workspace.profiles, recentProfiles]);
  const documents = useMemo(() => mergeNewest(workspace.documents, recentDocuments), [workspace.documents, recentDocuments]);
  const [selectedProfileId, setSelectedProfileId] = useState(workspace.profiles[0]?.id ?? "");
  const [profileEditorOpen, setProfileEditorOpen] = useState(workspace.profiles.length === 0);
  const [profileDraft, setProfileDraft] = useState<SaveInterviewProfile>(() => workspace.profiles[0] ? profileRequest(workspace.profiles[0]) : blankProfile());
  const [profileBaseline, setProfileBaseline] = useState(profileDraft);
  const [documentDraft, setDocumentDraft] = useState<SaveKnowledgeDocument | null>(null);
  const [documentBaseline, setDocumentBaseline] = useState<SaveKnowledgeDocument | null>(null);
  const [previewId, setPreviewId] = useState<string | null>(null);
  const [documentSearch, setDocumentSearch] = useState("");
  const [documentFilter, setDocumentFilter] = useState("all");
  const [importFolder, setImportFolder] = useState("default");
  const [pending, setPending] = useState<string | null>(null);
  const [modelChoice, setModelChoice] = useState<ModelChoice>(() => firstModel(providers));
  const [domain, setDomain] = useState("general");
  const [customDomain, setCustomDomain] = useState("");
  const [language, setLanguage] = useState(locale === "zh" ? "zh-CN" : "en-US");
  const [responseMode, setResponseMode] = useState<"manual" | "auto" | "smart">("auto");
  const autoAnswer = responseMode !== "manual";
  const [manualLookback, setManualLookback] = useState<"short" | "default" | "long">("default");
  const [smartWaitMs, setSmartWaitMs] = useState(6000);
  const [questionBank, setQuestionBank] = useState("adaptive");
  const [banks, setBanks] = useState(Object.keys(bankLabels).filter(key => key !== "adaptive"));
  const [pauseMs, setPauseMs] = useState(1200);
  const [assistance, setAssistance] = useState(false);
  const [knowledgeEnabled, setKnowledgeEnabled] = useState(false);
  const [knowledgeFolder, setKnowledgeFolder] = useState<string | null>(null);
  const [systemPrompt, setSystemPrompt] = useState("");
  const [userPrompt, setUserPrompt] = useState("");
  const [promptBeforePreset, setPromptBeforePreset] = useState<{ systemPrompt: string; userPrompt: string } | null>(null);
  const [promptTarget, setPromptTarget] = useState<"system" | "user">("system");
  const [profileResourceOpen, setProfileResourceOpen] = useState(workspace.profiles.length === 0);
  const [knowledgeResourceOpen, setKnowledgeResourceOpen] = useState(workspace.documents.length === 0);
  const [playgroundOpen, setPlaygroundOpen] = useState(false);
  const profileDetailsRef = useRef<HTMLDetailsElement>(null);
  const knowledgeDetailsRef = useRef<HTMLDetailsElement>(null);
  const playgroundDetailsRef = useRef<HTMLDetailsElement>(null);
  const availableProviders = useMemo(() => providers.filter((provider) => provider.enabled && provider.models.some((model) => model.enabled)), [providers]);
  const provider = availableProviders.find((item) => item.id === modelChoice.providerId);
  const models = provider?.models.filter((model) => model.enabled) ?? [];
  const model = models.find((item) => item.id === modelChoice.modelId);
  const selectedProfile = profiles.find((item) => item.id === selectedProfileId);
  const folders = useMemo(() => Array.from(new Set(documents.map((document) => document.folder))).sort((a, b) => a.localeCompare(b)), [documents]);
  const includedDocuments = documents.filter((document) => document.enabled && (!knowledgeFolder || document.folder === knowledgeFolder));
  const profileDirty = JSON.stringify(profileDraft) !== JSON.stringify(profileBaseline);
  const documentDirty = JSON.stringify(documentDraft) !== JSON.stringify(documentBaseline);
  const locked = busy || pending !== null;
  const filteredDocuments = documents.filter((document) => {
    const search = documentSearch.trim().toLocaleLowerCase();
    const matchesFolder = documentFilter === "all" || (documentFilter === "enabled" ? document.enabled : document.folder === documentFilter.slice(7));
    return matchesFolder &&
      (!search || `${document.title} ${document.folder} ${document.sourceName ?? ""} ${document.text}`.toLocaleLowerCase().includes(search));
  });
  const number = (value: number) => value.toLocaleString(locale === "zh" ? "zh-CN" : "en-US");
  const folderLabel = (folder: string) => folder === "default" || !folder ? txt("默认分组", "Default folder") : folder;
  const presetApplied = systemPrompt === intentFirstAnswerPreset.systemPrompt && userPrompt === intentFirstAnswerPreset.userPrompt;

  function applyAnswerPreset() {
    setPromptBeforePreset({ systemPrompt, userPrompt });
    setSystemPrompt(intentFirstAnswerPreset.systemPrompt);
    setUserPrompt(intentFirstAnswerPreset.userPrompt);
    setPromptTarget("system");
  }

  function restorePromptsBeforePreset() {
    if (!promptBeforePreset) return;
    setSystemPrompt(promptBeforePreset.systemPrompt);
    setUserPrompt(promptBeforePreset.userPrompt);
    setPromptBeforePreset(null);
  }

  useEffect(() => { setMode(initialMode); }, [initialMode]);
  useEffect(() => {
    setModelChoice((current) => {
      const nextProvider = availableProviders.find((item) => item.id === current.providerId);
      const nextModel = nextProvider?.models.find((item) => item.enabled && item.id === current.modelId);
      if (!nextModel) return firstModel(providers);
      const reasoning = reasoningFor(nextModel, current.reasoning);
      return reasoning === current.reasoning ? current : { ...current, reasoning };
    });
  }, [availableProviders, providers]);
  useEffect(() => {
    if (!selectedProfileId && !profileEditorOpen && profiles[0]) setSelectedProfileId(profiles[0].id);
  }, [profiles, selectedProfileId, profileEditorOpen]);

  async function perform(key: string, action: () => Promise<void>) {
    if (locked) return;
    setPending(key);
    try { await action(); } catch (error) { onError(error); } finally { setPending(null); }
  }

  function revealSection(ref: { current: HTMLDetailsElement | null }, setOpen: (open: boolean) => void, focusSelector = "summary") {
    setOpen(true);
    requestAnimationFrame(() => {
      const section = ref.current;
      section?.querySelector<HTMLElement>(focusSelector)?.focus({ preventScroll: true });
      section?.scrollIntoView({ behavior: "smooth", block: "start" });
    });
  }

  function editProfile(profile?: InterviewProfile) {
    const value = profile ? profileRequest(profile) : blankProfile();
    setProfileDraft(value); setProfileBaseline(value); setProfileEditorOpen(true);
    revealSection(profileDetailsRef, setProfileResourceOpen, ".ivs-editor input");
  }

  function cancelProfile() {
    const value = selectedProfile ? profileRequest(selectedProfile) : blankProfile();
    setProfileDraft(value); setProfileBaseline(value); setProfileEditorOpen(false);
  }

  async function saveProfile(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    await perform("profile", async () => {
      const saved = await interviewApi.saveProfile(profileDraft);
      setRecentProfiles((current) => mergeNewest(current, [saved]));
      setSelectedProfileId(saved.id);
      const value = profileRequest(saved);
      setProfileDraft(value); setProfileBaseline(value); setProfileEditorOpen(false);
      onNotice(txt("面试档案已保存。新会话将使用这份资料的快照。", "Interview profile saved. New sessions will use a snapshot of this profile."));
      await onRefresh();
    });
  }

  async function importCv() {
    await perform("cv", async () => {
      const value = await interviewApi.profileFromCv();
      setProfileDraft({ ...value, id: undefined });
      setProfileBaseline(blankProfile()); setProfileEditorOpen(true);
      revealSection(profileDetailsRef, setProfileResourceOpen, ".ivs-editor input");
      onNotice(txt("已读取本机 CV，检查内容并保存后即可使用。", "Your local CV is ready to review. Save the profile before starting."));
    });
  }

  async function importFiles() {
    await perform("import", async () => {
      const selected = await openDialog({
        multiple: true, directory: false,
        filters: [{ name: txt("面试资料", "Interview materials"), extensions: ["pdf", "docx", "pptx", "xlsx", "txt", "md", "markdown", "csv"] }],
      });
      if (!selected) return;
      const paths = Array.isArray(selected) ? selected : [selected];
      let imported = 0;
      for (const path of paths) {
        try {
          const saved = await interviewApi.importDocument(path, importFolder.trim() || "default");
          setRecentDocuments((current) => mergeNewest(current, [saved])); imported += 1;
        } catch (error) { onError(error); }
      }
      if (imported > 0) {
        onNotice(txt(`已导入 ${imported} 份资料，可展开检查识别后的正文。`, `Imported ${imported} document${imported === 1 ? "" : "s"}. Open a preview to check the extracted text.`));
        await onRefresh();
      }
    });
  }

  function editDocument(document?: KnowledgeDocument) {
    const value: SaveKnowledgeDocument = document ? documentRequest(document) : { title: "", folder: importFolder.trim() || "default", enabled: true, text: "" };
    setDocumentDraft(value); setDocumentBaseline(value);
  }

  async function saveDocument(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!documentDraft) return;
    const request = documentDraft;
    await perform("document", async () => {
      const saved = await interviewApi.saveDocument({ ...request, folder: request.folder.trim() || "default" });
      setRecentDocuments((current) => mergeNewest(current, [saved]));
      setDocumentDraft(null); setDocumentBaseline(null); setPreviewId(saved.id);
      onNotice(txt("知识库资料已保存，之后的新会话可使用更新后的内容。", "Knowledge document saved. New sessions can use the updated content."));
      await onRefresh();
    });
  }

  async function toggleDocument(document: KnowledgeDocument) {
    await perform(`toggle:${document.id}`, async () => {
      const saved = await interviewApi.saveDocument({ ...documentRequest(document), enabled: !document.enabled });
      setRecentDocuments((current) => mergeNewest(current, [saved]));
      await onRefresh();
    });
  }

  let startHint = "";
  if (profileEditorOpen) startHint = txt("先保存档案，或取消编辑以使用已保存的版本。", "Save your profile, or cancel editing to use the saved version.");
  else if (!selectedProfile) startHint = txt("先选择或创建一份面试档案。", "Choose or create an interview profile first.");
  else if (!provider || !model) startHint = txt("请先在设置中连接模型服务并启用至少一个模型。", "Connect a model service and enable a model in Settings first.");
  else if (!provider.configured) startHint = txt("此模型服务尚未连接，请先在设置中完成连接。", "This model service is not connected. Finish connecting it in Settings first.");
  else if (domain === "custom" && !customDomain.trim()) startHint = txt("填写这场面试的自定义领域。", "Enter a custom domain for this interview.");
  else if (knowledgeEnabled && documentDraft && documentDirty) startHint = txt("知识库还有未保存的修改，请保存或取消编辑。", "Save or cancel your knowledge document edits before starting.");
  else if (knowledgeEnabled && includedDocuments.length === 0) startHint = txt("选中的知识库范围没有启用的资料，请添加资料或关闭知识库。", "This knowledge scope has no enabled documents. Add documents or turn knowledge off.");
  const profileNeedsAttention = profileEditorOpen || !selectedProfile;
  const knowledgeNeedsAttention = knowledgeEnabled && Boolean((documentDraft && documentDirty) || includedDocuments.length === 0);

  const currentConfig: InterviewConfig | null = selectedProfile && provider && model ? {
      profileId: selectedProfile.id, mode, language, domain: domain === "custom" ? customDomain.trim() : domain,
      providerId: provider.id, model: model.slug || model.id, reasoning: reasoningFor(model, modelChoice.reasoning),
      knowledgeEnabled, knowledgeFolder: knowledgeEnabled ? knowledgeFolder : null,
      autoAnswer, pauseMs, assistance: mode === "mock" && assistance, systemPrompt, userPrompt, responseMode, manualLookback, smartWaitMs, questionBank,
    } : null;

  async function start() {
    if (startHint || !currentConfig) return;
    await perform("start", () => onStart(currentConfig));
  }

  function insertVariable(variable: string) {
    const current = promptTarget === "system" ? systemPrompt : userPrompt;
    const next = `${current}${current && !current.endsWith("\n") ? "\n" : ""}{{${variable}}}`;
    if (next.length > 12000) {
      onNotice(txt("提示词已接近 12,000 字符上限，请先缩短内容。", "This prompt is near the 12,000-character limit. Shorten it before inserting another variable."));
      return;
    }
    if (promptTarget === "system") setSystemPrompt(next); else setUserPrompt(next);
  }

  return <div className="interview-setup">
    <section className="ivs-intro" aria-labelledby={`${id}-intro`}>
      <div className="ivs-intro-copy"><span className="ivs-eyebrow">01 / INTERVIEW MODE</span><h2 id={`${id}-intro`}>{txt("这次怎么练？", "How would you like to practice?")}</h2></div>
      <div className="ivs-modes" role="group" aria-label={txt("面试模式", "Interview mode")}>
        <button type="button" aria-pressed={mode === "copilot"} className={mode === "copilot" ? "is-selected" : ""} onClick={() => setMode("copilot")} disabled={locked}><Radio size={20} /><span><strong>Copilot</strong><small>{txt("现场回答辅助", "Live answer assistance")}</small></span>{mode === "copilot" && <Check size={15} className="ivs-mode-check" />}</button>
        <button type="button" aria-pressed={mode === "mock"} className={mode === "mock" ? "is-selected" : ""} onClick={() => setMode("mock")} disabled={locked}><Sparkles size={20} /><span><strong>AI Mock</strong><small>{txt("逐题模拟练习", "Practice one question at a time")}</small></span>{mode === "mock" && <Check size={15} className="ivs-mode-check" />}</button>
      </div>
    </section>

    <div className="ivs-columns">
      <aside className="ivs-launch-column">
        <section className="ivs-card ivs-launch" aria-labelledby={`${id}-launch-heading`}>
          <header className="ivs-launch-heading"><span className="ivs-eyebrow">02 / SESSION SETUP</span><h3 id={`${id}-launch-heading`}>{txt("开始一场面试", "Start an interview")}</h3></header>
          <div className="ivs-profile-picker">
            <Field label={txt("本次使用的档案", "Profile for this session")}><select value={selectedProfileId} onChange={(event) => setSelectedProfileId(event.target.value)} disabled={locked || profileEditorOpen}>
              {!selectedProfileId && <option value="">{txt("请选择已保存的档案", "Choose a saved profile")}</option>}
              {profiles.map((profile) => <option value={profile.id} key={profile.id}>{profile.title}</option>)}
            </select></Field>
            <div className="ivs-actions"><button type="button" className="ivs-button" onClick={() => editProfile(selectedProfile)} disabled={locked || profileEditorOpen || !selectedProfile}><PenLine size={14} />{txt("编辑", "Edit")}</button><button type="button" className="ivs-button" onClick={() => editProfile()} disabled={locked || profileEditorOpen}><Plus size={14} />{txt("新建", "New")}</button></div>
          </div>
          <div className="ivs-launch-fields"><Field label={txt("面试领域", "Interview domain")}><select value={domain} onChange={(event) => setDomain(event.target.value)} disabled={locked}>{domains.map(([value, zh, en]) => <option value={value} key={value}>{txt(zh, en)}</option>)}</select></Field>{domain === "custom" && <Field label={txt("自定义领域 / 角色", "Custom domain / role")}><input value={customDomain} onChange={(event) => setCustomDomain(event.target.value)} placeholder={txt("例如：计算生物学博士后", "e.g. Computational biology postdoc")} maxLength={500} disabled={locked} /></Field>}<Field label={txt("回答语言", "Answer language")}><select value={language} onChange={(event) => setLanguage(event.target.value)} disabled={locked}>{languages.map(([value, zh, en]) => <option value={value} key={value}>{txt(zh, en)}</option>)}</select></Field></div>
          <div className="ivs-model-block"><div className="ivs-subheading"><Cpu size={14} /><span>{txt("使用的模型", "Model connection")}</span></div>{availableProviders.length > 0 ? <><Field label={txt("模型服务", "Provider")}><select value={modelChoice.providerId} onChange={(event) => { const nextProvider = availableProviders.find((item) => item.id === event.target.value); const nextModel = nextProvider?.models.find((item) => item.enabled); setModelChoice({ providerId: event.target.value, modelId: nextModel?.id ?? "", reasoning: reasoningFor(nextModel) }); }} disabled={locked}>{availableProviders.map((item) => <option value={item.id} key={item.id}>{item.displayName}{item.configured ? "" : txt(" · 未连接", " · Not connected")}</option>)}</select></Field><Field label={txt("模型", "Model")}><select value={modelChoice.modelId} onChange={(event) => { const next = models.find((item) => item.id === event.target.value); setModelChoice({ ...modelChoice, modelId: event.target.value, reasoning: reasoningFor(next, modelChoice.reasoning) }); }} disabled={locked}>{models.map((item) => <option value={item.id} key={item.id}>{item.displayName}</option>)}</select></Field>{model?.supportsReasoning && model.reasoningLevels.length > 0 && <Field label={txt("推理强度", "Reasoning effort")}><select value={modelChoice.reasoning} onChange={(event) => setModelChoice({ ...modelChoice, reasoning: event.target.value })} disabled={locked}>{model.reasoningLevels.map((level) => <option value={level} key={level}>{reasoningLabel(level, txt)}</option>)}</select></Field>}{model && <small className="ivs-model-capability"><Image size={13} />{model.supportsVision ? txt("此模型支持截图与文字问题。", "This model supports screenshots and text.") : txt("此模型接受文字问题。截图需选择视觉模型。", "This model accepts text. Choose a vision model for screenshots.")}</small>}</> : <div className="ivs-model-empty"><Cpu size={22} /><p>{txt("还没有启用的模型。请到设置连接 ChatGPT 或兼容服务，再回来开始面试。", "No model is enabled yet. Connect ChatGPT or a compatible service in Settings to start an interview.")}</p></div>}</div>
          <div className="ivs-session-knowledge"><div className="ivs-subheading"><BookOpen size={14} /><span>{txt("本场知识库", "Knowledge for this session")}</span></div><Field label={txt("资料范围", "Reference scope")}><select value={knowledgeEnabled ? knowledgeFolder === null ? "all" : `folder:${knowledgeFolder}` : "off"} onChange={(event) => { const value = event.target.value; setKnowledgeEnabled(value !== "off"); setKnowledgeFolder(value.startsWith("folder:") ? value.slice(7) : null); }} disabled={locked}><option value="off">{txt("关闭知识库", "Knowledge off")}</option><option value="all">{txt("全部已启用资料", "All enabled documents")}</option>{folders.map((folder) => <option value={`folder:${folder}`} key={folder}>{folderLabel(folder)}</option>)}</select></Field><p className={`ivs-scope-note${knowledgeEnabled ? "" : " is-off"}`}>{knowledgeEnabled ? txt(`本场将纳入 ${includedDocuments.length} 份已启用资料。回答会显示用到的参考片段。`, `${includedDocuments.length} enabled document${includedDocuments.length === 1 ? "" : "s"} will be included. Answers show the reference passages they use.`) : txt("知识库未启用；回答仍会参考档案与对话。", "Knowledge is off; answers can still use your profile and conversation.")}</p></div>
          <details className="ivs-options"><summary><Settings2 size={16} /><span>{txt("更多会话设置", "More session settings")}</span><small>{mode === "mock" && !assistance ? txt("独立模拟练习", "Independent mock practice") : responseMode.toUpperCase()}</small><ChevronRight size={15} /></summary>
          {mode === "mock" && <Field label={txt("练习题库", "Practice question bank")}><select value={questionBank} disabled={locked} onChange={event => setQuestionBank(event.target.value)}><option value="adaptive">{bankLabel("adaptive",txt)}</option>{banks.map(bank=><option key={bank} value={bank}>{bankLabel(bank,txt)}</option>)}</select></Field>}
          <div className="ivs-response-block">{mode === "mock" && <Toggle checked={assistance} onChange={setAssistance} label={txt("开启回答辅助", "Enable answer assistance")} hint={txt("模拟面试时也显示候选人回答参考。关闭后专注独立作答。", "Show suggested candidate answers during practice. Turn off to practice independently.")} disabled={locked} />}{(mode === "copilot" || assistance) && <>
            <Field label={txt("回答触发模式", "Answer trigger mode")}><select value={responseMode} onChange={event=>setResponseMode(event.target.value as typeof responseMode)} disabled={locked}><option value="manual">Manual · {txt("手动触发", "Manual trigger")}</option><option value="auto">Auto · {txt("停顿后回答", "Answer after pause")}</option><option value="smart">Smart · {txt("完整问题才回答", "Complete questions only")}</option></select></Field>
            <p className="ivs-card-copy">{responseMode === "smart" ? txt("先判断问题是否完整：残句等待、闲聊跳过。Smart 会额外使用所选模型进行判断。", "Checks completeness first: waits for fragments and skips small talk. Smart uses an additional model call for classification.") : responseMode === "manual" ? txt("持续转写，通过按钮或全局快捷键回答最近的问题。", "Keep transcribing and answer recent questions with a button or global shortcut.") : txt("面试官停顿后，根据最近转录自动生成回答。", "Generate an answer from recent transcription after the interviewer pauses.")}</p>
            {autoAnswer && <label className="ivs-pause"><span>{txt("等待停顿", "Pause before answering")}<strong>{(pauseMs / 1000).toFixed(1)} {txt("秒", "sec")}</strong></span><input type="range" min={300} max={8000} step={100} value={pauseMs} onChange={(event) => setPauseMs(Number(event.target.value))} aria-label={txt("自动回答等待停顿（毫秒）", "Auto-answer pause in milliseconds")} disabled={locked} /></label>}
            {responseMode === "smart" && <Field label={txt("残句等待时间", "Continuation wait")}><select value={smartWaitMs} onChange={e=>setSmartWaitMs(Number(e.target.value))} disabled={locked}>{[3000,6000,10000,15000,20000].map(ms=><option value={ms} key={ms}>{ms/1000}s</option>)}</select></Field>}
            {responseMode === "manual" && <Field label={txt("手动回看范围", "Manual lookback")}><select value={manualLookback} onChange={e=>setManualLookback(e.target.value as typeof manualLookback)} disabled={locked}><option value="short">{txt("短 · 8秒 / 1段", "Short · 8s / 1 fragment")}</option><option value="default">{txt("默认 · 12秒 / 2段", "Default · 12s / 2 fragments")}</option><option value="long">{txt("长 · 20秒 / 3段", "Long · 20s / 3 fragments")}</option></select></Field>}
          </>}</div>
          </details>
          <div className="ivs-primary-actions">
          <button type="button" className="ivs-start" disabled={locked || Boolean(startHint)} onClick={() => void start()}>{pending === "start" || busy ? <Loader2 size={17} className="ivs-spin" /> : mode === "copilot" ? <Radio size={17} /> : <Sparkles size={17} />}<span>{txt(mode === "copilot" ? "开始 Copilot 会话" : "开始模拟面试", mode === "copilot" ? "Start Copilot session" : "Start mock interview")}</span><ArrowRight size={17} /></button>
          <button type="button" className="ivs-playground-jump" onClick={() => revealSection(playgroundDetailsRef, setPlaygroundOpen)}><FlaskConical size={15} />{txt("先调试模型与回答", "Test the model and answer first")}</button>
          </div>
          <p className={`ivs-start-hint${startHint ? " needs-action" : ""}`} aria-live="polite">{startHint || txt("创建会话后，再选择音频来源或手动输入问题。", "After starting, choose an audio source or enter a question manually.")}</p>
          {startHint && (profileNeedsAttention || knowledgeNeedsAttention) && <button type="button" className="ivs-fix-link" onClick={() => { if (profileNeedsAttention) revealSection(profileDetailsRef, setProfileResourceOpen, profileEditorOpen ? ".ivs-editor input" : "summary"); else revealSection(knowledgeDetailsRef, setKnowledgeResourceOpen); }}>{profileNeedsAttention ? txt("打开面试档案", "Open interview profile") : txt("管理知识库资料", "Manage knowledge documents")}<ArrowRight size={14} /></button>}
        </section>
        <div className="ivs-session-footnote"><FileText size={16} /><p>{txt("档案、选中的资料与本场对话会保存为会话记录。生成回答时，相关内容会发给你选择的模型服务。", "Your profile, selected references, and conversation are saved with the session. Relevant content is sent to your selected model service when generating answers.")}</p></div>
      </aside>

      <div className="ivs-main">
        <div className="ivs-resources-heading"><div><span className="ivs-eyebrow">PREPARE WHEN NEEDED</span><h3>{txt("资料与练习", "Materials and practice")}</h3></div></div>
        <details className="ivs-card ivs-resource-card" ref={profileDetailsRef} open={profileResourceOpen} onToggle={(event) => setProfileResourceOpen(event.currentTarget.open)} aria-labelledby={`${id}-profile-heading`}>
          <summary className="ivs-card-heading"><div className="ivs-heading-icon"><UserRound size={19} /></div><div><span className="ivs-eyebrow">YOUR CONTEXT</span><h3 id={`${id}-profile-heading`}>{txt("面试档案", "Interview profile")}</h3><small className="ivs-resource-meta">{selectedProfile?.title || txt("先创建一份档案", "Create a profile to begin")}</small></div><span className={`ivs-badge${profileEditorOpen ? " is-amber" : ""}`}>{profileEditorOpen ? txt(profileDirty ? "有未保存的修改" : "正在编辑", profileDirty ? "Unsaved changes" : "Editing") : txt(`${profiles.length} 份档案`, `${profiles.length} profile${profiles.length === 1 ? "" : "s"}`)}</span><ChevronRight className="ivs-resource-chevron" size={17} /></summary>
          <div className="ivs-resource-body">
          {!profileEditorOpen && selectedProfile && <div className="ivs-profile-summary"><div><span>{txt("目标职位", "Target role")}</span><strong>{selectedProfile.role || txt("尚未填写职位", "No role added yet")}</strong>{selectedProfile.company && <small>{selectedProfile.company}</small>}</div><div className="ivs-profile-facts"><span className={selectedProfile.resume.trim() ? "is-complete" : ""}><Check size={12} />{txt("简历", "Resume")}</span><span className={selectedProfile.jobDescription.trim() ? "is-complete" : ""}><Check size={12} />{txt("职位描述", "Job description")}</span><span className={selectedProfile.companyContext.trim() ? "is-complete" : ""}><Check size={12} />{txt("公司背景", "Company context")}</span></div></div>}
          <div className="ivs-cv-import"><FileText size={17} /><span>{txt("已有 CareerOS 简历？可以直接读入一份草稿。", "Already have a CV in CareerOS? Bring it into a new draft.")}</span><button type="button" className="ivs-link-button" onClick={() => void importCv()} disabled={locked || (profileEditorOpen && profileDirty)}>{pending === "cv" ? <Loader2 size={14} className="ivs-spin" /> : <Upload size={14} />}{txt("从本机 CV 导入", "Import local CV")}</button></div>
          {profileEditorOpen && <form className="ivs-editor" onSubmit={(event) => void saveProfile(event)}>
            <div className="ivs-editor-heading"><strong>{profileDraft.id ? txt("编辑档案", "Edit profile") : txt("新建面试档案", "New interview profile")}</strong><small>{txt("保存后才能开始会话", "Save before starting a session")}</small></div>
            <div className="ivs-fields-grid"><Field label={txt("档案名称", "Profile name")} className="ivs-span-2"><input value={profileDraft.title} onChange={(event) => setProfileDraft({ ...profileDraft, title: event.target.value })} maxLength={200} required placeholder={txt("例如：研究岗位 · 机器学习", "e.g. Research role · Machine learning")} disabled={locked} /></Field><Field label={txt("目标职位", "Target role")}><input value={profileDraft.role} onChange={(event) => setProfileDraft({ ...profileDraft, role: event.target.value })} maxLength={500} placeholder={txt("职位或研究方向", "Position or research area")} disabled={locked} /></Field><Field label={txt("公司 / 机构", "Company / institution")}><input value={profileDraft.company} onChange={(event) => setProfileDraft({ ...profileDraft, company: event.target.value })} maxLength={500} disabled={locked} /></Field><Field label={txt("简历正文", "Resume content")} className="ivs-span-2" hint={txt("保留能支持回答的项目、职责与成果。", "Keep the projects, responsibilities, and outcomes you want answers to draw on.")}><textarea value={profileDraft.resume} onChange={(event) => setProfileDraft({ ...profileDraft, resume: event.target.value })} maxLength={30000} rows={8} disabled={locked} /></Field><Field label={txt("职位描述 / JD", "Job description")} className="ivs-span-2"><textarea value={profileDraft.jobDescription} onChange={(event) => setProfileDraft({ ...profileDraft, jobDescription: event.target.value })} maxLength={20000} rows={5} disabled={locked} /></Field><Field label={txt("公司背景", "Company context")}><textarea value={profileDraft.companyContext} onChange={(event) => setProfileDraft({ ...profileDraft, companyContext: event.target.value })} maxLength={12000} rows={5} disabled={locked} /></Field><Field label={txt("回答偏好", "Answer preferences")}><textarea value={profileDraft.instructions} onChange={(event) => setProfileDraft({ ...profileDraft, instructions: event.target.value })} maxLength={8000} rows={5} placeholder={txt("例如：先说结论，再结合研究项目说明；使用自然口语。", "e.g. Lead with the conclusion, then explain with a research example. Keep it conversational.")} disabled={locked} /></Field></div>
            <footer className="ivs-editor-footer"><span>{txt("修改会保存到档案；已开始的会话保留原有快照。", "Edits update this profile. Existing sessions keep their original snapshot.")}</span><button type="button" className="ivs-button" onClick={cancelProfile} disabled={locked}>{txt("取消编辑", "Cancel editing")}</button><button type="submit" className="ivs-button is-primary" disabled={locked || !profileDraft.title.trim()}>{pending === "profile" ? <Loader2 size={15} className="ivs-spin" /> : <Save size={15} />}{txt("保存档案", "Save profile")}</button></footer>
          </form>}
          </div>
        </details>

        <details className="ivs-card ivs-resource-card" ref={knowledgeDetailsRef} open={knowledgeResourceOpen} onToggle={(event) => setKnowledgeResourceOpen(event.currentTarget.open)} aria-labelledby={`${id}-knowledge-heading`}>
          <summary className="ivs-card-heading"><div className="ivs-heading-icon"><BookOpen size={19} /></div><div><span className="ivs-eyebrow">REFERENCE LIBRARY</span><h3 id={`${id}-knowledge-heading`}>{txt("知识库", "Knowledge library")}</h3><small className="ivs-resource-meta">{txt(`${folders.length} 个分组 · ${documents.length} 份资料`, `${folders.length} folders · ${documents.length} documents`)}</small></div><span className={`ivs-badge${documentDraft && documentDirty ? " is-amber" : ""}`}>{documentDraft && documentDirty ? txt("有未保存的修改", "Unsaved changes") : txt(`${documents.filter((document) => document.enabled).length} 份已启用`, `${documents.filter((document) => document.enabled).length} enabled`)}</span><ChevronRight className="ivs-resource-chevron" size={17} /></summary>
          <div className="ivs-resource-body">
          <p className="ivs-card-copy">{txt("导入项目资料、公司研究或准备好的回答。可检查提取正文，并按职位分组。", "Add project notes, company research, or prepared answers. Review the extracted text and group materials by role.")}</p>
          <div className="ivs-library-toolbar"><Field label={txt("导入到分组", "Import into folder")}><input list={`${id}-folders`} value={importFolder} onChange={(event) => setImportFolder(event.target.value)} maxLength={200} disabled={locked} /></Field><button type="button" className="ivs-button" onClick={() => void importFiles()} disabled={locked || documentDraft !== null}>{pending === "import" ? <Loader2 size={15} className="ivs-spin" /> : <Upload size={15} />}{txt("导入文件", "Import files")}</button><button type="button" className="ivs-button" onClick={() => editDocument()} disabled={locked || documentDraft !== null}><FilePlus2 size={15} />{txt("写一份笔记", "Write a note")}</button></div>
          <datalist id={`${id}-folders`}>{folders.map((folder) => <option value={folder} key={folder} />)}</datalist>
          <SemanticControls revision={documents.map(document => `${document.id}:${document.updatedAt}`).join("|")} onError={onError} text={txt} />
          <small className="ivs-format-note">PDF · DOCX · PPTX · XLSX · TXT · Markdown · CSV{txt("；扫描文件需先识别为文字。", ". Scanned files need text recognition first.")}</small>
          {documentDraft && <form className="ivs-editor ivs-document-editor" onSubmit={(event) => void saveDocument(event)}>
            <div className="ivs-editor-heading"><strong>{documentDraft.id ? txt("编辑知识资料", "Edit knowledge document") : txt("新建笔记", "New note")}</strong><span className="ivs-badge is-amber">{txt(documentDirty ? "未保存" : "正在编辑", documentDirty ? "Unsaved" : "Editing")}</span></div>
            <div className="ivs-fields-grid"><Field label={txt("资料名称", "Document title")}><input required maxLength={200} value={documentDraft.title} onChange={(event) => setDocumentDraft({ ...documentDraft, title: event.target.value })} disabled={locked} /></Field><Field label={txt("所属分组", "Folder")} hint={txt("输入新名称即可新建分组。", "Enter a new name to create a folder.")}><input list={`${id}-folders`} maxLength={200} value={documentDraft.folder} onChange={(event) => setDocumentDraft({ ...documentDraft, folder: event.target.value })} disabled={locked} /></Field><Field label={txt("资料正文", "Document text")} className="ivs-span-2" hint={txt("可以粘贴自由文本，或按情境、任务、行动、结果整理经历。", "Paste free-form notes, or structure an example as situation, task, action, and result.")}><textarea required rows={11} maxLength={1000000} value={documentDraft.text} onChange={(event) => setDocumentDraft({ ...documentDraft, text: event.target.value })} disabled={locked} /></Field></div>
            <Toggle checked={documentDraft.enabled} onChange={(enabled) => setDocumentDraft({ ...documentDraft, enabled })} label={txt("启用这份资料", "Enable this document")} hint={txt("会话开启知识库后，启用的资料才会被纳入。", "Enabled documents are included when a session uses this knowledge scope.")} disabled={locked} />
            <footer className="ivs-editor-footer"><span>{txt(`${number(documentDraft.text.length)} 字符`, `${number(documentDraft.text.length)} characters`)}</span><button type="button" className="ivs-button" onClick={() => { setDocumentDraft(null); setDocumentBaseline(null); }} disabled={locked}>{txt("取消编辑", "Cancel editing")}</button><button type="submit" className="ivs-button is-primary" disabled={locked || !documentDraft.title.trim() || !documentDraft.text.trim()}>{pending === "document" ? <Loader2 size={15} className="ivs-spin" /> : <Save size={15} />}{txt("保存资料", "Save document")}</button></footer>
          </form>}
          {documents.length > 0 ? <>
            <div className="ivs-library-filters"><label className="ivs-search"><Search size={15} /><input aria-label={txt("搜索知识库资料", "Search knowledge documents")} value={documentSearch} onChange={(event) => setDocumentSearch(event.target.value)} placeholder={txt("搜索资料名称或正文…", "Search documents or text…")} /></label><select aria-label={txt("按分组筛选资料", "Filter documents by folder")} value={documentFilter} onChange={(event) => setDocumentFilter(event.target.value)}><option value="all">{txt("全部资料", "All documents")}</option><option value="enabled">{txt("仅已启用", "Enabled only")}</option>{folders.map((folder) => <option value={`folder:${folder}`} key={folder}>{folderLabel(folder)}</option>)}</select></div>
            <div className="ivs-document-list">{filteredDocuments.length === 0 ? <p className="ivs-filter-empty">{txt("没有符合筛选条件的资料。", "No documents match your search.")}</p> : filteredDocuments.map((document) => <article className={`ivs-document${!document.enabled ? " is-inactive" : ""}`} key={document.id}>
              <div className="ivs-document-row"><div className="ivs-document-icon"><FileText size={18} /></div><button type="button" className="ivs-document-name" aria-expanded={previewId === document.id} aria-controls={`${id}-preview-${document.id}`} onClick={() => setPreviewId(previewId === document.id ? null : document.id)}><strong>{document.title}</strong><small><FolderOpen size={11} />{folderLabel(document.folder)}<span>·</span>{txt(`${number(document.text.length)} 字符`, `${number(document.text.length)} characters`)}</small></button><button type="button" className={`ivs-document-status${document.enabled ? " is-enabled" : ""}`} aria-label={txt(`${document.enabled ? "停用" : "启用"}资料：${document.title}`, `${document.enabled ? "Disable" : "Enable"} document: ${document.title}`)} aria-pressed={document.enabled} disabled={locked || documentDraft !== null} onClick={() => void toggleDocument(document)}>{pending === `toggle:${document.id}` ? <Loader2 size={12} className="ivs-spin" /> : <span />}{txt(document.enabled ? "已启用" : "已停用", document.enabled ? "Enabled" : "Disabled")}</button><button type="button" className="ivs-icon-button" aria-label={txt(`编辑资料：${document.title}`, `Edit document: ${document.title}`)} title={txt("编辑正文与分组", "Edit text and folder")} disabled={locked || documentDraft !== null} onClick={() => editDocument(document)}><PenLine size={14} /></button><button type="button" className={`ivs-icon-button ivs-preview-toggle${previewId === document.id ? " is-open" : ""}`} aria-label={txt(`预览资料：${document.title}`, `Preview document: ${document.title}`)} aria-expanded={previewId === document.id} aria-controls={`${id}-preview-${document.id}`} onClick={() => setPreviewId(previewId === document.id ? null : document.id)}><ChevronRight size={16} /></button></div>
              {previewId === document.id && <div className="ivs-document-preview" id={`${id}-preview-${document.id}`}><div><span>{txt("实际提取的正文", "Extracted document text")}</span><small>{document.sourceName || txt("手写笔记", "Written note")}</small></div><pre>{document.text}</pre><footer>{txt(`${document.chunkCount} 个本地检索片段`, `${document.chunkCount} local retrieval passages`)}</footer></div>}
            </article>)}</div>
          </> : <div className="ivs-library-empty"><div><BookOpen size={25} /></div><strong>{txt("把值得记住的细节放在这里", "Keep the details worth remembering")}</strong><p>{txt("项目背景、具体成果、技术笔记，都能成为回答的参考。", "Project context, concrete outcomes, and technical notes can all support your answers.")}</p></div>}
          </div>
        </details>

        <PracticeLibrary text={txt} onError={onError} onBanks={setBanks} />

        <details className="ivs-card ivs-prompts"><summary><span className="ivs-heading-icon"><Settings2 size={18} /></span><span><strong>{txt("自定义回答风格", "Custom answer style")}</strong><small>{txt("系统提示词与用户提示词，可留空使用默认规则", "System and user prompts; leave blank for the default behavior")}</small></span><ChevronRight size={17} className="ivs-details-chevron" /></summary><div className="ivs-prompt-body"><div className="ivs-style-preset"><div><span className="ivs-eyebrow">ANSWER STYLE PRESET</span><strong>{txt(intentFirstAnswerPreset.titleZh, intentFirstAnswerPreset.titleEn)}</strong><p>{txt(intentFirstAnswerPreset.descriptionZh, intentFirstAnswerPreset.descriptionEn)}</p></div><div className="ivs-style-preset-actions"><button type="button" className="ivs-button is-primary" disabled={locked || presetApplied} onClick={applyAnswerPreset}><Sparkles size={14} />{presetApplied ? txt("已套用", "Applied") : systemPrompt || userPrompt ? txt("替换为此预设", "Replace with preset") : txt("套用此预设", "Apply preset")}</button>{promptBeforePreset && <button type="button" className="ivs-button" disabled={locked} onClick={restorePromptsBeforePreset}>{txt("恢复套用前内容", "Restore previous text")}</button>}</div></div><p className="ivs-card-copy">{txt("档案、实际对话和相关资料会自动提供。这里补充你希望的语气、结构和回答方式。", "Your profile, actual conversation, and relevant references are supplied automatically. Add your preferred tone, structure, and response style here.")}</p><div className="ivs-fields-grid"><Field label={txt("系统提示词", "System prompt")} hint={`${number(systemPrompt.length)} / 12,000`}><textarea value={systemPrompt} onChange={(event) => setSystemPrompt(event.target.value)} onFocus={() => setPromptTarget("system")} maxLength={12000} rows={10} disabled={locked} placeholder={txt("留空使用当前面试任务的默认规则。", "Leave blank to use the default rules for the interview task.")} /></Field><Field label={txt("用户提示词", "User prompt")} hint={`${number(userPrompt.length)} / 12,000`}><textarea value={userPrompt} onChange={(event) => setUserPrompt(event.target.value)} onFocus={() => setPromptTarget("user")} maxLength={12000} rows={10} disabled={locked} placeholder={txt("例如：请用 {{interview.language}} 回答 {{interview.currentQuestion}}。", "e.g. Answer {{interview.currentQuestion}} in {{interview.language}}.")} /></Field></div><div className="ivs-variable-heading"><span>{txt("插入到", "Insert into")}</span><button type="button" className={promptTarget === "system" ? "is-selected" : ""} aria-pressed={promptTarget === "system"} onClick={() => setPromptTarget("system")}>{txt("系统提示词", "System prompt")}</button><button type="button" className={promptTarget === "user" ? "is-selected" : ""} aria-pressed={promptTarget === "user"} onClick={() => setPromptTarget("user")}>{txt("用户提示词", "User prompt")}</button></div><div className="ivs-variables">{templateVariables.map((variable) => <button type="button" key={variable} disabled={locked} onClick={() => insertVariable(variable)}><Plus size={10} />{variable}</button>)}</div></div></details>
      </div>

    </div>
    <details className="ivs-playground-shell" ref={playgroundDetailsRef} open={playgroundOpen} onToggle={(event) => setPlaygroundOpen(event.currentTarget.open)}>
      <summary><span className="ivs-heading-icon"><FlaskConical size={19} /></span><span><strong>{txt("先试一道题", "Try a question first")}</strong><small>{txt("模型调试 · 对比回答与引用，不建立会话", "Model playground · compare answers and references without starting a session")}</small></span><ChevronRight size={18} /></summary>
    <PlaygroundPanel id={`${id}-playground`} config={currentConfig} disabledReason={startHint} locked={locked} profileTitle={selectedProfile?.title ?? ""} knowledgeLabel={knowledgeEnabled ? knowledgeFolder ? folderLabel(knowledgeFolder) : txt("全部已启用资料", "All enabled documents") : txt("知识库关闭", "Knowledge off")} text={txt} />
    </details>
  </div>;
}
