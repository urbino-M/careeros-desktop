use super::*;
use crate::paths::runtime_binary;
use std::path::PathBuf;

#[derive(Debug,Clone,Deserialize)]
#[serde(rename_all="camelCase",deny_unknown_fields)]
pub struct PdfRequest { pub session_id:String,pub include_transcript:bool,pub include_suggestions:bool }

#[derive(Debug,Clone,Serialize)]
#[serde(rename_all="camelCase")]
struct Block { kind:String,text:String }

fn markdown_blocks(text:&str)->Vec<Block> {
    let mut result=Vec::new();let mut code=false;let mut buffered=Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if code { result.push(Block {kind:"code".into(),text:wrap_code(&buffered.join("\n"))});buffered.clear(); }
            code=!code;continue;
        }
        if code { buffered.push(line);continue; }
        if line.trim().is_empty() { continue; }
        let trimmed=line.trim();
        let (kind,text)=if trimmed.starts_with('#') { ("heading",trimmed.trim_start_matches('#').trim()) }
            else if trimmed.starts_with("- ") || trimmed.starts_with("* ") { ("bullet",&trimmed[2..]) }
            else if let Some(quote)=trimmed.strip_prefix("> ") { ("quote",quote) }
            else { ("paragraph",line) };
        result.push(Block {kind:kind.into(),text:text.replace("**","")});
    }
    if !buffered.is_empty() { result.push(Block {kind:"code".into(),text:wrap_code(&buffered.join("\n"))}); }
    result
}

fn wrap_code(text:&str)->String {
    let mut lines=Vec::new();
    for line in text.lines() {
        let mut part=String::new();let mut width=0;
        for character in line.chars() {
            let size=if character.is_ascii() {1} else {2};
            if width+size>96 { lines.push(part);part="  ↪ ".into();width=4; }
            part.push(character);width+=size;
        }
        lines.push(part);
    }
    lines.join("\n")
}

fn data(session:&Session,request:&PdfRequest)->serde_json::Value {
    let mut blocks=markdown_blocks(session.report.as_deref().unwrap_or("尚未生成面试复盘 / No interview review has been generated."));
    if !session.coding.problem.is_empty() {
        blocks.push(Block {kind:"section".into(),text:"编程工作区 / Coding workspace".into()});
        blocks.push(Block {kind:"paragraph".into(),text:session.coding.problem.clone()});
        if !session.coding.code.is_empty() { blocks.push(Block {kind:"code".into(),text:wrap_code(&session.coding.code)}); }
        if !session.coding.review.is_empty() { blocks.extend(markdown_blocks(&session.coding.review)); }
    }
    if request.include_transcript {
        blocks.push(Block {kind:"section".into(),text:"实际对话 / Actual transcript".into()});
        for message in &session.messages {
            blocks.push(Block {kind:"speaker".into(),text:format!("{} · {}",if message.role=="candidate" { "候选人 / Candidate" } else { "面试官 / Interviewer" },message.at)});
            blocks.push(Block {kind:"paragraph".into(),text:message.text.clone()});
        }
    }
    if request.include_suggestions {
        blocks.push(Block {kind:"section".into(),text:"AI 参考答案 / Suggested answers".into()});
        blocks.push(Block {kind:"quote".into(),text:"以下是辅助建议，不代表候选人实际说过的话。 / Suggestions are not evidence of candidate speech.".into()});
        for (index,answer) in session.answers.iter().enumerate() {
            blocks.push(Block {kind:"heading".into(),text:format!("{}. {}",index+1,answer.question)});
            blocks.extend(markdown_blocks(&answer.answer));
            for source in &answer.citations { blocks.push(Block {kind:"quote".into(),text:format!("{} · #{}\n{}",source.title,source.chunk_index+1,source.excerpt)}); }
        }
    }
    serde_json::json!({"title":session.title,"date":session.created_at,"role":session.profile.role,"company":session.profile.company,
        "mode":session.config.mode,"model":session.config.model,"language":session.config.language,"messages":session.messages.len(),
        "candidateMessages":session.messages.iter().filter(|m|m.role=="candidate").count(),"answers":session.answers.len(),"blocks":blocks})
}

fn write_private(path:&Path,bytes:&[u8])->Result<()> {
    let mut file=fs::OpenOptions::new().create_new(true).write(true).open(path)?;
    crate::secrets::ensure_private_file(path)?;file.write_all(bytes)?;file.sync_all()?;Ok(())
}

pub async fn export_pdf(paths:&AppPaths,request:PdfRequest)->Result<String> {
    let session=get_session(paths,&request.session_id)?;
    let directory=owned_directory(&paths.data_root,&format!("interviews/exports/{}",Uuid::new_v4()))?;
    write_private(&directory.join("report-data.json"),&serde_json::to_vec_pretty(&data(&session,&request))?)?;
    write_private(&directory.join("report.typ"),include_bytes!("../../resources/templates/interview-report.typ"))?;
    let candidates=[runtime_binary(&paths.runtime,"typst"),runtime_binary(&paths.data_root.join("runtime"),"typst"),PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/runtime/typst")];
    let binary=candidates.iter().find(|p|p.is_file()).context("缺少内置 PDF 排版程序，请重新安装 CareerOS")?;
    let pending=directory.join("report.pending.pdf");
    let output=tokio::time::timeout(std::time::Duration::from_secs(60),tokio::process::Command::new(binary)
        .arg("compile").arg("--root").arg(&directory).arg(directory.join("report.typ")).arg(&pending)
        .stdin(std::process::Stdio::null()).kill_on_drop(true).output()).await.context("PDF 生成超时")??;
    if !output.status.success() { bail!("PDF 生成失败：{}",String::from_utf8_lossy(&output.stderr).chars().take(3000).collect::<String>()); }
    crate::secrets::ensure_private_file(&pending)?;
    let document=lopdf::Document::load(&pending).context("PDF 输出无效")?;
    if document.get_pages().is_empty() { bail!("PDF 没有页面"); }
    let final_path=directory.join("interview-review.pdf");fs::rename(pending,&final_path)?;
    Ok(final_path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_text_is_data_and_code_stays_literal() {
        let blocks=markdown_blocks("## Review\n- Strong evidence\n```python\nprint('#include(\"secret\")')\n```\n> source");
        assert_eq!(blocks.len(),4);assert_eq!(blocks[2].kind,"code");assert!(blocks[2].text.contains("#include"));
    }
}
