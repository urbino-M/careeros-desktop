use crate::codex::{CodexManager, CodexTaskRequest, CodexTaskResult};
use crate::db;
use crate::materials;
use crate::models::JobSummary;
use crate::paths::AppPaths;
use crate::workflows;
use anyhow::{bail, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, Notify, Semaphore};
use uuid::Uuid;

const CAPACITY: usize = 5;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const LEASE_DURATION_SECONDS: i64 = 120;
const LEASE_REAP_INTERVAL: Duration = Duration::from_secs(15);
const TIMEOUT_ERROR: &str = "task_timeout";
const MAX_SEARCH_FINALIZATION_TURNS: usize = 2;
const INTERNSHIP_SEARCH_CONTRACT_VERSION: &str = "public-web-v1";
const DEFAULT_RESULT_LIMIT: usize = 5;
const MAX_RESULT_LIMIT: usize = 5;

#[derive(Clone)]
struct ExecutionIdentity { job_id: String, worker_id: String, attempt: i64 }

tokio::task_local! { static EXECUTION: ExecutionIdentity; }

/// Must be called inside the writer transaction, before publishing business state.
/// Manual commands have no task identity; queued jobs always run in this scope.
pub(crate) fn ensure_can_publish(conn: &rusqlite::Connection) -> Result<()> {
    let Ok(identity) = EXECUTION.try_with(Clone::clone) else { return Ok(()) };
    let current: Option<(String, i64, Option<String>, i64, bool, bool)> = conn.query_row(
        "SELECT status,cancel_requested,lease_owner,attempt,
         (timeout_at IS NULL OR timeout_at>strftime('%Y-%m-%dT%H:%M:%SZ','now'))
         ,(lease_expires_at IS NULL OR lease_expires_at>strftime('%Y-%m-%dT%H:%M:%SZ','now'))
         FROM native_jobs WHERE id=?1",
        [&identity.job_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)),
    ).optional()?;
    let Some((status, cancelled, owner, attempt, within_deadline, unexpired)) = current else { bail!("任务执行权已失效") };
    if cancelled != 0 { bail!("cancelled") }
    if !within_deadline { bail!(TIMEOUT_ERROR) }
    if status != "running" || owner.as_deref() != Some(identity.worker_id.as_str()) || attempt != identity.attempt || !unexpired {
        bail!("任务执行权已失效，旧执行结果未发布")
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueRequest {
    pub job_type: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub prompt: Option<String>,
    pub payload: Option<Value>,
    pub provider_id: Option<String>,
    pub account_id: Option<String>,
    pub model_id: Option<String>,
    pub reasoning: Option<String>,
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryJobRequest {
    pub job_id: String,
    pub prompt: Option<String>,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub reasoning: Option<String>,
    pub max_results: Option<usize>,
}

pub struct Scheduler {
    db_path: PathBuf,
    paths: AppPaths,
    semaphore: Arc<Semaphore>,
    notify: Arc<Notify>,
    shutdown: Arc<AtomicBool>,
    codex: Arc<CodexManager>,
    app: Option<AppHandle>,
    worker_id: String,
}

impl Scheduler {
    pub fn new(paths: AppPaths, codex: Arc<CodexManager>, app: Option<AppHandle>) -> Self {
        Self {
            db_path: paths.database.clone(),
            paths,
            semaphore: Arc::new(Semaphore::new(CAPACITY)),
            notify: Arc::new(Notify::new()),
            shutdown: Arc::new(AtomicBool::new(false)),
            codex,
            app,
            worker_id: format!("scheduler-{}", Uuid::new_v4().simple()),
        }
    }

    pub fn start(self: &Arc<Self>) -> Result<()> {
        self.shutdown.store(false, Ordering::SeqCst);
        recover_interrupted_jobs(&self.db_path)?;
        let scheduler = self.clone();
        tauri::async_runtime::spawn(async move {
            scheduler.dispatch_loop().await;
        });
        Ok(())
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn enqueue(&self, request: EnqueueRequest) -> Result<String> {
        let mut conn = db::connect(&self.db_path)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (provider_id, account_id, model_id, reasoning) = resolve_model_snapshot(&tx, &request)?;
        let id = format!("job-native-{}", Uuid::new_v4().simple());
        let mut payload = request.payload.clone().unwrap_or_else(|| json!({}));
        if !payload.is_object() {
            payload = json!({"value":payload});
        }
        normalize_result_limit(&request.job_type, &mut payload)?;
        if let Some(id) = payload.get("opportunityId").and_then(Value::as_str) {
            if db::opportunity_shelved(&tx, id)? { bail!("机会已搁置，请先恢复后再新建任务") }
        }
        if request.job_type == "reply_followup" {
            let target = request.target_id.as_deref().context("回复任务缺少联系人 ID")?;
            let version: i64 = tx.query_row("SELECT status_version FROM contact_targets_v2 WHERE id=?1 AND archived_at IS NULL", [target], |row| row.get(0))?;
            payload["_statusVersion"] = json!(version);
        }
        if let Some(prompt) = request.prompt.as_ref() {
            payload["prompt"] = Value::String(prompt.clone());
        }
        if request.job_type == "internship_search" {
            payload["searchContractVersion"] = Value::String(INTERNSHIP_SEARCH_CONTRACT_VERSION.into());
        }
        let active_key = active_key_for(&request, &payload)?;
        if let Some(existing) = active_duplicate(&tx, &request.job_type, &payload, active_key.as_deref(), None)? {
            bail!("相同任务已在队列或运行中：{existing}")
        }
        let timeout_seconds = timeout_seconds_for(&request.job_type);
        tx.execute(
            "INSERT INTO native_jobs(
                id, job_type, target_type, target_id, status, progress, message,
                provider_id, account_id, model_id, reasoning, thread_id, payload_json,
                active_key, timeout_seconds
             ) VALUES(?1,?2,?3,?4,'queued',0,'等待执行',?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                id,
                request.job_type,
                request.target_type,
                request.target_id,
                provider_id,
                account_id,
                model_id,
                reasoning,
                request.thread_id,
                serde_json::to_string(&payload)?,
                active_key,
                timeout_seconds,
            ],
        )?;
        insert_event(&tx, &id, "queued", Some(0), "任务已加入队列", json!({
            "activeKey": active_key,
            "timeoutSeconds": timeout_seconds,
        }))?;
        if request.job_type == "internship_search" {
            crate::internship::copy_into_workspace(&self.paths, &self.paths.workspaces.join(&id).join("profile"))?;
        } else if is_search_job_type(&request.job_type) {
            materials::snapshot_profile(&self.paths, &self.paths.workspaces.join(&id).join("profile"))?;
        }
        tx.commit()?;
        self.notify.notify_one();
        self.emit_changed();
        Ok(id)
    }

    pub async fn cancel(&self, job_id: &str) -> Result<()> {
        let conn = db::connect(&self.db_path)?;
        let changed = conn.execute(
            "UPDATE native_jobs
             SET cancel_requested=1,
                 status=CASE WHEN status='queued' THEN 'cancelled' ELSE status END,
                 message=CASE WHEN status='queued' THEN '已取消' ELSE '正在取消' END,
                 finished_at=CASE WHEN status='queued' THEN strftime('%Y-%m-%dT%H:%M:%SZ','now') ELSE finished_at END,
                 updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
             WHERE id=?1 AND status IN ('queued','running')",
            [job_id],
        )?;
        if changed == 0 {
            bail!("任务不存在，或当前状态不可取消")
        }
        insert_event(&conn, job_id, "cancel_requested", None, "已请求取消", json!({}))?;
        let running: Option<(String, Option<String>, String, Option<String>)> = conn
            .query_row(
                "SELECT j.thread_id,r.turn_id,j.provider_id,j.account_id
                 FROM native_jobs j LEFT JOIN native_job_runtime r ON r.job_id=j.id
                 WHERE j.id=?1 AND j.status='running' AND j.thread_id IS NOT NULL",
                [job_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        drop(conn);
        if let Some((thread_id, turn_id, provider_id, account_id)) = running {
            let _ = self.codex.interrupt(
                &provider_id,
                account_id.as_deref(),
                &thread_id,
                turn_id.as_deref(),
            ).await;
        }
        self.notify.notify_waiters();
        self.emit_changed();
        Ok(())
    }

    pub fn retry(&self, job_id: &str) -> Result<()> {
        self.retry_with_options(RetryJobRequest {
            job_id: job_id.to_owned(),
            prompt: None,
            provider_id: None,
            model_id: None,
            reasoning: None,
            max_results: None,
        })
    }

    pub fn retry_with_options(&self, request: RetryJobRequest) -> Result<()> {
        let job_id = request.job_id.as_str();
        let mut conn = db::connect(&self.db_path)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (job_type, payload_raw, active_key, last_error, provider_id, account_id, model_id, reasoning, thread_id): (String, String, Option<String>, Option<String>, String, Option<String>, Option<String>, Option<String>, Option<String>) = tx.query_row(
            "SELECT job_type,payload_json,active_key,error,provider_id,account_id,model_id,reasoning,thread_id FROM native_jobs WHERE id=?1",
            [job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?)),
        ).context("任务不存在")?;
        let mut payload: Value = serde_json::from_str(&payload_raw)?;
        if let Some(id) = payload.get("opportunityId").and_then(Value::as_str) {
            if db::opportunity_shelved(&tx, id)? { bail!("机会已搁置，请先恢复后再重试") }
        }
        if let Some(existing) = active_duplicate(&tx, &job_type, &payload, active_key.as_deref(), Some(job_id))? {
            bail!("相同任务已在队列或运行中，不能重试：{existing}")
        }
        let original_prompt = payload.get("prompt").and_then(Value::as_str).unwrap_or("");
        let prompt_changed = request.prompt.as_deref().is_some_and(|prompt| prompt.trim() != original_prompt.trim());
        if request.prompt.as_deref().is_some_and(|prompt| prompt.trim().is_empty()) {
            bail!("任务指令不能为空")
        }
        if prompt_changed {
            payload["prompt"] = Value::String(request.prompt.as_deref().unwrap_or_default().trim().to_owned());
            if is_revision_job(&job_type) || payload.get("instruction").is_some() {
                // The retry editor exposes the full effective instruction. Do not leave
                // an older requirement in the contract or learned-preference history.
                payload["instruction"] = payload["prompt"].clone();
            }
        }
        let legacy_internship_contract = job_type == "internship_search" && migrate_legacy_internship_search_payload(&mut payload);
        let original_result_limit = result_limit_for_job(&job_type, &payload)?;
        let result_limit_changed = if let Some(max_results) = request.max_results {
            let original = original_result_limit.context("只有机会检索任务可以调整结果数量上限")?;
            validate_result_limit(max_results)?;
            if max_results != original {
                payload["maxResults"] = json!(max_results);
                true
            } else {
                false
            }
        } else {
            false
        };
        let selected_provider_id = request.provider_id.clone().unwrap_or_else(|| provider_id.clone());
        let selected_model_id = request.model_id.clone().or_else(|| model_id.clone());
        let selected_reasoning = request.reasoning.clone().or_else(|| reasoning.clone());
        let provider_changed = selected_provider_id != provider_id;
        let model_changed = selected_provider_id != provider_id
            || selected_model_id != model_id
            || selected_reasoning != reasoning;
        if !model_changed && provider_id == "openai" && last_error.as_deref().is_some_and(|e| e.contains("model is not supported when using Codex with a ChatGPT account") || e.contains("ChatGPT/Codex 当前不支持模型")) {
            let available: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM provider_models WHERE id=?1 AND provider_id='openai' AND enabled=1)",
                [&model_id], |r| r.get(0),
            )?;
            if !available {
                bail!("原模型已被 ChatGPT/Codex 拒绝，请用“调整后重新运行”选择其他模型；原会话会保留。");
            }
        }
        let selected_snapshot = if model_changed {
            Some(resolve_model_snapshot(
                &tx,
                &EnqueueRequest {
                    job_type: job_type.clone(),
                    target_type: None,
                    target_id: None,
                    prompt: None,
                    payload: None,
                    provider_id: Some(selected_provider_id),
                    account_id: if provider_changed { None } else { account_id.clone() },
                    model_id: selected_model_id,
                    reasoning: selected_reasoning,
                    thread_id: None,
                },
            )?)
        } else {
            None
        };
        let settings_changed = prompt_changed || model_changed || result_limit_changed;
        let reuse_output = !settings_changed && !legacy_internship_contract && (has_reusable_output(&self.paths, job_id, &job_type)
            || has_saved_revision_baseline(&self.paths, job_id, &job_type, &payload));
        let openai_region_error = last_error
            .as_deref()
            .is_some_and(is_openai_region_unsupported_error);
        let provider_route_mismatch = !settings_changed && !reuse_output && provider_id != "openai" && openai_region_error;
        let regional_fallback = if !settings_changed && !reuse_output && provider_id == "openai" && openai_region_error {
            resolve_regional_fallback_snapshot(&tx, &job_type)?
        } else {
            None
        };
        let fresh_internship_thread = job_type == "internship_search" && !reuse_output;
        let reset_thread = provider_changed || provider_route_mismatch || regional_fallback.is_some() || legacy_internship_contract || fresh_internship_thread;
        let continue_existing_thread = settings_changed && !reset_thread && thread_id.is_some();
        let repair_error: Option<String> = None; // Import first; typed pending results drive material repair.
        if let Some(object) = payload.as_object_mut() {
            object.remove("_reuseExistingOutput");
            object.remove("_repairExistingOutputError");
            object.remove("_resumeWithUpdatedSettings");
            if let Some(error) = repair_error.as_ref() {
                object.insert("_repairExistingOutputError".into(), Value::String(error.clone()));
            } else if reuse_output {
                object.insert("_reuseExistingOutput".into(), Value::Bool(true));
            }
            if settings_changed {
                object.insert("_resumeWithUpdatedSettings".into(), Value::Bool(true));
            }
        }
        let message = if settings_changed && continue_existing_thread {
            "已更新任务设置，等待恢复原 Agent 线程".into()
        } else if settings_changed {
            "已更新服务商设置，等待新线程执行".into()
        } else if let Some((fallback_provider, _, _, _)) = regional_fallback.as_ref() {
            format!("OpenAI 当前地区不可用；已切换到 {fallback_provider} 并等待重新执行")
        } else if provider_route_mismatch {
            format!("检测到旧线程错误连接 OpenAI；已清除并将用 {provider_id} 新线程")
        } else if legacy_internship_contract {
            "旧版 Internship 搜索合同已更新为公开网页搜索；将从新线程开始执行".into()
        } else if fresh_internship_thread {
            "上次 Internship 检索未交付结果；将从新线程重新执行".into()
        } else if repair_error.is_some() {
            "等待定向修复已有检索结果"
                .into()
        } else if reuse_output {
            "等待重新导入已有结果"
                .into()
        } else {
            "等待重试"
                .into()
        };
        let (next_provider_id, next_account_id, next_model_id, next_reasoning) = selected_snapshot
            .as_ref()
            .or(regional_fallback.as_ref())
            .map(|snapshot| (
                snapshot.0.clone(),
                snapshot.1.clone(),
                Some(snapshot.2.clone()),
                Some(snapshot.3.clone()),
            ))
            .unwrap_or((provider_id.clone(), account_id.clone(), model_id.clone(), reasoning.clone()));
        let changed = tx.execute(
            "UPDATE native_jobs
             SET status='queued', progress=0, message=?2, error=NULL, payload_json=?3,
                 provider_id=?4,
                 account_id=?5, model_id=?6, reasoning=?7,
                 thread_id=CASE WHEN ?8 THEN NULL ELSE thread_id END,
                 cancel_requested=0, attempt=attempt+1, started_at=NULL, finished_at=NULL,
                 timeout_at=NULL, heartbeat_at=NULL, lease_owner=NULL, lease_expires_at=NULL,
                 updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
             WHERE id=?1 AND status IN ('failed','cancelled','needs_review','completed')",
            params![
                job_id,
                message,
                serde_json::to_string(&payload)?,
                next_provider_id,
                next_account_id,
                next_model_id,
                next_reasoning,
                reset_thread,
            ],
        )?;
        if changed == 0 {
            bail!("任务不存在，或当前状态不可重试")
        }
        if reset_thread {
            tx.execute("DELETE FROM native_job_runtime WHERE job_id=?1", [job_id])?;
        }
        let event_message = if settings_changed && continue_existing_thread {
            "任务已按更新后的设置重新加入队列；将续用原 Agent 线程".into()
        } else if settings_changed {
            "任务已按更新后的服务商设置重新加入队列；将创建新线程".into()
        } else if let Some((fallback_provider, _, _, _)) = regional_fallback.as_ref() {
            format!("任务已重新加入队列；OpenAI 地区限制后改用 {fallback_provider} 新线程")
        } else if provider_route_mismatch {
            format!("任务已重新加入队列；已丢弃错连 OpenAI 的旧线程并使用 {provider_id} 新线程")
        } else if repair_error.is_some() {
            "任务已重新加入队列；将沿用原线程定向修复已有检索结果".into()
        } else if reuse_output {
            "任务已重新加入队列；将直接校验并导入已有结果".into()
        } else if fresh_internship_thread {
            "任务已重新加入队列；将丢弃未完成的 Internship 线程并从新线程执行".into()
        } else {
            "任务已重新加入队列；将恢复原线程".into()
        };
        insert_event(
            &tx,
            job_id,
            "retried",
            Some(0),
            &event_message,
            json!({
                "reuseExistingOutput":reuse_output,
                "providerFallback":regional_fallback.as_ref().map(|snapshot| json!({
                    "from":provider_id,
                    "to":snapshot.0,
                    "modelId":snapshot.2,
                })),
                "providerRouteMismatch":provider_route_mismatch,
                "legacyInternshipContract":legacy_internship_contract,
                "freshInternshipThread":fresh_internship_thread,
                "promptChanged":prompt_changed,
                "modelChanged":model_changed,
                "resultLimitChanged":result_limit_changed,
                "continueExistingThread":continue_existing_thread,
            }),
        )?;
        tx.commit()?;
        self.notify.notify_one();
        self.emit_changed();
        Ok(())
    }

    pub fn approve(&self, job_id: &str) -> Result<()> {
        let conn = db::connect(&self.db_path)?;
        let changed = conn.execute(
            "UPDATE native_jobs
             SET status='completed', message='结果已审核',
                 finished_at=COALESCE(finished_at,strftime('%Y-%m-%dT%H:%M:%SZ','now')),
                 updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
             WHERE id=?1 AND status='needs_review'",
            [job_id],
        )?;
        if changed != 1 {
            bail!("任务不存在，或当前不在待审核状态")
        }
        insert_event(&conn, job_id, "completed", Some(100), "用户已确认审核结果", json!({}))?;
        self.emit_changed();
        Ok(())
    }

    async fn dispatch_loop(self: Arc<Self>) {
        let mut last_lease_reap = tokio::time::Instant::now() - LEASE_REAP_INTERVAL;
        while !self.shutdown.load(Ordering::SeqCst) {
            if last_lease_reap.elapsed() >= LEASE_REAP_INTERVAL {
                if let Err(error) = reclaim_expired_jobs(&self.db_path, &self.worker_id) {
                    eprintln!("CareerOS scheduler lease recovery failed: {error:#}");
                }
                last_lease_reap = tokio::time::Instant::now();
            }
            let mut dispatched = false;
            while !self.shutdown.load(Ordering::SeqCst) {
                let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
                    break;
                };
                let next = match claim_next_job(&self.db_path, &self.worker_id) {
                    Ok(value) => value,
                    Err(error) => {
                        eprintln!("CareerOS scheduler claim failed: {error:#}");
                        drop(permit);
                        break;
                    }
                };
                let Some(job) = next else {
                    drop(permit);
                    break;
                };
                dispatched = true;
                self.emit_changed();
                let scheduler = self.clone();
                tauri::async_runtime::spawn(async move {
                    let _permit = permit;
                    scheduler.execute_job(job).await;
                    scheduler.notify.notify_one();
                });
            }
            if !dispatched && !self.shutdown.load(Ordering::SeqCst) {
                tokio::select! {
                    _ = self.notify.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                }
            }
        }
    }

    async fn execute_job(&self, job: JobSummary) {
        let identity = match db::connect(&self.db_path).and_then(|conn| {
            Ok(ExecutionIdentity { job_id: job.id.clone(), worker_id: self.worker_id.clone(),
                attempt: conn.query_row("SELECT attempt FROM native_jobs WHERE id=?1 AND status='running' AND lease_owner=?2",
                    params![job.id,self.worker_id], |r| r.get(0))? })
        }) {
            Ok(identity) => identity,
            Err(_) => return, // A cancelled/reclaimed claim must not finish another execution.
        };
        EXECUTION.scope(identity, self.execute_claimed_job(job)).await;
    }

    async fn execute_claimed_job(&self, job: JobSummary) {
        let result = match load_timeout_seconds(&self.db_path, &job.id) {
            Ok(timeout_seconds) => {
                let run = self.execute_job_inner(&job);
                let deadline = tokio::time::sleep(Duration::from_secs(timeout_seconds));
                let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
                let mut cancellation = tokio::time::interval(Duration::from_millis(250));
                heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tokio::pin!(run);
                tokio::pin!(deadline);
                loop {
                    tokio::select! {
                        _ = cancellation.tick() => {
                            if let Err(error) = db::connect(&self.db_path).and_then(|conn| ensure_can_publish(&conn)) {
                                break Err(error);
                            }
                        }
                        outcome = &mut run => break outcome,
                        _ = &mut deadline => {
                            if let Ok(Some((thread_id, turn_id))) = load_runtime_checkpoint(&self.db_path, &job.id) {
                                let _ = self.codex.interrupt(
                                    &job.provider_id,
                                    job.account_id.as_deref(),
                                    &thread_id,
                                    turn_id.as_deref(),
                                ).await;
                            }
                            break Err(anyhow::anyhow!(TIMEOUT_ERROR));
                        }
                        _ = heartbeat.tick() => {
                            if let Err(error) = refresh_job_lease(&self.db_path, &job.id, &self.worker_id) {
                                break Err(error);
                            }
                        }
                    }
                }
            }
            Err(error) => Err(error),
        };
        let finish_result = match result {
            Ok(result) => {
                let message = result.pointer("/businessResult/summary").and_then(Value::as_str)
                    .unwrap_or("执行完成，请审核结果").to_owned();
                finish_job(&self.db_path, &job.id, "needs_review", &message, Some(result), None)
            },
            Err(error) if error.is::<materials::UnchangedMaterial>() => {
                let message = error.to_string();
                finish_job(&self.db_path, &job.id, "needs_review", &message,
                    Some(json!({"revisionOutcome":"unchanged","summary":message})), None)
            },
            Err(error) if error.to_string() == "cancelled" => {
                finish_job(&self.db_path, &job.id, "cancelled", "已取消", None, None)
            }
            Err(error) if error.to_string() == TIMEOUT_ERROR => finish_job(
                &self.db_path,
                &job.id,
                "failed",
                "任务超时，已中止",
                None,
                Some("任务超过允许的最长执行时间；可检查范围后重试".into()),
            ),
            Err(error) => finish_job(
                &self.db_path,
                &job.id,
                "failed",
                "任务失败",
                None,
                Some(format!("{error:#}")),
            ),
        };
        if let Err(error) = finish_result {
            eprintln!("CareerOS scheduler finish failed: {error:#}");
        }
        self.emit_changed();
    }

    async fn execute_job_inner(&self, job: &JobSummary) -> Result<Value> {
        let payload = load_payload(&self.db_path, &job.id)?;
        if let Some(delay) = payload.get("testDelayMs").and_then(Value::as_u64) {
            return self.run_test_delay(job, delay).await;
        }
        if job.job_type == "preference_rebuild" {
            update_progress(&self.db_path, &job.id, 20, "正在汇总自动记录的修订偏好")?;
            let result = workflows::rebuild_preferences(&self.paths)?;
            update_progress(&self.db_path, &job.id, 100, "偏好已重建，等待查看摘要")?;
            return Ok(result);
        }
        let prompt = payload
            .get("prompt")
            .and_then(Value::as_str)
            .context("任务缺少 Agent 指令")?;
        let workspace = self.paths.workspaces.join(&job.id);
        std::fs::create_dir_all(&workspace)?;
        let is_search_job = is_search_job_type(&job.job_type);
        let repair_existing_output_error = payload
            .get("_repairExistingOutputError")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if (!is_search_job || job.job_type == "internship_search") && payload.get("_reuseExistingOutput").and_then(Value::as_bool) == Some(true) {
            let result = self.import_existing_output(job, &payload, &workspace).await?;
            clear_output_retry_flags(&self.db_path, &job.id)?;
            return Ok(result)
        }
        // Validate/reuse a revision's original input before clearing an old
        // proposal. A changed model or prompt is not consent to rebase on edits
        // the user saved after this task started.
        let prepared_revision = if is_revision_job(&job.job_type) {
            Some(prepare_revision_for_run(&self.paths,&workspace,job,&payload)?)
        } else { None };
        let output = workspace.join("output");
        if !is_search_job && output.exists() && repair_existing_output_error.is_none() {
            std::fs::remove_dir_all(&output)?;
        }
        update_progress(&self.db_path, &job.id, 4, "正在准备独立任务工作区")?;
        let (contract, revision_base_sha256) = if let Some(prepared) = prepared_revision {
            std::fs::create_dir_all(&output)?;
            persist_revision_base_sha256(&self.db_path, &job.id, &prepared.base_sha256)?;
            (prepared.prompt_suffix, Some(prepared.base_sha256))
        } else {
            let contract = materials::prepare_general_workspace(
                &self.paths,
                &workspace,
                job.target_id.as_deref(),
                &job.job_type,
                &payload,
            )?;
            (contract, None)
        };
        update_progress(&self.db_path, &job.id, 8, "正在启动 Codex")?;
        let model_slug: String = db::connect(&self.db_path)?.query_row(
            "SELECT model_slug FROM provider_models WHERE id=?1 AND provider_id=?2 AND enabled=1",
            params![
                job.model_id.as_deref().unwrap_or("openai:gpt-5.6-sol"),
                job.provider_id,
            ],
            |row| row.get(0),
        ).context("任务模型当前不可用，请在“调整后重新运行”选择已启用模型；原会话保留")?;
        if job.job_type == "internship_search" {
            return self.execute_internship_search(job, &payload, &workspace, &model_slug, prompt, &contract).await;
        }
        if is_search_job {
            return self.execute_search_pipeline(job, &payload, &workspace, &model_slug, prompt, &contract).await;
        }
        let initial_prompt = if payload.get("_resumeWithUpdatedSettings").and_then(Value::as_bool) == Some(true) {
            updated_thread_prompt(prompt, &contract, &job.job_type, &payload)?
        } else { format!("{prompt}{contract}") };
        let result = self.run_codex_turn(job,&workspace,&model_slug,initial_prompt,job.thread_id.clone()).await?;
        let mut output_result = json!({
            "threadId":result.thread_id,
            "turnId":result.turn_id,
            "finalEvent":result.final_event
        });
        if matches!(job.job_type.as_str(), "revision_request" | "material_revision") {
            update_progress(&self.db_path, &job.id, 92, "正在校验并保存修订版本")?;
            let base_sha256 = revision_base_sha256.as_deref().context("材料修订缺少基线 SHA-256")?;
            let applied = self.apply_revision_with_repair(job,&payload,&workspace,base_sha256).await?;
            output_result.as_object_mut().unwrap().extend(applied.as_object().unwrap().clone());
        } else {
            update_progress(&self.db_path, &job.id, 92, "正在校验并导入业务结果")?;
            output_result["businessResult"] = workflows::import_job_result(
                &self.paths, job, &payload, &workspace,
            ).await?;
        }
        update_progress(&self.db_path, &job.id, 100, "Codex 已完成，等待审核")?;
        clear_output_retry_flags(&self.db_path, &job.id)?;
        Ok(output_result)
    }

    async fn execute_internship_search(
        &self, job: &JobSummary, payload: &Value, workspace: &Path,
        model: &str, prompt: &str, contract: &str,
    ) -> Result<Value> {
        // Keep Internship's one-phase, checklist-only contract separate from
        // the local Postdoc discovery -> material publication pipeline.
        // A changed request must not import an earlier pass's output as new.
        let previous = workspace.join(search_output_path(&job.job_type));
        if previous.is_file() {
            fs::rename(&previous, workspace.join("output").join(format!("previous-internship-result-{}.json",Uuid::new_v4())))?;
        }
        let bounded_contract = format!("{contract}{}", result_limit_instruction(&job.job_type,payload)?);
        let mut result = self.run_codex_turn(job,workspace,model,format!("{prompt}{bounded_contract}"),job.thread_id.clone()).await?;
        for attempt in 1..=MAX_SEARCH_FINALIZATION_TURNS {
            if has_reusable_output(&self.paths,&job.id,&job.job_type) { break; }
            update_activity(&self.db_path,&job.id,"模型未交付 Internship 结果，正在用新线程重新检索")?;
            self.emit_changed();
            result = self.run_codex_turn(job,workspace,model,fresh_internship_search_retry_prompt(prompt,&bounded_contract,attempt,MAX_SEARCH_FINALIZATION_TURNS),None).await?;
        }
        if !has_reusable_output(&self.paths,&job.id,&job.job_type) {
            bail!("Internship 检索未生成 {}，请检查任务范围后重试",search_output_path(&job.job_type))
        }
        let business = workflows::import_job_result(&self.paths,job,payload,workspace).await?;
        update_progress(&self.db_path,&job.id,100,"Codex 已完成，等待审核")?;
        clear_output_retry_flags(&self.db_path,&job.id)?;
        Ok(json!({"threadId":result.thread_id,"turnId":result.turn_id,"businessResult":business}))
    }

    async fn execute_search_pipeline(
        &self, job: &JobSummary, payload: &Value, workspace: &Path,
        model: &str, prompt: &str, contract: &str,
    ) -> Result<Value> {
        let mut thread = job.thread_id.clone();
        let mut last_turn = None;
        let changed = payload.get("_resumeWithUpdatedSettings").and_then(Value::as_bool) == Some(true);
        if changed || !has_reusable_output(&self.paths, &job.id, &job.job_type) {
            update_activity(&self.db_path, &job.id, "正在读取上传 CV 并核验机会；本阶段先保存机会，不生成材料")?;
            self.emit_changed();
            let instruction = format!(
                "{prompt}{contract}{}\nExecution phase: DISCOVERY ONLY. This phase overrides any request above to produce materials immediately. Read source CV and infer the candidate context; preserve uncertainty. Save verified opportunities and contacts to output/search-results.json, OMIT materials, then end the turn. On resume reuse existing evidence and files. Do not overwrite existing material packages.",
                result_limit_instruction(&job.job_type,payload)?,
            );
            let result = self.run_codex_turn(job,workspace,model,instruction,thread).await?;
            thread = Some(result.thread_id);
            last_turn = result.turn_id;
        }
        for attempt in 1..=MAX_SEARCH_FINALIZATION_TURNS {
            if has_reusable_output(&self.paths,&job.id,&job.job_type) { break; }
            update_activity(&self.db_path,&job.id,"正在整理已找到的机会为可保存结果")?;
            let result = self.run_codex_turn(job,workspace,model,
                format!("{}\nDiscovery phase only: omit materials; preserve source-backed contacts and save now.",search_finalization_prompt(&job.job_type,attempt,MAX_SEARCH_FINALIZATION_TURNS)),
                thread.clone()).await?;
            thread = Some(result.thread_id); last_turn = result.turn_id;
        }
        ensure_search_output(workspace, &job.job_type)?;
        update_activity(&self.db_path,&job.id,"正在校验并保存搜索结果")?;
        let mut business = match workflows::import_job_result(&self.paths,job,payload,workspace).await {
            Ok(value) => value,
            Err(error) if error.downcast_ref::<workflows::SearchContractError>().is_some() => {
                update_activity(&self.db_path,&job.id,"正在修正搜索结果数据结构，不重新检索")?;
                let result = self.run_codex_turn(job,workspace,model,
                    format!("Repair only the JSON structure in output/search-results.json according to CAREEROS_TASK.json. Error: {error}. Keep verified opportunities, omit unfinished materials, do not browse or invent facts."),
                    thread.clone()).await?;
                thread = Some(result.thread_id); last_turn = result.turn_id;
                workflows::import_job_result(&self.paths,job,payload,workspace).await?
            },
            Err(error) => return Err(error),
        };
        self.emit_changed(); // Cards exist before any PDF is attempted.
        for attempt in 1..=2 {
            let pending = business.get("pendingMaterials").and_then(Value::as_array).cloned().unwrap_or_default();
            if pending.is_empty() { break; }
            let activity = format!("已保存机会；正在完成 {} 份待处理材料（{attempt}/2）",pending.len());
            update_activity(&self.db_path,&job.id,&activity)?;
            self.emit_changed();
            let instruction = format!(
                "Continue this same thread. Discovery has already been saved. Complete ONLY pending materials in output/search-results.json; preserve all other opportunities and existing files. Do not restart broad search. Read CAREEROS_TASK.json (including cvPolicy, cvCustomization, language and source CV). Use structured fitScores, flexible Markdown headings and source-backed facts. References are optional and source-based. Pending items with local validation details: {}. If evidence is missing, state uncertainty; never fabricate details to satisfy formatting. Only use narrowly targeted institutional/Scholar/publisher lookup for a genuine evidence gap, not for layout repairs. Save the JSON and end this turn.",
                serde_json::to_string(&pending)?,
            );
            match self.run_codex_turn(job,workspace,model,instruction,thread.clone()).await {
                Ok(result) => {
                    thread = Some(result.thread_id); last_turn = result.turn_id;
                    match workflows::import_job_result(&self.paths,job,payload,workspace).await {
                        Ok(value) => business = value,
                        Err(error) => {
                            business["generationError"] = json!(format!("{error:#}"));
                            business["summary"] = json!("机会已保存；材料结果未能导入，可继续原任务。");
                            break;
                        },
                    }
                },
                Err(error) => {
                    if error.to_string() == "cancelled" { return Err(error); }
                    business["generationError"] = json!(format!("{error:#}"));
                    business["summary"] = json!("机会已保存；模型在材料阶段中断，可继续原任务。");
                    break;
                },
            }
        }
        clear_output_retry_flags(&self.db_path,&job.id)?;
        Ok(json!({"threadId":thread,"turnId":last_turn,"businessResult":business}))
    }

    async fn run_codex_turn(
        &self,
        job: &JobSummary,
        workspace: &Path,
        model_slug: &str,
        prompt: String,
        thread_id: Option<String>,
    ) -> Result<CodexTaskResult> {
        let (checkpoint_tx, mut checkpoint_rx) = mpsc::unbounded_channel();
        let (activity_tx, mut activity_rx) = mpsc::unbounded_channel();
        let run = self.codex.run_task(
            CodexTaskRequest {
                prompt,
                workspace: workspace.to_path_buf(),
                provider_id: job.provider_id.clone(),
                account_id: job.account_id.clone(),
                model: model_slug.to_owned(),
                reasoning: job.reasoning.clone().unwrap_or_else(|| "xhigh".into()),
                thread_id,
            },
            Some(checkpoint_tx),
            Some(activity_tx),
        );
        tokio::pin!(run);
        let result = loop {
            tokio::select! {
                biased;
                outcome = &mut run => break outcome?,
                checkpoint = checkpoint_rx.recv() => {
                    if let Some(checkpoint) = checkpoint {
                        save_runtime_checkpoint(
                            &self.db_path,
                            &job.id,
                            &checkpoint.thread_id,
                            checkpoint.turn_id.as_deref(),
                        )?;
                    }
                }
                Some(message) = activity_rx.recv() => {
                    update_activity(&self.db_path, &job.id, &message)?;
                    self.emit_changed();
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    if is_cancel_requested(&self.db_path, &job.id)? {
                        if let Some((thread_id, turn_id)) = load_runtime_checkpoint(&self.db_path, &job.id)? {
                            let _ = self.codex.interrupt(
                                &job.provider_id,
                                job.account_id.as_deref(),
                                &thread_id,
                                turn_id.as_deref(),
                            ).await;
                        }
                        bail!("cancelled")
                    }
                }
            }
        };
        save_runtime_checkpoint(
            &self.db_path,
            &job.id,
            &result.thread_id,
            result.turn_id.as_deref(),
        )?;
        Ok(result)
    }

    async fn apply_revision_with_repair(&self, job: &JobSummary, payload: &Value, workspace: &Path, base: &str) -> Result<Value> {
        let target = job.target_id.as_deref().context("材料修订缺少联系人")?;
        let artifact = payload.get("artifactType").and_then(Value::as_str).context("材料修订缺少材料类型")?;
        with_bounded_revision_repairs(|| async {
            if artifact == "cv_data" {
                let applied = materials::apply_agent_cv_revision(&self.paths,workspace,target,artifact,base,&job.id,
                    &job.provider_id,job.model_id.as_deref(),job.reasoning.as_deref(),revision_instruction(payload)).await?;
                Ok(json!({"revision":applied.revision,"typst":applied.generation}))
            } else {
                let revision = materials::apply_agent_revision(&self.paths,workspace,target,artifact,base,&job.id,
                    &job.provider_id,job.model_id.as_deref(),job.reasoning.as_deref(),revision_instruction(payload)).await?;
                Ok(json!({"revision":revision}))
            }
        }, |error, repair_count| async move {
            // Recheck immediately before spending a repair turn. Never rebase on a
            // newer material, even when the original error was malformed output.
            let live = materials::verify_agent_revision_base(&self.paths,target,artifact,base)?;
            let checkpoint = load_runtime_checkpoint(&self.db_path,&job.id)?;
            let thread = checkpoint.map(|v|v.0).or_else(||job.thread_id.clone())
                .context("材料输出需要修复，但原会话不可用；请重新发起修订，原输出已保留")?;
            if artifact == "cv_data" { materials::refresh_revision_cv_contract(&self.paths,workspace)?; }
            materials::preserve_revision_output(workspace,&live)?;
            let model:String=db::connect(&self.db_path)?.query_row("SELECT model_slug FROM provider_models WHERE id=?1 AND provider_id=?2",
                params![job.model_id,job.provider_id],|r|r.get(0))?;
            update_activity(&self.db_path,&job.id,&format!("材料输出未通过：{error}；正在原会话修复（{repair_count}/2）"))?;
            self.emit_changed();
            let prompt = if error.is::<crate::typst::CvLayoutError>() { cv_layout_repair_prompt(&error) }
                else { revision_output_repair_prompt(&error) };
            self.run_codex_turn(job,workspace,&model,prompt,Some(thread)).await?;
            Ok(())
        }).await
    }

    async fn import_existing_output(&self, job:&JobSummary, payload:&Value, workspace:&Path) -> Result<Value> {
        update_progress(&self.db_path, &job.id, 92, "正在重新校验并导入已有结果")?;
        let mut output_result = json!({"recoveredExistingOutput":true});
        if matches!(job.job_type.as_str(), "revision_request" | "material_revision") {
            let base_sha256 = revision_base_sha256(payload)?;
            let applied = self.apply_revision_with_repair(job,payload,workspace,&base_sha256).await?;
            output_result.as_object_mut().unwrap().extend(applied.as_object().unwrap().clone());
        } else {
            output_result["businessResult"] = workflows::import_job_result(&self.paths,job,payload,workspace).await?;
        }
        update_progress(&self.db_path, &job.id, 100, "已有结果已恢复，等待审核")?;
        Ok(output_result)
    }

    async fn run_test_delay(&self, job: &JobSummary, delay_ms: u64) -> Result<Value> {
        let steps = 20_u64;
        for index in 0..steps {
            tokio::time::sleep(Duration::from_millis((delay_ms / steps).max(5))).await;
            if is_cancel_requested(&self.db_path, &job.id)? {
                bail!("cancelled")
            }
            let progress = (((index + 1) * 100) / steps) as i64;
            update_progress(&self.db_path, &job.id, progress, "正在执行并发验证")?;
        }
        Ok(json!({"test":true,"durationMs":delay_ms}))
    }

    fn emit_changed(&self) {
        if let Some(app) = &self.app {
            let _ = app.emit("careeros://jobs-changed", ());
        }
    }
}

fn is_openai_region_unsupported_error(error: &str) -> bool {
    error.contains("Country, region, or territory not supported")
        && error.contains("api.openai.com/v1/responses")
}

fn resolve_regional_fallback_snapshot(
    conn: &rusqlite::Connection,
    job_type: &str,
) -> Result<Option<(String, Option<String>, String, String)>> {
    let default_type = model_default_type(job_type);
    let provider_id: Option<String> = conn
        .query_row(
            "SELECT p.id
             FROM model_providers p
             WHERE p.id<>'openai' AND p.enabled=1 AND p.adapter_kind!='reserved'
               AND EXISTS(
                   SELECT 1 FROM provider_accounts a
                   WHERE a.provider_id=p.id AND a.enabled=1
                     AND a.secret_keychain_ref IS NOT NULL
               )
               AND EXISTS(
                   SELECT 1 FROM provider_models m
                   WHERE m.provider_id=p.id AND m.enabled=1 AND m.supports_tools=1
               )
             ORDER BY
               CASE WHEN p.id=(SELECT provider_id FROM task_model_defaults WHERE task_type=?1)
                    THEN 0 WHEN p.id='deepseek' THEN 1 ELSE 2 END,
               p.sort_order,p.id
             LIMIT 1",
            [default_type],
            |row| row.get(0),
        )
        .optional()?;
    provider_id
        .map(|provider_id| {
            resolve_model_snapshot(
                conn,
                &EnqueueRequest {
                    job_type: job_type.to_owned(),
                    target_type: None,
                    target_id: None,
                    prompt: None,
                    payload: None,
                    provider_id: Some(provider_id),
                    account_id: None,
                    model_id: None,
                    reasoning: None,
                    thread_id: None,
                },
            )
        })
        .transpose()
}

fn cv_layout_repair_allowed(error: &anyhow::Error, repairs: usize) -> bool {
    repairs < 2 && error.downcast_ref::<crate::typst::CvLayoutError>().is_some()
}

async fn with_bounded_revision_repairs<T, A, AF, R, RF>(mut apply: A, mut repair: R) -> Result<T>
where
    A: FnMut() -> AF,
    AF: std::future::Future<Output = Result<T>>,
    R: FnMut(anyhow::Error, usize) -> RF,
    RF: std::future::Future<Output = Result<()>>,
{
    for repairs in 0..=2 {
        match apply().await {
            Ok(value) => return Ok(value),
            Err(error) if cv_layout_repair_allowed(&error, repairs)
                || (repairs < 2 && error.is::<materials::InvalidRevisionOutput>()) => {
                repair(error, repairs + 1).await?;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the last attempt always returns its result")
}

fn revision_output_repair_prompt(error: &anyhow::Error) -> String {
    format!("Continue this SAME material revision thread. Local validation could not publish your output: {error:#}. Read CAREEROS_TASK.json and repair ONLY its replacementFile and changeSetFile under output/. Keep the unchanged input/current baseline and satisfy the current userInstruction. Write the complete replacement and valid change-set JSON, including a nonempty summary, with the exact schema and filenames in the contract. Do not browse, restart research, modify input/profile/template, or bypass validation. Preserve source-backed facts and unrelated content. No section or entry count is locked; ignore legacy preserveStructure/cv_structure.json. End this turn after saving both output files for local validation.")
}

fn is_revision_job(job_type: &str) -> bool {
    matches!(job_type, "material_revision" | "revision_request")
}

fn revision_instruction(payload: &Value) -> Option<&str> {
    payload.get("instruction").and_then(Value::as_str).filter(|value| !value.trim().is_empty())
        .or_else(|| payload.get("prompt").and_then(Value::as_str))
}

fn prepare_revision_for_run(paths: &AppPaths, workspace: &Path, job: &JobSummary, payload: &Value) -> Result<materials::PreparedRevisionWorkspace> {
    let target = job.target_id.as_deref().context("材料修订缺少联系人 ID")?;
    let artifact = payload.get("artifactType").and_then(Value::as_str).context("材料修订缺少材料类型")?;
    if payload.get("_baseSha256").is_some() || workspace.join("CAREEROS_TASK.json").exists() || workspace.join("input/current").exists() {
        let base = revision_base_sha256(payload)?;
        materials::resume_revision_workspace(paths,workspace,target,artifact,revision_instruction(payload),&base)
    } else {
        materials::prepare_revision_workspace(paths,workspace,target,artifact,revision_instruction(payload))
    }
}

fn has_saved_revision_baseline(paths: &AppPaths, job_id: &str, job_type: &str, payload: &Value) -> bool {
    let workspace = paths.workspaces.join(job_id);
    is_revision_job(job_type)
        && revision_base_sha256(payload).is_ok_and(|value| !value.is_empty())
        && workspace.join("CAREEROS_TASK.json").is_file()
        && workspace.join("input/current").is_dir()
}

fn cv_layout_repair_prompt(error: &anyhow::Error) -> String {
    format!("Continue this SAME CV revision thread. The proposed output was NOT published because of local layout validation: {error:#}. Read refreshed CAREEROS_TASK.json: cvCustomization.pageCount is authoritative, including legacy fixed-page settings. Repair ONLY output/cv-data.json and output/change-set.json against the unchanged input/current baseline. Do not browse or redo research. For an almost empty overflow page, tighten repetition and redistribute existing source-backed details; do not add filler to fill another page. Preserve source references unless the user excluded them. Never shrink typography, invent skills/achievements, modify input/profile/template, or bypass validation. Do not freeze section or entry counts. Honor the user request and ignore legacy preserveStructure/cv_structure.json locks. Write the complete replacement and change summary, then finish for local validation.")
}

fn revision_base_sha256(payload: &Value) -> Result<String> {
    payload
        .get("_baseSha256")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .context("材料修订缺少可信基线 SHA-256，请重新发起任务")
}

fn persist_revision_base_sha256(path: &Path, job_id: &str, base_sha256: &str) -> Result<()> {
    let database_conn = db::connect(path)?;
    let conn = db::publication_transaction(&database_conn)?;
    let raw: String = conn.query_row(
        "SELECT payload_json FROM native_jobs WHERE id=?1",
        [job_id],
        |row| row.get(0),
    )?;
    let mut payload: Value = serde_json::from_str(&raw)?;
    payload["_baseSha256"] = Value::String(base_sha256.to_owned());
    let changed = conn.execute(
        "UPDATE native_jobs SET payload_json=?2,updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE id=?1 AND status='running'",
        params![job_id,serde_json::to_string(&payload)?],
    )?;
    if changed != 1 {
        bail!("材料修订任务已不在运行状态，不能记录基线 SHA-256")
    }
    conn.commit()?;
    Ok(())
}

fn has_reusable_output(paths:&AppPaths, job_id:&str, job_type:&str) -> bool {
    let output = paths.workspaces.join(job_id).join("output");
    match job_type {
        "revision_request" | "material_revision" => {
            output.join("change-set.json").is_file()
                && fs::read_dir(&output).ok().into_iter().flatten().flatten()
                    .any(|entry| entry.path().is_file() && entry.file_name().to_string_lossy() != "change-set.json")
        }
        "internship_search" => output.join("internship-search-results.json").is_file(),
        "full_run" | "full_search" | "research_pi" => output.join("search-results.json").is_file(),
        "reply_followup" => output.join("reply-followup.json").is_file(),
        "checklist_refresh" => output.join("checklist.json").is_file(),
        "follow_up_scan" => output.join("follow-up-scan.json").is_file(),
        "opportunity_health" | "pi_verification" => output.join("verification.json").is_file(),
        _ => false,
    }
}

fn is_search_job_type(job_type: &str) -> bool {
    matches!(job_type, "full_run" | "full_search" | "research_pi" | "internship_search")
}

fn supports_result_limit(job_type: &str) -> bool {
    matches!(job_type, "full_search" | "internship_search")
}

fn validate_result_limit(limit: usize) -> Result<()> {
    if !(1..=MAX_RESULT_LIMIT).contains(&limit) {
        bail!("每次最多处理的机会数必须在 1 到 {MAX_RESULT_LIMIT} 之间")
    }
    Ok(())
}

fn result_limit_for_job(job_type: &str, payload: &Value) -> Result<Option<usize>> {
    if !supports_result_limit(job_type) {
        return Ok(None);
    }
    let limit = match payload.get("maxResults") {
        None | Some(Value::Null) => DEFAULT_RESULT_LIMIT,
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .context("每次最多处理的机会数必须是整数")?,
    };
    validate_result_limit(limit)?;
    Ok(Some(limit))
}

fn normalize_result_limit(job_type: &str, payload: &mut Value) -> Result<()> {
    let Some(limit) = result_limit_for_job(job_type, payload)? else {
        return Ok(());
    };
    payload["maxResults"] = json!(limit);
    Ok(())
}

fn result_limit_instruction(job_type: &str, payload: &Value) -> Result<String> {
    let Some(limit) = result_limit_for_job(job_type, payload)? else {
        return Ok(String::new());
    };
    let instruction = if job_type == "internship_search" {
        format!(
            "\n\nConfigured result limit: return and prepare at most {limit} reviewable internship opportunities for this run. Stop once that limit is met; do not continue broad discovery solely to find more results."
        )
    } else {
        format!(
            "\n\nConfigured result limit: return and prepare at most {limit} complete reviewable opportunity and material package(s) for this run. Stop once that limit is met; do not continue broad discovery solely to find more results."
        )
    };
    Ok(instruction)
}

fn updated_thread_prompt(prompt: &str, contract: &str, job_type: &str, payload: &Value) -> Result<String> {
    Ok(format!(
        "Continue the existing task in this thread with the updated settings below. Preserve and reuse all already verified evidence and prior analysis. Do not restart broad research; if sufficient evidence already exists, proceed directly to the required structured output.\n\nCurrent task instruction:\n{prompt}{contract}{}",
        result_limit_instruction(job_type, payload)?,
    ))
}

fn search_output_path(job_type: &str) -> &'static str {
    if job_type == "internship_search" {
        "output/internship-search-results.json"
    } else {
        "output/search-results.json"
    }
}

fn ensure_search_output(workspace: &Path, job_type: &str) -> Result<()> {
    let path = workspace.join(search_output_path(job_type));
    if !path.is_file() {
        bail!("Agent 在补交后仍未生成搜索结果文件：{}。未导入结果；原会话与工作区已保留，请检查工具运行时后重试。",path.display());
    }
    Ok(())
}

fn search_finalization_prompt(job_type: &str, attempt: usize, total: usize) -> String {
    let output_path = search_output_path(job_type);
    format!(
        "Your previous turn ended before producing the required structured search result. \
This is finalization turn {attempt} of {total}. Do not call web search, open URLs, or gather any new evidence. \
Use only the evidence already present in this thread and workspace. Finish the task now: write \
{output_path} so it conforms exactly to resultContract in CAREEROS_TASK.json, include only \
evidence-supported candidates, omit unfinished materials during discovery, and validate the JSON file before ending. \
If the completed search found no matching opportunities, save a valid result with an empty opportunities array; never fabricate candidates. If tools cannot run, report the exact tool error instead of claiming completion. The turn is not complete until {output_path} exists and is valid."
    )
}

fn fresh_internship_search_retry_prompt(prompt: &str, contract: &str, attempt: usize, total: usize) -> String {
    format!("{prompt}{contract}\nThis is a fresh Internship search pass ({attempt} of {total}) because the previous pass did not create the required result file. Perform the public-web search again within the stated limits, then write output/internship-search-results.json exactly according to resultContract in CAREEROS_TASK.json. Preserve source evidence and uncertainty; do not generate CVs or send applications. Validate the JSON file before ending.")
}

fn clear_output_retry_flags(path:&Path, job_id:&str) -> Result<()> {
    let database_conn = db::connect(path)?;
    let conn = db::publication_transaction(&database_conn)?;
    let raw:String = conn.query_row("SELECT payload_json FROM native_jobs WHERE id=?1",[job_id],|row|row.get(0))?;
    let mut payload:Value = serde_json::from_str(&raw)?;
    if let Some(object) = payload.as_object_mut() {
        object.remove("_reuseExistingOutput");
        object.remove("_repairExistingOutputError");
        object.remove("_resumeWithUpdatedSettings");
    }
    conn.execute("UPDATE native_jobs SET payload_json=?2 WHERE id=?1",params![job_id,serde_json::to_string(&payload)?])?;
    conn.commit()?;
    Ok(())
}

fn active_duplicate(conn: &rusqlite::Connection, job_type: &str, payload: &Value, active_key: Option<&str>, exclude_id: Option<&str>) -> Result<Option<String>> {
    let opportunity_id = if job_type == "full_search" { payload.get("opportunityId").and_then(Value::as_str) } else { None };
    Ok(conn.query_row(
        "SELECT id FROM native_jobs
         WHERE status IN ('queued','running') AND (?3 IS NULL OR id<>?3) AND
           (active_key=?1 OR (?2 IS NOT NULL AND job_type='full_search'
             AND json_extract(CASE WHEN json_valid(payload_json) THEN payload_json ELSE '{}' END,'$.opportunityId')=?2))
         ORDER BY created_at,id LIMIT 1",
        params![active_key, opportunity_id, exclude_id], |row| row.get(0),
    ).optional()?)
}

fn active_key_for(request: &EnqueueRequest, payload: &Value) -> Result<Option<String>> {
    if request.job_type == "full_search" {
        if let Some(id) = payload.get("opportunityId").and_then(Value::as_str) {
            return Ok(Some(format!("continue_opportunity:{id}")));
        }
    }
    let job_type = match request.job_type.as_str() {
        "full_run" => "full_search",
        "revision_request" => "material_revision",
        value => value,
    };
    if job_type == "material_revision" {
        let target_id = request.target_id.as_deref().context("材料修订缺少联系人 ID")?;
        let artifact_type = payload.get("artifactType").and_then(Value::as_str)
            .context("材料修订缺少材料类型")?;
        return Ok(Some(format!("material_revision:{target_id}:{artifact_type}")))
    }
    if let Some(target_id) = request.target_id.as_deref() {
        let target_type = request.target_type.as_deref().unwrap_or("target");
        return Ok(Some(format!("{job_type}:{target_type}:{target_id}")))
    }
    match job_type {
        "full_search" | "research_pi" | "internship_search" | "opportunity_health" => {
            let query = payload.get("query").and_then(Value::as_str).unwrap_or("").trim();
            let normalized_query = query.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            let digest = format!("{:x}", Sha256::digest(normalized_query.as_bytes()));
            Ok(Some(format!("{job_type}:query:{}", &digest[..24])))
        }
        "follow_up_scan" | "preference_rebuild" => Ok(Some(format!("{job_type}:global"))),
        _ => Ok(None),
    }
}

fn timeout_seconds_for(job_type: &str) -> i64 {
    match job_type {
        "full_run" | "full_search" | "research_pi" | "internship_search" => 2 * 60 * 60,
        "revision_request" | "material_revision" => 60 * 60,
        "reply_followup" | "checklist_refresh" | "follow_up_scan"
        | "opportunity_health" | "pi_verification" => 45 * 60,
        "preference_rebuild" => 10 * 60,
        _ => 60 * 60,
    }
}

fn migrate_legacy_internship_search_payload(payload: &mut Value) -> bool {
    let Some(object) = payload.as_object_mut() else { return false };
    let legacy_prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .is_some_and(|prompt| {
            prompt.contains("input/channel-results.json")
                || prompt.contains("Combine the normalized results")
        });
    if !legacy_prompt {
        return false
    }
    let query = object
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("the saved Internship search request");
    object.insert(
        "prompt".into(),
        Value::String(format!(
            "Search for current industry internships matching this request: {query}. Use Codex web search to discover public recruitment information, including accessible LinkedIn and Twitter / X posts. Do not install or invoke channel tools, connect social accounts, or bypass login restrictions. Use official company career pages or official ATS records as primary evidence; keep opportunities supported only by public posts or search snippets unverified and state any access or freshness limits. Exclude postdoctoral, doctoral, faculty and regular full-time roles. Check hard eligibility requirements against the independent Internship profile; missing facts are uncertain, not a reason to stop discovery. Return no more than 20 discovered and 10 saved review-only opportunities with application checklists. Do not create a CV, contact anyone or submit an application."
        )),
    );
    object.insert(
        "searchContractVersion".into(),
        Value::String(INTERNSHIP_SEARCH_CONTRACT_VERSION.into()),
    );
    true
}

fn model_default_type(job_type: &str) -> &str {
    match job_type {
        "internship_search" => "full_search",
        "full_run" | "full_search" => "full_search",
        "research_pi" => "research_pi",
        "revision_request" | "material_revision" => "material_revision",
        "reply_followup" => "reply_followup",
        _ => "maintenance",
    }
}

fn resolve_model_snapshot(
    conn: &rusqlite::Connection,
    request: &EnqueueRequest,
) -> Result<(String, Option<String>, String, String)> {
    let default_type = model_default_type(&request.job_type);
    let defaults: (String, Option<String>, String, String) = conn.query_row(
        "SELECT provider_id, account_id, model_id, reasoning
         FROM task_model_defaults WHERE task_type=?1",
        [default_type],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let provider_id = request.provider_id.clone().unwrap_or_else(|| defaults.0.clone());
    let account_id = if let Some(account_id) = request.account_id.clone() {
        Some(account_id)
    } else if provider_id == defaults.0 {
        defaults.1.clone()
    } else {
        conn.query_row(
            "SELECT id FROM provider_accounts
             WHERE provider_id=?1 AND enabled=1 ORDER BY updated_at DESC,id LIMIT 1",
            [&provider_id],
            |row| row.get(0),
        ).optional()?
    };
    let model_id = if let Some(model_id) = request.model_id.clone() {
        model_id
    } else if provider_id == defaults.0 {
        defaults.2.clone()
    } else {
        conn.query_row(
            "SELECT id FROM provider_models
             WHERE provider_id=?1 AND enabled=1 ORDER BY display_name,id LIMIT 1",
            [&provider_id],
            |row| row.get(0),
        ).context("所选服务商没有已启用模型")?
    };
    let reasoning = request.reasoning.clone().unwrap_or_else(|| {
        if provider_id == defaults.0 { defaults.3.clone() } else { "high".into() }
    });
    let enabled: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM model_providers p JOIN provider_models m ON m.provider_id=p.id
            WHERE p.id=?1 AND m.id=?2 AND p.enabled=1 AND m.enabled=1
              AND (p.id='openai' OR EXISTS(
                  SELECT 1 FROM provider_accounts a
                  WHERE a.provider_id=p.id AND a.enabled=1
                    AND (?3 IS NULL OR a.id=?3)
              ))
         )",
        params![provider_id, model_id, account_id],
        |row| row.get(0),
    )?;
    if !enabled {
        bail!("所选服务商或模型尚未启用")
    }
    Ok((provider_id, account_id, model_id, reasoning))
}

fn recover_interrupted_jobs(path: &Path) -> Result<()> {
    let conn = db::connect(path)?;
    conn.execute(
        "UPDATE native_jobs SET status='cancelled',message='已取消',
          finished_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),lease_owner=NULL,lease_expires_at=NULL
         WHERE cancel_requested=1 AND status IN ('running','queued')
           AND (status='queued' OR lease_expires_at IS NULL OR lease_expires_at<=strftime('%Y-%m-%dT%H:%M:%SZ','now'))", [],
    )?;
    conn.execute(
        "UPDATE native_jobs
         SET status='queued', message='应用重启，正在恢复原线程',
             started_at=NULL, timeout_at=NULL, heartbeat_at=NULL,
             lease_owner=NULL, lease_expires_at=NULL,
             updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE status='running' AND cancel_requested=0
           AND (lease_expires_at IS NULL OR lease_expires_at<=strftime('%Y-%m-%dT%H:%M:%SZ','now'))",
        [],
    )?;
    Ok(())
}

fn reclaim_expired_jobs(path: &Path, current_worker_id: &str) -> Result<usize> {
    let mut conn = db::connect(path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let expired = {
        let mut statement = tx.prepare(
            "SELECT id,
                    CASE WHEN timeout_at IS NOT NULL
                              AND timeout_at<=strftime('%Y-%m-%dT%H:%M:%SZ','now')
                         THEN 1 ELSE 0 END, cancel_requested
             FROM native_jobs
             WHERE status='running'
               AND lease_expires_at IS NOT NULL
               AND lease_expires_at<=strftime('%Y-%m-%dT%H:%M:%SZ','now')
               AND (lease_owner IS NULL OR lease_owner<>?1)",
        )?;
        statement.query_map([current_worker_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0, row.get::<_, i64>(2)? != 0))
        })?.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (job_id, timed_out, cancelled) in &expired {
        if *cancelled {
            tx.execute("UPDATE native_jobs SET status='cancelled',message='已取消',
                finished_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),heartbeat_at=NULL,lease_owner=NULL,lease_expires_at=NULL,
                updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE id=?1 AND status='running'",[job_id])?;
            insert_event(&tx,job_id,"cancelled",None,"已取消",json!({}))?;
        } else if *timed_out {
            tx.execute(
                "UPDATE native_jobs
                 SET status='failed',progress=100,message='失联任务已超时',
                     error='任务租约失效且超过最长执行时间',finished_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),
                     heartbeat_at=NULL,lease_owner=NULL,lease_expires_at=NULL,
                     updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
                 WHERE id=?1 AND status='running'",
                [job_id],
            )?;
            insert_event(&tx, job_id, "timed_out", Some(100), "失联任务已超时", json!({}))?;
        } else {
            tx.execute(
                "UPDATE native_jobs
                 SET status='queued',progress=0,message='任务租约失联，已回收到队列',
                     attempt=attempt+1,started_at=NULL,timeout_at=NULL,heartbeat_at=NULL,
                     lease_owner=NULL,lease_expires_at=NULL,
                     updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
                 WHERE id=?1 AND status='running'",
                [job_id],
            )?;
            insert_event(&tx, job_id, "lease_recovered", Some(0), "失联任务已回收到队列", json!({}))?;
        }
    }
    tx.commit()?;
    Ok(expired.len())
}

fn claim_next_job(path: &Path, worker_id: &str) -> Result<Option<JobSummary>> {
    let mut conn = db::connect(path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let id: Option<String> = tx
        .query_row(
            "SELECT id FROM native_jobs WHERE status='queued' AND cancel_requested=0 ORDER BY created_at, id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(id) = id else {
        tx.commit()?;
        return Ok(None);
    };
    let changed = tx.execute(
        "UPDATE native_jobs
         SET status='running', progress=1, message='正在启动',
             started_at=COALESCE(started_at,strftime('%Y-%m-%dT%H:%M:%SZ','now')),
             timeout_at=strftime('%Y-%m-%dT%H:%M:%SZ','now','+' || timeout_seconds || ' seconds'),
             heartbeat_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),
             lease_owner=?2,
             lease_expires_at=strftime('%Y-%m-%dT%H:%M:%SZ','now','+' || ?3 || ' seconds'),
             updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE id=?1 AND status='queued'",
        params![id,worker_id,LEASE_DURATION_SECONDS],
    )?;
    if changed != 1 {
        tx.commit()?;
        return Ok(None);
    }
    tx.execute(
        "INSERT INTO native_job_events(job_id,event_type,progress,message) VALUES(?1,'running',1,'开始执行')",
        [&id],
    )?;
    let job = tx.query_row(
        "SELECT id, job_type, target_id, status, progress, message, provider_id,
                account_id, model_id, reasoning, thread_id, error, created_at, started_at, finished_at
         FROM native_jobs WHERE id=?1",
        [&id],
        |row| {
            Ok(JobSummary {
                id: row.get(0)?, job_type: row.get(1)?, target_id: row.get(2)?,
                result_target_ids: Vec::new(),
                status: row.get(3)?, progress: row.get(4)?, message: row.get(5)?,
                provider_id: row.get(6)?, account_id: row.get(7)?, model_id: row.get(8)?, reasoning: row.get(9)?,
                thread_id: row.get(10)?, error: row.get(11)?, created_at: row.get(12)?,
                started_at: row.get(13)?, finished_at: row.get(14)?,
                request_summary: None, prompt: None, max_results: None,
                events: Vec::new(),
            })
        },
    )?;
    tx.commit()?;
    Ok(Some(job))
}

fn load_payload(path: &Path, job_id: &str) -> Result<Value> {
    let conn = db::connect(path)?;
    let payload: String = conn.query_row("SELECT payload_json FROM native_jobs WHERE id=?1", [job_id], |row| row.get(0))?;
    Ok(serde_json::from_str(&payload)?)
}

fn is_cancel_requested(path: &Path, job_id: &str) -> Result<bool> {
    let conn = db::connect(path)?;
    Ok(conn.query_row("SELECT cancel_requested FROM native_jobs WHERE id=?1", [job_id], |row| row.get::<_, i64>(0))? != 0)
}

fn load_timeout_seconds(path: &Path, job_id: &str) -> Result<u64> {
    let conn = db::connect(path)?;
    let value: i64 = conn.query_row(
        "SELECT timeout_seconds FROM native_jobs WHERE id=?1",
        [job_id],
        |row| row.get(0),
    )?;
    u64::try_from(value).ok().filter(|value| *value > 0)
        .context("任务超时配置无效")
}

fn refresh_job_lease(path: &Path, job_id: &str, worker_id: &str) -> Result<()> {
    let database_conn = db::connect(path)?;
    let conn = db::publication_transaction(&database_conn)?;
    let changed = conn.execute(
        "UPDATE native_jobs
         SET heartbeat_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),
             lease_expires_at=strftime('%Y-%m-%dT%H:%M:%SZ','now','+' || ?3 || ' seconds'),
             updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE id=?1 AND status='running' AND lease_owner=?2",
        params![job_id,worker_id,LEASE_DURATION_SECONDS],
    )?;
    if changed != 1 {
        bail!("任务租约已失效，停止旧执行器")
    }
    conn.commit()?;
    Ok(())
}

fn update_progress(path: &Path, job_id: &str, progress: i64, message: &str) -> Result<()> {
    let database_conn = db::connect(path)?;
    let conn = db::publication_transaction(&database_conn)?;
    conn.execute(
        "UPDATE native_jobs SET progress=?2,message=?3,updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE id=?1 AND status='running'",
        params![job_id, progress.clamp(0, 100), message],
    )?;
    insert_event(&conn, job_id, "progress", Some(progress), message, json!({}))?;
    conn.commit()?;
    Ok(())
}

fn update_activity(path: &Path, job_id: &str, message: &str) -> Result<()> {
    let database_conn = db::connect(path)?;
    let conn = db::publication_transaction(&database_conn)?;
    let changed = conn.execute(
        "UPDATE native_jobs SET message=?2,updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE id=?1 AND status='running' AND COALESCE(message,'')<>?2",
        params![job_id, message],
    )?;
    if changed == 1 {
        insert_event(&conn, job_id, "activity", None, message, json!({}))?;
    }
    conn.commit()?;
    Ok(())
}

fn save_runtime_checkpoint(
    path: &Path,
    job_id: &str,
    thread_id: &str,
    turn_id: Option<&str>,
) -> Result<()> {
    let conn = db::connect(path)?;
    let tx = db::publication_transaction(&conn)?;
    tx.execute(
        "UPDATE native_jobs SET thread_id=?2,updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE id=?1",
        params![job_id, thread_id],
    )?;
    tx.execute(
        "INSERT INTO native_job_runtime(job_id,turn_id) VALUES(?1,?2)
         ON CONFLICT(job_id) DO UPDATE SET turn_id=excluded.turn_id,
             updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')",
        params![job_id, turn_id],
    )?;
    tx.commit()?;
    Ok(())
}

fn load_runtime_checkpoint(path: &Path, job_id: &str) -> Result<Option<(String, Option<String>)>> {
    let conn = db::connect(path)?;
    Ok(conn
        .query_row(
            "SELECT j.thread_id,r.turn_id
             FROM native_jobs j LEFT JOIN native_job_runtime r ON r.job_id=j.id
             WHERE j.id=?1 AND j.thread_id IS NOT NULL",
            [job_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

fn finish_job(
    path: &Path,
    job_id: &str,
    status: &str,
    message: &str,
    result: Option<Value>,
    error: Option<String>,
) -> Result<()> {
    let mut conn = db::connect(path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let identity = EXECUTION.try_with(Clone::clone).context("任务完成缺少执行身份")?;
    let cancelled: bool = tx.query_row("SELECT cancel_requested<>0 FROM native_jobs WHERE id=?1", [job_id], |r| r.get(0))?;
    let (status, message) = if cancelled { ("cancelled", "已取消；此前已保存的结果保留") } else { (status, message) };
    let changed = tx.execute(
        "UPDATE native_jobs
         SET status=?2, progress=CASE WHEN ?2 IN ('needs_review','completed','failed','cancelled') THEN 100 ELSE progress END,
             message=?3, result_json=?4, error=?5,
             finished_at=strftime('%Y-%m-%dT%H:%M:%SZ','now'),
             heartbeat_at=NULL,lease_owner=NULL,lease_expires_at=NULL,
             updated_at=strftime('%Y-%m-%dT%H:%M:%SZ','now')
         WHERE id=?1 AND status='running' AND lease_owner=?6 AND attempt=?7",
        params![job_id, status, message, result.map(|value| value.to_string()), error, identity.worker_id, identity.attempt],
    )?;
    if changed == 1 {
        insert_event(&tx, job_id, status, Some(100), message, json!({}))?;
    }
    tx.commit()?;
    Ok(())
}

fn insert_event(
    conn: &rusqlite::Connection,
    job_id: &str,
    event_type: &str,
    progress: Option<i64>,
    message: &str,
    payload: Value,
) -> Result<()> {
    conn.execute(
        "INSERT INTO native_job_events(job_id,event_type,progress,message,payload_json)
         VALUES(?1,?2,?3,?4,?5)",
        params![job_id, event_type, progress, message, payload.to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn edited_revision_retry_uses_one_instruction_for_contract_and_history() -> Result<()> {
        for job_type in ["material_revision", "revision_request"] {
            let temp = tempfile::tempdir()?;
            let paths = materials::tests::publication_fixture(temp.path())?;
            let conn = db::connect(&paths.database)?;
            conn.execute_batch(include_str!("../migrations/0011_scheduler_leases.sql"))?;
            let scheduler = Scheduler::new(paths.clone(),Arc::new(CodexManager::new(paths.clone())),None);
            let id = scheduler.enqueue(EnqueueRequest {
                job_type:job_type.into(),target_type:Some("contact_target".into()),target_id:Some("target".into()),
                prompt:Some("Revise the email. User request: remove research detail.".into()),
                payload:Some(json!({"artifactType":"email_en","instruction":"remove research detail"})),
                provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:Some("original-thread".into()),
            })?;
            conn.execute("UPDATE native_jobs SET status='failed' WHERE id=?1",[&id])?;
            let instruction = "Keep the research detail and clarify the closing sentence.";
            scheduler.retry_with_options(RetryJobRequest { job_id:id.clone(),prompt:Some(instruction.into()),
                provider_id:None,model_id:None,reasoning:None,max_results:None })?;
            let payload = load_payload(&paths.database,&id)?;
            assert_eq!(payload["prompt"],instruction);
            assert_eq!(payload["instruction"],instruction);
            let workspace = paths.workspaces.join(&id);
            let prepared = materials::prepare_revision_workspace(&paths,&workspace,"target","email_en",revision_instruction(&payload))?;
            let contract:Value = serde_json::from_slice(&fs::read(workspace.join("CAREEROS_TASK.json"))?)?;
            assert_eq!(contract["userInstruction"],instruction);
            fs::write(workspace.join("output/email.md"),"Dear Professor, I would welcome a discussion of the documented research fit.")?;
            fs::write(workspace.join("output/change-set.json"),br#"{"summary":"Clarified closing"}"#)?;
            let applied = materials::apply_agent_revision(&paths,&workspace,"target","email_en",&prepared.base_sha256,
                &id,"test",None,None,revision_instruction(&payload)).await?;
            let note:String = conn.query_row("SELECT note FROM artifact_revisions WHERE id=?1",[&applied.revision_id],|r|r.get(0))?;
            let signal:String = conn.query_row("SELECT signal_json FROM preference_observations WHERE revision_id=?1",[&applied.revision_id],|r|r.get(0))?;
            assert_eq!(note,instruction);
            assert_eq!(serde_json::from_str::<Value>(&signal)?["instruction"],instruction);
        }
        assert_eq!(revision_instruction(&json!({"prompt":"legacy prompt"})),Some("legacy prompt"));
        assert_eq!(revision_instruction(&json!({"prompt":"wrapper","instruction":"original requirement"})),Some("original requirement"));
        Ok(())
    }

    #[tokio::test]
    async fn changed_revision_settings_keep_original_input_and_reject_newer_materials() -> Result<()> {
        for artifact in ["email_en", "cv_data"] {
            for change in ["prompt", "reasoning", "provider"] {
                let temp = tempfile::tempdir()?;
                let paths = materials::tests::publication_fixture(temp.path())?;
                let conn = db::connect(&paths.database)?;
                conn.execute_batch(include_str!("../migrations/0011_scheduler_leases.sql"))?;
                install_deepseek_provider(&paths.database)?;
                let scheduler = Scheduler::new(paths.clone(),Arc::new(CodexManager::new(paths.clone())),None);
                let id = scheduler.enqueue(EnqueueRequest {
                    job_type:"material_revision".into(),target_type:Some("contact_target".into()),target_id:Some("target".into()),
                    prompt:Some("Improve the source-backed description.".into()),
                    payload:Some(json!({"artifactType":artifact,"instruction":"Improve the source-backed description."})),
                    provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:Some("original-thread".into()),
                })?;
                let first = claim_next_job(&paths.database,&scheduler.worker_id)?.context("Initial job not queued")?;
                let workspace = paths.workspaces.join(&id);
                fs::create_dir_all(&workspace)?;
                let original = prepare_revision_for_run(&paths,&workspace,&first,&load_payload(&paths.database,&id)?)?;
                persist_revision_base_sha256(&paths.database,&id,&original.base_sha256)?;
                let filename = if artifact == "cv_data" { "cv-data.json" } else { "email.md" };
                let input_path = workspace.join("input/current").join(filename);
                let original_input = fs::read(&input_path)?;
                let original_profile = fs::read(workspace.join("profile/.snapshot-complete"))?;
                conn.execute("UPDATE native_jobs SET status='failed' WHERE id=?1",[&id])?;
                scheduler.retry_with_options(RetryJobRequest {
                    job_id:id.clone(),prompt:(change=="prompt").then(||"Clarify the final sentence instead.".into()),
                    provider_id:(change=="provider").then(||"deepseek".into()),
                    model_id:(change=="provider").then(||"deepseek:deepseek-chat".into()),
                    reasoning:(change=="reasoning").then(||"medium".into()),max_results:None,
                })?;
                let mut retry = claim_next_job(&paths.database,&scheduler.worker_id)?.context("Retry not queued")?;
                let payload = load_payload(&paths.database,&id)?;
                assert!(payload.get("_reuseExistingOutput").is_none());
                let resumed = prepare_revision_for_run(&paths,&workspace,&retry,&payload)?;
                assert_eq!(resumed.base_sha256,original.base_sha256);
                assert_eq!(fs::read(&input_path)?,original_input);
                assert_eq!(fs::read(workspace.join("profile/.snapshot-complete"))?,original_profile);
                let contract:Value = serde_json::from_slice(&fs::read(workspace.join("CAREEROS_TASK.json"))?)?;
                assert_eq!(contract["baseSha256"],original.base_sha256);
                assert_eq!(contract["userInstruction"],payload["instruction"]);
                // Exercise the actual run entry: conflict must stop before output
                // removal or another Agent call, including after a provider switch.
                fs::write(workspace.join("output").join(filename),"Previous proposal")?;
                fs::write(paths.generated.join(filename),"A newer user material version")?;
                // If the guard regresses, fail model lookup rather than invoking
                // any real provider from an offline regression fixture.
                retry.model_id = Some("test-missing-model-must-not-be-resolved".into());
                let error = scheduler.execute_job_inner(&retry).await.err().context("Changed live base must stop the retry")?;
                assert!(error.to_string().contains("SHA-256"),"{artifact}/{change}: {error:#}");
                assert_eq!(fs::read(&input_path)?,original_input);
                assert_eq!(fs::read_to_string(workspace.join("output").join(filename))?,"Previous proposal");
                assert_eq!(fs::read_to_string(paths.generated.join(filename))?,"A newer user material version");
                assert_eq!(load_payload(&paths.database,&id)?["_baseSha256"],original.base_sha256);
            }
        }
        Ok(())
    }

    #[test]
    fn old_revision_without_trusted_hash_and_modified_input_cannot_be_rebased() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = materials::tests::publication_fixture(temp.path())?;
        let conn = db::connect(&paths.database)?;
        conn.execute_batch(include_str!("../migrations/0011_scheduler_leases.sql"))?;
        let scheduler = Scheduler::new(paths.clone(),Arc::new(CodexManager::new(paths.clone())),None);
        let id = scheduler.enqueue(EnqueueRequest {
            job_type:"material_revision".into(),target_type:Some("contact_target".into()),target_id:Some("target".into()),
            prompt:Some("Revise email".into()),payload:Some(json!({"artifactType":"email_en"})),
            provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:None,
        })?;
        let job = claim_next_job(&paths.database,&scheduler.worker_id)?.context("Job not queued")?;
        let workspace = paths.workspaces.join(&id);
        let prepared = materials::prepare_revision_workspace(&paths,&workspace,"target","email_en",None)?;
        let input = workspace.join("input/current/email.md");
        let original = fs::read(&input)?;
        let error = prepare_revision_for_run(&paths,&workspace,&job,&load_payload(&paths.database,&id)?).err().context("Old task without trusted hash must not silently restart")?;
        assert!(error.to_string().contains("请重新发起任务"));
        assert_eq!(fs::read(&input)?,original);
        let payload = json!({"artifactType":"email_en","_baseSha256":prepared.base_sha256,"instruction":"New instruction"});
        fs::write(&input,"Modified by Agent")?;
        let error = prepare_revision_for_run(&paths,&workspace,&job,&payload).err().context("Modified original input must not be accepted")?;
        assert!(error.to_string().contains("SHA-256"));
        assert_eq!(fs::read(&paths.generated.join("email.md"))?,original);
        assert_eq!(fs::read_to_string(input)?,"Modified by Agent");
        Ok(())
    }

    #[test]
    fn changed_search_retry_synchronizes_instruction_but_preserves_query_and_facts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = materials::tests::publication_fixture(temp.path())?;
        let conn = db::connect(&paths.database)?;
        conn.execute_batch(include_str!("../migrations/0011_scheduler_leases.sql"))?;
        let scheduler = Scheduler::new(paths.clone(),Arc::new(CodexManager::new(paths.clone())),None);
        let facts = json!({"organization":"Original University","title":"Original role"});
        let id = scheduler.enqueue(EnqueueRequest {
            job_type:"full_search".into(),target_type:Some("search".into()),target_id:None,
            prompt:Some("Find the official application route.".into()),
            payload:Some(json!({"query":"Original search request","instruction":"Find a PI first","opportunity":facts})),
            provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:None,
        })?;
        conn.execute("UPDATE native_jobs SET status='failed' WHERE id=?1",[&id])?;
        let prompt = "Verify the deadline first, then find the official application route.";
        scheduler.retry_with_options(RetryJobRequest { job_id:id.clone(),prompt:Some(prompt.into()),provider_id:None,model_id:None,reasoning:None,max_results:None })?;
        let payload = load_payload(&paths.database,&id)?;
        assert_eq!(payload["instruction"],prompt);
        assert_eq!(payload["prompt"],prompt);
        assert_eq!(payload["query"],"Original search request");
        assert_eq!(payload["opportunity"],facts);
        let workspace = paths.workspaces.join(&id);
        materials::prepare_general_workspace(&paths,&workspace,None,"full_search",&payload)?;
        let request:Value = serde_json::from_slice(&fs::read(workspace.join("input/request.json"))?)?;
        assert_eq!(request["instruction"],prompt);
        assert_eq!(request["opportunity"],facts);
        let claimed = claim_next_job(&paths.database,&scheduler.worker_id)?.context("Retry not queued")?;
        assert_eq!(claimed.id,id);
        // The worker claim deliberately omits presentation fields; assert against
        // the same database projection consumed by the Agent-center UI.
        let visible = db::job_groups(&paths.database,10)?.running.into_iter()
            .find(|job| job.id==id).context("Retried task missing from running UI group")?;
        assert_eq!(visible.request_summary.as_deref(),Some("Original search request"));
        assert_eq!(visible.prompt.as_deref(),Some(prompt));
        Ok(())
    }

    #[tokio::test]
    async fn invalid_revision_output_repairs_once_against_the_saved_baseline() -> Result<()> {
        for failure in ["missing_both", "missing_replacement", "bad_json", "empty_summary", "wrong_schema"] {
            let temp = tempfile::tempdir()?;
            let paths = materials::tests::publication_fixture(temp.path())?;
            let conn = db::connect(&paths.database)?;
            conn.execute_batch(include_str!("../migrations/0011_scheduler_leases.sql"))?;
            let workspace = paths.workspaces.join("repair-test");
            let prepared = materials::prepare_revision_workspace(&paths,&workspace,"target","email_en",Some("Clarify the closing"))?;
            let baseline = fs::read(workspace.join("input/current/email.md"))?;
            let replacement = "Dear Professor, I would welcome a discussion of the documented research fit.";
            if !matches!(failure,"missing_both"|"missing_replacement") {
                fs::write(workspace.join("output/email.md"),replacement)?;
            }
            if failure != "missing_both" {
                let changes = match failure {
                    "bad_json" => "{",
                    "empty_summary" => r#"{"summary":" "}"#,
                    "wrong_schema" => r#"{"schemaVersion":99,"summary":"Closing"}"#,
                    _ => r#"{"summary":"Closing"}"#,
                };
                fs::write(workspace.join("output/change-set.json"),changes)?;
            }
            let payload=json!({"prompt":"Clarify the closing","artifactType":"email_en","_baseSha256":prepared.base_sha256});
            conn.execute("INSERT INTO native_jobs(id,job_type,target_id,status,payload_json,thread_id) VALUES('repair-test','material_revision','target','failed',?1,'original-thread')",[payload.to_string()])?;
            let scheduler = Scheduler::new(paths.clone(),Arc::new(CodexManager::new(paths.clone())),None);
            scheduler.retry("repair-test")?;
            let retry_payload=load_payload(&paths.database,"repair-test")?;
            assert_eq!(retry_payload["_reuseExistingOutput"],true,"{failure}");
            assert_eq!(retry_payload["_baseSha256"],prepared.base_sha256);
            let repairs=std::cell::Cell::new(0);
            let applied=with_bounded_revision_repairs(
                || materials::apply_agent_revision(&paths,&workspace,"target","email_en",&prepared.base_sha256,"repair-test","test",None,None,Some("Clarify the closing")),
                |error, count| {
                    assert!(error.is::<materials::InvalidRevisionOutput>(),"{error:#}");
                    repairs.set(count);
                    let result=(|| -> Result<()> {
                        let live=materials::verify_agent_revision_base(&paths,"target","email_en",&prepared.base_sha256)?;
                        materials::preserve_revision_output(&workspace,&live)?;
                        fs::write(workspace.join("output/email.md"),replacement)?;
                        fs::write(workspace.join("output/change-set.json"),br#"{"summary":"Clarified closing"}"#)?;
                        Ok(())
                    })();
                    std::future::ready(result)
                },
            ).await?;
            assert_eq!(repairs.get(),1);
            assert_eq!(fs::read(workspace.join("input/current/email.md"))?,baseline);
            assert_eq!(fs::read_to_string(paths.data_root.join(applied.artifact_path))?,replacement);
        }
        Ok(())
    }

    #[tokio::test]
    async fn revision_repair_is_bounded_and_changed_bases_never_call_repair() -> Result<()> {
        let attempts=std::cell::Cell::new(0);
        let repairs=std::cell::Cell::new(0);
        let result:Result<()> = with_bounded_revision_repairs(|| {
            attempts.set(attempts.get()+1);
            std::future::ready(Err(materials::InvalidRevisionOutput("invalid JSON".into()).into()))
        }, |_,count| { repairs.set(count); std::future::ready(Ok(())) }).await;
        assert!(result.unwrap_err().is::<materials::InvalidRevisionOutput>());
        assert_eq!((attempts.get(),repairs.get()),(3,2));

        let temp=tempfile::tempdir()?;
        let paths=materials::tests::publication_fixture(temp.path())?;
        let workspace=paths.workspaces.join("conflict");
        let prepared=materials::prepare_revision_workspace(&paths,&workspace,"target","email_en",None)?;
        fs::write(paths.generated.join("email.md"),"A newer user version")?;
        let repairs=std::cell::Cell::new(0);
        let result=with_bounded_revision_repairs(
            || materials::apply_agent_revision(&paths,&workspace,"target","email_en",&prepared.base_sha256,"conflict","test",None,None,None),
            |_,_| { repairs.set(repairs.get()+1); std::future::ready(Ok(())) },
        ).await;
        assert!(result.unwrap_err().to_string().contains("SHA-256"));
        assert_eq!(repairs.get(),0);
        assert_eq!(fs::read_to_string(paths.generated.join("email.md"))?,"A newer user version");
        let result:Result<()> = with_bounded_revision_repairs(
            || std::future::ready(Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())),
            |_,_| { repairs.set(repairs.get()+1); std::future::ready(Ok(())) },
        ).await;
        assert!(result.unwrap_err().is::<std::io::Error>());
        assert_eq!(repairs.get(),0);
        assert!(revision_base_sha256(&json!({})).is_err());
        assert!(!has_saved_revision_baseline(&paths,"conflict","material_revision",&json!({})));
        Ok(())
    }

    #[test]
    fn cv_repair_is_bounded_and_does_not_retry_publication_or_base_conflicts() {
        let error=anyhow::Error::new(crate::typst::CvLayoutError("3 pages; overflow".into())).context("preflight");
        assert!(cv_layout_repair_allowed(&error,0));
        assert!(cv_layout_repair_allowed(&error,1));
        assert!(!cv_layout_repair_allowed(&error,2));
        assert!(!cv_layout_repair_allowed(&anyhow::anyhow!("SQLite publication failed"),0));
        assert!(!cv_layout_repair_allowed(&anyhow::anyhow!("base changed"),0));
        let prompt=cv_layout_repair_prompt(&error);
        assert!(prompt.contains("SAME CV revision thread"));
        assert!(prompt.contains("Do not browse"));
        assert!(prompt.contains("unchanged input/current baseline"));
    }

    #[tokio::test]
    async fn cancellation_recovery_and_stale_owner_cannot_publish_or_finish() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let conn = db::connect(&scheduler.db_path)?;
        conn.execute("INSERT INTO native_jobs(id,job_type,status,provider_id) VALUES('fenced','test_delay','queued','openai')",[])?;
        claim_next_job(&scheduler.db_path,&scheduler.worker_id)?.context("claim")?;
        let attempt = conn.query_row("SELECT attempt FROM native_jobs WHERE id='fenced'",[],|r|r.get(0))?;
        let identity = ExecutionIdentity {job_id:"fenced".into(),worker_id:scheduler.worker_id.clone(),attempt};
        EXECUTION.scope(identity.clone(), async {
            let tx = db::publication_transaction(&conn)?;
            tx.commit()?;
            conn.execute("UPDATE native_jobs SET cancel_requested=1 WHERE id='fenced'",[])?;
            assert!(db::publication_transaction(&conn).is_err());
            finish_job(&scheduler.db_path,"fenced","needs_review","done",None,None)?;
            assert_eq!(conn.query_row("SELECT status FROM native_jobs WHERE id='fenced'",[],|r|r.get::<_,String>(0))?,"cancelled");
            Ok::<_,anyhow::Error>(())
        }).await?;
        conn.execute("UPDATE native_jobs SET status='running',cancel_requested=1,lease_expires_at=NULL WHERE id='fenced'",[])?;
        recover_interrupted_jobs(&scheduler.db_path)?;
        assert_eq!(conn.query_row("SELECT status FROM native_jobs WHERE id='fenced'",[],|r|r.get::<_,String>(0))?,"cancelled");
        conn.execute("UPDATE native_jobs SET status='running',cancel_requested=0,lease_owner='new-owner',attempt=attempt+1,lease_expires_at='2999-01-01T00:00:00Z' WHERE id='fenced'",[])?;
        recover_interrupted_jobs(&scheduler.db_path)?;
        EXECUTION.scope(identity, async {
            assert!(db::publication_transaction(&conn).is_err());
            finish_job(&scheduler.db_path,"fenced","failed","old owner stopped",None,None)?;
            Ok::<_,anyhow::Error>(())
        }).await?;
        assert_eq!(conn.query_row("SELECT status||':'||lease_owner FROM native_jobs WHERE id='fenced'",[],|r|r.get::<_,String>(0))?,"running:new-owner");
        conn.execute("UPDATE native_jobs SET cancel_requested=1,lease_expires_at='2000-01-01T00:00:00Z',timeout_at='2000-01-01T00:00:00Z' WHERE id='fenced'",[])?;
        reclaim_expired_jobs(&scheduler.db_path,&scheduler.worker_id)?;
        assert_eq!(conn.query_row("SELECT status FROM native_jobs WHERE id='fenced'",[],|r|r.get::<_,String>(0))?,"cancelled");
        Ok(())
    }
    use tempfile::TempDir;

    fn test_paths(temp: &TempDir) -> AppPaths {
        let root = temp.path().to_path_buf();
        AppPaths {
            database: root.join("database/careeros.sqlite3"),
            generated: root.join("generated"), profile: root.join("profile"),
            workspaces: root.join("workspaces"), codex_home: root.join("codex"),
            backups: root.join("backups"), cache: root.join("cache"), logs: root.join("logs"),
            runtime: root.join("runtime"),
            data_root: root,
        }
    }

    fn setup_test_scheduler(temp: &TempDir) -> Result<Arc<Scheduler>> {
        let paths = test_paths(temp);
        paths.ensure()?;
        let conn = db::connect(&paths.database)?;
        conn.execute_batch(include_str!("../migrations/0001_legacy_foundation.sql"))?;
        conn.execute_batch(include_str!("../migrations/0014_opportunity_shelving.sql"))?;
        conn.execute_batch(include_str!("../migrations/0008_native_desktop.sql"))?;
        conn.execute_batch(include_str!("../migrations/0011_scheduler_leases.sql"))?;
        drop(conn);
        let codex = Arc::new(CodexManager::new(paths.clone()));
        Ok(Arc::new(Scheduler::new(paths, codex, None)))
    }

    #[tokio::test]
    async fn unchanged_saved_cv_is_reviewable_without_model_or_new_revision() -> Result<()> {
        let temp=TempDir::new()?;
        let paths=materials::tests::publication_fixture(temp.path())?;
        let conn=db::connect(&paths.database)?;
        conn.execute_batch(include_str!("../migrations/0011_scheduler_leases.sql"))?;
        let workspace=paths.workspaces.join("unchanged");
        let prepared=materials::prepare_revision_workspace(&paths,&workspace,"target","cv_data",Some("Already satisfied"))?;
        fs::copy(workspace.join("input/current/cv-data.json"),workspace.join("output/cv-data.json"))?;
        fs::write(workspace.join("output/change-set.json"),br#"{"schemaVersion":1,"summary":"No content changes"}"#)?;
        let payload=json!({"prompt":"revise","artifactType":"cv_data","_reuseExistingOutput":true,"_baseSha256":prepared.base_sha256});
        conn.execute("INSERT INTO native_jobs(id,job_type,target_id,status,payload_json) VALUES('unchanged','material_revision','target','queued',?1)",[payload.to_string()])?;
        let codex=Arc::new(CodexManager::new(paths.clone()));
        let scheduler=Scheduler::new(paths,codex,None);
        let job=claim_next_job(&scheduler.db_path,&scheduler.worker_id)?.context("claim")?;
        scheduler.execute_job(job).await;
        let (status,error,result):(String,Option<String>,String)=conn.query_row("SELECT status,error,result_json FROM native_jobs WHERE id='unchanged'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        assert_eq!(status,"needs_review");
        assert!(error.is_none());
        assert_eq!(serde_json::from_str::<Value>(&result)?["revisionOutcome"],"unchanged");
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM artifact_revisions",[],|r|r.get::<_,i64>(0))?,0);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM target_artifact_approvals",[],|r|r.get::<_,i64>(0))?,1);
        Ok(())
    }

    fn install_deepseek_provider(path: &Path) -> Result<()> {
        let conn = db::connect(path)?;
        conn.execute(
            "INSERT INTO model_providers(
                id,display_name,adapter_kind,connection_mode,enabled,built_in,sort_order
             ) VALUES('deepseek','DeepSeek','deepseek_responses','native_responses',1,0,40)",
            [],
        )?;
        conn.execute(
            "INSERT INTO provider_accounts(
                id,provider_id,display_name,auth_kind,secret_keychain_ref,enabled
             ) VALUES('deepseek-active','deepseek','DeepSeek API Key','api_key','deepseek-secret',1)",
            [],
        )?;
        conn.execute(
            "INSERT INTO provider_models(
                id,provider_id,model_slug,display_name,supports_reasoning,supports_tools,enabled
             ) VALUES('deepseek:deepseek-chat','deepseek','deepseek-chat','DeepSeek Chat',1,1,1)",
            [],
        )?;
        Ok(())
    }

    #[test]
    fn explicit_provider_uses_that_providers_account_and_model() -> Result<()> {
        let conn = rusqlite::Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE task_model_defaults(
                task_type TEXT PRIMARY KEY,provider_id TEXT NOT NULL,account_id TEXT,
                model_id TEXT NOT NULL,reasoning TEXT NOT NULL
             );
             CREATE TABLE model_providers(id TEXT PRIMARY KEY,enabled INTEGER NOT NULL);
             CREATE TABLE provider_models(
                id TEXT PRIMARY KEY,provider_id TEXT NOT NULL,display_name TEXT NOT NULL,
                enabled INTEGER NOT NULL
             );
             CREATE TABLE provider_accounts(
                id TEXT PRIMARY KEY,provider_id TEXT NOT NULL,enabled INTEGER NOT NULL,
                updated_at TEXT NOT NULL
             );
             INSERT INTO task_model_defaults VALUES(
                'maintenance','openai','openai-active','openai:gpt-default','xhigh'
             );
             INSERT INTO model_providers VALUES('openai',1),('deepseek',1);
             INSERT INTO provider_models VALUES
                ('openai:gpt-default','openai','GPT Default',1),
                ('deepseek:deepseek-v4-flash','deepseek','DeepSeek V4 Flash',1);
             INSERT INTO provider_accounts VALUES
                ('openai-active','openai',1,'2026-01-01'),
                ('deepseek-active','deepseek',1,'2026-01-02');",
        )?;
        let snapshot = resolve_model_snapshot(
            &conn,
            &EnqueueRequest {
                job_type: "maintenance".into(),
                target_type: None,
                target_id: None,
                prompt: None,
                payload: None,
                provider_id: Some("deepseek".into()),
                account_id: None,
                model_id: None,
                reasoning: None,
                thread_id: None,
            },
        )?;
        assert_eq!(snapshot.0, "deepseek");
        assert_eq!(snapshot.1.as_deref(), Some("deepseek-active"));
        assert_eq!(snapshot.2, "deepseek:deepseek-v4-flash");
        assert_eq!(snapshot.3, "high");
        Ok(())
    }

    #[test]
    fn search_enqueue_keeps_track_profiles_and_retry_snapshots_separate() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        fs::write(scheduler.paths.profile.join("master_profile.json"), b"{\"track\":\"postdoc\"}")?;
        crate::internship::save(&scheduler.paths, crate::internship::InternshipProfile {
            target_roles: "Intern original".into(), ..Default::default()
        })?;
        let mut request = EnqueueRequest { job_type:"internship_search".into(),target_type:Some("search".into()),target_id:None,
            payload:Some(json!({"query":"fixture"})),prompt:None,provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:None };
        let intern = scheduler.enqueue(request.clone())?;
        let snapshot = scheduler.paths.workspaces.join(&intern).join("profile");
        assert!(!snapshot.join("master_profile.json").exists());
        let original = fs::read(snapshot.join("internship.json"))?;
        request.job_type = "full_search".into();
        let postdoc = scheduler.enqueue(request)?;
        let postdoc_snapshot = scheduler.paths.workspaces.join(postdoc).join("profile");
        assert!(postdoc_snapshot.join("master_profile.json").exists());
        assert!(!postdoc_snapshot.join("internship.json").exists());
        crate::internship::save(&scheduler.paths, crate::internship::InternshipProfile {
            target_roles:"Changed profile".into(), ..Default::default()
        })?;
        db::connect(&scheduler.db_path)?.execute("UPDATE native_jobs SET status='failed' WHERE id=?1",[&intern])?;
        scheduler.retry(&intern)?;
        crate::internship::copy_into_workspace(&scheduler.paths,&snapshot)?;
        assert_eq!(fs::read(snapshot.join("internship.json"))?,original);
        Ok(())
    }

    #[test]
    fn enqueue_snapshots_status_and_deduplicates_legacy_continuations_by_id() -> Result<()> {
        let temp=TempDir::new()?;
        let paths=test_paths(&temp);
        crate::migration::initialize(&paths)?;
        let conn=db::connect(&paths.database)?;
        conn.execute("INSERT INTO applications(id,status) VALUES('app','draft')",[])?;
        conn.execute("INSERT INTO contact_targets_v2(id,application_id,name,normalized_name,organization,title,identity_key) VALUES('target','app','Contact','contact','University','Role','fixture')",[])?;
        let codex=Arc::new(CodexManager::new(paths.clone()));
        let scheduler=Scheduler::new(paths.clone(),codex,None);
        let mut request=EnqueueRequest { job_type:"reply_followup".into(),target_type:Some("contact_target".into()),target_id:Some("target".into()),
            payload:Some(json!({"_statusVersion":999})),prompt:None,provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:None };
        let id=scheduler.enqueue(request.clone())?;
        let raw:String=conn.query_row("SELECT payload_json FROM native_jobs WHERE id=?1",[&id],|row|row.get(0))?;
        assert_eq!(serde_json::from_str::<Value>(&raw)?["_statusVersion"],0);
        conn.execute("INSERT INTO native_jobs(id,job_type,status,provider_id,active_key,payload_json) VALUES('legacy-cont','full_search','running','openai','old-query-key',?1)",[json!({"opportunityId":"opp-1"}).to_string()])?;
        request.job_type="full_search".into();request.target_id=None;request.target_type=Some("search".into());
        request.payload=Some(json!({"opportunityId":"opp-1","query":"Renamed title"}));
        assert!(scheduler.enqueue(request).unwrap_err().to_string().contains("legacy-cont"));
        Ok(())
    }

    #[test]
    fn retry_deduplicates_continuations_across_legacy_and_current_keys() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let request = EnqueueRequest { job_type:"full_search".into(),target_type:Some("search".into()),target_id:None,
            payload:Some(json!({"opportunityId":"opp-1","query":"Research role"})),prompt:None,
            provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:None };
        let old = scheduler.enqueue(request.clone())?;
        let conn = db::connect(&scheduler.db_path)?;
        conn.execute("UPDATE native_jobs SET status='failed',active_key='legacy-query-key',thread_id='original-context' WHERE id=?1",[&old])?;
        let new = scheduler.enqueue(request)?;
        assert!(scheduler.retry(&old).unwrap_err().to_string().contains(&new));
        let unchanged:(String,String) = conn.query_row("SELECT status,thread_id FROM native_jobs WHERE id=?1",[&old],|row|Ok((row.get(0)?,row.get(1)?)))?;
        assert_eq!(unchanged,("failed".into(),"original-context".into()));
        conn.execute("UPDATE native_jobs SET status='failed' WHERE id=?1",[&new])?;
        scheduler.retry(&old)?;
        assert!(scheduler.retry(&new).unwrap_err().to_string().contains(&old));
        // Old persisted tasks may even lack an active_key; opportunity ID still wins.
        conn.execute("UPDATE native_jobs SET active_key=NULL WHERE id=?1",[&new])?;
        assert!(scheduler.retry(&new).unwrap_err().to_string().contains(&old));
        conn.execute("UPDATE native_jobs SET status='cancelled' WHERE id=?1",[&old])?;
        scheduler.retry(&new)?;
        assert_eq!(conn.query_row("SELECT status FROM native_jobs WHERE id=?1",[&new],|row|row.get::<_,String>(0))?,"queued");
        Ok(())
    }

    #[test]
    fn live_activity_updates_message_without_faking_progress_or_duplicate_events() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "test_delay".into(), target_type: None, target_id: None,
            prompt: None, payload: Some(json!({"testDelayMs":100})), provider_id: None,
            account_id: None, model_id: None, reasoning: None, thread_id: None,
        })?;
        claim_next_job(&scheduler.paths.database, &scheduler.worker_id)?.context("任务没有进入运行态")?;

        update_activity(&scheduler.paths.database, &job_id, "正在搜索网页：target field")?;
        update_activity(&scheduler.paths.database, &job_id, "正在搜索网页：target field")?;

        let conn = db::connect(&scheduler.paths.database)?;
        let (message, progress): (String, i64) = conn.query_row(
            "SELECT message,progress FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let event_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM native_job_events WHERE job_id=?1 AND event_type='activity'",
            [&job_id],
            |row| row.get(0),
        )?;
        assert_eq!(message, "正在搜索网页：target field");
        assert_eq!(progress, 1);
        assert_eq!(event_count, 1);
        Ok(())
    }

    #[test]
    fn search_finalization_stops_new_research_and_requires_the_contract_file() -> Result<()> {
        let prompt = search_finalization_prompt("full_search", 1, MAX_SEARCH_FINALIZATION_TURNS);
        assert!(prompt.contains("Do not call web search"));
        assert!(prompt.contains("output/search-results.json"));
        assert!(prompt.contains("validate the JSON file"));
        assert!(search_finalization_prompt("internship_search", 1, MAX_SEARCH_FINALIZATION_TURNS)
            .contains("output/internship-search-results.json"));
        let fresh_retry = fresh_internship_search_retry_prompt(
            "Search for AI Infra internships.",
            "\nUse the result contract.",
            1,
            MAX_SEARCH_FINALIZATION_TURNS,
        );
        assert!(fresh_retry.contains("Perform the public-web search again"));
        assert!(fresh_retry.contains("output/internship-search-results.json"));

        let temp = TempDir::new()?;
        let paths = test_paths(&temp);
        let job_id = "job-finalize";
        assert!(!has_reusable_output(&paths, job_id, "full_search"));
        let output = paths.workspaces.join(job_id).join("output");
        fs::create_dir_all(&output)?;
        fs::write(output.join("search-results.json"), b"{}")?;
        assert!(has_reusable_output(&paths, job_id, "full_search"));
        assert!(prompt.contains("omit unfinished materials"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn six_jobs_run_as_five_plus_one() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        scheduler.start()?;
        for _ in 0..6 {
            scheduler.enqueue(EnqueueRequest {
                job_type: "test_delay".into(), target_type: None, target_id: None,
                prompt: None, payload: Some(json!({"testDelayMs":1200})), provider_id: None,
                account_id: None, model_id: None, reasoning: None, thread_id: None,
            })?;
        }
        let mut concurrency = (0, 6);
        for _ in 0..80 {
            let conn = db::connect(&paths.database)?;
            let running: i64 = conn.query_row(
                "SELECT COUNT(*) FROM native_jobs WHERE status='running'",
                [],
                |row| row.get(0),
            )?;
            let queued: i64 = conn.query_row(
                "SELECT COUNT(*) FROM native_jobs WHERE status='queued'",
                [],
                |row| row.get(0),
            )?;
            concurrency = (running, queued);
            if concurrency == (5, 1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(concurrency, (5, 1));

        let mut review_id: Option<String> = None;
        for _ in 0..80 {
            let conn = db::connect(&paths.database)?;
            review_id = conn
                .query_row(
                    "SELECT id FROM native_jobs WHERE status='needs_review' LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if review_id.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let review_id = review_id.context("并发验证任务没有进入待审核状态")?;
        scheduler.approve(&review_id)?;
        let conn = db::connect(&paths.database)?;
        let approved: String = conn.query_row(
            "SELECT status FROM native_jobs WHERE id=?1",
            [&review_id],
            |row| row.get(0),
        )?;
        assert_eq!(approved, "completed");
        drop(conn);
        let mut active = 1_i64;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let conn = db::connect(&paths.database)?;
            active = conn.query_row(
                "SELECT COUNT(*) FROM native_jobs WHERE status IN ('queued','running')",
                [],
                |row| row.get(0),
            )?;
            if active == 0 {
                break;
            }
        }
        assert_eq!(active, 0, "并发验证任务没有在时限内结束");
        scheduler.shutdown();
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(())
    }

    #[test]
    fn duplicate_active_material_task_is_rejected_until_the_first_finishes() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let request = EnqueueRequest {
            job_type: "material_revision".into(),
            target_type: Some("contact_target".into()),
            target_id: Some("target-1".into()),
            prompt: Some("revise".into()),
            payload: Some(json!({"artifactType":"cv_data"})),
            provider_id: None,
            account_id: None,
            model_id: None,
            reasoning: None,
            thread_id: None,
        };
        let first = scheduler.enqueue(request.clone())?;
        let claimed = claim_next_job(&scheduler.paths.database, &scheduler.worker_id)?
            .context("材料任务没有进入运行态")?;
        assert_eq!(claimed.id, first);
        persist_revision_base_sha256(&scheduler.paths.database, &first, "trusted-base-hash")?;
        let duplicate = scheduler.enqueue(request.clone()).unwrap_err();
        assert!(duplicate.to_string().contains(&first));
        let conn = db::connect(&scheduler.paths.database)?;
        let (active_key,payload_raw): (String,String) = conn.query_row(
            "SELECT active_key,payload_json FROM native_jobs WHERE id=?1",
            [&first],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        assert_eq!(active_key, "material_revision:target-1:cv_data");
        assert_eq!(serde_json::from_str::<Value>(&payload_raw)?["_baseSha256"], "trusted-base-hash");
        conn.execute("UPDATE native_jobs SET status='completed' WHERE id=?1", [&first])?;
        drop(conn);
        assert_ne!(scheduler.enqueue(request)?, first);
        Ok(())
    }

    #[tokio::test]
    async fn whole_job_timeout_stops_execution_and_marks_failure() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "test_delay".into(), target_type: None, target_id: None,
            prompt: None, payload: Some(json!({"testDelayMs":2500})), provider_id: None,
            account_id: None, model_id: None, reasoning: None, thread_id: None,
        })?;
        let conn = db::connect(&scheduler.paths.database)?;
        conn.execute("UPDATE native_jobs SET timeout_seconds=1 WHERE id=?1", [&job_id])?;
        drop(conn);
        let claimed = claim_next_job(&scheduler.paths.database, &scheduler.worker_id)?
            .context("超时测试任务没有进入运行态")?;
        scheduler.execute_job(claimed).await;
        let conn = db::connect(&scheduler.paths.database)?;
        let (status,message,lease_owner):(String,String,Option<String>) = conn.query_row(
            "SELECT status,message,lease_owner FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        )?;
        assert_eq!(status, "failed");
        assert!(message.contains("超时"));
        assert!(lease_owner.is_none());
        Ok(())
    }

    #[test]
    fn expired_foreign_lease_is_requeued_or_failed_when_already_timed_out() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "test_delay".into(), target_type: None, target_id: None,
            prompt: None, payload: Some(json!({"testDelayMs":50})), provider_id: None,
            account_id: None, model_id: None, reasoning: None, thread_id: None,
        })?;
        claim_next_job(&scheduler.paths.database, "dead-worker")?
            .context("租约测试任务没有进入运行态")?;
        let conn = db::connect(&scheduler.paths.database)?;
        conn.execute(
            "UPDATE native_jobs
             SET lease_expires_at='2000-01-01T00:00:00Z',timeout_at='2999-01-01T00:00:00Z'
             WHERE id=?1",
            [&job_id],
        )?;
        drop(conn);
        assert_eq!(reclaim_expired_jobs(&scheduler.paths.database, &scheduler.worker_id)?, 1);
        let conn = db::connect(&scheduler.paths.database)?;
        let (status,attempt):(String,i64) = conn.query_row(
            "SELECT status,attempt FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        assert_eq!((status,attempt), ("queued".into(),1));
        conn.execute(
            "UPDATE native_jobs
             SET status='running',lease_owner='dead-worker',
                 lease_expires_at='2000-01-01T00:00:00Z',timeout_at='2000-01-01T00:00:00Z'
             WHERE id=?1",
            [&job_id],
        )?;
        drop(conn);
        assert_eq!(reclaim_expired_jobs(&scheduler.paths.database, &scheduler.worker_id)?, 1);
        let conn = db::connect(&scheduler.paths.database)?;
        let status: String = conn.query_row(
            "SELECT status FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| row.get(0),
        )?;
        assert_eq!(status, "failed");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn running_job_can_be_cancelled_and_retried_without_losing_thread() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "test_delay".into(),
            target_type: None,
            target_id: None,
            prompt: None,
            payload: Some(json!({"testDelayMs":1200})),
            provider_id: None,
            account_id: None,
            model_id: None,
            reasoning: None,
            thread_id: None,
        })?;
        let claimed = claim_next_job(&paths.database, &scheduler.worker_id)?.context("测试任务没有进入运行态")?;
        let running_scheduler = scheduler.clone();
        let running_job = tokio::spawn(async move {
            running_scheduler.execute_job(claimed).await;
        });
        tokio::time::sleep(Duration::from_millis(120)).await;
        scheduler.cancel(&job_id).await?;
        running_job.await?;

        let conn = db::connect(&paths.database)?;
        let status: String = conn.query_row(
            "SELECT status FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| row.get(0),
        )?;
        assert_eq!(status, "cancelled");
        drop(conn);

        save_runtime_checkpoint(
            &paths.database,
            &job_id,
            "thread-preserved-on-retry",
            Some("turn-preserved-on-retry"),
        )?;
        scheduler.retry(&job_id)?;
        let conn = db::connect(&paths.database)?;
        let (status, attempt, thread_id): (String, i64, Option<String>) = conn.query_row(
            "SELECT status,attempt,thread_id FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert!(matches!(status.as_str(), "queued" | "running"));
        assert_eq!(attempt, 1);
        assert_eq!(thread_id.as_deref(), Some("thread-preserved-on-retry"));
        Ok(())
    }

    #[test]
    fn retry_after_openai_region_error_uses_deepseek_and_clears_checkpoint() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        install_deepseek_provider(&paths.database)?;

        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "research_pi".into(),
            target_type: Some("person".into()),
            target_id: None,
            prompt: Some("research".into()),
            payload: Some(json!({"query":"Example Researcher"})),
            provider_id: Some("openai".into()),
            account_id: None,
            model_id: None,
            reasoning: None,
            thread_id: Some("old-openai-thread".into()),
        })?;
        save_runtime_checkpoint(
            &paths.database,
            &job_id,
            "old-openai-thread",
            Some("old-openai-turn"),
        )?;
        let conn = db::connect(&paths.database)?;
        conn.execute(
            "UPDATE native_jobs SET status='failed',error=?2 WHERE id=?1",
            params![
                &job_id,
                "Codex 线程压缩失败：403 Forbidden: Country, region, or territory not supported, url: https://api.openai.com/v1/responses",
            ],
        )?;
        drop(conn);

        scheduler.retry(&job_id)?;
        let conn = db::connect(&paths.database)?;
        let snapshot: (String, Option<String>, Option<String>, Option<String>, Option<String>, String) = conn.query_row(
            "SELECT provider_id,account_id,model_id,reasoning,thread_id,message
             FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
        )?;
        assert_eq!(snapshot.0, "deepseek");
        assert_eq!(snapshot.1.as_deref(), Some("deepseek-active"));
        assert_eq!(snapshot.2.as_deref(), Some("deepseek:deepseek-chat"));
        assert_eq!(snapshot.3.as_deref(), Some("high"));
        assert_eq!(snapshot.4, None);
        assert!(snapshot.5.contains("已切换到 deepseek"));
        let runtime_rows: i64 = conn.query_row(
            "SELECT COUNT(*) FROM native_job_runtime WHERE job_id=?1",
            [&job_id],
            |row| row.get(0),
        )?;
        assert_eq!(runtime_rows, 0);
        Ok(())
    }

    #[test]
    fn retry_clears_a_deepseek_job_thread_that_was_routed_to_openai() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        install_deepseek_provider(&paths.database)?;
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "research_pi".into(),
            target_type: Some("person".into()),
            target_id: None,
            prompt: Some("research".into()),
            payload: Some(json!({"query":"Example Researcher"})),
            provider_id: Some("deepseek".into()),
            account_id: None,
            model_id: None,
            reasoning: None,
            thread_id: Some("misrouted-thread".into()),
        })?;
        save_runtime_checkpoint(
            &paths.database,
            &job_id,
            "misrouted-thread",
            Some("misrouted-turn"),
        )?;
        let conn = db::connect(&paths.database)?;
        conn.execute(
            "UPDATE native_jobs SET status='failed',error=?2 WHERE id=?1",
            params![
                &job_id,
                "Codex 线程压缩失败：403 Forbidden: Country, region, or territory not supported, url: https://api.openai.com/v1/responses",
            ],
        )?;
        drop(conn);

        scheduler.retry(&job_id)?;
        let conn = db::connect(&paths.database)?;
        let snapshot: (String, Option<String>, Option<String>, Option<String>, String) = conn.query_row(
            "SELECT provider_id,account_id,model_id,thread_id,message FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        )?;
        assert_eq!(snapshot.0, "deepseek");
        assert_eq!(snapshot.1.as_deref(), Some("deepseek-active"));
        assert_eq!(snapshot.2.as_deref(), Some("deepseek:deepseek-chat"));
        assert_eq!(snapshot.3, None);
        assert!(snapshot.4.contains("将用 deepseek 新线程"));
        let runtime_rows: i64 = conn.query_row(
            "SELECT COUNT(*) FROM native_job_runtime WHERE job_id=?1",
            [&job_id],
            |row| row.get(0),
        )?;
        assert_eq!(runtime_rows, 0);
        Ok(())
    }

    #[test]
    fn crash_recovery_requeues_job_and_keeps_runtime_checkpoint() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "test_delay".into(),
            target_type: None,
            target_id: None,
            prompt: None,
            payload: Some(json!({"testDelayMs":50})),
            provider_id: None,
            account_id: None,
            model_id: None,
            reasoning: None,
            thread_id: Some("thread-before-crash".into()),
        })?;
        let conn = db::connect(&paths.database)?;
        conn.execute(
            "UPDATE native_jobs SET status='running',message='interrupted' WHERE id=?1",
            [&job_id],
        )?;
        drop(conn);
        save_runtime_checkpoint(&paths.database, &job_id, "thread-before-crash", Some("turn-before-crash"))?;

        recover_interrupted_jobs(&paths.database)?;
        let checkpoint = load_runtime_checkpoint(&paths.database, &job_id)?;
        assert_eq!(checkpoint, Some(("thread-before-crash".into(), Some("turn-before-crash".into()))));
        let claimed = claim_next_job(&paths.database, &scheduler.worker_id)?.context("恢复后的任务没有重新进入队列")?;
        assert_eq!(claimed.id, job_id);
        assert_eq!(claimed.thread_id.as_deref(), Some("thread-before-crash"));
        assert_eq!(claimed.status, "running");
        Ok(())
    }

    #[test]
    fn retry_reuses_complete_agent_output_instead_of_calling_model_again() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type:"checklist_refresh".into(),target_type:Some("contact_target".into()),target_id:Some("target-test".into()),
            prompt:Some("refresh".into()),payload:Some(json!({})),provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:None,
        })?;
        let output = paths.workspaces.join(&job_id).join("output");
        fs::create_dir_all(&output)?;
        fs::write(output.join("checklist.json"), br#"{"schemaVersion":1,"items":[]}"#)?;
        let conn = db::connect(&paths.database)?;
        conn.execute("UPDATE native_jobs SET status='failed',error='semantic import error' WHERE id=?1",[&job_id])?;
        drop(conn);
        scheduler.retry(&job_id)?;
        let conn = db::connect(&paths.database)?;
        let (payload,message):(String,String)=conn.query_row(
            "SELECT payload_json,message FROM native_jobs WHERE id=?1",[&job_id],|row|Ok((row.get(0)?,row.get(1)?)),
        )?;
        assert_eq!(serde_json::from_str::<Value>(&payload)?["_reuseExistingOutput"], true);
        assert!(message.contains("重新导入"));
        Ok(())
    }

    #[test]
    fn retry_with_updated_same_provider_settings_preserves_the_existing_thread() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        install_deepseek_provider(&paths.database)?;
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "research_pi".into(),
            target_type: Some("person".into()),
            target_id: None,
            prompt: Some("Research the original contact.".into()),
            payload: Some(json!({"query":"Original researcher"})),
            provider_id: Some("deepseek".into()),
            account_id: None,
            model_id: None,
            reasoning: None,
            thread_id: Some("old-thread".into()),
        })?;
        save_runtime_checkpoint(&paths.database, &job_id, "old-thread", Some("old-turn"))?;
        let conn = db::connect(&paths.database)?;
        conn.execute("UPDATE native_jobs SET status='failed' WHERE id=?1", [&job_id])?;
        drop(conn);

        scheduler.retry_with_options(RetryJobRequest {
            job_id: job_id.clone(),
            prompt: Some("Research the updated contact direction.".into()),
            provider_id: None,
            model_id: None,
            reasoning: Some("medium".into()),
            max_results: None,
        })?;

        let conn = db::connect(&paths.database)?;
        let (payload, account_id, reasoning, thread_id, message): (String, Option<String>, Option<String>, Option<String>, String) = conn.query_row(
            "SELECT payload_json,account_id,reasoning,thread_id,message FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )?;
        let payload: Value = serde_json::from_str(&payload)?;
        assert_eq!(payload["prompt"], "Research the updated contact direction.");
        assert_eq!(payload["_resumeWithUpdatedSettings"], true);
        assert!(payload.get("_reuseExistingOutput").is_none());
        assert_eq!(account_id.as_deref(), Some("deepseek-active"));
        assert_eq!(reasoning.as_deref(), Some("medium"));
        assert_eq!(thread_id.as_deref(), Some("old-thread"));
        assert!(message.contains("恢复原 Agent 线程"));
        let runtime_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM native_job_runtime WHERE job_id=?1",
            [&job_id],
            |row| row.get(0),
        )?;
        assert_eq!(runtime_count, 1);
        Ok(())
    }

    #[test]
    fn retry_with_changed_result_limit_preserves_the_existing_search_thread() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "full_search".into(),
            target_type: Some("search".into()),
            target_id: None,
            prompt: Some("Search for official opportunities.".into()),
            payload: Some(json!({"query":"DAS postdoc", "maxResults":5})),
            provider_id: None,
            account_id: None,
            model_id: None,
            reasoning: None,
            thread_id: Some("old-search-thread".into()),
        })?;
        save_runtime_checkpoint(&paths.database, &job_id, "old-search-thread", Some("old-turn"))?;
        let conn = db::connect(&paths.database)?;
        conn.execute("UPDATE native_jobs SET status='failed' WHERE id=?1", [&job_id])?;
        drop(conn);

        scheduler.retry_with_options(RetryJobRequest {
            job_id: job_id.clone(),
            prompt: None,
            provider_id: None,
            model_id: None,
            reasoning: None,
            max_results: Some(2),
        })?;

        let conn = db::connect(&paths.database)?;
        let (payload, thread_id, message): (String, Option<String>, String) = conn.query_row(
            "SELECT payload_json,thread_id,message FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let payload = serde_json::from_str::<Value>(&payload)?;
        assert_eq!(payload["maxResults"], 2);
        assert_eq!(payload["_resumeWithUpdatedSettings"], true);
        assert_eq!(thread_id.as_deref(), Some("old-search-thread"));
        assert!(message.contains("恢复原 Agent 线程"));
        Ok(())
    }

    #[test]
    fn retry_with_changed_provider_starts_a_new_thread() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        install_deepseek_provider(&paths.database)?;
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "research_pi".into(),
            target_type: Some("person".into()),
            target_id: None,
            prompt: Some("Research the original contact.".into()),
            payload: Some(json!({"query":"Original researcher"})),
            provider_id: Some("openai".into()),
            account_id: None,
            model_id: None,
            reasoning: None,
            thread_id: Some("old-openai-thread".into()),
        })?;
        save_runtime_checkpoint(&paths.database, &job_id, "old-openai-thread", Some("old-turn"))?;
        let conn = db::connect(&paths.database)?;
        conn.execute("UPDATE native_jobs SET status='failed' WHERE id=?1", [&job_id])?;
        drop(conn);

        scheduler.retry_with_options(RetryJobRequest {
            job_id: job_id.clone(),
            prompt: None,
            provider_id: Some("deepseek".into()),
            model_id: Some("deepseek:deepseek-chat".into()),
            reasoning: None,
            max_results: None,
        })?;

        let conn = db::connect(&paths.database)?;
        let (provider_id, thread_id, message): (String, Option<String>, String) = conn.query_row(
            "SELECT provider_id,thread_id,message FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(provider_id, "deepseek");
        assert_eq!(thread_id, None);
        assert!(message.contains("新线程"));
        Ok(())
    }

    #[test]
    fn retry_imports_saved_results_before_deciding_whether_material_repair_is_needed() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type:"full_search".into(), target_type:None, target_id:None,
            prompt:Some("search".into()), payload:Some(json!({})), provider_id:None,
            account_id:None, model_id:None, reasoning:None, thread_id:Some("thread-search".into()),
        })?;
        let output = paths.workspaces.join(&job_id).join("output");
        fs::create_dir_all(&output)?;
        fs::write(output.join("search-results.json"), br#"{"schemaVersion":1,"opportunities":[]}"#)?;
        let error = "没有结果同时通过职业层级、来源、严格阈值和完整材料校验：Postdoctoral fellowship / Cédric Richard：英文匹配分析缺少评分行：Research/topic alignment";
        let conn = db::connect(&paths.database)?;
        conn.execute(
            "UPDATE native_jobs SET status='failed',error=?2 WHERE id=?1",
            params![&job_id,error],
        )?;
        drop(conn);

        scheduler.retry(&job_id)?;
        let conn = db::connect(&paths.database)?;
        let (payload,message):(String,String)=conn.query_row(
            "SELECT payload_json,message FROM native_jobs WHERE id=?1",[&job_id],|row|Ok((row.get(0)?,row.get(1)?)),
        )?;
        let payload:Value = serde_json::from_str(&payload)?;
        assert!(payload.get("_repairExistingOutputError").is_none());
        assert_eq!(payload["_reuseExistingOutput"], true);
        assert!(message.contains("重新导入"));
        Ok(())
    }

    #[test]
    fn retry_reimports_a_compatible_combined_fit_table_without_another_agent_turn() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "full_search".into(), target_type: None, target_id: None,
            prompt: Some("search".into()), payload: Some(json!({})), provider_id: None,
            account_id: None, model_id: None, reasoning: None, thread_id: Some("thread-search".into()),
        })?;
        let output = paths.workspaces.join(&job_id).join("output");
        fs::create_dir_all(&output)?;
        fs::write(output.join("search-results.json"), br#"{"schemaVersion":1,"opportunities":[]}"#)?;
        let error = "没有结果同时通过职业层级、来源、严格阈值和完整材料校验：Postdoctoral fellowship / Cédric Richard：英文匹配分析的 Research/topic alignment 必须同时说明证据和缺口";
        let conn = db::connect(&paths.database)?;
        conn.execute(
            "UPDATE native_jobs SET status='failed',error=?2 WHERE id=?1",
            params![&job_id,error],
        )?;
        drop(conn);

        scheduler.retry(&job_id)?;
        let conn = db::connect(&paths.database)?;
        let (payload, message): (String, String) = conn.query_row(
            "SELECT payload_json,message FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let payload: Value = serde_json::from_str(&payload)?;
        assert_eq!(payload["_reuseExistingOutput"], true);
        assert!(payload.get("_repairExistingOutputError").is_none());
        assert!(message.contains("重新导入"));
        Ok(())
    }

    #[test]
    fn retry_migrates_legacy_internship_search_to_a_fresh_public_web_thread() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "internship_search".into(), target_type: Some("internship".into()), target_id: None,
            prompt: Some("Combine the normalized results from input/channel-results.json across official Web / ATS, Exa, RSS, LinkedIn, Facebook, and Twitter / X.".into()),
            payload: Some(json!({"query":"AI Infra internships in Hong Kong", "threshold":75})),
            provider_id: None, account_id: None, model_id: None, reasoning: None,
            thread_id: Some("legacy-channel-thread".into()),
        })?;
        let conn = db::connect(&paths.database)?;
        conn.execute(
            "UPDATE native_jobs SET status='failed',error='任务超过允许的最长执行时间；可检查范围后重试' WHERE id=?1",
            [&job_id],
        )?;
        drop(conn);

        scheduler.retry(&job_id)?;
        let conn = db::connect(&paths.database)?;
        let (payload_raw, thread_id, message): (String, Option<String>, String) = conn.query_row(
            "SELECT payload_json,thread_id,message FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let payload: Value = serde_json::from_str(&payload_raw)?;
        let prompt = payload["prompt"].as_str().unwrap_or_default();
        assert!(prompt.contains("Codex web search"));
        assert!(!prompt.contains("channel-results.json"));
        assert_eq!(payload["searchContractVersion"], "public-web-v1");
        assert_eq!(thread_id, None);
        assert!(message.contains("公开网页"));
        Ok(())
    }

    #[test]
    fn retry_restarts_current_internship_search_instead_of_compacting_old_thread() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let paths = scheduler.paths.clone();
        let job_id = scheduler.enqueue(EnqueueRequest {
            job_type: "internship_search".into(), target_type: Some("internship".into()), target_id: None,
            prompt: Some("Search for current AI Infra internships using Codex web search.".into()),
            payload: Some(json!({
                "query":"AI Infra internships in Hong Kong",
                "threshold":75,
                "searchContractVersion": INTERNSHIP_SEARCH_CONTRACT_VERSION,
            })),
            provider_id: None, account_id: None, model_id: None, reasoning: None,
            thread_id: Some("timed-out-internship-thread".into()),
        })?;
        let conn = db::connect(&paths.database)?;
        conn.execute(
            "UPDATE native_jobs SET status='failed',error=?2 WHERE id=?1",
            params![&job_id, "任务超过允许的最长执行时间；可检查范围后重试"],
        )?;
        drop(conn);

        scheduler.retry(&job_id)?;
        let conn = db::connect(&paths.database)?;
        let (thread_id, message): (Option<String>, String) = conn.query_row(
            "SELECT thread_id,message FROM native_jobs WHERE id=?1",
            [&job_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(thread_id, None);
        assert!(message.contains("新线程"));
        let event_payload: String = conn.query_row(
            "SELECT payload_json FROM native_job_events WHERE job_id=?1 AND event_type='retried' ORDER BY id DESC LIMIT 1",
            [&job_id],
            |row| row.get(0),
        )?;
        assert_eq!(serde_json::from_str::<Value>(&event_payload)?["freshInternshipThread"], true);
        Ok(())
    }

    #[tokio::test]
    async fn missing_search_delivery_reports_its_path_and_accepts_true_empty_results() -> Result<()> {
        let temp=TempDir::new()?;
        let scheduler=setup_test_scheduler(&temp)?;
        let id=scheduler.enqueue(EnqueueRequest { job_type:"full_search".into(),target_type:None,target_id:None,prompt:Some("search".into()),payload:Some(json!({})),provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:Some("original-thread".into()) })?;
        let workspace=scheduler.paths.workspaces.join(&id);
        let error=ensure_search_output(&workspace,"full_search").unwrap_err().to_string();
        assert!(error.contains("output/search-results.json"));
        assert!(error.contains("原会话"));
        let job=db::job_groups(&scheduler.db_path,10)?.queued.remove(0);
        let error=workflows::import_job_result(&scheduler.paths,&job,&json!({}),&workspace).await.unwrap_err();
        assert!(format!("{error:#}").contains("无法导入搜索结果文件"));
        fs::create_dir_all(workspace.join("output"))?;
        fs::write(workspace.join("output/search-results.json"),br#"{"schemaVersion":1,"opportunities":[]}"#)?;
        ensure_search_output(&workspace,"full_search")?;
        let result=workflows::import_job_result(&scheduler.paths,&job,&json!({}),&workspace).await?;
        assert_eq!(result["outcome"],"no_matches");
        Ok(())
    }

    #[test]
    fn rejected_model_defaults_and_retry_preserve_history_and_original_thread() -> Result<()> {
        let temp=TempDir::new()?;
        let scheduler=setup_test_scheduler(&temp)?;
        let conn=db::connect(&scheduler.db_path)?;
        conn.execute_batch(include_str!("../migrations/0010_responses_model_providers.sql"))?;
        conn.execute_batch(include_str!("../migrations/0016_current_models.sql"))?;
        let id=scheduler.enqueue(EnqueueRequest { job_type:"full_search".into(),target_type:None,target_id:None,prompt:Some("search".into()),payload:Some(json!({})),provider_id:None,account_id:None,model_id:None,reasoning:None,thread_id:Some("original-thread".into()) })?;
        conn.execute("UPDATE native_jobs SET status='failed',finished_at='2099-01-01T00:00:00Z',error=?2 WHERE id=?1",params![id,"The 'gpt-5.6-sol' model is not supported when using Codex with a ChatGPT account."])?;
        db::reconcile_recorded_model_rejections(&scheduler.db_path)?;
        let defaults=db::task_defaults(&scheduler.db_path)?;
        assert_eq!(defaults.iter().find(|d|d.task_type=="full_search").unwrap().model_id,"openai:gpt-6.1-sol");
        assert_eq!(defaults.iter().find(|d|d.task_type=="maintenance").unwrap().model_id,"openai:gpt-5.6-luna");
        assert!(scheduler.retry(&id).unwrap_err().to_string().contains("调整后重新运行"));
        scheduler.retry_with_options(RetryJobRequest { job_id:id.clone(),model_id:Some("openai:gpt-6.1-sol".into()),provider_id:None,reasoning:None,prompt:None,max_results:None })?;
        let thread:String=conn.query_row("SELECT thread_id FROM native_jobs WHERE id=?1",[&id],|r|r.get(0))?;
        assert_eq!(thread,"original-thread");
        let catalog=json!({"data":[{"model":"gpt-5.6-sol","supportedReasoningEfforts":[{"reasoningEffort":"high"}]},{"model":"gpt-6.1-sol","supportedReasoningEfforts":[{"reasoningEffort":"high"}]}]});
        db::sync_codex_models(&scheduler.db_path,&catalog)?;
        let enabled:bool=conn.query_row("SELECT enabled FROM provider_models WHERE id='openai:gpt-5.6-sol'",[],|r|r.get(0))?;
        assert!(!enabled); // A cached catalog cannot undo a real server rejection.
        let before=db::providers(&scheduler.db_path)?.iter().flat_map(|p|&p.models).filter(|m|m.enabled).count();
        assert!(db::sync_codex_models(&scheduler.db_path,&json!({"data":[]})).is_err());
        let after=db::providers(&scheduler.db_path)?.iter().flat_map(|p|&p.models).filter(|m|m.enabled).count();
        assert_eq!(before,after);
        assert!(!db::job_events(&scheduler.db_path,&id)?.is_empty());
        Ok(())
    }


    #[test]
    fn revalidated_model_retries_with_original_model_and_thread() -> Result<()> {
        let temp = TempDir::new()?;
        let scheduler = setup_test_scheduler(&temp)?;
        let conn = db::connect(&scheduler.db_path)?;
        conn.execute_batch(include_str!("../migrations/0010_responses_model_providers.sql"))?;
        conn.execute_batch(include_str!("../migrations/0016_current_models.sql"))?;
        let id = scheduler.enqueue(EnqueueRequest {
            job_type: "full_search".into(), target_type: None, target_id: None,
            prompt: Some("search".into()), payload: Some(json!({})), provider_id: None, account_id: None,
            model_id: Some("openai:gpt-6.1-sol".into()), reasoning: None,
            thread_id: Some("original-thread".into()),
        })?;
        conn.execute("UPDATE native_jobs SET status='failed',error=?2 WHERE id=?1",
            params![id, "The 'gpt-6.1-sol' model is not supported when using Codex with a ChatGPT account."])?;
        db::reject_codex_model(&scheduler.db_path, "gpt-6.1-sol")?;
        assert!(scheduler.retry(&id).is_err());
        db::set_openai_auth_kind(&scheduler.db_path, "chatgpt_oauth")?;
        scheduler.retry(&id)?;
        let state: (String, String, String) = conn.query_row(
            "SELECT status,model_id,thread_id FROM native_jobs WHERE id=?1", [&id],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
        )?;
        assert_eq!(state, ("queued".into(), "openai:gpt-6.1-sol".into(), "original-thread".into()));
        Ok(())
    }

}
