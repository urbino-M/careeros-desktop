//! User-started macOS interview transcription. The helper owns audio capture;
//! this manager owns its lifetime and only forwards bounded, correlated text.
use crate::paths::AppPaths;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

#[cfg(target_os = "macos")]
use {
    std::collections::HashSet,
    std::sync::atomic::{AtomicBool, AtomicU64, Ordering},
    tauri::Emitter,
    tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        sync::{mpsc, oneshot},
        time::{Duration, timeout},
    },
};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStartRequest {
    pub session_id: String,
    pub source: String,
    pub locale: String,
    pub local_only: bool,
    pub microphone_role: String,
    #[serde(default = "default_pause_ms")]
    pub pause_ms: u32,
}

fn default_pause_ms() -> u32 {
    1_000
}

impl AudioStartRequest {
    fn validate(&self) -> Result<()> {
        if self.session_id.trim().is_empty() || self.session_id.len() > 256 {
            bail!("请选择有效的面试会话");
        }
        if !matches!(self.source.as_str(), "microphone" | "system" | "both") {
            bail!("音频来源应为 microphone、system 或 both");
        }
        if !matches!(self.microphone_role.as_str(), "interviewer" | "candidate") {
            bail!("麦克风角色应为 interviewer 或 candidate");
        }
        if self.locale.is_empty()
            || self.locale.len() > 32
            || !self
                .locale
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            bail!("请选择有效的语音识别语言，例如 zh-CN 或 en-US");
        }
        if !(300..=15_000).contains(&self.pause_ms) {
            bail!("面试转写停顿需为 300–15000 毫秒");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStatus {
    pub supported: bool,
    pub running: bool,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub diagnostic: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioEvent {
    session_id: String,
    run_id: String,
    kind: String,
    source: String,
    role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    segment_id: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    level: Option<f32>,
}

fn decode_event(line: &str, session_id: &str, run_id: &str) -> Result<AudioEvent> {
    if line.len() > 128 * 1024 {
        bail!("音频助手事件过大");
    }
    let event: AudioEvent = serde_json::from_str(line).context("音频助手事件格式错误")?;
    if event.session_id != session_id || event.run_id != run_id {
        bail!("忽略已结束会话的音频事件");
    }
    if !matches!(
        event.kind.as_str(),
        "partial" | "final" | "status" | "error" | "level"
    ) || !matches!(event.source.as_str(), "microphone" | "system")
        || !matches!(event.role.as_str(), "interviewer" | "candidate")
        || event.text.chars().count() > 16_384
        || event
            .message
            .as_ref()
            .is_some_and(|message| message.len() > 16_384)
        || event.level.is_some_and(|level| !level.is_finite() || !(0.0..=1.0).contains(&level))
        || (event.kind == "level" && event.level.is_none())
    {
        bail!("音频助手事件无效");
    }
    if matches!(event.kind.as_str(), "partial" | "final") {
        let segment_id = event
            .segment_id
            .as_deref()
            .context("转录事件缺少 segmentId")?;
        if segment_id.is_empty() || segment_id.len() > 128 {
            bail!("转录事件 segmentId 无效");
        }
    }
    Ok(event)
}

fn transcript_request(event: &AudioEvent) -> Result<crate::interview::AppendTranscriptRequest> {
    if event.kind != "final" {
        bail!("只有 final 事件可以写入面试转录");
    }
    if event.text.trim().is_empty() {
        bail!("最终转录内容为空");
    }
    Ok(crate::interview::AppendTranscriptRequest {
        session_id: event.session_id.clone(),
        role: event.role.clone(),
        text: event.text.clone(),
        source: event.source.clone(),
    })
}

fn persist_final_blocking(paths: &AppPaths, event: &AudioEvent, diagnostic: bool) -> Result<()> {
    if diagnostic { return Ok(()); }
    crate::interview::append_transcript(paths, transcript_request(event)?)?;
    Ok(())
}

#[cfg(target_os = "macos")]
enum Control {
    Stop(Option<oneshot::Sender<()>>),
}

#[cfg(target_os = "macos")]
struct RunningAudio {
    session_id: String,
    run_id: String,
    running: Arc<AtomicBool>,
    control: mpsc::UnboundedSender<Control>,
    request: AudioStartRequest,
    diagnostic: bool,
}

pub struct InterviewAudioManager {
    paths: AppPaths,
    operation: AsyncMutex<()>,
    #[cfg(target_os = "macos")]
    active: Arc<Mutex<Option<RunningAudio>>>,
    #[cfg(target_os = "macos")]
    cancellation: AtomicU64,
}

impl InterviewAudioManager {
    pub fn new(paths: AppPaths) -> Self {
        Self {
            paths,
            operation: AsyncMutex::new(()),
            #[cfg(target_os = "macos")]
            active: Arc::new(Mutex::new(None)),
            #[cfg(target_os = "macos")]
            cancellation: AtomicU64::new(0),
        }
    }

    pub async fn status(&self) -> AudioStatus {
        #[cfg(target_os = "macos")]
        {
            let active = self
                .active
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let available = self.helper_path().is_file();
            AudioStatus {
                supported: available,
                running: active
                    .as_ref()
                    .is_some_and(|audio| audio.running.load(Ordering::SeqCst)),
                session_id: active.as_ref().map(|audio| audio.session_id.clone()),
                run_id: active.as_ref().map(|audio| audio.run_id.clone()),
                diagnostic: active.as_ref().is_some_and(|audio| audio.diagnostic),
                message: if active
                    .as_ref()
                    .is_some_and(|audio| audio.running.load(Ordering::SeqCst))
                {
                    "正在转写面试音频".into()
                } else if active.is_some() {
                    "等待系统音频或语音识别授权".into()
                } else if available {
                    "支持 macOS 麦克风及系统音频；点击开始后才申请权限".into()
                } else {
                    "缺少本地音频助手，请重新构建或安装 CareerOS".into()
                },
            }
        }
        #[cfg(not(target_os = "macos"))]
        AudioStatus {
            supported: false,
            running: false,
            session_id: None,
            run_id: None,
            diagnostic: false,
            message: "实时音频转写目前仅支持 macOS 13 及以上；仍可手动输入面试问题".into(),
        }
    }

    pub async fn start(
        &self,
        app: tauri::AppHandle,
        request: AudioStartRequest,
    ) -> Result<AudioStatus> {
        self.start_with_mode(app, request, false).await
    }

    pub async fn start_test(
        &self,
        app: tauri::AppHandle,
        request: AudioStartRequest,
    ) -> Result<AudioStatus> {
        if request.source == "both" { bail!("请分别测试麦克风和系统音频"); }
        self.start_with_mode(app, request, true).await
    }

    async fn start_with_mode(
        &self,
        app: tauri::AppHandle,
        request: AudioStartRequest,
        diagnostic: bool,
    ) -> Result<AudioStatus> {
        request.validate()?;
        #[cfg(target_os = "macos")]
        let generation = self.cancellation.fetch_add(1, Ordering::SeqCst) + 1;
        let _operation = self.operation.lock().await;
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (app, diagnostic);
            bail!("实时音频转写目前仅支持 macOS 13 及以上");
        }
        #[cfg(target_os = "macos")]
        {
            let active_diagnostic = self.active.lock().unwrap_or_else(|error| error.into_inner())
                .as_ref().map(|audio| audio.diagnostic);
            if diagnostic && active_diagnostic.is_some() {
                bail!("请先停止当前面试转录或音频测试");
            }
            if !diagnostic && active_diagnostic == Some(true) {
                bail!("请先停止音频测试，再开始正式转录");
            }
            self.stop_active().await?;
            let helper = self.helper_path();
            if !helper.is_file() {
                bail!("缺少本地面试音频助手，请重新构建或安装 CareerOS");
            }
            let run_id = uuid::Uuid::new_v4().to_string();
            let mut configuration = serde_json::to_value(&request)?;
            configuration["runId"] = run_id.clone().into();
            configuration["diagnostic"] = diagnostic.into();
            let mut child = tokio::process::Command::new(&helper)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .context("无法启动本地面试音频助手")?;
            let mut stdin = child.stdin.take().context("音频助手输入不可用")?;
            let stdout = child.stdout.take().context("音频助手输出不可用")?;
            stdin
                .write_all(format!("{}\n", serde_json::to_string(&configuration)?).as_bytes())
                .await?;
            stdin.flush().await?;
            if self.cancellation.load(Ordering::SeqCst) != generation {
                let _ = child.kill().await;
                bail!("音频转写启动已取消");
            }
            let (control, mut controls) = mpsc::unbounded_channel();
            let diagnostic_timeout_control = diagnostic.then(|| control.clone());
            let (started, startup) = oneshot::channel::<std::result::Result<(), String>>();
            let running = Arc::new(AtomicBool::new(false));
            *self
                .active
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(RunningAudio {
                session_id: request.session_id.clone(),
                run_id: run_id.clone(),
                running: running.clone(),
                control,
                request:request.clone(),
                diagnostic,
            });
            let reader_app = app.clone();
            let reader_session = request.session_id.clone();
            let reader_run = run_id.clone();
            let reader_running = running.clone();
            let reader_paths = self.paths.clone();
            let reader = tokio::spawn(async move {
                let mut started = Some(started);
                let mut test_timeout_armed = false;
                let mut finalized_segments = HashSet::new();
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let event = match decode_event(&line, &reader_session, &reader_run) {
                        Ok(event) => event,
                        Err(_) => continue,
                    };
                    if event.kind == "status" && event.text == "started" {
                        reader_running.store(true, Ordering::SeqCst);
                        if !test_timeout_armed {
                            if let Some(timeout_control) = diagnostic_timeout_control.as_ref() {
                                let timeout_control = timeout_control.clone();
                                test_timeout_armed = true;
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_secs(20)).await;
                                    let _ = timeout_control.send(Control::Stop(None));
                                });
                            }
                        }
                        if let Some(sender) = started.take() {
                            let _ = sender.send(Ok(()));
                        }
                    } else if event.kind == "error" {
                        reader_running.store(false, Ordering::SeqCst);
                        if let Some(sender) = started.take() {
                            let _ = sender.send(Err(event
                                .message
                                .clone()
                                .unwrap_or_else(|| "音频转写启动失败".into())));
                        }
                    } else if event.kind == "status" && event.text == "stopped" {
                        reader_running.store(false, Ordering::SeqCst);
                        // The monitor emits the sole terminal event after it has
                        // removed this run from active state. Forwarding the
                        // helper's earlier stop would unlock the next test too soon.
                        continue;
                    }
                    if event.kind == "level" && !diagnostic { continue; }
                    if event.kind == "final" {
                        // Recognition callbacks can repeat a final result while a
                        // task is being cancelled. A segment UUID makes this
                        // idempotent before touching the durable session.
                        if let Some(segment_id) = event.segment_id.as_ref() {
                            if !finalized_segments.insert(segment_id.clone()) {
                                continue;
                            }
                        }
                        let persistence_paths = reader_paths.clone();
                        let persistence_event = event.clone();
                        let persisted = tokio::task::spawn_blocking(move || {
                            persist_final_blocking(&persistence_paths, &persistence_event, diagnostic)
                        })
                        .await;
                        let persistence_error = match persisted {
                            Ok(Ok(())) => None,
                            Ok(Err(error)) => Some(error.to_string()),
                            Err(error) => Some(format!("音频转录持久化任务失败: {error}")),
                        };
                        if let Some(message) = persistence_error {
                            let mut failure = event.clone();
                            failure.kind = "error".into();
                            failure.text = "persistence-failed".into();
                            failure.message =
                                Some(format!("无法保存最终转录，未显示该回答：{message}"));
                            let _ = reader_app.emit("careeros://interview-audio", &failure);
                            continue;
                        }
                        if !diagnostic {
                            let _ = reader_app.emit(
                                "careeros://interview-updated",
                                serde_json::json!({"sessionId": event.session_id}),
                            );
                            if event.role == "interviewer" {
                                crate::interview_commands::schedule_audio_answer(
                                    reader_app.clone(),
                                    event.session_id.clone(),
                                );
                            }
                        }
                    }
                    let channel = if diagnostic { "careeros://interview-audio-test" } else { "careeros://interview-audio" };
                    let _ = reader_app.emit(channel, &event);
                }
                reader_running.store(false, Ordering::SeqCst);
                if let Some(sender) = started.take() {
                    let _ = sender.send(Err("音频助手在就绪前退出，请检查系统权限".into()));
                }
            });
            let active = self.active.clone();
            let monitor_run = run_id.clone();
            let monitor_session = request.session_id.clone();
            let monitor_source = if request.source == "system" {
                "system"
            } else {
                "microphone"
            }
            .to_string();
            let monitor_role = if request.source == "system" {
                "interviewer".into()
            } else {
                request.microphone_role.clone()
            };
            tokio::spawn(async move {
                let mut stopped = None;
                let exit = tokio::select! {
                    exit = child.wait() => exit,
                    command = controls.recv() => {
                        if let Some(Control::Stop(reply)) = command { stopped = reply; }
                        // Closing stdin also handles parent shutdown. Give the helper
                        // time to flush final hypotheses before forcing termination.
                        let _ = stdin.write_all(b"stop\n").await;
                        let _ = stdin.shutdown().await;
                        drop(stdin);
                        match timeout(Duration::from_secs(6), child.wait()).await {
                            Ok(result) => result,
                            Err(_) => { let _ = child.kill().await; child.wait().await }
                        }
                    }
                };
                running.store(false, Ordering::SeqCst);
                let _ = timeout(Duration::from_secs(2), reader).await;
                {
                    let mut current = active.lock().unwrap_or_else(|error| error.into_inner());
                    if current
                        .as_ref()
                        .is_some_and(|audio| audio.run_id == monitor_run)
                    {
                        *current = None;
                    }
                }
                let event = AudioEvent {
                    session_id: monitor_session,
                    run_id: monitor_run,
                    kind:
                        if exit.as_ref().is_ok_and(|status| status.success()) || stopped.is_some() {
                            "status"
                        } else {
                            "error"
                        }
                        .into(),
                    source: monitor_source,
                    role: monitor_role,
                    segment_id: None,
                    text: "stopped".into(),
                    message:
                        Some(
                            if exit.as_ref().is_ok_and(|status| status.success())
                                || stopped.is_some()
                            {
                                "面试音频转写已停止"
                            } else {
                                "音频助手已退出，请检查系统权限后重试"
                            }
                            .into(),
                        ),
                    level: None,
                };
                let channel = if diagnostic { "careeros://interview-audio-test" } else { "careeros://interview-audio" };
                let _ = app.emit(channel, event);
                if let Some(reply) = stopped {
                    let _ = reply.send(());
                }
            });
            match timeout(Duration::from_secs(55), startup).await {
                Ok(Ok(Ok(()))) if self.cancellation.load(Ordering::SeqCst) == generation => {
                    Ok(self.status().await)
                }
                Ok(Ok(Ok(()))) => {
                    self.stop_active().await?;
                    bail!("音频转写启动已取消")
                }
                Ok(Ok(Err(message))) => {
                    self.stop_active().await?;
                    bail!("{message}")
                }
                Ok(Err(_)) => {
                    self.stop_active().await?;
                    bail!("音频助手启动失败")
                }
                Err(_) => {
                    self.stop_active().await?;
                    bail!("等待系统音频授权超时，请在系统设置中允许后重试")
                }
            }
        }
    }

    pub async fn reconfigure_pause(&self,app:tauri::AppHandle,session_id:&str,pause_ms:u32)->Result<()> {
        #[cfg(target_os="macos")] {
            let request=self.active.lock().unwrap_or_else(|e|e.into_inner()).as_ref()
                .filter(|audio|audio.session_id==session_id && audio.running.load(Ordering::SeqCst) && audio.request.pause_ms!=pause_ms)
                .map(|audio|audio.request.clone());
            if let Some(mut request)=request { request.pause_ms=pause_ms;self.start(app,request).await?; }
        }
        #[cfg(not(target_os="macos"))] let _=(app,session_id,pause_ms);
        Ok(())
    }

    pub async fn stop(&self) -> Result<AudioStatus> {
        #[cfg(target_os = "macos")]
        {
            self.cancellation.fetch_add(1, Ordering::SeqCst);
            self.stop_active().await?;
        }
        Ok(self.status().await)
    }

    pub async fn stop_test(&self) -> Result<AudioStatus> {
        #[cfg(target_os = "macos")]
        {
            let active = self.active.lock().unwrap_or_else(|error| error.into_inner());
            if active.as_ref().is_some_and(|audio| !audio.diagnostic) {
                bail!("当前是正式面试转录，请使用暂停转录按钮");
            }
        }
        self.stop().await
    }

    #[cfg(target_os = "macos")]
    fn helper_path(&self) -> std::path::PathBuf {
        self.paths.runtime.join("careeros-interview-audio")
    }

    #[cfg(target_os = "macos")]
    async fn stop_active(&self) -> Result<()> {
        let control = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|audio| audio.control.clone());
        if let Some(control) = control {
            let (reply, stopped) = oneshot::channel();
            if control.send(Control::Stop(Some(reply))).is_ok() {
                timeout(Duration::from_secs(10), stopped)
                    .await
                    .context("停止音频助手超时")?
                    .ok();
            }
        }
        Ok(())
    }
}

impl Drop for InterviewAudioManager {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(active) = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            let _ = active.control.send(Control::Stop(None));
        }
    }
}

struct ScreenshotFile(std::path::PathBuf);
impl Drop for ScreenshotFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn screenshot_data_url(data: Vec<u8>) -> Result<String> {
    use base64::Engine;
    if data.len() > 10 * 1024 * 1024 {
        bail!("截图超过 10 MiB，请选择更小的区域");
    }
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        bail!("未获取到有效 PNG 截图");
    }
    Ok(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(data)
    ))
}

/// Called only by an explicit user screenshot action. macOS shows its own region
/// selector; the temporary PNG remains under the data-root and is always removed.
pub async fn capture_screenshot(paths: &AppPaths) -> Result<String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = paths;
        bail!("区域截图目前仅支持 macOS");
    }
    #[cfg(target_os = "macos")]
    {
        let directory = crate::interview::owned_directory(&paths.data_root, "interview/captures")?;
        let temporary = ScreenshotFile(directory.join(format!("{}.png", uuid::Uuid::new_v4())));
        let result = timeout(
            Duration::from_secs(120),
            tokio::process::Command::new("/usr/sbin/screencapture")
                .args(["-i", "-s", "-x", "-t", "png"])
                .arg(&temporary.0)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .context("截图选择超时，请重试")??;
        if !result.success() || !temporary.0.is_file() {
            bail!("已取消截图，或系统未授予屏幕录制权限");
        }
        crate::secrets::ensure_private_file(&temporary.0)?;
        if std::fs::metadata(&temporary.0)?.len() > 10 * 1024 * 1024 {
            bail!("截图超过 10 MiB，请选择更小的区域");
        }
        screenshot_data_url(std::fs::read(&temporary.0)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> AudioStartRequest {
        AudioStartRequest {
            session_id: "session-1".into(),
            source: "both".into(),
            locale: "zh-CN".into(),
            local_only: true,
            microphone_role: "candidate".into(),
            pause_ms: 1_000,
        }
    }

    #[test]
    fn validates_source_role_and_locale_before_launching_capture() {
        let mut valid = request();
        assert!(valid.validate().is_ok());
        valid.source = "desktop".into();
        assert!(valid.validate().is_err());
        valid.source = "microphone".into();
        valid.microphone_role = "system".into();
        assert!(valid.validate().is_err());
        valid.microphone_role = "interviewer".into();
        valid.locale = "en-US\nstop".into();
        assert!(valid.validate().is_err());
    }

    #[test]
    fn events_preserve_channels_and_reject_prior_run() {
        let raw = r#"{"sessionId":"session-1","runId":"run-2","kind":"final","source":"system","role":"interviewer","segmentId":"segment-7","text":"Tell me about your project"}"#;
        let event = decode_event(raw, "session-1", "run-2").unwrap();
        assert_eq!(event.source, "system");
        assert_eq!(event.role, "interviewer");
        assert_eq!(event.segment_id.as_deref(), Some("segment-7"));
        assert!(decode_event(raw, "session-1", "run-1").is_err());
        assert!(decode_event(raw, "session-2", "run-2").is_err());
        assert!(
            decode_event(
                &raw.replace("\"final\"", "\"audioBytes\""),
                "session-1",
                "run-2"
            )
            .is_err()
        );
        let level = r#"{"sessionId":"session-1","runId":"run-2","kind":"level","source":"system","role":"interviewer","text":"","level":0.5}"#;
        assert_eq!(decode_event(level, "session-1", "run-2").unwrap().level, Some(0.5));
        assert!(decode_event(&level.replace("0.5", "2.0"), "session-1", "run-2").is_err());
        assert!(decode_event(&level.replace(",\"level\":0.5", ""), "session-1", "run-2").is_err());
        assert!(decode_event(level, "session-1", "other-run").is_err());
    }

    #[test]
    fn audio_status_exposes_run_identity_for_diagnostic_event_filtering() {
        let status = AudioStatus {
            supported: true,
            running: true,
            session_id: Some("session-1".into()),
            run_id: Some("run-2".into()),
            diagnostic: true,
            message: "ready".into(),
        };
        let json = serde_json::to_value(status).unwrap();
        assert_eq!(json["runId"], "run-2");
        assert_eq!(json["sessionId"], "session-1");
        assert_eq!(json["diagnostic"], true);
    }

    #[test]
    fn final_audio_event_persists_with_role_and_source_before_delivery() -> Result<()> {
        use tempfile::TempDir;
        let temp = TempDir::new()?;
        let root = temp.path().to_path_buf();
        let paths = AppPaths {
            database: root.join("database/careeros.sqlite3"),
            generated: root.join("generated"),
            profile: root.join("profile"),
            workspaces: root.join("workspaces"),
            codex_home: root.join("codex"),
            backups: root.join("backups"),
            cache: root.join("cache"),
            logs: root.join("logs"),
            runtime: root.join("runtime"),
            data_root: root,
        };
        crate::migration::initialize(&paths)?;
        let profile = crate::interview::save_profile(
            &paths,
            crate::interview::SaveProfileRequest {
                id: None,
                title: "Audio test".into(),
                role: "Engineer".into(),
                company: "Example".into(),
                company_context: String::new(),
                job_description: String::new(),
                resume: "Candidate resume".into(),
                instructions: String::new(),
            },
        )?;
        let session = crate::interview::create_session(
            &paths,
            crate::interview::SessionConfig {
                profile_id: profile.id,
                mode: "copilot".into(),
                language: "en-US".into(),
                domain: "Engineering".into(),
                provider_id: "openai".into(),
                model: "test".into(),
                reasoning: "low".into(),
                knowledge_enabled: false,
                knowledge_folder: None,
                auto_answer: false,
                pause_ms: 1_000,
                assistance: true,
                system_prompt: String::new(),
                user_prompt: String::new(),
                    response_mode: String::new(), manual_lookback: "default".into(), smart_wait_ms: 6000, question_bank: "adaptive".into(),
            },
        )?;
        let event = AudioEvent {
            session_id: session.id.clone(),
            run_id: "run-2".into(),
            kind: "final".into(),
            source: "system".into(),
            role: "interviewer".into(),
            segment_id: Some("segment-7".into()),
            text: "Tell me about your project".into(),
            message: None,
            level: None,
        };
        persist_final_blocking(&paths, &event, true)?;
        assert!(crate::interview::get_session(&paths, &session.id)?.messages.is_empty(),
            "diagnostic speech must never enter the interview transcript");
        persist_final_blocking(&paths, &event, false)?;
        let saved = crate::interview::get_session(&paths, &session.id)?;
        assert_eq!(saved.messages.len(), 1);
        assert_eq!(saved.messages[0].role, "interviewer");
        assert_eq!(saved.messages[0].source, "system");
        assert_eq!(saved.messages[0].text, event.text);
        Ok(())
    }

    #[test]
    fn screenshot_rejects_invalid_or_oversized_data() {
        assert!(screenshot_data_url(b"not-png".to_vec()).is_err());
        let mut huge = vec![0; 10 * 1024 * 1024 + 1];
        huge[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert!(screenshot_data_url(huge).is_err());
        assert_eq!(
            screenshot_data_url(b"\x89PNG\r\n\x1a\n".to_vec()).unwrap(),
            "data:image/png;base64,iVBORw0KGgo="
        );
    }

    #[test]
    fn cancelled_screenshot_files_are_removed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("cancelled.png");
        std::fs::write(&path, b"temporary").unwrap();
        {
            let _capture = ScreenshotFile(path.clone());
        }
        assert!(!path.exists());
    }
}
