import { useEffect, useState } from "react";
import { Database, RefreshCw } from "lucide-react";
import { interviewApi } from "../api";
import type { SemanticStatus } from "./types";
export function SemanticControls({ revision,onError,text }: {revision:string;onError:(error:unknown)=>void;text:(zh:string,en:string)=>string}) {
  const [status,setStatus]=useState<SemanticStatus>();const [busy,setBusy]=useState(false);
  useEffect(()=>{let active=true;void interviewApi.semanticStatus().then(s=>{if(active)setStatus(s);}).catch(onError);return()=>{active=false;};},[revision]);
  return <div className={`semantic-status ${status?.available?"ready":""}`}><Database size={15}/><div><strong>{status?.available?text("本地多语言语义 + 关键词检索", "Local multilingual semantic + keyword search"):text("本地关键词检索", "Local keyword search")}</strong><small>{status?status.available?text(`${status.indexedPassages} / ${status.totalPassages} 个片段已建立向量索引。模型随应用附带，不上传资料。`,`${status.indexedPassages} / ${status.totalPassages} passages indexed. The bundled model processes documents locally.`):status.message:text("正在检查检索索引…", "Checking retrieval index…")}</small></div><button className="ivs-button" disabled={busy||!status?.available} onClick={async()=>{setBusy(true);try{setStatus(await interviewApi.indexKnowledge());}catch(error){onError(error);}finally{setBusy(false);}}}><RefreshCw size={13} className={busy?"spinning":""}/>{text(busy?"建立索引中…":"更新索引",busy?"Indexing…":"Update index")}</button></div>;
}
