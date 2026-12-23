export interface AnswerStylePreset {
  id: string;
  titleZh: string;
  titleEn: string;
  descriptionZh: string;
  descriptionEn: string;
  systemPrompt: string;
  userPrompt: string;
}

// Inspired by the intent-first answer style the user supplied from Verve AI.
// CareerOS already supplies the profile, question, conversation and retrieved
// passages separately, so the preset contains style instructions only.
export const intentFirstAnswerPreset: AnswerStylePreset = {
  id: "intent-first",
  titleZh: "自然口语 · 意图优先",
  titleEn: "Conversational · Intent first",
  descriptionZh: "参考 Verve AI 的回答风格：先回答问题核心，再用最相关的经历支撑。套用后仍可编辑。",
  descriptionEn: "Based on Verve AI's answer style: address the question first, then support it with the most relevant experience. You can edit it after applying.",
  systemPrompt: `When the INTERVIEW TASK asks for a candidate answer, identify the interviewer's main intent before drafting. Answer that intent directly, then support it with the most relevant concrete experience or reasoning. Match the depth to the question: keep simple answers brief and expand technical questions or follow-ups where useful. Write in a natural, friendly, confident voice that is easy to say aloud and skim under pressure. Avoid robotic openings, rigid templates and repeating the same example in every answer. Use the supplied resume, role, company context, conversation and knowledge passages selectively; mention company or job alignment only when the question calls for it. Frame genuine contributions strongly without inventing specific facts or numbers. If a live transcription is unclear, use the clear context but do not guess missing facts. For mock interviewer questions, coding tasks and reviews, follow their task-specific instructions instead of these candidate-answer style rules.`,
  userPrompt: `For a candidate-answer task, respond to the CURRENT QUESTION JSON in the configured OUTPUT LANGUAGE. Start with a sentence the candidate can say immediately, then add the strongest relevant example or explanation. Keep the answer complete, easy to scan and natural to deliver; do not include coaching preambles.`,
};
