import CodeMirror from "@uiw/react-codemirror";
import { python } from "@codemirror/lang-python";
import { javascript } from "@codemirror/lang-javascript";
import { cpp } from "@codemirror/lang-cpp";
import { java } from "@codemirror/lang-java";
import { rust } from "@codemirror/lang-rust";
import { Copy, Save, Sparkles } from "lucide-react";
import { useMemo, useState } from "react";
import ReactMarkdown from "react-markdown";
import { errorMessage } from "../api";
import { useUiPreferences } from "../uiPreferences";
import type { useInterviewSession } from "./useInterviewSession";
import type { CodingWorkspace } from "./types";

const empty:CodingWorkspace={problem:"",language:"python",code:"",testCases:"",solution:"",review:""};
export default function CodingPanel({controller:c,text}:{controller:ReturnType<typeof useInterviewSession>;text:(zh:string,en:string)=>string}) {
  const {theme}=useUiPreferences();
  const [draft,setDraft]=useState<CodingWorkspace>({...empty,...c.session?.coding,language:c.session?.coding?.language||"python"});
  const [dirty,setDirty]=useState(false);const [saving,setSaving]=useState(false);const [resultTab,setResultTab]=useState<"solution"|"review">("solution");
  const ended=Boolean(c.session?.endedAt);
  const extensions=useMemo(()=>draft.language==="python"?[python()]:draft.language==="javascript"?[javascript()]:draft.language==="typescript"?[javascript({typescript:true})]:draft.language==="cpp"?[cpp()]:draft.language==="java"?[java()]:draft.language==="rust"?[rust()]:[],[draft.language]);
  const update=(next:Partial<CodingWorkspace>)=>{setDraft({...draft,...next});setDirty(true);};
  const save=async()=>{setSaving(true);try{await c.saveCoding(draft);setDirty(false);}finally{setSaving(false);}};
  const generate=async(kind:"coding_solution"|"coding_review")=>{try{await save();setResultTab(kind==="coding_review"?"review":"solution");await c.generate(kind,draft.problem);}catch(error){c.setError(errorMessage(error));}};
  const streaming=c.busy&&c.generationKind===(resultTab==="solution"?"coding_solution":"coding_review");
  const result=streaming?c.stream:resultTab==="solution"?c.session?.coding?.solution:c.session?.coding?.review;
  const resultHash=resultTab==="solution"?c.session?.coding?.solutionHash:c.session?.coding?.reviewHash;
  const stale=Boolean(result && (dirty || (resultHash && resultHash!==c.session?.coding?.sourceHash)));
  const questions=(c.session?.practiceQuestions||[]).filter(q=>q.bank==="coding"||q.bank==="system-design");
  const assistance=c.session?.config.mode!=="mock"||c.session.config.assistance;
  return <div className="coding-workspace"><section className="panel coding-editor-panel"><div className="panel-title"><div><span className="section-kicker">PROBLEM / REASONING / CODE</span><h3>{text("编程工作区", "Coding workspace")}</h3></div><span className="ivs-badge">{dirty?text("未保存", "Unsaved"):text("已保存到本场", "Saved to session")}</span></div>
    {questions.length>0&&<label>{text("载入练习题", "Load a practice problem")}<select defaultValue="" disabled={ended} onChange={e=>{const q=questions.find(q=>q.id===e.target.value);if(q)update({problem:q.question});}}><option value="">{text("选择题目，或填写自己的题目…", "Choose a problem, or write your own…")}</option>{questions.map(q=><option key={q.id} value={q.id}>{q.title}</option>)}</select></label>}
    <label>{text("题目与约束", "Problem and constraints")}<textarea rows={5} value={draft.problem} maxLength={12000} disabled={ended} onChange={e=>update({problem:e.target.value})}/></label><div className="coding-editor-toolbar"><label>{text("语言", "Language")}<select value={draft.language} disabled={ended} onChange={e=>update({language:e.target.value})}>{["python","javascript","typescript","cpp","java","rust","go","sql"].map(lang=><option value={lang} key={lang}>{lang=== "cpp"?"C++":lang}</option>)}</select></label><button className="button ghost small" disabled={!draft.code} onClick={()=>void navigator.clipboard.writeText(draft.code)}><Copy size={13}/>{text("复制代码", "Copy code")}</button></div>
    <div className="code-editor" aria-label={text("候选人代码编辑器", "Candidate code editor")}><CodeMirror value={draft.code} height="370px" extensions={extensions} theme={theme==="dark"?"dark":"light"} editable={!ended && !c.busy} basicSetup={{lineNumbers:true,foldGutter:true,highlightActiveLine:true,autocompletion:true}} onChange={value=>update({code:value})}/></div>
    <label>{text("示例、边界条件与预期结果", "Examples, edge cases and expected results")}<textarea rows={4} maxLength={12000} value={draft.testCases} disabled={ended} onChange={e=>update({testCases:e.target.value})}/></label><div className="answer-actions"><button className="button secondary small" disabled={ended||saving||!dirty} onClick={()=>void save().catch(error=>c.setError(errorMessage(error)))}><Save size={14}/>{text("保存代码", "Save code")}</button><button className="button primary small" disabled={ended||c.busy||saving||!draft.problem.trim()||!assistance} onClick={()=>void generate("coding_solution")}><Sparkles size={14}/>{text("思路与解法", "Approach and solution")}</button><button className="button secondary small" disabled={ended||c.busy||saving||!draft.problem.trim()||!draft.code.trim()} onClick={()=>void generate("coding_review")}>{text("检查我的代码", "Review my code")}</button></div><small>{text("模型会分析逻辑、复杂度和用例；代码不会在本机执行。", "The model reviews logic, complexity and test cases. Code is not executed locally.")}</small>
  </section><section className="panel coding-result-panel"><div className="workspace-tabs"><button className={resultTab==="solution"?"active":""} onClick={()=>setResultTab("solution")}>{text("参考解法", "Suggested solution")}</button><button className={resultTab==="review"?"active":""} onClick={()=>setResultTab("review")}>{text("代码检查", "Code review")}</button></div>{c.busy&&<button className="text-action" onClick={()=>void c.cancel()}>{text("停止生成", "Stop generation")}</button>}{stale && <p className="answer-question-label">{text("这是上一版本的检查结果；当前代码已有修改。", "This result refers to an earlier version; the code has changed.")}</p>}<div className="markdown-document coding-result">{result && (resultTab === "review" || assistance)?<ReactMarkdown>{result}</ReactMarkdown>:<p>{text("先填写题目。可以请求解题思路，也可以提交自己的代码获取检查意见。", "Add a problem to request an approach, or write your own code and ask for a review.")}</p>}</div></section></div>;
}
