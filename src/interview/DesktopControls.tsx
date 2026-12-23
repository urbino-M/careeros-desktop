import { useEffect, useState } from "react";
import { Keyboard, Settings2 } from "lucide-react";
import type { InterviewDesktop } from "./types";
type Text = (zh: string, en: string) => string;

export function DesktopControls({ value, onSave, onError, text }: { value?: InterviewDesktop; onSave: (value: InterviewDesktop) => Promise<void>; onError: (error: unknown) => void; text: Text }) {
  const [draft, setDraft] = useState(value);
  const [saving, setSaving] = useState(false);
  useEffect(() => { setDraft(value); }, [value]);
  if (!draft) return null;
  const update = (next: Partial<InterviewDesktop>) => setDraft({ ...draft, ...next });
  const labels: Record<string,string> = { answer: text("生成回答", "Answer"), screenshot: text("选择截图", "Capture region"), toggleOverlay: text("显示 / 隐藏悬浮窗", "Show / hide floating window"), toggleClickThrough: text("切换点击穿透 / 恢复交互", "Toggle click-through / restore interaction"), stop: text("停止生成和转录", "Stop generation and audio"), scrollUp: text("向上滚动答案", "Scroll answer up"), scrollDown: text("向下滚动答案", "Scroll answer down") };
  return <details className="interview-desktop-settings panel"><summary><Settings2 size={16}/>{text("悬浮窗口与全局快捷键", "Floating window and global shortcuts")}<span>{draft.layout.toUpperCase()}</span></summary><div className="desktop-settings-grid">
    <label>{text("悬浮布局", "Layout")}<select value={draft.layout} onChange={(e)=>update({layout:e.target.value as InterviewDesktop["layout"]})}><option value="chip">Chip · {text("迷你条", "Compact bar")}</option><option value="classic">Classic · {text("经典", "Classic")}</option><option value="prompter">Prompter · {text("提词器", "Prompter")}</option><option value="split">Split · {text("分栏", "Split")}</option></select></label>
    <label>{text("窗口透明度", "Window opacity")} · {Math.round(draft.opacity*100)}%<input type="range" min={0.25} max={1} step={0.05} value={draft.opacity} onChange={(e)=>update({opacity:Number(e.target.value)})}/></label>
    <label>{text("答案字号", "Answer text size")} · {Math.round(draft.fontScale*100)}%<input type="range" min={0.8} max={1.8} step={0.1} value={draft.fontScale} onChange={(e)=>update({fontScale:Number(e.target.value)})}/></label>
    <label>{text("提词滚动速度", "Prompter speed")} · {draft.prompterSpeed}<input type="range" min={8} max={100} step={4} value={draft.prompterSpeed} onChange={(e)=>update({prompterSpeed:Number(e.target.value)})}/></label>
    <label className="setting-check"><input type="checkbox" checked={draft.alwaysOnTop} onChange={(e)=>update({alwaysOnTop:e.target.checked})}/>{text("窗口置顶", "Always on top")}</label>
    <label className="setting-check"><input type="checkbox" checked={draft.protectedContent} onChange={(e)=>update({protectedContent:e.target.checked})}/>{text("系统截图保护", "System capture protection")}</label>
    <label className="setting-check"><input type="checkbox" checked={draft.clickThrough} onChange={(e)=>update({clickThrough:e.target.checked})}/>{text("点击穿透（用恢复快捷键重新交互）", "Click-through (use the recovery shortcut to interact)")}</label>
    <label className="setting-check"><input type="checkbox" checked={draft.shortcutsEnabled} onChange={(e)=>update({shortcutsEnabled:e.target.checked})}/><Keyboard size={15}/>{text("启用全局快捷键", "Enable global shortcuts")}</label>
  </div><div className="shortcut-grid">{Object.entries(labels).map(([action,label])=><label key={action}>{label}<input aria-label={label} value={draft.shortcuts[action] || ""} onChange={(e)=>update({shortcuts:{...draft.shortcuts,[action]:e.target.value}})} spellCheck={false}/></label>)}</div>
    <p className="desktop-settings-help">{text("CommandOrControl 在 Mac 上是 ⌘，其他系统上是 Ctrl。快捷键在活动面试期间生效；冲突时保留原设置。截图保护效果取决于系统和录屏软件。", "CommandOrControl means ⌘ on Mac and Ctrl elsewhere. Shortcuts apply during an active interview; conflicts keep your previous settings. Capture protection depends on the OS and recording software.")}</p>
    <button className="button secondary small" disabled={saving} onClick={async()=>{setSaving(true);try{await onSave(draft);}catch(error){onError(error);}finally{setSaving(false);}}}>{text(saving?"正在应用…":"应用窗口和快捷键设置",saving?"Applying…":"Apply window and shortcut settings")}</button>
  </details>;
}
