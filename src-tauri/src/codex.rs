use crate::db;
use crate::paths::{AppPaths, runtime_binary};
use crate::providers;
use crate::secrets;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex};

pub struct TextCompletionRequest {
    pub prompt: String,
    pub workspace: PathBuf,
    pub provider_id: String,
    pub model: String,
    pub reasoning: String,
    pub image_url: Option<String>,
}

#[derive(Default)]
struct CompletionText {
    order: Vec<String>,
    items: HashMap<String, String>,
    final_text: Option<String>,
}

impl CompletionText {
    fn observe(&mut self, event: &Value) -> Option<String> {
        let method = event["method"].as_str()?;
        let params = &event["params"];
        if method == "item/agentMessage/delta" {
            let id = params["itemId"].as_str()?.to_owned();
            let delta = params["delta"].as_str()?.to_owned();
            if !self.items.contains_key(&id) { self.order.push(id.clone()); }
            self.items.entry(id).or_default().push_str(&delta);
            return Some(delta);
        }
        if method == "item/completed" && params["item"]["type"] == "agentMessage" {
            let item = &params["item"];
            let id = item["id"].as_str()?.to_owned();
            let text = item["text"].as_str()?.to_owned();
            if !self.items.contains_key(&id) { self.order.push(id.clone()); }
            self.items.insert(id, text.clone());
            if item["phase"] == "final_answer" { self.final_text = Some(text); }
        }
        None
    }

    fn finish(self, event: &Value) -> Result<String> {
        let turn = &event["params"]["turn"];
        if turn["status"].as_str() != Some("completed") {
            bail!("{}", turn["error"]["message"].as_str().unwrap_or("模型回答未完成，请重试"));
        }
        let final_message = turn["items"].as_array().and_then(|items| {
            items.iter().rev().find(|i| i["type"] == "agentMessage" && i["phase"] == "final_answer")
                .or_else(|| items.iter().rev().find(|i| i["type"] == "agentMessage"))
                .and_then(|i| i["text"].as_str()).map(str::to_owned)
        });
        let text = final_message.or(self.final_text).unwrap_or_else(|| {
            self.order.iter().filter_map(|id| self.items.get(id)).cloned().collect::<Vec<_>>().join("\n\n")
        });
        if text.trim().is_empty() { bail!("模型没有返回回答内容，请检查模型连接后重试"); }
        Ok(text)
    }
}

#[derive(Debug, Clone)]
pub struct CodexTaskRequest {
    pub prompt: String,
    pub workspace: PathBuf,
    pub provider_id: String,
    pub account_id: Option<String>,
    pub model: String,
    pub reasoning: String,
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CodexTaskResult {
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub final_event: Value,
}

#[derive(Debug, Clone)]
pub struct CodexTaskCheckpoint {
    pub thread_id: String,
    pub turn_id: Option<String>,
}

pub struct CodexManager {
    paths: AppPaths,
    clients: Mutex<HashMap<String, Arc<CodexClient>>>,
    login_receivers: Mutex<HashMap<String, broadcast::Receiver<Value>>>,
}

impl CodexManager {
    pub fn new(paths: AppPaths) -> Self {
        Self {
            paths,
            clients: Mutex::new(HashMap::new()),
            login_receivers: Mutex::new(HashMap::new()),
        }
    }

    async fn openai_client(&self) -> Result<Arc<CodexClient>> {
        self.client_for_provider("openai", None).await
    }

    async fn client_for_provider(
        &self,
        provider_id: &str,
        account_id: Option<&str>,
    ) -> Result<Arc<CodexClient>> {
        // The built-in route has one OAuth credential store. Login, account
        // reads and jobs must not keep independent snapshots of that account.
        let client_key = if provider_id == "openai" {
            "openai:active".to_owned()
        } else {
            format!("{}:{}", provider_id, account_id.unwrap_or("default"))
        };
        let mut guard = self.clients.lock().await;
        if let Some(client) = guard.get(&client_key) {
            return Ok(client.clone());
        }
        let client = if provider_id == "openai" {
            Arc::new(CodexClient::start(&self.paths, &[], None).await?)
        } else {
            let config = db::provider_runtime_config(
                &self.paths.database,
                provider_id,
                account_id,
            )?;
            let prepared = providers::prepare_codex_provider(&self.paths.codex_home, &config)?;
            let secret = secrets::get_secret(&prepared.secret_reference)?
                .context("该模型服务的 API Key 不在 CareerOS 凭据文件中，请重新连接")?;
            Arc::new(
                CodexClient::start(
                    &self.paths,
                    &prepared.config_overrides,
                    Some((&prepared.env_key, &secret)),
                )
                .await?,
            )
        };
        client.initialize().await?;
        guard.insert(client_key, client.clone());
        Ok(client)
    }

    pub async fn invalidate_provider(&self, provider_id: &str) {
        let prefix = format!("{provider_id}:");
        self.clients.lock().await.retain(|key, _| !key.starts_with(&prefix));
    }

    pub async fn account_status(&self) -> Result<Value> {
        self.openai_client().await?.request("account/read", json!({})).await
    }

    pub async fn model_list(&self) -> Result<Value> {
        self.openai_client().await?.model_catalog().await
    }

    pub async fn start_chatgpt_login(&self) -> Result<Value> {
        let client = self.openai_client().await?;
        // Subscribe before starting OAuth so a fast browser callback cannot race past us.
        let receiver = client.subscribe();
        let result = client
            .request(
                "account/login/start",
                json!({
                    "type":"chatgpt",
                    "useHostedLoginSuccessPage": true,
                    "appBrand": "chatgpt"
                }),
            )
            .await?;
        if let Some(login_id) = find_key_string(&result, "loginId") {
            self.login_receivers.lock().await.insert(login_id, receiver);
        }
        Ok(result)
    }

    pub async fn wait_for_chatgpt_login(&self, login_id: &str) -> Result<Value> {
        let client = self.openai_client().await?;
        let saved_receiver = self.login_receivers.lock().await.remove(login_id);
        let receiver_was_saved = saved_receiver.is_some();
        let mut events = saved_receiver.unwrap_or_else(|| client.subscribe());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
        let mut completion_seen = false;

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                bail!("等待 ChatGPT 授权超时。请关闭浏览器授权页后重试")
            }

            // If the app was restarted after the browser callback, account/read is the
            // durable source of truth. During a live login, wait for this login's own
            // completion event before accepting the account to avoid stale-account races.
            if completion_seen || !receiver_was_saved {
                let account = client.request("account/read", json!({})).await?;
                if account_is_chatgpt(&account) {
                    self.invalidate_provider("openai").await;
                    return Ok(account);
                }
            }

            let wait = std::cmp::min(
                deadline.saturating_duration_since(now),
                std::time::Duration::from_millis(800),
            );
            match tokio::time::timeout(wait, events.recv()).await {
                Ok(Ok(event)) => {
                    let method = event.get("method").and_then(Value::as_str).unwrap_or("");
                    if method == "account/login/completed" {
                        if let Some(event_login_id) = find_key_string(&event, "loginId") {
                            if event_login_id != login_id {
                                continue;
                            }
                        }
                        if find_key_bool(&event, "success") == Some(false) {
                            let reason = find_key_string(&event, "error")
                                .unwrap_or_else(|| "ChatGPT 授权未完成".to_owned());
                            bail!("{reason}")
                        }
                        completion_seen = true;
                    } else if method == "account/updated" && completion_seen {
                        let account = client.request("account/read", json!({})).await?;
                        if account_is_chatgpt(&account) {
                            self.invalidate_provider("openai").await;
                            return Ok(account);
                        }
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) | Err(_) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    bail!("Codex 登录事件流已结束，请重新连接")
                }
            }
        }
    }

    pub async fn run_task(
        &self,
        request: CodexTaskRequest,
        checkpoints: Option<mpsc::UnboundedSender<CodexTaskCheckpoint>>,
        activities: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<CodexTaskResult> {
        let model = request.model.clone();
        let provider = request.provider_id.clone();
        let mut request = request;
        let mut result = self.run_task_inner(&mut request, checkpoints.clone(), activities.clone()).await;
        if provider == "openai" && result.as_ref().err()
            .is_some_and(|error| chatgpt_model_rejected(&format!("{error:#}"), &model)) {
            // A long-lived App Server may still hold pre-login credentials or
            // model state. Reconnect once with the same model and saved thread
            // before treating this as a genuine account/model restriction.
            self.invalidate_provider("openai").await;
            if let Some(sender) = &activities {
                let _ = sender.send("正在刷新登录连接，使用原模型和原会话再验证一次".into());
            }
            result = self.run_task_inner(&mut request, checkpoints, activities).await;
        }
        if let Err(error) = &result {
            if provider == "openai" && chatgpt_model_rejected(&format!("{error:#}"), &model) {
                db::reject_codex_model(&self.paths.database, &model)?;
                bail!("ChatGPT/Codex 当前不支持模型 {model}。该模型已停止用于新任务，请在“调整后重新运行”中选择其他模型；同一服务商会保留原会话。原始原因：{error:#}");
            }
        }
        result
    }

    async fn run_task_inner(
        &self, request: &mut CodexTaskRequest,
        checkpoints: Option<mpsc::UnboundedSender<CodexTaskCheckpoint>>,
        activities: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<CodexTaskResult> {
        ensure_codex_task_runtime(&locate_codex_binary(&self.paths)?)?;
        let client = self
            .client_for_provider(&request.provider_id, request.account_id.as_deref())
            .await?;
        let thread_id = if let Some(thread_id) = request.thread_id.clone() {
            let _ = client
                .request(
                    "thread/resume",
                    json!({
                        "threadId": thread_id,
                        "model": request.model,
                        "modelProvider": request.provider_id
                    }),
                )
                .await?;
            thread_id
        } else {
            let result = client
                .request(
                    "thread/start",
                    json!({
                        "cwd": request.workspace,
                        "model": request.model,
                        "modelProvider": request.provider_id,
                        "approvalPolicy": "never",
                        "sandbox": "workspace-write",
                        "experimentalRawEvents": false
                    }),
                )
                .await?;
            find_string(&result, &["thread", "id"])
                .or_else(|| find_string(&result, &["threadId"]))
                .context("Codex 没有返回 thread_id")?
        };

        // Keep the created thread even when turn/start or its first event
        // fails, so reconnecting never discards the user's accumulated context.
        request.thread_id = Some(thread_id.clone());
        if let Some(sender) = &checkpoints {
            let _ = sender.send(CodexTaskCheckpoint {
                thread_id: thread_id.clone(),
                turn_id: None,
            });
        }

        let mut events = client.subscribe();
        let turn_result = client
            .request(
                "turn/start",
                json!({
                    "threadId": thread_id,
                    "input": [{"type":"text","text":request.prompt}],
                    "model": request.model,
                    "effort": request.reasoning
                }),
            )
            .await?;
        let turn_id = find_string(&turn_result, &["turn", "id"])
            .or_else(|| find_string(&turn_result, &["turnId"]));
        if let Some(sender) = &checkpoints {
            let _ = sender.send(CodexTaskCheckpoint {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
            });
        }

        loop {
            let event = events.recv().await.context("Codex 事件流已结束")?;
            if !event_mentions_thread(&event, &thread_id) {
                continue;
            }
            let method = event.get("method").and_then(Value::as_str).unwrap_or("");
            if let Some(message) = codex_activity_message(&event) {
                if let Some(sender) = &activities {
                    let _ = sender.send(message);
                }
            }
            if method == "item/tool/call" {
                client
                    .respond_to_server_request(
                        event.get("id").context("Codex 动态工具请求缺少 request id")?,
                        json!({
                            "success": false,
                            "contentItems": [{
                                "type": "inputText",
                                "text": "CareerOS 不提供客户端动态工具；请使用任务工作区中的内置文件或网页能力。"
                            }]
                        }),
                    )
                    .await?;
                if let Some(sender) = &activities {
                    let _ = sender.send("已拒绝不受支持的客户端动态工具，继续使用 CareerOS 内置能力".into());
                }
                continue;
            }
            if matches!(method, "turn/completed" | "turn/complete") {
                validate_task_completion(&event)?;
                return Ok(CodexTaskResult {
                    thread_id,
                    turn_id,
                    final_event: event,
                });
            }
            // App Server reports transient transport failures through `error` while it is
            // already reconnecting. Do not turn those retry notifications into failed jobs.
            if method == "error" && find_key_bool(&event, "willRetry") == Some(true) {
                continue;
            }
            if matches!(method, "turn/failed" | "error") {
                bail!("Codex 任务失败：{event}")
            }
        }
    }

    /// Short, ephemeral text/vision turns for the interview workspace. This
    /// deliberately does not use the application-agent job/shell workflow.
    pub async fn complete_text(
        &self,
        request: TextCompletionRequest,
        deltas: mpsc::UnboundedSender<String>,
        mut cancellation: watch::Receiver<bool>,
    ) -> Result<String> {
        if *cancellation.borrow() { bail!("已停止生成"); }
        let client = tokio::select! {
            biased;
            _ = cancellation.changed() => bail!("已停止生成"),
            result = tokio::time::timeout(std::time::Duration::from_secs(45),self.client_for_provider(&request.provider_id,None)) => result.context("模型连接启动超时")??,
        };
        if *cancellation.borrow() { bail!("已停止生成"); }
        let started = completion_request(&client, "thread/start", json!({
            "cwd": request.workspace, "model": request.model,
            "modelProvider": request.provider_id, "approvalPolicy": "never",
            "sandbox": "read-only", "ephemeral": true,
            "baseInstructions": "You are a text-only interview coach inside CareerOS. Answer only using the supplied conversation and source material. Never use tools, execute commands, read local files, browse, or perform external actions. Return only the requested answer; no process commentary.",
            "config": {
                "web_search": "disabled",
                "developer_instructions": "",
                "project_doc_max_bytes": 0,
                "skills": {"include_instructions": false, "bundled": {"enabled": false}},
                "agents": {"enabled": false},
                "tools": {"update_plan": {"enabled": false}, "experimental_request_user_input": {"enabled": false}},
                "include_apps_instructions": false,
                "include_collaboration_mode_instructions": false,
                "features": {
                    "shell_tool": false, "multi_agent": false, "multi_agent_v2": false,
                    "apps": false, "plugins": false, "hooks": false,
                    "skill_search": false, "skip_host_skill_discovery": true,
                    "view_image": false, "image_generation": false,
                    "goals": false, "sleep_tool": false
                }
            }
        }), &mut cancellation).await?;
        let thread_id = find_string(&started, &["thread", "id"]).context("模型没有返回回答线程")?;
        let mut events = client.subscribe();
        let mut input = vec![json!({"type":"text","text":request.prompt,"text_elements":[]})];
        if let Some(image) = request.image_url { input.push(json!({"type":"image","url":image})); }
        let mut params = json!({"threadId":thread_id,"input":input,"model":request.model});
        if !request.reasoning.trim().is_empty() { params["effort"] = request.reasoning.into(); }
        let turn = completion_request(&client,"turn/start",params,&mut cancellation).await;
        let turn = match turn {
            Ok(value) => value,
            Err(error) => {
                let _ = client.request("thread/unsubscribe", json!({"threadId":thread_id})).await;
                return Err(error);
            }
        };
        let turn_id = find_string(&turn, &["turn","id"]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
        let mut text = CompletionText::default();
        let mut bytes = 0usize;
        let result = loop {
            if *cancellation.borrow() { break Err(anyhow::anyhow!("已停止生成")); }
            tokio::select! {
                biased;
                _ = cancellation.changed() => break Err(anyhow::anyhow!("已停止生成")),
                _ = tokio::time::sleep_until(deadline) => break Err(anyhow::anyhow!("生成回答超时，请重试或选择更快的模型")),
                event = events.recv() => {
                    let event = match event { Ok(e) => e, Err(_) => break Err(anyhow::anyhow!("回答事件流中断，请重试")) };
                    if !event_mentions_thread(&event,&thread_id) { continue; }
                    let method = event["method"].as_str().unwrap_or("");
                    if let Some(delta) = text.observe(&event) {
                        bytes += delta.len();
                        if bytes > 128_000 { break Err(anyhow::anyhow!("回答超过长度上限，请缩小问题范围")); }
                        let _ = deltas.send(delta);
                    }
                    if method == "turn/completed" { break text.finish(&event); }
                    if method == "error" && find_key_bool(&event,"willRetry") == Some(true) { continue; }
                    if method == "error" || method == "turn/failed" {
                        break Err(anyhow::anyhow!("{}",find_key_string(&event,"message").unwrap_or_else(|| "模型回答失败，请检查连接".into())));
                    }
                    if method == "item/tool/call" {
                        if let Some(id) = event.get("id") {
                            let _ = client.respond_to_server_request(id,json!({"success":false,"contentItems":[{"type":"inputText","text":"Only answer the supplied interview question. Tools are unavailable."}]})).await;
                        }
                    }
                }
            }
        };
        if result.is_err() {
            if let Some(turn_id) = turn_id {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5),client.request("turn/interrupt",json!({"threadId":thread_id,"turnId":turn_id}))).await;
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3),client.request("thread/unsubscribe",json!({"threadId":thread_id}))).await;
        result
    }

    pub async fn compact_thread(
        &self,
        provider_id: &str,
        account_id: Option<&str>,
        thread_id: &str,
    ) -> Result<()> {
        let client = self.client_for_provider(provider_id, account_id).await?;
        client
            .request(
                "thread/resume",
                json!({"threadId":thread_id,"modelProvider":provider_id}),
            )
            .await
            .context("Codex 无法恢复待压缩线程")?;
        let mut events = client.subscribe();
        client
            .request("thread/compact/start", json!({"threadId":thread_id}))
            .await
            .context("Codex 无法启动线程压缩")?;
        let wait_for_compaction = async {
            loop {
                let event = events.recv().await.context("Codex 线程压缩事件流已结束")?;
                if !event_mentions_thread(&event, thread_id) {
                    continue;
                }
                if compaction_completed(&event) {
                    return Ok::<(), anyhow::Error>(())
                }
                let method = event.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "error" && find_key_bool(&event, "willRetry") == Some(true) {
                    continue;
                }
                if matches!(method, "turn/failed" | "error") {
                    bail!("Codex 线程压缩失败：{event}")
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(300), wait_for_compaction)
            .await
            .context("Codex 线程压缩超过 5 分钟")??;
        Ok(())
    }

    pub async fn interrupt(
        &self,
        provider_id: &str,
        account_id: Option<&str>,
        thread_id: &str,
        turn_id: Option<&str>,
    ) -> Result<()> {
        let mut params = json!({"threadId":thread_id});
        if let Some(turn_id) = turn_id {
            params["turnId"] = Value::String(turn_id.to_owned());
        }
        self.client_for_provider(provider_id, account_id)
            .await?
            .request("turn/interrupt", params)
            .await?;
        Ok(())
    }
}

struct CodexClient {
    stdin: Mutex<ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    events: broadcast::Sender<Value>,
    next_id: AtomicU64,
    _child: Mutex<Child>,
}

async fn completion_request(client: &CodexClient, method: &str, params: Value, cancellation: &mut watch::Receiver<bool>) -> Result<Value> {
    if *cancellation.borrow() { bail!("已停止生成"); }
    tokio::select! {
        biased;
        _ = cancellation.changed() => bail!("已停止生成"),
        result = tokio::time::timeout(std::time::Duration::from_secs(45), client.request(method,params)) => result.context("模型请求启动超时")?,
    }
}

impl CodexClient {
    async fn start(
        paths: &AppPaths,
        config_overrides: &[String],
        provider_secret: Option<(&str, &str)>,
    ) -> Result<Self> {
        let binary = locate_codex_binary(paths)?;
        let mut command = Command::new(&binary);
        let no_proxy = local_model_no_proxy(
            std::env::var_os("NO_PROXY"),
            std::env::var_os("no_proxy"),
        );
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        for value in config_overrides {
            command.arg("-c").arg(value);
        }
        // CareerOS is an App Server client, not a host for Codex Apps or the
        // client-side unified `exec` tool. Those features emit `item/tool/call`
        // requests that require a separate callback loop. Built-in sandboxed
        // file and shell tools remain available with these features disabled.
        for value in ["features.apps=false", "features.unified_exec=false"] {
            command.arg("-c").arg(value);
        }
        command.arg("app-server");
        if provider_secret.is_some() {
            command.args(["--forced-login-method", "api"]);
        }
        command
            .arg("--listen")
            .arg("stdio://")
            .env("CODEX_HOME", &paths.codex_home)
            .env("NO_PROXY", &no_proxy)
            .env("no_proxy", &no_proxy)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some((name, secret)) = provider_secret {
            command.env(name, secret);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("无法启动 Codex App Server：{}", binary.display()))?;
        let stdin = child.stdin.take().context("Codex stdin 不可用")?;
        let stdout = child.stdout.take().context("Codex stdout 不可用")?;
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let reader_pending = pending.clone();
        let (events, _) = broadcast::channel(2048);
        let reader_events = events.clone();

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                if value.get("method").is_none() {
                    if let Some(id) = value.get("id").and_then(Value::as_u64) {
                        if let Some(sender) = reader_pending.lock().await.remove(&id) {
                            let _ = sender.send(value);
                            continue;
                        }
                    }
                }
                let _ = reader_events.send(value);
            }
        });

        Ok(Self {
            stdin: Mutex::new(stdin),
            pending,
            events,
            next_id: AtomicU64::new(1),
            _child: Mutex::new(child),
        })
    }

    async fn initialize(&self) -> Result<()> {
        self.request(
            "initialize",
            json!({
                "clientInfo": {"name":"CareerOS","title":"CareerOS","version":env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true}
            }),
        )
        .await?;
        self.notify("initialized", json!({})).await?;
        Ok(())
    }

    async fn model_catalog(&self) -> Result<Value> {
        // Reconciliation disables absent models. Never publish a partial page.
        let mut data = Vec::new();
        let mut params = json!({"limit": 100, "includeHidden": false});
        let mut seen = std::collections::HashSet::new();
        loop {
            let page = self.request("model/list", params.clone()).await?;
            let rows = page["data"].as_array().context("Codex 模型列表格式不正确")?;
            data.extend(rows.iter().cloned());
            match page.get("nextCursor") {
                None | Some(Value::Null) => return Ok(json!({"data": data, "nextCursor": null})),
                Some(Value::String(cursor)) if !cursor.is_empty() && seen.insert(cursor.clone()) => {
                    params["cursor"] = json!(cursor);
                }
                _ => bail!("Codex 模型列表分页异常，已保留原设置"),
            }
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, sender);
        let payload = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        if let Err(error) = self.write(&payload).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        let response = tokio::time::timeout(std::time::Duration::from_secs(60), receiver)
            .await
            .context("Codex App Server 响应超时")?
            .context("Codex App Server 连接中断")?;
        if let Some(error) = response.get("error") {
            bail!("Codex App Server 返回错误：{error}")
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.write(&json!({"jsonrpc":"2.0","method":method,"params":params})).await
    }

    async fn respond_to_server_request(&self, id: &Value, result: Value) -> Result<()> {
        self.write(&json!({"jsonrpc":"2.0","id":id,"result":result})).await
    }

    async fn write(&self, value: &Value) -> Result<()> {
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(serde_json::to_string(value)?.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }
}

fn local_model_no_proxy(upper: Option<std::ffi::OsString>, lower: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let mut entries = std::ffi::OsString::new();
    for value in [upper, lower].into_iter().flatten() {
        if value.is_empty() { continue; }
        if !entries.is_empty() { entries.push(","); }
        entries.push(value);
    }
    if !entries.is_empty() { entries.push(","); }
    entries.push("localhost,127.0.0.1,::1,[::1]");
    entries
}

fn chatgpt_model_rejected(error: &str, model: &str) -> bool {
    error.contains(&format!("'{model}'"))
        && error.contains("model is not supported when using Codex with a ChatGPT account")
}

fn bundled_codex_package(runtime: &std::path::Path) -> Option<PathBuf> {
    match std::env::consts::OS {
        "macos" => Some(runtime.join("codex-darwin")),
        "windows" => Some(runtime.join("codex-win32")),
        _ => None,
    }
}

fn ensure_codex_task_runtime(binary: &std::path::Path) -> Result<()> {
    let directory = binary.parent().context("Codex 运行时目录无效")?;
    let mut required = vec![runtime_binary(directory, "codex-code-mode-host")];
    // External/legacy CLI overrides can have a different layout.
    if let Some(root) = directory.parent().filter(|p| {
        matches!(p.file_name().and_then(|s| s.to_str()), Some("codex-darwin" | "codex-win32"))
    }) {
        required.push(root.join("codex-package.json"));
        required.push(runtime_binary(directory, "codex-exec-server"));
        required.push(runtime_binary(&root.join("codex-path"), "rg"));
        #[cfg(windows)]
        for name in ["codex-command-runner", "codex-windows-sandbox-setup"] {
            required.push(runtime_binary(&root.join("codex-resources"), name));
        }
    }
    if let Some(missing) = required.iter().find(|p| !p.is_file()) {
        bail!("Codex 工具运行时缺失：{}。当前安装包不完整，无法读取任务资料或保存结果；请安装包含配套运行器的新版本后重试，原任务会话保留。", missing.display());
    }
    Ok(())
}

fn validate_task_completion(event: &Value) -> Result<()> {
    let turn = event.pointer("/params/turn").context("Codex 结束通知缺少回合状态，无法确认成功")?;
    match turn.get("status").and_then(Value::as_str) {
        Some("completed") => {},
        Some("interrupted") | Some("cancelled") => bail!("cancelled"),
        status => bail!("Codex 回合未成功结束（{}）：{}", status.unwrap_or("unknown"),
            turn.pointer("/error/message").and_then(Value::as_str).unwrap_or("没有返回具体原因")),
    }
    // Capture infrastructure failures reported in a final answer rather than
    // asking the model to re-save files it has no tools to create.
    if let Some(items) = turn.get("items").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                if text.contains("codex-code-mode-host") && ["缺少", "missing", "No such file", "not found"].iter().any(|s|text.contains(s)) {
                    bail!("Codex 工具运行时缺失（codex-code-mode-host）；无法读取资料或写入结果，请修复安装包后恢复原任务。");
                }
            }
        }
    }
    Ok(())
}

fn locate_codex_binary(paths: &AppPaths) -> Result<PathBuf> {
    if let Some(value) = std::env::var_os("CAREEROS_CODEX_BIN") {
        let path = PathBuf::from(value);
        if path.is_file() {
            return Ok(path);
        }
    }
    if let Some(package) = bundled_codex_package(&paths.runtime).filter(|p| p.is_dir()) {
        let binary = runtime_binary(&package.join("bin"), "codex");
        if !binary.is_file() {
            bail!("内置 Codex 安装不完整，缺少 {}", binary.display());
        }
        return Ok(binary);
    }
    for path in [
        runtime_binary(&paths.runtime, "codex"),
        runtime_binary(&paths.data_root.join("runtime"), "codex"),
        PathBuf::from("/usr/local/bin/codex"),
        PathBuf::from("/opt/homebrew/bin/codex"),
    ] {
        if path.is_file() {
            return Ok(path);
        }
    }
    bail!("没有找到内置 Codex。开发模式可设置 CAREEROS_CODEX_BIN")
}

fn find_string(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str().map(str::to_owned)
}

fn find_key_string(value: &Value, key: &str) -> Option<String> {
    match value {
        Value::Object(object) => {
            if let Some(value) = object.get(key).and_then(Value::as_str) {
                return Some(value.to_owned());
            }
            object.values().find_map(|value| find_key_string(value, key))
        }
        Value::Array(values) => values.iter().find_map(|value| find_key_string(value, key)),
        _ => None,
    }
}

fn find_key_bool(value: &Value, key: &str) -> Option<bool> {
    match value {
        Value::Object(object) => {
            if let Some(value) = object.get(key).and_then(Value::as_bool) {
                return Some(value);
            }
            object.values().find_map(|value| find_key_bool(value, key))
        }
        Value::Array(values) => values.iter().find_map(|value| find_key_bool(value, key)),
        _ => None,
    }
}

fn account_is_chatgpt(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            let direct_match = object
                .get("authMode")
                .or_else(|| object.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|value| matches!(value, "chatgpt" | "chatgpt_oauth"));
            direct_match || object.values().any(account_is_chatgpt)
        }
        Value::Array(values) => values.iter().any(account_is_chatgpt),
        _ => false,
    }
}

fn event_mentions_thread(value: &Value, thread_id: &str) -> bool {
    value.pointer("/params/threadId").and_then(Value::as_str) == Some(thread_id)
        || value.pointer("/params/thread/id").and_then(Value::as_str) == Some(thread_id)
        || value.to_string().contains(thread_id)
}

fn codex_activity_message(event: &Value) -> Option<String> {
    let method = event.get("method")?.as_str()?;
    match method {
        "turn/started" => Some("模型线程已启动，正在分析任务".into()),
        "turn/plan/updated" => Some("执行计划已更新，正在继续处理".into()),
        "turn/completed" | "turn/complete" => Some("模型线程已结束，正在校验结构化结果".into()),
        "item/started" => activity_for_item(event.pointer("/params/item")?, false),
        "item/completed" => activity_for_item(event.pointer("/params/item")?, true),
        _ => None,
    }
}

fn activity_for_item(item: &Value, completed: bool) -> Option<String> {
    let item_type = item.get("type")?.as_str()?;
    let message = match (item_type, completed) {
        ("webSearch", false) => {
            let query = item.get("query").and_then(Value::as_str).map(compact_activity_text);
            match query.filter(|value| !value.is_empty()) {
                Some(query) => format!("正在搜索网页：{query}"),
                None => "正在搜索网页并核验来源".into(),
            }
        }
        ("webSearch", true) => "网页证据已返回，正在继续核验".into(),
        ("commandExecution", false) => "正在读取并处理本地任务资料".into(),
        ("commandExecution", true) => "本地资料处理完成，正在继续分析".into(),
        ("fileChange", false) => "正在写入结构化结果文件".into(),
        ("fileChange", true) => "结果文件已更新，正在继续校验".into(),
        ("mcpToolCall" | "dynamicToolCall", false) => "正在调用外部工具".into(),
        ("mcpToolCall" | "dynamicToolCall", true) => "工具执行完成，正在继续处理".into(),
        ("reasoning", false) => "正在分析当前证据".into(),
        ("reasoning", true) => "一轮分析已完成，正在继续处理".into(),
        ("agentMessage", false) => "正在整理阶段性结论".into(),
        ("agentMessage", true) => "阶段性结论已整理，正在继续处理".into(),
        ("plan", false) => "正在更新执行计划".into(),
        ("plan", true) => "执行计划已更新".into(),
        ("contextCompaction", false) => "正在压缩过长的模型上下文".into(),
        ("contextCompaction", true) => "模型上下文压缩完成".into(),
        _ => return None,
    };
    Some(message)
}

fn compaction_completed(event: &Value) -> bool {
    event.get("method").and_then(Value::as_str) == Some("thread/compacted")
        || (event.get("method").and_then(Value::as_str) == Some("item/completed")
            && event.pointer("/params/item/type").and_then(Value::as_str) == Some("contextCompaction"))
}

fn compact_activity_text(value: &str) -> String {
    let without_call_id = value.split("#ws_call_id=").next().unwrap_or(value);
    let normalized = without_call_id.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut compact = normalized.chars().take(120).collect::<String>();
    if normalized.chars().count() > 120 {
        compact.push('…');
    }
    compact
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ProviderRuntimeConfig, ProviderRuntimeModel};
    use tempfile::TempDir;

    #[test]
    fn local_model_bypasses_proxy_without_dropping_existing_exclusions() {
        let value = local_model_no_proxy(Some("internal.example".into()), Some(".example.org".into()));
        assert_eq!(value, "internal.example,.example.org,localhost,127.0.0.1,::1,[::1]");
        assert_eq!(local_model_no_proxy(None, None), "localhost,127.0.0.1,::1,[::1]");
    }

    #[test]
    fn interview_stream_keeps_final_text_and_rejects_failed_partial_answers() {
        let mut completion = CompletionText::default();
        assert_eq!(completion.observe(&json!({"method":"item/agentMessage/delta","params":{"itemId":"answer","delta":"I built "}})),Some("I built ".into()));
        completion.observe(&json!({"method":"item/agentMessage/delta","params":{"itemId":"answer","delta":"a pipeline."}}));
        completion.observe(&json!({"method":"item/completed","params":{"item":{"type":"agentMessage","id":"answer","phase":"final_answer","text":"I built a pipeline."}}}));
        assert_eq!(completion.finish(&json!({"params":{"turn":{"status":"completed","items":[]}}})).unwrap(),"I built a pipeline.");
        let mut failed = CompletionText::default();
        failed.observe(&json!({"method":"item/agentMessage/delta","params":{"itemId":"partial","delta":"This is incomplete"}}));
        assert!(failed.finish(&json!({"params":{"turn":{"status":"failed","error":{"message":"Disconnected"}}}})).unwrap_err().to_string().contains("Disconnected"));
        assert!(CompletionText::default().finish(&json!({"params":{"turn":{"status":"completed","items":[]}}})).is_err());
    }

    #[test]
    fn recognizes_chatgpt_account_read_result() {
        let account = json!({
            "account": {
                "type": "chatgpt",
                "email": "person@example.com",
                "planType": "plus"
            },
            "requiresOpenaiAuth": false
        });
        assert!(account_is_chatgpt(&account));
    }

    #[test]
    fn reads_login_completion_and_retry_fields_recursively() {
        let completion = json!({
            "method": "account/login/completed",
            "params": {"loginId": "login-1", "success": true}
        });
        let retry = json!({"method": "error", "params": {"willRetry": true}});
        assert_eq!(find_key_string(&completion, "loginId").as_deref(), Some("login-1"));
        assert_eq!(find_key_bool(&completion, "success"), Some(true));
        assert_eq!(find_key_bool(&retry, "willRetry"), Some(true));
    }

    #[test]
    fn summarizes_live_activity_without_exposing_reasoning_or_commands() {
        let web_search = json!({
            "method":"item/started",
            "params":{
                "threadId":"thread-1",
                "item":{"type":"webSearch","query":"site:example.edu target field   opportunity"}
            }
        });
        let command = json!({
            "method":"item/started",
            "params":{
                "threadId":"thread-1",
                "item":{"type":"commandExecution","command":"cat profile/master_profile.json"}
            }
        });
        let reasoning = json!({
            "method":"item/started",
            "params":{
                "threadId":"thread-1",
                "item":{"type":"reasoning","summary":["private chain of thought"]}
            }
        });

        assert_eq!(
            codex_activity_message(&web_search).as_deref(),
            Some("正在搜索网页：site:example.edu target field opportunity")
        );
        assert_eq!(
            codex_activity_message(&command).as_deref(),
            Some("正在读取并处理本地任务资料")
        );
        assert!(!codex_activity_message(&command).unwrap().contains("master_profile"));
        assert_eq!(codex_activity_message(&reasoning).as_deref(), Some("正在分析当前证据"));
        assert!(!codex_activity_message(&reasoning).unwrap().contains("chain of thought"));
        let compacted = json!({
            "method":"item/completed",
            "params":{
                "threadId":"thread-1",
                "item":{"type":"contextCompaction","id":"compact-1"}
            }
        });
        assert!(compaction_completed(&compacted));
        assert_eq!(codex_activity_message(&compacted).as_deref(), Some("模型上下文压缩完成"));
    }

    #[tokio::test]
    async fn bundled_app_server_accepts_generated_provider_profile_and_catalog() -> Result<()> {
        let runtime = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/runtime");
        if !bundled_codex_package(&runtime).is_some_and(|p| p.is_dir())
            && !runtime_binary(&runtime, "codex").is_file() {
            return Ok(())
        }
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
            data_root: root,
            runtime,
        };
        paths.ensure()?;
        let config = ProviderRuntimeConfig {
            id: "relay-test".into(),
            display_name: "Test Relay".into(),
            adapter_kind: "responses_relay".into(),
            base_url: "http://127.0.0.1:9".into(),
            secret_reference: "model-provider:relay-test:api-key".into(),
            models: vec![ProviderRuntimeModel {
                slug: "gpt-test".into(),
                display_name: "GPT Test".into(),
                supports_vision: false,
                reasoning_levels: vec!["low".into(), "high".into()],
            }],
        };
        let prepared = providers::prepare_codex_provider(&paths.codex_home, &config)?;
        let client = CodexClient::start(
            &paths,
            &prepared.config_overrides,
            Some((&prepared.env_key, "test-api-key")),
        )
        .await?;
        client.initialize().await?;
        let models = client.model_catalog().await?;
        assert!(models.to_string().contains("gpt-test"));
        Ok(())
    }

    #[cfg(any(target_os = "macos", windows))]
    #[tokio::test]
    async fn packaged_catalog_contains_astra_and_legacy_models_offline() -> Result<()> {
        let runtime = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/runtime");
        let package = bundled_codex_package(&runtime).unwrap();
        let temp = TempDir::new()?;
        let root = temp.path().to_path_buf();
        let paths = AppPaths {
            database: root.join("database/test.sqlite3"), generated: root.join("generated"),
            profile: root.join("profile"), workspaces: root.join("workspaces"),
            codex_home: root.join("codex"), backups: root.join("backups"),
            cache: root.join("cache"), logs: root.join("logs"), data_root: root, runtime,
        };
        paths.ensure()?;
        let binary = locate_codex_binary(&paths)?;
        assert_eq!(binary, runtime_binary(&package.join("bin"), "codex"));
        ensure_codex_task_runtime(&binary)?;
        let client = CodexClient::start(&paths, &[], None).await?;
        client.initialize().await?;
        let catalog = client.model_catalog().await?;
        let models = catalog["data"].as_array().unwrap();
        for name in ["gpt-6.3-astra", "gpt-6.1-sol", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"] {
            assert!(models.iter().any(|m| m["model"] == name), "Missing {name}");
        }
        let started = client.request("thread/start", json!({
            "model":"gpt-6.3-astra", "modelProvider":"openai", "cwd":paths.workspaces,
            "ephemeral":true, "sandbox":"read-only", "approvalPolicy":"never"
        })).await?;
        assert_eq!(started["model"], "gpt-6.3-astra");
        Ok(())
    }

    #[test]
    fn task_completion_checks_status_and_reports_infrastructure_failure() {
        let failed=json!({"params":{"turn":{"status":"failed","error":{"message":"model unavailable"}}}});
        assert!(validate_task_completion(&failed).unwrap_err().to_string().contains("model unavailable"));
        assert!(validate_task_completion(&json!({"params":{"turn":{"status":"completed"}}})).is_ok());
        assert_eq!(validate_task_completion(&json!({"params":{"turn":{"status":"interrupted"}}})).unwrap_err().to_string(),"cancelled");
        assert!(validate_task_completion(&json!({"params":{"turn":{}}})).is_err());
        let missing=json!({"params":{"turn":{"status":"completed","items":[{"type":"agentMessage","text":"缺少 codex-code-mode-host，无法保存结果"}]}}});
        assert!(validate_task_completion(&missing).unwrap_err().to_string().contains("工具运行时缺失"));
    }

    #[test]
    fn task_runtime_requires_companion_and_model_rejection_is_exact() -> Result<()> {
        let temp=TempDir::new()?;
        let binary=runtime_binary(temp.path(),"codex");
        let error=ensure_codex_task_runtime(&binary).unwrap_err().to_string();
        assert!(error.contains("codex-code-mode-host"));
        std::fs::write(runtime_binary(temp.path(),"codex-code-mode-host"),b"fixture")?;
        assert!(ensure_codex_task_runtime(&binary).is_ok());
        let error="The 'gpt-5.6-sol' model is not supported when using Codex with a ChatGPT account.";
        assert!(chatgpt_model_rejected(error,"gpt-5.6-sol"));
        assert!(!chatgpt_model_rejected(error,"gpt-6.1-sol"));
        assert!(!chatgpt_model_rejected("401 Unauthorized","gpt-5.6-sol"));
        Ok(())
    }

    #[cfg(unix)]
    fn auth_fixture(temp: &TempDir, state: &str) -> Result<AppPaths> {
        use std::os::unix::fs::PermissionsExt;
        let root = temp.path().to_path_buf();
        let paths = AppPaths {
            database: root.join("database/careeros.sqlite3"), generated: root.join("generated"),
            profile: root.join("profile"), workspaces: root.join("workspaces"),
            codex_home: root.join("codex"), backups: root.join("backups"),
            cache: root.join("cache"), logs: root.join("logs"), runtime: root.join("runtime"), data_root: root,
        };
        paths.ensure()?;
        std::fs::create_dir_all(&paths.runtime)?;
        std::fs::write(paths.codex_home.join("auth-state"), state)?;
        let binary = paths.runtime.join("codex");
        std::fs::write(&binary, r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
root = Path(os.environ['CODEX_HOME'])
snapshot = (root / 'auth-state').read_text()
def send(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request: continue
    method = request['method']
    params = request.get('params', {})
    with (root / 'calls.jsonl').open('a') as log:
        log.write(json.dumps({'method': method, 'threadId': params.get('threadId'), 'model': params.get('model'), 'snapshot': snapshot}) + '\n')
    result = {}
    if method == 'model/list':
        second = params.get('cursor') == 'page-two'
        result = {'data': [{'model': 'gpt-6.3-astra' if second else 'gpt-6.1-sol'}],
                  'nextCursor': 'page-two' if not second or snapshot == 'repeat' else None}
    elif method == 'account/login/start':
        snapshot = 'fresh'
        (root / 'auth-state').write_text(snapshot)
        result = {'loginId': 'fixture-login'}
    elif method == 'account/read':
        result = {'account': {'type': 'chatgpt'}, 'generation': snapshot}
    elif method in ['thread/start', 'thread/resume']:
        result = {'thread': {'id': 'fixture-thread'}}
    elif method == 'turn/start':
        result = {'turn': {'id': 'fixture-turn'}}
    send({'id': request['id'], 'result': result})
    if method == 'account/login/start':
        send({'method': 'account/login/completed', 'params': {'loginId': 'fixture-login', 'success': True}})
    if method == 'turn/start':
        if snapshot != 'fresh':
            message = "The 'gpt-6.1-sol' model is not supported when using Codex with a ChatGPT account."
            send({'method': 'error', 'params': {'threadId': 'fixture-thread', 'willRetry': False, 'error': {'message': message}}})
        else:
            send({'method': 'turn/completed', 'params': {'threadId': 'fixture-thread', 'turn': {'id': 'fixture-turn', 'status': 'completed', 'items': []}}})
"#)?;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))?;
        std::fs::write(paths.runtime.join("codex-code-mode-host"), "fixture")?;
        let conn = db::connect(&paths.database)?;
        conn.execute_batch("CREATE TABLE provider_models(id TEXT PRIMARY KEY,provider_id TEXT,model_slug TEXT,enabled INTEGER,metadata_json TEXT);
            CREATE TABLE task_model_defaults(task_type TEXT,provider_id TEXT,model_id TEXT,reasoning TEXT);
            INSERT INTO provider_models VALUES('openai:gpt-6.1-sol','openai','gpt-6.1-sol',1,'{}');")?;
        Ok(paths)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn model_list_collects_all_pages_and_rejects_repeated_cursors() -> Result<()> {
        let temp = TempDir::new()?;
        let manager = CodexManager::new(auth_fixture(&temp, "fresh")?);
        let catalog = manager.model_list().await?;
        assert_eq!(catalog["data"].as_array().unwrap().len(), 2);
        assert_eq!(catalog["data"][1]["model"], "gpt-6.3-astra");
        let other = TempDir::new()?;
        let manager = CodexManager::new(auth_fixture(&other, "repeat")?);
        assert!(manager.model_list().await.is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn login_refreshes_the_same_builtin_connection_used_by_tasks() -> Result<()> {
        let temp = TempDir::new()?;
        let paths = auth_fixture(&temp, "stale")?;
        let manager = CodexManager::new(paths);
        let login_client = manager.openai_client().await?;
        let task_client = manager.client_for_provider("openai", Some("openai-active")).await?;
        assert!(Arc::ptr_eq(&login_client, &task_client), "Login and jobs must share the same OAuth session");
        manager.start_chatgpt_login().await?;
        manager.wait_for_chatgpt_login("fixture-login").await?;
        let refreshed = manager.client_for_provider("openai", Some("openai-active")).await?;
        assert!(!Arc::ptr_eq(&refreshed, &task_client), "Successful login must invalidate cached clients");
        assert_eq!(refreshed.request("account/read", json!({})).await?["generation"], "fresh");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_model_rejection_reconnects_once_without_changing_model_or_thread() -> Result<()> {
        let temp = TempDir::new()?;
        let paths = auth_fixture(&temp, "stale")?;
        let manager = CodexManager::new(paths.clone());
        manager.client_for_provider("openai", Some("openai-active")).await?;
        std::fs::write(paths.codex_home.join("auth-state"), "fresh")?;
        let result = manager.run_task(CodexTaskRequest {
            prompt: "fixture".into(), workspace: paths.workspaces.clone(), provider_id: "openai".into(),
            account_id: Some("openai-active".into()), model: "gpt-6.1-sol".into(),
            reasoning: "high".into(), thread_id: None,
        }, None, None).await?;
        assert_eq!(result.thread_id, "fixture-thread");
        let calls: Vec<Value> = std::fs::read_to_string(paths.codex_home.join("calls.jsonl"))?.lines()
            .map(serde_json::from_str).collect::<serde_json::Result<_>>()?;
        let turns: Vec<_> = calls.iter().filter(|c| c["method"] == "turn/start").collect();
        assert_eq!(turns.len(), 2);
        assert!(turns.iter().all(|c| c["model"] == "gpt-6.1-sol"));
        assert_eq!(calls.iter().filter(|c| c["method"] == "thread/start").count(), 1);
        assert!(calls.iter().any(|c| c["method"] == "thread/resume" && c["threadId"] == "fixture-thread"));
        let enabled: bool = db::connect(&paths.database)?.query_row("SELECT enabled FROM provider_models", [], |r| r.get(0))?;
        assert!(enabled, "A stale session must not disable a working model");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn genuine_model_rejection_stops_after_one_reconnect() -> Result<()> {
        let temp = TempDir::new()?;
        let paths = auth_fixture(&temp, "blocked")?;
        let manager = CodexManager::new(paths.clone());
        let result = manager.run_task(CodexTaskRequest {
            prompt: "fixture".into(), workspace: paths.workspaces.clone(), provider_id: "openai".into(),
            account_id: Some("openai-active".into()), model: "gpt-6.1-sol".into(),
            reasoning: "high".into(), thread_id: None,
        }, None, None).await;
        assert!(result.unwrap_err().to_string().contains("ChatGPT/Codex 当前不支持模型"));
        let calls: Vec<Value> = std::fs::read_to_string(paths.codex_home.join("calls.jsonl"))?.lines()
            .map(serde_json::from_str).collect::<serde_json::Result<_>>()?;
        assert_eq!(calls.iter().filter(|c| c["method"] == "turn/start").count(), 2);
        let enabled: bool = db::connect(&paths.database)?.query_row("SELECT enabled FROM provider_models", [], |r| r.get(0))?;
        assert!(!enabled);
        Ok(())
    }

}
