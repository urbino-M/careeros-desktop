import { useEffect, useState } from "react";
import type { InterviewTurn } from "./types";
export function SmartTurns({turns,onAnswer,disabled,text}:{turns:InterviewTurn[];onAnswer:(question:string)=>void;disabled:boolean;text:(zh:string,en:string)=>string}) {
  const [now,setNow]=useState(Date.now());
  useEffect(()=>{if(!turns.some(t=>t.state==="waiting"))return;const timer=window.setInterval(()=>setNow(Date.now()),250);return()=>window.clearInterval(timer);},[turns]);
  if(!turns.length)return null;
  return <div className="smart-turns" aria-label={text("Smart 问题状态", "Smart question states")}>{turns.slice(-12).map(turn=>{
    const label={checking:text("判断中", "Checking"),ready:text("准备回答", "Ready"),waiting:text("等待续句", "Waiting for continuation"),skipped:text("已跳过", "Skipped"),answered:`Q${turn.sequence||""} · ${text("已回答", "Answered")}`,failed:text("判断失败，可手动回答", "Check failed; answer manually")}[turn.state];
    const seconds=turn.waitUntil?Math.max(0,Math.ceil((Date.parse(turn.waitUntil)-now)/1000)):0;
    return <article key={turn.id} className={`smart-turn ${turn.state}`}><header><strong>{label}{turn.state==="waiting"&&` · ${seconds}s`}</strong>{turn.state!=="answered"&&<button disabled={disabled} className="text-action" onClick={()=>onAnswer(turn.question)}>{text("手动回答", "Answer manually")}</button>}</header><p>{turn.question}</p>{turn.reason&&<small>{turn.reason}</small>}</article>;
  })}</div>;
}
