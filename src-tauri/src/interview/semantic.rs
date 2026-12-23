use super::*;
use fastembed::{InitOptionsUserDefined, Pooling, QuantizationMode, TextEmbedding, TokenizerFiles, UserDefinedEmbeddingModel};
use std::sync::{Mutex, OnceLock};

const MODEL_ID:&str = "multilingual-minilm-l12-q:faf4aa42:384";
const DIMENSIONS:usize = 384;
static MODEL:Mutex<Option<TextEmbedding>>=Mutex::new(None);
static ORT_INIT:OnceLock<std::result::Result<(),String>>=OnceLock::new();

/// Release inference sessions before the dynamic runtime's process-exit hooks.
/// Rust statics are otherwise intentionally leaked, leaving ONNX worker pools
/// alive when the C++ runtime begins destroying its own synchronization state.
pub fn shutdown() {
    if let Ok(mut model)=MODEL.lock() { model.take(); }
}

#[derive(Debug,Clone,Serialize)]
#[serde(rename_all="camelCase")]
pub struct SemanticStatus { pub available:bool, pub model:String, pub dimensions:usize, pub indexed_passages:usize, pub total_passages:usize, pub message:String }

fn model_directory(paths:&AppPaths)->std::path::PathBuf { paths.runtime.join("interview-semantic") }

pub fn status(paths:&AppPaths)->Result<SemanticStatus> {
    let conn=db::connect(&paths.database)?;
    let hashes=conn.prepare("SELECT content_hash FROM native_interview_embeddings WHERE model=?1")?
        .query_map([MODEL_ID],|r|r.get::<_,String>(0))?.collect::<std::result::Result<std::collections::HashSet<_>,_>>()?;
    let current=conn.prepare("SELECT c.text FROM native_interview_chunks c JOIN native_interview_documents d ON d.id=c.document_id WHERE d.enabled=1")?
        .query_map([],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
    let total=current.len();let indexed=current.iter().filter(|text|hashes.contains(&hash(text))).count();
    let available=model_directory(paths).join("model_optimized.onnx").is_file() && runtime_library(paths).is_file();
    Ok(SemanticStatus { available,model:MODEL_ID.into(),dimensions:DIMENSIONS,indexed_passages:indexed,total_passages:total,
        message:if available { "本地多语言语义检索 / Local multilingual semantic search" } else { "本地语义模型未安装，暂用关键词检索；运行 prepare_interview_runtime.py 后重新构建 / Semantic resources are missing" }.into() })
}

fn runtime_library(paths:&AppPaths)->std::path::PathBuf {
    #[cfg(target_os="macos")] let file="libonnxruntime.1.23.2.dylib";
    #[cfg(target_os="windows")] let file="onnxruntime.dll";
    #[cfg(not(any(target_os="macos",target_os="windows")))] let file="libonnxruntime.so.1.23.2";
    #[cfg(target_os="macos")]
    if let Ok(executable)=std::env::current_exe() {
        if let Some(contents)=executable.parent().and_then(|p|p.parent()).filter(|p|p.file_name().is_some_and(|n|n=="Contents")) {
            let signed=contents.join("Frameworks").join(file);
            if signed.is_file() { return signed; }
        }
    }
    paths.runtime.join(file)
}

// ort's dynamic loader panics on dlopen failures. Release builds abort on a
// panic, so validate the runtime/API before entering ort and return a normal
// command error for missing, damaged or incorrectly signed packaged libraries.
fn load_runtime(library:&Path)->Result<libloading::Library> {
    unsafe {
        let loaded=libloading::Library::new(library).context("无法加载本地语义运行库；请检查应用签名并重新构建")?;
        let api:libloading::Symbol<unsafe extern "C" fn()->*const ort::sys::OrtApiBase>=loaded.get(b"OrtGetApiBase")?;
        let base=api().as_ref().context("本地语义运行库缺少 API")?;
        if (base.GetApi)(ort::sys::ORT_API_VERSION).is_null() { bail!("本地语义运行库版本不兼容"); }
        Ok(loaded)
    }
}

fn embed(paths:&AppPaths,texts:Vec<String>)->Result<Vec<Vec<f32>>> {
    if texts.is_empty() { return Ok(Vec::new()); }
    let mut guard=MODEL.lock().map_err(|_|anyhow::anyhow!("语义模型状态不可用"))?;
    if guard.is_none() {
        let library=runtime_library(paths);
        if !library.is_file() { bail!("本地 ONNX 运行时缺失"); }
        ORT_INIT.get_or_init(|| {
            let _loaded=load_runtime(&library).map_err(|error|format!("{error:#}"))?;
            ort::init_from(library.to_string_lossy()).with_name("careeros-interview").commit()
                .map(|_|()).map_err(|error|error.to_string())
        }).as_ref().map_err(|error|anyhow::anyhow!("无法启动语义模型：{error}"))?;
        let directory=model_directory(paths);
        let tokenizer=TokenizerFiles {
            tokenizer_file:fs::read(directory.join("tokenizer.json"))?,config_file:fs::read(directory.join("config.json"))?,
            special_tokens_map_file:fs::read(directory.join("special_tokens_map.json"))?,tokenizer_config_file:fs::read(directory.join("tokenizer_config.json"))?,
        };
        let model=UserDefinedEmbeddingModel::new(fs::read(directory.join("model_optimized.onnx"))?,tokenizer)
            .with_pooling(Pooling::Mean).with_quantization(QuantizationMode::Dynamic);
        *guard=Some(TextEmbedding::try_new_from_user_defined(model,InitOptionsUserDefined::new().with_max_length(256))?);
    }
    let mut embeddings=guard.as_mut().unwrap().embed(texts,Some(16))?;
    for vector in &mut embeddings { normalize(vector)?; }
    Ok(embeddings)
}

fn normalize(vector:&mut [f32])->Result<()> {
    if vector.len()!=DIMENSIONS || vector.iter().any(|v|!v.is_finite()) { bail!("语义向量维度或数值无效"); }
    let norm=vector.iter().map(|v|v*v).sum::<f32>().sqrt();
    if norm<1e-8 { bail!("语义向量为空"); }
    for value in vector { *value/=norm; } Ok(())
}
fn hash(text:&str)->String { format!("{:x}",Sha256::digest(text.as_bytes())) }
fn decode(bytes:&[u8])->Option<Vec<f32>> {
    if bytes.len()!=DIMENSIONS*4 { return None; }
    let mut vector=bytes.chunks_exact(4).map(|b|f32::from_le_bytes(b.try_into().unwrap())).collect::<Vec<_>>();
    normalize(&mut vector).ok()?; Some(vector)
}
fn cached(conn:&Connection,text:&str)->Result<Option<Vec<f32>>> {
    let raw:Option<Vec<u8>>=conn.query_row("SELECT embedding FROM native_interview_embeddings WHERE content_hash=?1 AND model=?2",params![hash(text),MODEL_ID],|r|r.get(0)).optional()?;
    Ok(raw.as_deref().and_then(decode))
}
fn persist(conn:&Connection,text:&str,embedding:&[f32])->Result<()> {
    let bytes=embedding.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>();
    conn.execute("INSERT INTO native_interview_embeddings(content_hash,model,dimensions,embedding,created_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(content_hash,model) DO UPDATE SET dimensions=excluded.dimensions,embedding=excluded.embedding",params![hash(text),MODEL_ID,DIMENSIONS,bytes,now()])?; Ok(())
}

pub fn index_documents(paths:&AppPaths)->Result<SemanticStatus> {
    if !status(paths)?.available { bail!("本地语义模型资源缺失，请重新准备运行时"); }
    let conn=db::connect(&paths.database)?;
    let texts=conn.prepare("SELECT c.text FROM native_interview_chunks c JOIN native_interview_documents d ON d.id=c.document_id WHERE d.enabled=1 ORDER BY c.document_id,c.chunk_index")?
        .query_map([],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
    let mut missing=Vec::new();
    for text in texts { if cached(&conn,&text)?.is_none() { missing.push(text); } }
    for batch in missing.chunks(16) {
        let vectors=embed(paths,batch.to_vec())?;
        for (text,vector) in batch.iter().zip(vectors) { persist(&conn,text,&vector)?; }
    }
    status(paths)
}

/// Hybrid ranking is content-addressed against frozen session passages. It
/// never consults mutable document metadata to decide the session's scope.
pub(super) fn retrieve(paths:&AppPaths,snapshots:&[KnowledgeSnapshot],query:&str)->Result<Vec<Citation>> {
    let lexical=retrieval::retrieve(snapshots,query);
    if snapshots.is_empty() || query.trim().is_empty() || !status(paths)?.available { return Ok(lexical); }
    let conn=db::connect(&paths.database)?;
    let passages=snapshots.iter().flat_map(|d|d.chunks.iter().enumerate().map(move |(i,t)|(d,i,t))).collect::<Vec<_>>();
    // Lazy-index modest snapshots; larger libraries are indexed in the explicit
    // background indexing path instead of blocking a live question indefinitely.
    let mut missing=Vec::new();
    for (_,_,text) in &passages { if cached(&conn,text)?.is_none() && missing.len()<64 && !missing.contains(text) { missing.push(*text); } }
    if !missing.is_empty() {
        let vectors=embed(paths,missing.iter().map(|t|(*t).clone()).collect())?;
        for (text,vector) in missing.iter().zip(vectors) { persist(&conn,text,&vector)?; }
    }
    let query_vector=embed(paths,vec![query.chars().take(4000).collect()])?.remove(0);
    let mut semantic=Vec::new();
    for (document,index,text) in passages {
        if let Some(vector)=cached(&conn,text)? {
            let similarity=query_vector.iter().zip(vector).map(|(a,b)|a*b).sum::<f32>();
            if similarity>=0.36 { semantic.push((similarity,Citation { document_id:document.document_id.clone(),title:document.title.clone(),chunk_index:index,excerpt:text.clone(),score:similarity as f64 })); }
        }
    }
    semantic.sort_by(|a,b|b.0.total_cmp(&a.0));
    let mut merged:std::collections::BTreeMap<(String,usize),(f64,Citation)>=std::collections::BTreeMap::new();
    for (rank,citation) in lexical.into_iter().enumerate() { merged.insert((citation.document_id.clone(),citation.chunk_index),(0.45/(30.0+rank as f64),citation)); }
    for (rank,(_,citation)) in semantic.into_iter().take(18).enumerate() {
        let entry=merged.entry((citation.document_id.clone(),citation.chunk_index)).or_insert((0.0,citation));
        entry.0+=0.55/(30.0+rank as f64);
    }
    let mut ranked=merged.into_values().collect::<Vec<_>>();
    ranked.sort_by(|a,b|b.0.total_cmp(&a.0).then_with(||a.1.document_id.cmp(&b.1.document_id)).then_with(||a.1.chunk_index.cmp(&b.1.chunk_index)));
    let mut selected=Vec::new();let mut chars=0;
    for (score,mut citation) in ranked {
        let size=citation.excerpt.chars().count();
        if selected.len()==6 { break; }
        if chars+size>6000 { continue; }
        citation.score=score*1000.0;chars+=size;selected.push(citation);
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn damaged_runtime_returns_an_error_before_entering_ort() {
        let directory=tempfile::tempdir().unwrap();let library=directory.path().join("invalid-runtime.dylib");
        fs::write(&library,b"not a shared library").unwrap();
        assert!(load_runtime(&library).is_err());
        assert!(load_runtime(&directory.path().join("missing")).is_err());
    }
    #[test]
    fn malformed_embedding_caches_are_not_trusted() {
        assert!(decode(&[0;12]).is_none());
        assert!(decode(&vec![0;DIMENSIONS*4]).is_none());
        assert!(decode(&f32::NAN.to_le_bytes().repeat(DIMENSIONS)).is_none());
        let mut vector=vec![1.0;DIMENSIONS];normalize(&mut vector).unwrap();
        assert!((vector.iter().map(|v|v*v).sum::<f32>()-1.0).abs()<0.0001);
    }
}
