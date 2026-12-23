export interface InterviewProfile {
  id: string; title: string; role: string; company: string; companyContext: string;
  jobDescription: string; resume: string; instructions: string; createdAt: string; updatedAt: string;
}
export type SaveInterviewProfile = Omit<InterviewProfile, "id" | "createdAt" | "updatedAt"> & { id?: string };
export interface KnowledgeDocument {
  id: string; title: string; folder: string; enabled: boolean; text: string;
  sourceName?: string | null; sha256: string; chunkCount: number; createdAt: string; updatedAt: string;
}
export type SaveKnowledgeDocument = Pick<KnowledgeDocument, "title" | "folder" | "enabled" | "text"> & { id?: string };
export interface InterviewConfig {
  profileId: string; mode: "copilot" | "mock"; language: string; domain: string;
  providerId: string; model: string; reasoning: string; knowledgeEnabled: boolean;
  knowledgeFolder?: string | null; autoAnswer: boolean; pauseMs: number; assistance: boolean;
  systemPrompt: string; userPrompt: string;
  responseMode?: "manual" | "auto" | "smart"; manualLookback?: "short" | "default" | "long";
  smartWaitMs?: number; questionBank?: string;
}
export interface TranscriptItem {
  id: string; role: "interviewer" | "candidate"; text: string; at: string;
  source: "manual" | "microphone" | "system" | "import" | "mock";
}
export interface InterviewCitation {
  documentId: string; title: string; chunkIndex: number; excerpt: string; score: number;
}
export interface InterviewPlaygroundRequest { config: InterviewConfig; question: string }
export interface InterviewPlaygroundEvent {
  requestId: string; kind: "prepared" | "delta" | "error"; text: string;
  prompt?: string; citations?: InterviewCitation[];
}
export interface InterviewPlaygroundResult {
  answer: string; prompt: string; citations: InterviewCitation[];
  providerId: string; model: string; reasoning: string;
  elapsedMs: number; firstTokenMs?: number | null;
}
export interface InterviewAnswer {
  id: string; question: string; answer: string; citations: InterviewCitation[]; at: string; model: string;
}
export interface InterviewSession {
  id: string; title: string; config: InterviewConfig; profile: InterviewProfile; createdAt: string;
  endedAt?: string | null; messages: TranscriptItem[]; answers: InterviewAnswer[]; report?: string | null;
  turns?: InterviewTurn[]; coding?: CodingWorkspace; practiceQuestions?: PracticeQuestion[];
}
export interface InterviewSessionSummary {
  id: string; title: string; mode: string; createdAt: string; endedAt?: string | null;
  messageCount: number; answerCount: number;
}
export interface InterviewWorkspace {
  profiles: InterviewProfile[]; documents: KnowledgeDocument[]; sessions: InterviewSessionSummary[];
}
export interface InterviewGenerationRequest {
  sessionId: string; question: string; kind: "answer" | "mock_question" | "report" | "coding_solution" | "coding_review"; screenshot?: string | null;
}
export interface InterviewScreenshot { sessionId: string; revision: number; image: string | null }
export interface InterviewGenerationEvent {
  sessionId: string; requestId: string; kind: "started" | "delta" | "completed" | "error";
  text: string; question?: string; citations?: InterviewCitation[];
}
export interface InterviewAudioStatus { supported: boolean; running: boolean; diagnostic: boolean; sessionId?: string | null; runId?: string | null; message: string }
export interface InterviewAudioStart {
  sessionId: string; source: "microphone" | "system" | "both"; locale: string;
  localOnly: boolean; microphoneRole: "interviewer" | "candidate";
}
export interface InterviewAudioEvent {
  sessionId: string; runId: string; kind: "partial" | "final" | "status" | "error" | "level";
  source: "microphone" | "system"; role: "interviewer" | "candidate"; text: string; message?: string; segmentId?: string;
  level?: number;
}
export interface InterviewTurn {
  id: string; messageIds: string[]; question: string;
  state: "checking" | "ready" | "waiting" | "skipped" | "answered" | "failed";
  reason: string; revision: number; waitUntil?: string | null; answerId?: string | null; sequence?: number | null;
}
export interface CodingWorkspace { problem: string; language: string; code: string; testCases: string; solution: string; review: string; sourceHash?:string; solutionHash?:string; reviewHash?:string }
export interface PracticeQuestion { id: string; bank: string; title: string; question: string; difficulty: "easy" | "medium" | "hard"; tags: string[]; enabled: boolean; custom?: boolean }
export interface SemanticStatus { available: boolean; model: string; dimensions: number; indexedPassages: number; totalPassages: number; message: string }
export interface InterviewDesktop {
  layout: "chip" | "classic" | "prompter" | "split"; opacity: number; clickThrough: boolean; protectedContent: boolean;
  alwaysOnTop: boolean; fontScale: number; prompterSpeed: number; shortcutsEnabled: boolean; shortcuts: Record<string,string>;
}
export interface DeliverySettings { responseMode: "manual" | "auto" | "smart"; pauseMs: number; assistance: boolean; manualLookback: "short" | "default" | "long"; smartWaitMs: number }
