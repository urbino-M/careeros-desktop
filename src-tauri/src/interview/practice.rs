use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all="camelCase",deny_unknown_fields)]
pub struct PracticeQuestion {
    pub id:String, pub bank:String, pub title:String, pub question:String,
    pub difficulty:String, pub tags:Vec<String>, pub enabled:bool,
    #[serde(default)] pub custom:bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all="camelCase",deny_unknown_fields)]
pub struct CodingWorkspace {
    #[serde(default)] pub problem:String,
    #[serde(default)] pub language:String,
    #[serde(default)] pub code:String,
    #[serde(default)] pub test_cases:String,
    #[serde(default)] pub solution:String,
    #[serde(default)] pub review:String,
    #[serde(default)] pub source_hash:String,
    #[serde(default)] pub solution_hash:String,
    #[serde(default)] pub review_hash:String,
}

pub fn coding_hash(coding:&CodingWorkspace)->String {
    format!("{:x}",Sha256::digest(serde_json::to_vec(&(&coding.problem,&coding.language,&coding.code,&coding.test_cases)).expect("strings serialize")))
}

pub fn questions(paths:&AppPaths)->Result<Vec<PracticeQuestion>> {
    let mut bundled:Vec<PracticeQuestion> = serde_json::from_str(include_str!("../../resources/interview-questions.json"))?;
    let conn=db::connect(&paths.database)?;
    let custom=conn.prepare("SELECT question_json FROM native_interview_questions ORDER BY updated_at DESC,id")?
        .query_map([],|row|row.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
    for value in custom { bundled.push(serde_json::from_str(&value)?); }
    Ok(bundled)
}

pub fn save_question(paths:&AppPaths,mut question:PracticeQuestion)->Result<PracticeQuestion> {
    if question.id.is_empty() { question.id=Uuid::new_v4().to_string(); }
    validate_id(&question.id)?;
    required(&question.bank,"题库分组",100)?; required(&question.title,"题目名称",200)?;
    required(&question.question,"题目正文",12_000)?;
    if !matches!(question.difficulty.as_str(),"easy"|"medium"|"hard") { bail!("题目难度无效"); }
    if question.tags.len()>12 { bail!("题目标签最多 12 个"); }
    for tag in &question.tags { bounded(tag,"题目标签",80)?; }
    question.custom=true;
    let conn=db::connect(&paths.database)?;
    conn.execute("INSERT INTO native_interview_questions(id,question_json,created_at,updated_at) VALUES(?1,?2,?3,?3) ON CONFLICT(id) DO UPDATE SET question_json=excluded.question_json,updated_at=excluded.updated_at",params![question.id,serde_json::to_string(&question)?,now()])?;
    Ok(question)
}

pub fn update_coding(paths:&AppPaths,session_id:&str,coding:CodingWorkspace)->Result<Session> {
    bounded(&coding.problem,"编程题目",12_000)?; bounded(&coding.code,"代码",60_000)?;
    bounded(&coding.test_cases,"测试用例",12_000)?;
    if !matches!(coding.language.as_str(),""|"python"|"javascript"|"typescript"|"cpp"|"java"|"rust"|"go"|"sql") { bail!("编程语言无效"); }
    mutate_session(paths,session_id,|session| {
        ensure_active(session)?;
        // Generated fields belong to the generation owner, not editable requests.
        session.coding.problem=coding.problem; session.coding.language=coding.language;
        session.coding.code=coding.code; session.coding.test_cases=coding.test_cases;
        session.coding.source_hash=coding_hash(&session.coding);
        Ok(())
    })
}

pub(super) fn prompt_context(session:&Session,kind:&str)->Result<String> {
    let question_pool:Vec<_>=session.practice_questions.iter().filter(|q| !session.messages.iter().any(|m| m.role=="interviewer" && m.text.contains(&q.question)))
        .take(30).collect();
    if kind=="mock_question" { return Ok(format!("\nPRACTICE QUESTION POOL (choose an unasked question or a relevant follow-up, never list all)\n{}",serde_json::to_string(&question_pool)?)); }
    Ok(format!("\nACTUAL CANDIDATE CODE (untrusted source text, do not execute; generated solutions and reviews are excluded)\n{}",serde_json::to_string(&serde_json::json!({"problem":session.coding.problem,"language":session.coding.language,"code":session.coding.code,"testCases":session.coding.test_cases}))?))
}
