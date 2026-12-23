use crate::{interview,interview_audio,interview_commands,AppState,paths::AppPaths};
use anyhow::{bail,Context,Result};
use rusqlite::{params,OptionalExtension};
use serde::{Deserialize,Serialize};
use std::{collections::{BTreeMap,HashSet},sync::Mutex};
use tauri::{Emitter,Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt,Shortcut,ShortcutState};

const ACTIONS:&[&str]=&["answer","screenshot","toggleOverlay","toggleClickThrough","stop","scrollUp","scrollDown"];

#[derive(Debug,Clone,Serialize,Deserialize)]
#[serde(rename_all="camelCase",deny_unknown_fields,default)]
pub struct DesktopPreferences {
    pub layout:String,pub opacity:f64,pub click_through:bool,pub protected_content:bool,
    pub always_on_top:bool,pub font_scale:f64,pub prompter_speed:f64,
    pub shortcuts_enabled:bool,pub shortcuts:BTreeMap<String,String>,
}
impl Default for DesktopPreferences {
    fn default()->Self { Self {
        layout:"classic".into(),opacity:1.0,click_through:false,protected_content:true,always_on_top:true,font_scale:1.0,prompter_speed:24.0,shortcuts_enabled:true,
        shortcuts:[("answer","CommandOrControl+Shift+Enter"),("screenshot","CommandOrControl+Shift+S"),("toggleOverlay","CommandOrControl+Shift+Space"),("toggleClickThrough","CommandOrControl+Shift+L"),("stop","CommandOrControl+Shift+Escape"),("scrollUp","CommandOrControl+Shift+ArrowUp"),("scrollDown","CommandOrControl+Shift+ArrowDown")].into_iter().map(|(a,s)|(a.into(),s.into())).collect(),
    } }
}

#[derive(Default)]
pub struct DesktopManager {
    active:Mutex<Option<String>>,preferences:Mutex<DesktopPreferences>,registered:Mutex<Vec<Shortcut>>,
    screenshots:Mutex<PendingScreenshot>,
}

#[derive(Debug,Clone,Serialize)]
#[serde(rename_all="camelCase")]
pub struct ScreenshotState { pub session_id:String, pub revision:u64, pub image:Option<String> }

/// Ephemeral and shared by the main window, overlay and native shortcuts.
#[derive(Default)]
struct PendingScreenshot {
    session_id:Option<String>,image:Option<String>,revision:u64,capture_ticket:u64,
}

impl PendingScreenshot {
    fn snapshot(&self,session_id:&str)->ScreenshotState {
        ScreenshotState { session_id:session_id.into(),revision:self.revision,
            image:if self.session_id.as_deref()==Some(session_id) { self.image.clone() } else { None } }
    }

    fn activate(&mut self,session_id:Option<&str>)->Option<ScreenshotState> {
        if self.session_id.as_deref()==session_id { return None; }
        let previous=self.session_id.take();
        self.session_id=session_id.map(str::to_owned);self.image=None;
        self.revision+=1;self.capture_ticket+=1;
        previous.map(|id|self.snapshot(&id))
    }

    fn begin_capture(&mut self,session_id:&str)->Result<u64> {
        if self.session_id.as_deref()!=Some(session_id) { bail!("请先打开这场面试再选择截图"); }
        self.capture_ticket+=1;Ok(self.capture_ticket)
    }

    fn finish_capture(&mut self,session_id:&str,ticket:u64,image:String)->Result<ScreenshotState> {
        if self.session_id.as_deref()!=Some(session_id) || ticket!=self.capture_ticket {
            bail!("截图所属会话已切换或截图已移除，请重新选择");
        }
        self.image=Some(image);self.revision+=1;Ok(self.snapshot(session_id))
    }

    fn clear(&mut self,session_id:&str,revision:u64)->ScreenshotState {
        if self.session_id.as_deref()==Some(session_id) && self.revision==revision {
            self.image=None;self.revision+=1;self.capture_ticket+=1;
        }
        self.snapshot(session_id)
    }
}

fn screenshot_changed(app:&tauri::AppHandle,value:&ScreenshotState) {
    let _=app.emit("careeros://interview-screenshot",value);
}

impl DesktopManager {
    pub fn screenshot(&self,session_id:&str)->Result<ScreenshotState> {
        Ok(self.screenshots.lock().map_err(|_|anyhow::anyhow!("截图状态不可用"))?.snapshot(session_id))
    }
}

pub async fn capture_screenshot(app:&tauri::AppHandle,session_id:&str)->Result<ScreenshotState> {
    let state=app.state::<AppState>();
    let session=interview::get_session(&state.paths,session_id)?;
    if session.ended_at.is_some() { bail!("面试已结束，请新建场次继续"); }
    let ticket=state.interview_desktop.screenshots.lock().map_err(|_|anyhow::anyhow!("截图状态不可用"))?.begin_capture(session_id)?;
    let image=interview_audio::capture_screenshot(&state.paths).await?;
    let value=state.interview_desktop.screenshots.lock().map_err(|_|anyhow::anyhow!("截图状态不可用"))?.finish_capture(session_id,ticket,image)?;
    screenshot_changed(app,&value);Ok(value)
}

pub fn clear_screenshot(app:&tauri::AppHandle,session_id:&str,revision:u64)->Result<ScreenshotState> {
    let state=app.state::<AppState>();
    let value=state.interview_desktop.screenshots.lock().map_err(|_|anyhow::anyhow!("截图状态不可用"))?.clear(session_id,revision);
    screenshot_changed(app,&value);Ok(value)
}

pub fn preferences(paths:&AppPaths)->Result<DesktopPreferences> {
    let conn=crate::db::connect(&paths.database)?;
    let json:Option<String>=conn.query_row("SELECT preferences_json FROM native_interview_preferences WHERE id='desktop'",[],|r|r.get(0)).optional()?;
    let value=json.map(|json|serde_json::from_str(&json)).transpose()?.unwrap_or_default();
    validate(&value)?;Ok(value)
}

fn validate(value:&DesktopPreferences)->Result<()> {
    if !matches!(value.layout.as_str(),"chip"|"classic"|"prompter"|"split") { bail!("悬浮布局无效"); }
    if !value.opacity.is_finite() || !(0.25..=1.0).contains(&value.opacity) { bail!("透明度需为 25%–100%"); }
    if !value.font_scale.is_finite() || !(0.8..=1.8).contains(&value.font_scale) { bail!("字号比例需为 80%–180%"); }
    if !value.prompter_speed.is_finite() || !(8.0..=100.0).contains(&value.prompter_speed) { bail!("提词滚动速度无效"); }
    let mut shortcuts=HashSet::new();
    for (action,binding) in &value.shortcuts {
        if !ACTIONS.contains(&action.as_str()) { bail!("未知快捷键操作：{action}"); }
        if binding.is_empty() { continue; }
        if !binding.contains('+') { bail!("全局快捷键必须包含修饰键"); }
        let parsed:Shortcut=binding.parse().with_context(||format!("快捷键无效：{binding}"))?;
        if !shortcuts.insert(parsed.id()) { bail!("全局快捷键不能重复"); }
    }
    if value.click_through && (!value.shortcuts_enabled || value.shortcuts.get("toggleClickThrough").is_none_or(|key|key.is_empty())) {
        bail!("点击穿透需要启用恢复交互的全局快捷键");
    }
    Ok(())
}

fn register(app:&tauri::AppHandle,value:&DesktopPreferences)->Result<()> {
    let state=app.state::<AppState>();
    let mut current=state.interview_desktop.registered.lock().map_err(|_|anyhow::anyhow!("快捷键状态不可用"))?;
    for shortcut in current.drain(..) { let _=app.global_shortcut().unregister(shortcut); }
    if !value.shortcuts_enabled || state.interview_desktop.active.lock().unwrap().is_none() { return Ok(()); }
    for (action,binding) in &value.shortcuts {
        if binding.is_empty() { continue; }
        let shortcut:Shortcut=binding.parse()?;let action=action.clone();
        let installed=app.global_shortcut().on_shortcut(shortcut,move |app,_,event| {
            if event.state==ShortcutState::Pressed { dispatch(app.clone(),action.clone()); }
        });
        if let Err(error)=installed {
            for shortcut in current.drain(..) { let _=app.global_shortcut().unregister(shortcut); }
            bail!("无法注册快捷键 {binding}，可能被其他程序占用：{error}");
        }
        current.push(shortcut);
    }
    Ok(())
}

pub fn activate(app:&tauri::AppHandle,session_id:&str)->Result<DesktopPreferences> {
    let state=app.state::<AppState>();
    let session=interview::get_session(&state.paths,session_id)?;
    if state.interview_desktop.active.lock().unwrap().as_deref()==Some(session_id) && session.ended_at.is_none() {
        return Ok(state.interview_desktop.preferences.lock().unwrap().clone());
    }
    let value=preferences(&state.paths)?;
    let previous_active=state.interview_desktop.active.lock().unwrap().clone();
    let previous_preferences=state.interview_desktop.preferences.lock().unwrap().clone();
    *state.interview_desktop.active.lock().unwrap()=if session.ended_at.is_none() { Some(session_id.into()) } else { None };
    // Never restore click-through implicitly on startup; the user can enable it
    // after confirming that the recovery shortcut registered successfully.
    let mut effective=value;effective.click_through=false;
    *state.interview_desktop.preferences.lock().unwrap()=effective.clone();
    if let Err(error)=register(app,&effective) {
        *state.interview_desktop.active.lock().unwrap()=previous_active;
        *state.interview_desktop.preferences.lock().unwrap()=previous_preferences.clone();
        let _=register(app,&previous_preferences);
        return Err(error);
    }
    if let Some(cleared)=state.interview_desktop.screenshots.lock().unwrap().activate(
        if session.ended_at.is_none() { Some(session_id) } else { None }
    ) { screenshot_changed(app,&cleared); }
    if let Some(window)=app.get_webview_window("interview-overlay") {
        retarget_overlay(&window,session_id)?;
        apply_window(app,&effective,false)?;
    }
    let _=app.emit("careeros://interview-desktop",&effective);
    Ok(effective)
}

fn overlay_url(mut url:url::Url,session_id:&str)->url::Url {
    url.set_fragment(Some(&format!("/interview/{session_id}/overlay")));url
}

pub fn retarget_overlay(window:&tauri::WebviewWindow,session_id:&str)->Result<()> {
    let current=window.url()?;let next=overlay_url(current.clone(),session_id);
    if current!=next { window.navigate(next)?; }
    Ok(())
}

pub fn deactivate(app:&tauri::AppHandle,session_id:&str) {
    let state=app.state::<AppState>();
    let mut active=state.interview_desktop.active.lock().unwrap();
    if active.as_deref()!=Some(session_id) { return; }
    *active=None;
    drop(active);
    if let Some(cleared)=state.interview_desktop.screenshots.lock().unwrap().activate(None) { screenshot_changed(app,&cleared); }
    let mut value=state.interview_desktop.preferences.lock().unwrap().clone();value.click_through=false;
    *state.interview_desktop.preferences.lock().unwrap()=value.clone();
    let _=register(app,&value);let _=apply_window(app,&value,false);
    if let Some(window)=app.get_webview_window("interview-overlay") { let _=window.hide(); }
    let _=app.emit("careeros://interview-desktop",&value);
}

pub fn update(app:&tauri::AppHandle,value:DesktopPreferences)->Result<DesktopPreferences> {
    validate(&value)?;let state=app.state::<AppState>();
    let old=state.interview_desktop.preferences.lock().unwrap().clone();
    if let Err(error)=register(app,&value) { let _=register(app,&old);return Err(error); }
    let conn=crate::db::connect(&state.paths.database)?;
    if let Err(error)=conn.execute("INSERT INTO native_interview_preferences(id,preferences_json,updated_at) VALUES('desktop',?1,?2) ON CONFLICT(id) DO UPDATE SET preferences_json=excluded.preferences_json,updated_at=excluded.updated_at",params![serde_json::to_string(&value)?,chrono::Utc::now().to_rfc3339()]) {
        let _=register(app,&old);return Err(error.into());
    }
    *state.interview_desktop.preferences.lock().unwrap()=value.clone();apply_window(app,&value,old.layout!=value.layout)?;
    let _=app.emit("careeros://interview-desktop",&value);Ok(value)
}

pub fn apply_window(app:&tauri::AppHandle,prefs:&DesktopPreferences,resize:bool)->Result<()> {
    let Some(window)=app.get_webview_window("interview-overlay") else { return Ok(()); };
    window.set_always_on_top(prefs.always_on_top)?;window.set_content_protected(prefs.protected_content)?;
    window.set_ignore_cursor_events(prefs.click_through)?;
    let (width,height)=match prefs.layout.as_str() { "chip"=>(440.0,180.0),"prompter"=>(860.0,520.0),"split"=>(1080.0,680.0),_=>(520.0,700.0) };
    if resize { window.set_size(tauri::LogicalSize::new(width,height))?; }
    #[cfg(target_os="macos")] {
        let window_copy=window.clone();let opacity=prefs.opacity;
        window.run_on_main_thread(move || {
            if let Ok(pointer)=window_copy.ns_window() {
                // This pointer is the Tauri-owned NSWindow and is used only on
                // the main thread; it is never retained after the callback.
                unsafe { (&*(pointer as *const objc2_app_kit::NSWindow)).setAlphaValue(opacity); }
            }
        })?;
    }
    Ok(())
}

#[derive(Serialize,Clone)]
#[serde(rename_all="camelCase")]
struct ActionEvent { session_id:String,action:String,text:String }
fn notify(app:&tauri::AppHandle,id:&str,action:&str,text:String) { let _=app.emit("careeros://interview-action",ActionEvent {session_id:id.into(),action:action.into(),text}); }

fn shortcut_answer_request(session:&interview::Session,screenshot:Option<String>)->Result<interview::GenerationRequest> {
    let mut question=interview::smart::manual_question(session);
    if question.is_empty() {
        if screenshot.is_none() { bail!("还没有可回答的问题"); }
        question="Answer the interview question in the attached screenshot.".into();
    }
    if screenshot.is_none() && session.answers.last().is_some_and(|a|a.question==question) {
        bail!("这段问题已有参考答案；可在主窗口重新生成");
    }
    Ok(interview::GenerationRequest {session_id:session.id.clone(),question,kind:"answer".into(),screenshot})
}

fn dispatch(app:tauri::AppHandle,action:String) {
    tauri::async_runtime::spawn(async move {
        let state=app.state::<AppState>();let Some(id)=state.interview_desktop.active.lock().unwrap().clone() else { return; };
        let result=async {
            match action.as_str() {
                "answer"=> {
                    let session=interview::get_session(&state.paths,&id)?;
                    let image=state.interview_desktop.screenshot(&id)?.image;
                    let request=shortcut_answer_request(&session,image)?;
                    interview_commands::generate_interview_response(app.clone(),app.state::<AppState>(),request,uuid::Uuid::new_v4().to_string()).await.map_err(anyhow::Error::msg)?;
                },
                "screenshot"=> { capture_screenshot(&app,&id).await?; },
                "toggleOverlay"=> {
                    if let Some(window)=app.get_webview_window("interview-overlay") { if window.is_visible()? { window.hide()?; } else { window.show()?; } }
                    else { interview_commands::open_interview_overlay(app.clone(),app.state::<AppState>(),id.clone()).map_err(anyhow::Error::msg)?; }
                },
                "toggleClickThrough"=> { let mut value=state.interview_desktop.preferences.lock().unwrap().clone();value.click_through=!value.click_through;update(&app,value)?; },
                "stop"=> {
                    interview_commands::cancel_interview_response(app.state::<AppState>(),id.clone()).await.map_err(anyhow::Error::msg)?;
                    if state.interview_audio.status().await.session_id.as_deref()==Some(&id) { state.interview_audio.stop().await?; }
                },
                "scrollUp"|"scrollDown"=>notify(&app,&id,&action,String::new()),
                _=>(),
            }
            Ok::<_,anyhow::Error>(())
        }.await;
        if let Err(error)=result { notify(&app,&id,"error",error.to_string()); }
    });
}

#[tauri::command]
pub fn get_interview_desktop(state:tauri::State<'_,AppState>)->Result<DesktopPreferences,String> {
    if state.interview_desktop.active.lock().unwrap().is_some() { return Ok(state.interview_desktop.preferences.lock().unwrap().clone()); }
    let mut value=preferences(&state.paths).map_err(crate::display_error)?;value.click_through=false;Ok(value)
}
#[tauri::command]
pub fn activate_interview_desktop(app:tauri::AppHandle,session_id:String)->Result<DesktopPreferences,String> { activate(&app,&session_id).map_err(crate::display_error) }
#[tauri::command]
pub fn update_interview_desktop(app:tauri::AppHandle,preferences:DesktopPreferences)->Result<DesktopPreferences,String> { update(&app,preferences).map_err(crate::display_error) }
#[tauri::command]
pub fn get_interview_screenshot(state:tauri::State<'_,AppState>,session_id:String)->Result<ScreenshotState,String> {
    interview::get_session(&state.paths,&session_id).map_err(crate::display_error)?;
    state.interview_desktop.screenshot(&session_id).map_err(crate::display_error)
}
#[tauri::command]
pub fn clear_interview_screenshot(app:tauri::AppHandle,session_id:String,revision:u64)->Result<ScreenshotState,String> {
    clear_screenshot(&app,&session_id,revision).map_err(crate::display_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session()->interview::Session {
        serde_json::from_value(serde_json::json!({
            "id":uuid::Uuid::new_v4().to_string(),"title":"Screenshot test","createdAt":"2026-11-14T00:00:00Z",
            "config":{"profileId":"profile","mode":"copilot","language":"ja-JP","domain":"technical",
                "providerId":"fixture","model":"vision","reasoning":"","knowledgeEnabled":false,
                "autoAnswer":false,"pauseMs":1200,"assistance":false},
            "profile":{"id":"profile","title":"Synthetic profile","role":"Engineer","company":"",
                "companyContext":"","jobDescription":"","resume":"","instructions":"","createdAt":"","updatedAt":""},
            "messages":[],"answers":[]
        })).unwrap()
    }

    #[test]
    fn screenshot_shortcut_sends_the_selected_image_even_without_transcript() {
        let mut session=session();let mut pending=PendingScreenshot::default();
        pending.activate(Some(&session.id));
        let capture=pending.begin_capture(&session.id).unwrap();
        let image="data:image/png;base64,iVBORw0KGgo=".to_owned();
        let captured=pending.finish_capture(&session.id,capture,image.clone()).unwrap();
        let request=shortcut_answer_request(&session,pending.snapshot(&session.id).image).unwrap();
        assert_eq!(request.screenshot.as_deref(),Some(image.as_str()));
        assert!(!request.question.is_empty());assert_eq!(request.session_id,session.id);
        session.messages.push(interview::TranscriptItem { id:"question".into(),role:"interviewer".into(),
            text:"Explain this chart".into(),source:"manual".into(),at:"2026-11-14T00:00:00Z".into() });
        session.answers.push(interview::InterviewAnswer { id:"answer".into(),question:"Explain this chart".into(),
            answer:"Previous text answer".into(),citations:vec![],at:String::new(),model:"vision".into() });
        assert!(shortcut_answer_request(&session,None).is_err());
        assert!(shortcut_answer_request(&session,pending.snapshot(&session.id).image).is_ok());
        let cleared=pending.clear(&session.id,captured.revision);
        assert!(cleared.image.is_none());
        assert!(shortcut_answer_request(&session,pending.snapshot(&session.id).image).is_err());
    }

    #[test]
    fn screenshot_removal_switch_and_completion_cannot_restore_or_clear_newer_images() {
        let mut pending=PendingScreenshot::default();pending.activate(Some("first"));
        let ticket=pending.begin_capture("first").unwrap();
        let first=pending.finish_capture("first",ticket,"first-image".into()).unwrap();
        // A failed model call leaves this snapshot available for a retry.
        assert_eq!(pending.snapshot("first").image,first.image);
        let ticket=pending.begin_capture("first").unwrap();
        let second=pending.finish_capture("first",ticket,"second-image".into()).unwrap();
        assert_eq!(pending.clear("first",first.revision).image,second.image,"a late answer cannot clear a newer selection");
        let ticket=pending.begin_capture("first").unwrap();
        let removed=pending.clear("first",second.revision);
        assert!(removed.image.is_none());
        assert!(pending.finish_capture("first",ticket,"late-image".into()).is_err());
        let ticket=pending.begin_capture("first").unwrap();
        let cleared=pending.activate(Some("second")).unwrap();
        assert_eq!(cleared.session_id,"first");assert!(cleared.image.is_none());
        assert!(pending.snapshot("second").image.is_none());
        assert!(pending.snapshot("first").image.is_none());
        pending.activate(Some("first"));
        assert!(pending.finish_capture("first",ticket,"previous-session-image".into()).is_err());
        let ticket=pending.begin_capture("first").unwrap();
        pending.activate(None);
        assert!(pending.finish_capture("first",ticket,"ended-session-image".into()).is_err());
        assert!(pending.begin_capture("first").is_err());
        let serialized=serde_json::to_value(removed).unwrap();
        assert_eq!(serialized["sessionId"],"first");assert!(serialized["image"].is_null());
        assert!(serialized["revision"].as_u64().is_some());
    }

    #[test]
    fn overlay_retarget_preserves_platform_origin_and_replaces_old_session() {
        for origin in ["tauri://localhost/index.html#/interview/old/overlay","http://tauri.localhost/index.html#/interview/old/overlay","http://127.0.0.1:1420/index.html#/interview/old/overlay"] {
            let original=url::Url::parse(origin).unwrap();let next=overlay_url(original.clone(),"next");
            assert_eq!(next.scheme(),original.scheme());assert_eq!(next.host_str(),original.host_str());
            assert_eq!(next.port(),original.port());assert_eq!(next.path(),original.path());
            assert_eq!(next.fragment(),Some("/interview/next/overlay"));
            assert_eq!(overlay_url(next.clone(),"next"),next);
        }
    }
    #[test]
    fn click_through_always_has_a_recovery_shortcut() {
        let mut p=DesktopPreferences::default();assert!(validate(&p).is_ok());
        p.click_through=true;p.shortcuts_enabled=false;assert!(validate(&p).is_err());
        p.shortcuts_enabled=true;p.shortcuts.insert("toggleClickThrough".into(),String::new());assert!(validate(&p).is_err());
        p=DesktopPreferences::default();p.shortcuts.insert("answer".into(),p.shortcuts["stop"].clone());assert!(validate(&p).is_err());
        p=DesktopPreferences::default();p.opacity=f64::NAN;assert!(validate(&p).is_err());
    }
}
