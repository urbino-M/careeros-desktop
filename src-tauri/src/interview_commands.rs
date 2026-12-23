use crate::{codex::TextCompletionRequest, interview, interview_audio, AppState};
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::Serialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};
use tokio::sync::{mpsc, watch, Mutex};

#[derive(Default)]
pub struct InterviewGenerationManager {
    jobs: Mutex<HashMap<String, watch::Sender<bool>>>,
    scheduled: Mutex<HashMap<String, String>>,
    playground_jobs: Mutex<PlaygroundJobs>,
}

#[derive(Default)]
struct PlaygroundJobs {
    running: HashMap<String, watch::Sender<bool>>,
    cancelled_before_start: HashMap<String, Instant>,
}

impl PlaygroundJobs {
    fn start(&mut self, request_id: &str) -> Result<watch::Receiver<bool>> {
        self.prune_cancelled();
        if self.cancelled_before_start.remove(request_id).is_some() { bail!("已停止模型调试"); }
        if !self.running.is_empty() { bail!("已有模型调试正在运行，请先停止或等待结果"); }
        let (sender, receiver) = watch::channel(false);
        self.running.insert(request_id.to_owned(), sender);
        Ok(receiver)
    }

    fn cancel(&mut self, request_id: &str) {
        self.prune_cancelled();
        if let Some(sender) = self.running.get(request_id) {
            let _ = sender.send(true);
        } else {
            // Tauri commands can arrive out of order. Keep a bounded tombstone
            // so a cancellation arriving before run registration still wins.
            self.cancelled_before_start.insert(request_id.to_owned(), Instant::now());
            if self.cancelled_before_start.len() > 128 {
                if let Some(oldest) = self.cancelled_before_start.iter()
                    .min_by_key(|(_, at)| *at).map(|(id, _)| id.clone()) {
                    self.cancelled_before_start.remove(&oldest);
                }
            }
        }
    }

    fn finish(&mut self, request_id: &str) { self.running.remove(request_id); }

    fn prune_cancelled(&mut self) {
        self.cancelled_before_start.retain(|_, at| at.elapsed() < Duration::from_secs(300));
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerationEvent {
    session_id: String,
    request_id: String,
    kind: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    question: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaygroundEvent {
    request_id: String,
    kind: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    citations: Option<Vec<interview::Citation>>,
}

fn changed(app: &tauri::AppHandle, session_id: &str) {
    let _ = app.emit("careeros://interview-updated", serde_json::json!({"sessionId":session_id}));
}

/// Audio capture persists completed lines first. Debounce centrally so multiple
/// windows never create duplicate automatic answers or lose a queued question.
pub fn schedule_audio_answer(app: tauri::AppHandle, session_id: String) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let Ok(session) = interview::get_session(&state.paths, &session_id) else { return; };
        if session.ended_at.is_some() || session.config.response_mode() == "manual" ||
            (session.config.mode == "mock" && !session.config.assistance) { return; }
        let token = uuid::Uuid::new_v4().to_string();
        state.interview_generation.scheduled.lock().await.insert(session_id.clone(), token.clone());
        tokio::time::sleep(std::time::Duration::from_millis(session.config.pause_ms as u64)).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
        loop {
            if state.interview_generation.scheduled.lock().await.get(&session_id) != Some(&token) { return; }
            if !state.interview_generation.jobs.lock().await.contains_key(&session_id) { break; }
            if tokio::time::Instant::now() >= deadline { return; }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let Ok(session) = interview::get_session(&state.paths, &session_id) else { return; };
        if session.ended_at.is_some() || session.config.response_mode() == "manual" ||
            (session.config.mode == "mock" && !session.config.assistance) { return; }
        let mut question = latest_interviewer_question(&session.messages);
        if session.config.response_mode() == "smart" {
            let Ok(Some(turn)) = interview::smart::prepare_turn(&state.paths,&session_id) else { return; };
            changed(&app,&session_id);
            let (cancel,cancellation)=watch::channel(false);
            {
                let mut jobs=state.interview_generation.jobs.lock().await;
                if jobs.contains_key(&session_id) { return; }
                jobs.insert(session_id.clone(),cancel);
            }
            let result=async {
                let prompt=interview::smart::classifier_prompt(&session,&turn)?;
                let workspace=interview::owned_directory(&state.paths.data_root,"interviews/model-workspace")?;
                let (sender,_receiver)=mpsc::unbounded_channel();
                let text=state.codex.complete_text(TextCompletionRequest {
                    prompt,workspace,provider_id:session.config.provider_id.clone(),model:session.config.model.clone(),
                    reasoning:String::new(),image_url:None,
                },sender,cancellation).await?;
                interview::smart::parse_decision(&text)
            }.await;
            state.interview_generation.jobs.lock().await.remove(&session_id);
            if state.interview_generation.scheduled.lock().await.get(&session_id) != Some(&token) { return; }
            match result {
                Ok(decision)=> {
                    let Ok(Some(updated))=interview::smart::apply_decision(&state.paths,&session_id,&turn,decision) else { return; };
                    changed(&app,&session_id);
                    if updated.state=="waiting" {
                        tokio::time::sleep(std::time::Duration::from_millis(session.config.smart_wait_ms as u64)).await;
                        if state.interview_generation.scheduled.lock().await.get(&session_id)==Some(&token) {
                            let _=interview::smart::expire_turn(&state.paths,&session_id,&updated);changed(&app,&session_id);
                            state.interview_generation.scheduled.lock().await.remove(&session_id);
                        }
                        return;
                    }
                    if updated.state!="ready" { state.interview_generation.scheduled.lock().await.remove(&session_id);return; }
                    question=updated.question;
                },
                Err(error)=> { let _=interview::smart::fail_turn(&state.paths,&session_id,&turn,&error.to_string());changed(&app,&session_id);return; },
            }
        }
        if question.is_empty() || session.answers.last().is_some_and(|answer| answer.question == question) { return; }
        {
            let mut scheduled=state.interview_generation.scheduled.lock().await;
            if scheduled.get(&session_id)!=Some(&token) { return; }
            scheduled.remove(&session_id);
        }
        let _=generate_interview_response(app.clone(),state,interview::GenerationRequest {
            session_id,question,kind:"answer".into(),screenshot:None,
        },uuid::Uuid::new_v4().to_string()).await;
    });
}

fn latest_interviewer_question(messages: &[interview::TranscriptItem]) -> String {
    let mut lines = Vec::new();
    for message in messages.iter().rev() {
        if message.role != "interviewer" {
            if !lines.is_empty() { break; }
            continue;
        }
        lines.push(message.text.as_str());
        if lines.len() == 5 || message.source == "manual" || message.source == "mock" { break; }
    }
    lines.into_iter().rev().collect::<Vec<_>>().join("\n")
}

#[tauri::command]
pub fn get_interview_workspace(state: tauri::State<'_, AppState>) -> Result<interview::InterviewWorkspace, String> {
    interview::workspace(&state.paths).map_err(crate::display_error)
}

#[tauri::command]
pub fn save_interview_profile(state: tauri::State<'_, AppState>, request: interview::SaveProfileRequest) -> Result<interview::InterviewProfile, String> {
    interview::save_profile(&state.paths, request).map_err(crate::display_error)
}

#[tauri::command]
pub fn interview_profile_from_cv(state: tauri::State<'_, AppState>) -> Result<interview::SaveProfileRequest, String> {
    interview::profile_request_from_onboarding(&state.paths).map_err(crate::display_error)
}

#[tauri::command]
pub fn save_interview_document(state: tauri::State<'_, AppState>, request: interview::SaveDocumentRequest) -> Result<interview::KnowledgeDocument, String> {
    let document=interview::save_document(&state.paths, request).map_err(crate::display_error)?;
    let paths=state.paths.clone();tauri::async_runtime::spawn_blocking(move || { let _=interview::semantic::index_documents(&paths); });
    Ok(document)
}

#[tauri::command]
pub async fn import_interview_document(state: tauri::State<'_, AppState>, request: interview::ImportDocumentRequest) -> Result<interview::KnowledgeDocument, String> {
    let paths = state.paths.clone();
    let document=tokio::task::spawn_blocking(move || interview::import_document(&paths, request))
        .await.map_err(crate::display_error)?.map_err(crate::display_error)
        ?;
    let paths=state.paths.clone();tauri::async_runtime::spawn_blocking(move || { let _=interview::semantic::index_documents(&paths); });
    Ok(document)
}

#[tauri::command]
pub fn create_interview_session(state: tauri::State<'_, AppState>, config: interview::SessionConfig) -> Result<interview::Session, String> {
    interview::create_session(&state.paths, config).map_err(crate::display_error)
}

#[tauri::command]
pub async fn get_interview_session(app:tauri::AppHandle,state: tauri::State<'_, AppState>, session_id: String) -> Result<interview::Session, String> {
    let has_job=state.interview_generation.jobs.lock().await.contains_key(&session_id);
    let has_timer=state.interview_generation.scheduled.lock().await.contains_key(&session_id);
    let session=if has_job || has_timer { interview::get_session(&state.paths,&session_id) }
        else { interview::smart::recover_orphaned_turns(&state.paths,&session_id) }.map_err(crate::display_error)?;
    if !has_job && !has_timer && session.ended_at.is_none() && session.config.response_mode()=="smart" &&
        (session.config.mode!="mock" || session.config.assistance) {
        if let Some(turn)=session.turns.iter().rev().find(|turn|turn.state=="waiting") {
            if let Some(deadline)=turn.wait_until.as_deref().and_then(|time|chrono::DateTime::parse_from_rfc3339(time).ok()) {
                let delay=deadline.with_timezone(&chrono::Utc).signed_duration_since(chrono::Utc::now()).to_std().unwrap_or_default();
                let token=uuid::Uuid::new_v4().to_string();
                let mut scheduled=state.interview_generation.scheduled.lock().await;
                if !scheduled.contains_key(&session_id) {
                    scheduled.insert(session_id.clone(),token.clone());
                    let id=session_id.clone();let expected=turn.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let state=app.state::<AppState>();
                        let mut scheduled=state.interview_generation.scheduled.lock().await;
                        if scheduled.get(&id)!=Some(&token) { return; }
                        scheduled.remove(&id);drop(scheduled);
                        let _=interview::smart::expire_turn(&state.paths,&id,&expected);
                        changed(&app,&id);
                    });
                }
            }
        }
    }
    Ok(session)
}

#[tauri::command]
pub fn append_interview_transcript(app: tauri::AppHandle, state: tauri::State<'_, AppState>, request: interview::AppendTranscriptRequest) -> Result<interview::Session, String> {
    let interviewer=request.role=="interviewer";
    let session = interview::append_transcript(&state.paths, request).map_err(crate::display_error)?;
    changed(&app, &session.id);
    if interviewer { schedule_audio_answer(app,session.id.clone()); }
    Ok(session)
}

#[tauri::command]
pub async fn end_interview_session(app: tauri::AppHandle, state: tauri::State<'_, AppState>, session_id: String) -> Result<interview::Session, String> {
    if let Some(cancel) = state.interview_generation.jobs.lock().await.get(&session_id) { let _ = cancel.send(true); }
    let audio = state.interview_audio.status().await;
    if audio.session_id.as_deref() == Some(session_id.as_str()) { let _ = state.interview_audio.stop().await; }
    let session = interview::end_session(&state.paths, &session_id).map_err(crate::display_error)?;
    state.interview_generation.scheduled.lock().await.remove(&session_id);
    crate::interview_desktop::deactivate(&app,&session_id);
    changed(&app, &session.id);
    Ok(session)
}

fn validate_image(image: Option<&str>) -> Result<()> {
    let Some(image) = image else { return Ok(()); };
    let data = image.strip_prefix("data:image/png;base64,").context("截图必须是本机选择的 PNG 图片")?;
    if data.len() > 14 * 1024 * 1024 { bail!("截图不能超过 10 MB"); }
    let bytes = base64::engine::general_purpose::STANDARD.decode(data).context("截图数据无效")?;
    if bytes.len() > 10 * 1024 * 1024 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") { bail!("截图数据无效或超过大小限制"); }
    Ok(())
}

#[tauri::command]
pub async fn generate_interview_response(app: tauri::AppHandle, state: tauri::State<'_, AppState>, request: interview::GenerationRequest, request_id: String) -> Result<interview::Session, String> {
    uuid::Uuid::parse_str(&request_id).map_err(|_| "无效的回答请求标识".to_owned())?;
    validate_image(request.screenshot.as_deref()).map_err(crate::display_error)?;
    let session = interview::get_session(&state.paths, &request.session_id).map_err(crate::display_error)?;
    if matches!(request.kind.as_str(),"answer"|"coding_solution") && session.config.mode == "mock" && !session.config.assistance {
        return Err("模拟面试 Assistance 已关闭，开启后可生成回答建议".into());
    }
    let screenshot_revision=if request.kind=="answer" && request.screenshot.is_some() {
        let pending=state.interview_desktop.screenshot(&request.session_id).map_err(crate::display_error)?;
        if pending.image!=request.screenshot { return Err("截图已移除或发生变化，请确认当前预览后重新回答".into()); }
        Some(pending.revision)
    } else { None };
    let (cancel, cancellation) = watch::channel(false);
    {
        let mut jobs = state.interview_generation.jobs.lock().await;
        if jobs.contains_key(&request.session_id) { return Err("这场面试正在生成回答，请等待或先停止生成".into()); }
        jobs.insert(request.session_id.clone(), cancel);
    }
    let _ = app.emit("careeros://interview-generation", GenerationEvent {
        session_id: request.session_id.clone(), request_id: request_id.clone(), kind: "started".into(), text: request.kind.clone(),
        question: Some(request.question.clone()),
    });
    let result = async {
        let paths=state.paths.clone();let plan_request=request.clone();
        let plan=tokio::task::spawn_blocking(move || interview::prepare_generation(&paths,&plan_request)).await??;
        let workspace = interview::owned_directory(&state.paths.data_root, "interviews/model-workspace")?;
        let (sender, mut deltas) = mpsc::unbounded_channel::<String>();
        let event_app = app.clone();
        let event_session = request.session_id.clone();
        let event_request = request_id.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(text) = deltas.recv().await {
                let _ = event_app.emit("careeros://interview-generation", GenerationEvent {
                    session_id: event_session.clone(), request_id: event_request.clone(), kind: "delta".into(), text, question: None,
                });
            }
        });
        let generated = state.codex.complete_text(TextCompletionRequest {
            prompt: plan.prompt, workspace, provider_id: plan.config.provider_id,
            model: plan.config.model, reasoning: plan.config.reasoning,
            image_url: request.screenshot.clone(),
        }, sender, cancellation).await;
        let _ = forwarder.await;
        let text = generated?;
        let session = interview::save_generation_snapshot(&state.paths, &request, &text, plan.citations,plan.coding_hash)?;
        if let Some(revision)=screenshot_revision {
            let _=crate::interview_desktop::clear_screenshot(&app,&request.session_id,revision);
        }
        let _ = app.emit("careeros://interview-generation", GenerationEvent { session_id: session.id.clone(), request_id: request_id.clone(), kind: "completed".into(), text, question: None });
        changed(&app, &session.id);
        Ok::<_, anyhow::Error>(session)
    }.await;
    state.interview_generation.jobs.lock().await.remove(&request.session_id);
    if let Err(error) = &result {
        let _ = app.emit("careeros://interview-generation", GenerationEvent { session_id: request.session_id, request_id, kind: "error".into(), text: error.to_string(), question: None });
    }
    result.map_err(crate::display_error)
}

#[tauri::command]
pub async fn cancel_interview_response(state: tauri::State<'_, AppState>, session_id: String) -> Result<(), String> {
    state.interview_generation.scheduled.lock().await.remove(&session_id);
    if let Some(cancel) = state.interview_generation.jobs.lock().await.get(&session_id) { let _ = cancel.send(true); }
    Ok(())
}

#[tauri::command]
pub async fn run_interview_playground(app: tauri::AppHandle, state: tauri::State<'_, AppState>, request: interview::PlaygroundRequest, request_id: String) -> Result<interview::PlaygroundResult, String> {
    uuid::Uuid::parse_str(&request_id).map_err(|_| "无效的模型调试请求标识".to_owned())?;
    let cancellation = state.interview_generation.playground_jobs.lock().await
        .start(&request_id).map_err(crate::display_error)?;
    let started = tokio::time::Instant::now();
    let result = async {
        let paths = state.paths.clone();
        let plan = tokio::task::spawn_blocking(move || interview::prepare_playground(&paths, &request)).await??;
        if *cancellation.borrow() { bail!("已停止模型调试"); }
        let _ = app.emit("careeros://interview-playground", PlaygroundEvent {
            request_id: request_id.clone(), kind: "prepared".into(), text: String::new(),
            prompt: Some(plan.prompt.clone()), citations: Some(plan.citations.clone()),
        });
        let workspace = interview::owned_directory(&state.paths.data_root, "interviews/model-workspace")?;
        let (sender, mut deltas) = mpsc::unbounded_channel::<String>();
        let event_app = app.clone();
        let event_request = request_id.clone();
        let forwarder = tokio::spawn(async move {
            let mut first_token_ms = None;
            while let Some(text) = deltas.recv().await {
                if first_token_ms.is_none() && !text.is_empty() {
                    first_token_ms = Some(started.elapsed().as_millis() as u64);
                }
                let _ = event_app.emit("careeros://interview-playground", PlaygroundEvent {
                    request_id: event_request.clone(), kind: "delta".into(), text,
                    prompt: None, citations: None,
                });
            }
            first_token_ms
        });
        let generated = state.codex.complete_text(TextCompletionRequest {
            prompt: plan.prompt.clone(), workspace,
            provider_id: plan.config.provider_id.clone(), model: plan.config.model.clone(),
            reasoning: plan.config.reasoning.clone(), image_url: None,
        }, sender, cancellation).await;
        let first_token_ms = forwarder.await?;
        let answer = generated?;
        Ok::<_, anyhow::Error>(interview::PlaygroundResult {
            answer, prompt: plan.prompt, citations: plan.citations,
            provider_id: plan.config.provider_id, model: plan.config.model,
            reasoning: plan.config.reasoning, elapsed_ms: started.elapsed().as_millis() as u64,
            first_token_ms,
        })
    }.await;
    state.interview_generation.playground_jobs.lock().await.finish(&request_id);
    if let Err(error) = &result {
        let _ = app.emit("careeros://interview-playground", PlaygroundEvent {
            request_id, kind: "error".into(), text: error.to_string(),
            prompt: None, citations: None,
        });
    }
    result.map_err(crate::display_error)
}

#[tauri::command]
pub async fn cancel_interview_playground(state: tauri::State<'_, AppState>, request_id: String) -> Result<(), String> {
    uuid::Uuid::parse_str(&request_id).map_err(|_| "无效的模型调试请求标识".to_owned())?;
    state.interview_generation.playground_jobs.lock().await.cancel(&request_id);
    Ok(())
}

#[tauri::command]
pub fn update_interview_settings(app: tauri::AppHandle, state: tauri::State<'_, AppState>, session_id: String, auto_answer: bool, pause_ms: u32, assistance: bool) -> Result<interview::Session, String> {
    let session = interview::update_session_settings(&state.paths, &session_id, auto_answer, pause_ms, assistance).map_err(crate::display_error)?;
    changed(&app, &session.id);
    Ok(session)
}

#[tauri::command]
pub async fn get_interview_audio_status(state: tauri::State<'_, AppState>) -> Result<interview_audio::AudioStatus, String> { Ok(state.interview_audio.status().await) }

#[tauri::command]
pub async fn start_interview_audio(app: tauri::AppHandle, state: tauri::State<'_, AppState>, mut request: interview_audio::AudioStartRequest) -> Result<interview_audio::AudioStatus, String> {
    let session = interview::get_session(&state.paths, &request.session_id).map_err(crate::display_error)?;
    if session.ended_at.is_some() { return Err("这场面试已结束，请新建会话".into()); }
    request.pause_ms = session.config.pause_ms;
    state.interview_audio.start(app, request).await.map_err(crate::display_error)
}

#[tauri::command]
pub async fn stop_interview_audio(state: tauri::State<'_, AppState>) -> Result<interview_audio::AudioStatus, String> { state.interview_audio.stop().await.map_err(crate::display_error) }

#[tauri::command]
pub async fn start_interview_audio_test(app: tauri::AppHandle, state: tauri::State<'_, AppState>, mut request: interview_audio::AudioStartRequest) -> Result<interview_audio::AudioStatus, String> {
    let session = interview::get_session(&state.paths, &request.session_id).map_err(crate::display_error)?;
    if session.ended_at.is_some() { return Err("这场面试已结束，请新建会话".into()); }
    request.pause_ms = 1_500;
    state.interview_audio.start_test(app, request).await.map_err(crate::display_error)
}

#[tauri::command]
pub async fn stop_interview_audio_test(state: tauri::State<'_, AppState>) -> Result<interview_audio::AudioStatus, String> {
    state.interview_audio.stop_test().await.map_err(crate::display_error)
}

#[tauri::command]
pub async fn capture_interview_screenshot(app:tauri::AppHandle,session_id:String)->Result<crate::interview_desktop::ScreenshotState,String> {
    crate::interview_desktop::capture_screenshot(&app,&session_id).await.map_err(crate::display_error)
}

#[tauri::command]
pub fn export_interview_session(state: tauri::State<'_, AppState>, session_id: String) -> Result<String, String> {
    interview::export_session(&state.paths, &session_id).map(|path| path.display().to_string()).map_err(crate::display_error)
}

#[tauri::command]
pub fn open_interview_overlay(app: tauri::AppHandle, state: tauri::State<'_, AppState>, session_id: String) -> Result<(), String> {
    let session = interview::get_session(&state.paths,&session_id).map_err(crate::display_error)?;
    let preferences=crate::interview_desktop::activate(&app,&session_id).map_err(crate::display_error)?;
    let window=if let Some(window) = app.get_webview_window("interview-overlay") {
        crate::interview_desktop::retarget_overlay(&window,&session.id).map_err(crate::display_error)?;
        window
    } else { tauri::WebviewWindowBuilder::new(&app,"interview-overlay",tauri::WebviewUrl::App(format!("index.html#/interview/{}/overlay",session.id).into()))
        .title("CareerOS · Interview").inner_size(500.0,680.0).min_inner_size(320.0,110.0).decorations(false)
        .always_on_top(true).skip_taskbar(true).content_protected(preferences.protected_content).center().focused(true)
        .build().map_err(crate::display_error)? };
    crate::interview_desktop::apply_window(&app,&preferences,true).map_err(crate::display_error)?;
    window.show().map_err(crate::display_error)?;
    window.set_focus().map_err(crate::display_error)?;
    Ok(())
}

#[tauri::command]
pub async fn update_interview_delivery(app:tauri::AppHandle,state:tauri::State<'_,AppState>,session_id:String,settings:interview::DeliverySettings)->Result<interview::Session,String> {
    let session=interview::update_delivery(&state.paths,&session_id,settings).map_err(crate::display_error)?;
    state.interview_generation.scheduled.lock().await.remove(&session_id);
    changed(&app,&session_id);
    state.interview_audio.reconfigure_pause(app,&session_id,session.config.pause_ms).await.map_err(crate::display_error)?;
    Ok(session)
}
#[tauri::command]
pub fn get_interview_questions(state:tauri::State<'_,AppState>)->Result<Vec<interview::practice::PracticeQuestion>,String> { interview::practice::questions(&state.paths).map_err(crate::display_error) }
#[tauri::command]
pub fn save_interview_question(state:tauri::State<'_,AppState>,question:interview::practice::PracticeQuestion)->Result<interview::practice::PracticeQuestion,String> { interview::practice::save_question(&state.paths,question).map_err(crate::display_error) }
#[tauri::command]
pub fn update_interview_coding(app:tauri::AppHandle,state:tauri::State<'_,AppState>,session_id:String,coding:interview::practice::CodingWorkspace)->Result<interview::Session,String> {
    let session=interview::practice::update_coding(&state.paths,&session_id,coding).map_err(crate::display_error)?;changed(&app,&session_id);Ok(session)
}
#[tauri::command]
pub async fn get_interview_semantic_status(state:tauri::State<'_,AppState>)->Result<interview::semantic::SemanticStatus,String> {
    let paths=state.paths.clone();tokio::task::spawn_blocking(move || interview::semantic::status(&paths)).await.map_err(crate::display_error)?.map_err(crate::display_error)
}
#[tauri::command]
pub async fn index_interview_knowledge(state:tauri::State<'_,AppState>)->Result<interview::semantic::SemanticStatus,String> {
    let paths=state.paths.clone();tokio::task::spawn_blocking(move || interview::semantic::index_documents(&paths)).await.map_err(crate::display_error)?.map_err(crate::display_error)
}
#[tauri::command]
pub async fn export_interview_pdf(state:tauri::State<'_,AppState>,request:interview::report::PdfRequest)->Result<String,String> { interview::report::export_pdf(&state.paths,request).await.map_err(crate::display_error) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn playground_cancel_before_start_prevents_the_late_run() {
        let mut jobs = PlaygroundJobs::default();
        let cancelled_id = uuid::Uuid::new_v4().to_string();
        jobs.cancel(&cancelled_id);
        assert!(jobs.start(&cancelled_id).is_err());
        assert!(jobs.running.is_empty());

        let next_id = uuid::Uuid::new_v4().to_string();
        let receiver = jobs.start(&next_id).expect("a later run is not blocked");
        jobs.cancel(&next_id);
        assert!(*receiver.borrow(), "cancellation after registration reaches the running job");
        jobs.finish(&next_id);
        assert!(jobs.running.is_empty());
    }
    #[test]
    fn screenshot_must_be_bounded_png_not_an_arbitrary_remote_url() {
        assert!(validate_image(None).is_ok());
        assert!(validate_image(Some("https://example.com/image.png")).is_err());
        assert!(validate_image(Some("data:image/png;base64,aGVsbG8=")).is_err());
        let png = format!("data:image/png;base64,{}",base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nexample"));
        assert!(validate_image(Some(&png)).is_ok());
    }
}
