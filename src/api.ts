import { invoke } from "@tauri-apps/api/core";
import type { InterviewAudioStart, InterviewAudioStatus, InterviewConfig, InterviewGenerationRequest, InterviewPlaygroundRequest, InterviewPlaygroundResult, InterviewSession, InterviewWorkspace, KnowledgeDocument, SaveInterviewProfile, SaveKnowledgeDocument, InterviewProfile, TranscriptItem } from "./interview/types";
import type { InterviewDesktop, InterviewScreenshot, DeliverySettings, PracticeQuestion, CodingWorkspace, SemanticStatus } from "./interview/types";
import type {
  DashboardData,
  DiscoveredOpportunityPage,
  CvGenerationResult,
  CoverLetterGenerationResult,
  CareerSystem,
  OpportunityCategory,
  ApplicationFilter,
  CvCustomizationSettings,
  EnqueueRequest,
  RetryJobRequest,
  JobGroups,
  GmailDraftInfo,
  GmailOAuthStart,
  GmailStatus,
  InboundReplyRequest,
  ManualRevisionRequest,
  MigrationReport,
  OnboardingProfile,
  InternshipProfile,
  ProviderInfo,
  ProviderConnectionRequest,
  TargetCard,
  TargetDetail,
  TaskModelDefault,
  ReplyItem,
  RevisionResult,
} from "./types";

export const api = {
  jobEvents: (jobId: string) => invoke<import("./types").JobEvent[]>("get_job_events", { jobId }),
  migration: () => invoke<MigrationReport>("get_migration_report"),
  discoveredOpportunities: (search = "", offset = 0, limit = 10, pendingOnly = true, category?: OpportunityCategory, shelvedOnly = false) =>
    invoke<DiscoveredOpportunityPage>("get_discovered_opportunities", { search: search || null, offset, limit, pendingOnly, category: category ?? null, shelvedOnly }),
  setOpportunityShelved: (opportunityId: string, shelved: boolean) => invoke<void>("set_opportunity_shelved", { opportunityId, shelved }),
  dashboard: (careerTrack: CareerSystem) => invoke<DashboardData>("get_dashboard", { careerTrack }),
  targets: (careerTrack: CareerSystem, status: ApplicationFilter, search = "", offset = 0, limit = 20, category?: OpportunityCategory) =>
    invoke<TargetCard[]>("get_contact_targets", {
      careerTrack,
      category: careerTrack === "postdoc" ? category ?? null : null,
      status: careerTrack === "postdoc" ? status : null,
      submissionStatus: careerTrack === "internship" && ["not_set", "portal_pending", "submitted", "not_required"].includes(status) ? status : null,
      verificationStatus: careerTrack === "internship"
        ? status === "unverified" ? "unverified" : status === "all" ? null : "verified"
        : null,
      search: search || null,
      offset,
      limit,
    }),
  target: (targetId: string) =>
    invoke<TargetDetail>("get_contact_target", { targetId }),
  setStatus: (targetId: string, status: string) =>
    invoke<void>("set_contact_status", { targetId, status }),
  setSubmissionStatus: (targetId: string, status: string) =>
    invoke<void>("set_submission_status", { targetId, status }),
  readMaterial: (artifactPath: string) =>
    invoke<string>("read_material_text", { artifactPath }),
  pdfPreview: (artifactPath: string) =>
    invoke<string>("read_pdf_preview", { artifactPath }),
  saveManualMaterial: (request: ManualRevisionRequest) =>
    invoke<RevisionResult>("save_manual_material", { request }),
  saveInboundReply: (request: InboundReplyRequest) =>
    invoke<ReplyItem>("save_inbound_reply", { request }),
  generateTypstCv: (targetId: string) =>
    invoke<CvGenerationResult>("generate_typst_cv", { targetId }),
  generateCoverLetter: (targetId: string) =>
    invoke<CoverLetterGenerationResult>("generate_cover_letter", { targetId }),
  providers: () => invoke<ProviderInfo[]>("get_model_providers"),
  connectResponsesProvider: (request: ProviderConnectionRequest) =>
    invoke<ProviderInfo>("connect_responses_provider", { request }),
  disconnectResponsesProvider: (providerId: string) =>
    invoke<void>("disconnect_responses_provider", { providerId }),
  taskDefaults: () =>
    invoke<TaskModelDefault[]>("get_task_model_defaults"),
  saveTaskDefault: (value: TaskModelDefault) =>
    invoke<void>("save_task_model_default", { value }),
  cvCustomization: () =>
    invoke<CvCustomizationSettings>("get_cv_customization"),
  saveCvCustomization: (value: CvCustomizationSettings) =>
    invoke<CvCustomizationSettings>("save_cv_customization", { value }),
  onboardingProfile: () =>
    invoke<OnboardingProfile>("get_onboarding_profile"),
  saveOnboardingProfile: (value: OnboardingProfile) =>
    invoke<OnboardingProfile>("save_onboarding_profile", { value }),
  importOnboardingCv: (path: string) =>
    invoke<string>("import_onboarding_cv", { path }),
  importInternshipCv: (path: string) =>
    invoke<string>("import_internship_cv", { path }),
  internshipProfile: () => invoke<InternshipProfile>("get_internship_profile"),
  saveInternshipProfile: (value: InternshipProfile) =>
    invoke<InternshipProfile>("save_internship_profile", { value }),
  jobs: (pageSize = 5) => invoke<JobGroups>("get_jobs", { pageSize }),
  enqueue: (request: EnqueueRequest) =>
    invoke<string>("enqueue_job", { request }),
  cancelJob: (jobId: string) => invoke<void>("cancel_job", { jobId }),
  retryJob: (request: RetryJobRequest) => invoke<void>("retry_job", { request }),
  approveJob: (jobId: string) => invoke<void>("approve_job", { jobId }),
  codexAccount: () => invoke<Record<string, unknown>>("get_codex_account"),
  codexModels: () => invoke<Record<string, unknown>>("get_codex_models"),
  connectChatGpt: () =>
    invoke<Record<string, unknown>>("connect_chatgpt"),
  waitForChatGptLogin: (loginId: string) =>
    invoke<Record<string, unknown>>("wait_for_chatgpt_login", { loginId }),
  gmailStatus: () => invoke<GmailStatus>("get_gmail_status"),
  importGmailClient: (path: string) =>
    invoke<void>("import_gmail_client", { path }),
  startGmailOAuth: () => invoke<GmailOAuthStart>("start_gmail_oauth"),
  approveCv: (targetId: string, previewPath: string, previewSha256: string) =>
    invoke<string>("approve_cv_for_gmail", { targetId, previewPath, previewSha256 }),
  cvApproval: (targetId: string) =>
    invoke<boolean>("get_cv_approval", { targetId }),
  createGmailDraft: (
    targetId: string,
    recipient: string,
    subject: string,
    body: string,
  ) => invoke<GmailDraftInfo>("create_gmail_draft", {
    targetId,
    recipient,
    subject,
    body,
  }),
  gmailDrafts: (targetId: string) =>
    invoke<GmailDraftInfo[]>("list_gmail_drafts", { targetId }),
};

export function errorMessage(error: unknown): string {
  const raw = typeof error === "string" ? error : error instanceof Error ? error.message : "";
  if (/token exchange failed|auth\.openai\.com\/oauth\/token/i.test(raw)) {
    return `${raw}\n\nChatGPT 登录的令牌交换未完成。请检查当前网络、代理和证书是否允许访问 auth.openai.com，然后重新授权。`;
  }
  if (/无法连接模型中转站/i.test(raw)) {
    return `${raw}\n\n请检查服务 URL、网络连接和代理配置。具体原因需要结合连接错误判断。`;
  }
  return raw || "发生未知错误";
}

export const interviewApi = {
  workspace: () => invoke<InterviewWorkspace>("get_interview_workspace"),
  saveProfile: (request: SaveInterviewProfile) => invoke<InterviewProfile>("save_interview_profile", { request }),
  profileFromCv: () => invoke<SaveInterviewProfile>("interview_profile_from_cv"),
  saveDocument: (request: SaveKnowledgeDocument) => invoke<KnowledgeDocument>("save_interview_document", { request }),
  importDocument: (path: string, folder: string) => invoke<KnowledgeDocument>("import_interview_document", { request: { path, folder, title: null } }),
  createSession: (config: InterviewConfig) => invoke<InterviewSession>("create_interview_session", { config }),
  session: (sessionId: string) => invoke<InterviewSession>("get_interview_session", { sessionId }),
  appendTranscript: (sessionId: string, role: TranscriptItem["role"], text: string, source: TranscriptItem["source"]) =>
    invoke<InterviewSession>("append_interview_transcript", { request: { sessionId, role, text, source } }),
  endSession: (sessionId: string) => invoke<InterviewSession>("end_interview_session", { sessionId }),
  generate: (request: InterviewGenerationRequest, requestId: string) => invoke<InterviewSession>("generate_interview_response", { request, requestId }),
  cancel: (sessionId: string) => invoke<void>("cancel_interview_response", { sessionId }),
  runPlayground: (request: InterviewPlaygroundRequest, requestId: string) => invoke<InterviewPlaygroundResult>("run_interview_playground", { request, requestId }),
  cancelPlayground: (requestId: string) => invoke<void>("cancel_interview_playground", { requestId }),
  settings: (sessionId: string, autoAnswer: boolean, pauseMs: number, assistance: boolean) => invoke<InterviewSession>("update_interview_settings", { sessionId, autoAnswer, pauseMs, assistance }),
  audioStatus: () => invoke<InterviewAudioStatus>("get_interview_audio_status"),
  startAudio: (request: InterviewAudioStart) => invoke<InterviewAudioStatus>("start_interview_audio", { request }),
  stopAudio: () => invoke<InterviewAudioStatus>("stop_interview_audio"),
  startAudioTest: (request: InterviewAudioStart) => invoke<InterviewAudioStatus>("start_interview_audio_test", { request }),
  stopAudioTest: () => invoke<InterviewAudioStatus>("stop_interview_audio_test"),
  screenshot: (sessionId: string) => invoke<InterviewScreenshot>("capture_interview_screenshot", { sessionId }),
  pendingScreenshot: (sessionId: string) => invoke<InterviewScreenshot>("get_interview_screenshot", { sessionId }),
  clearScreenshot: (sessionId: string, revision: number) => invoke<InterviewScreenshot>("clear_interview_screenshot", { sessionId, revision }),
  exportSession: (sessionId: string) => invoke<string>("export_interview_session", { sessionId }),
  overlay: (sessionId: string) => invoke<void>("open_interview_overlay", { sessionId }),
  desktop: () => invoke<InterviewDesktop>("get_interview_desktop"),
  activateDesktop: (sessionId: string) => invoke<InterviewDesktop>("activate_interview_desktop", { sessionId }),
  saveDesktop: (preferences: InterviewDesktop) => invoke<InterviewDesktop>("update_interview_desktop", { preferences }),
  delivery: (sessionId: string, settings: DeliverySettings) => invoke<InterviewSession>("update_interview_delivery", { sessionId, settings }),
  questions: () => invoke<PracticeQuestion[]>("get_interview_questions"),
  saveQuestion: (question: PracticeQuestion) => invoke<PracticeQuestion>("save_interview_question", { question }),
  coding: (sessionId: string, coding: Pick<CodingWorkspace,"problem"|"language"|"code"|"testCases">) => invoke<InterviewSession>("update_interview_coding", { sessionId, coding }),
  semanticStatus: () => invoke<SemanticStatus>("get_interview_semantic_status"),
  indexKnowledge: () => invoke<SemanticStatus>("index_interview_knowledge"),
  exportPdf: (sessionId: string, includeTranscript: boolean, includeSuggestions: boolean) => invoke<string>("export_interview_pdf", { request: { sessionId, includeTranscript, includeSuggestions } }),
};
