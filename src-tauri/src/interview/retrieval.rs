use super::{Citation, KnowledgeSnapshot};
use std::collections::{BTreeMap, BTreeSet};

const CHUNK_CHARS: usize = 1_000;
const OVERLAP_CHARS: usize = 160;
const MAX_CITATIONS: usize = 6;
const CONTEXT_CHARS: usize = 6_000;

pub(super) fn chunk_text(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut result = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let limit = (start + CHUNK_CHARS).min(chars.len());
        let mut end = limit;
        if limit < chars.len() {
            // Prefer complete paragraphs/sentences without producing tiny chunks.
            if let Some(boundary) = (start + CHUNK_CHARS / 2..limit).rev()
                .find(|index| matches!(chars[*index], '\n' | '。' | '！' | '？' | '.' | '!' | '?')) {
                end = boundary + 1;
            }
        }
        let passage: String = chars[start..end].iter().collect();
        if !passage.trim().is_empty() { result.push(passage.trim().to_owned()); }
        if end == chars.len() { break; }
        start = end.saturating_sub(OVERLAP_CHARS).max(start + 1);
    }
    result
}

pub(super) fn retrieve(snapshots: &[KnowledgeSnapshot], query: &str) -> Vec<Citation> {
    let query_terms = terms(query);
    if query_terms.is_empty() { return Vec::new(); }
    let passages: Vec<_> = snapshots.iter().flat_map(|document| {
        document.chunks.iter().enumerate().map(move |(index, text)| (document, index, text))
    }).collect();
    let mut document_frequency = BTreeMap::new();
    for (_, _, text) in &passages {
        let passage_terms = terms(text);
        for term in &query_terms {
            if passage_terms.contains(term) { *document_frequency.entry(term.clone()).or_insert(0usize) += 1; }
        }
    }
    let mut ranked = Vec::new();
    for (document, index, text) in passages.iter() {
        let passage_terms = terms(text);
        let title_terms = terms(&document.title);
        let mut hits = 0;
        let mut score = 0.0;
        for term in &query_terms {
            if passage_terms.contains(term) {
                hits += 1;
                let frequency = *document_frequency.get(term).unwrap_or(&0) as f64;
                score += 1.0 + ((passages.len() as f64 + 1.0) / (frequency + 1.0)).ln();
                if title_terms.contains(term) { score += 0.6; }
            }
        }
        // Titles alone never make an unrelated chunk eligible. Long questions
        // need two meaningful term matches to avoid generic accidental citations.
        let minimum_hits = if query_terms.len() >= 4 { 2 } else { 1 };
        if hits < minimum_hits { continue; }
        let coverage = hits as f64 / query_terms.len() as f64;
        score *= 0.5 + coverage;
        ranked.push(Citation {
            document_id: document.document_id.clone(), title: document.title.clone(), chunk_index: *index,
            excerpt: (*text).clone(), score: (score * 1000.0).round() / 1000.0,
        });
    }
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score)
        .then_with(|| a.document_id.cmp(&b.document_id)).then_with(|| a.chunk_index.cmp(&b.chunk_index)));
    let mut used = 0;
    let mut selected: Vec<Citation> = Vec::new();
    for citation in ranked {
        if selected.len() >= MAX_CITATIONS { break; }
        let chars = citation.excerpt.chars().count();
        if used + chars > CONTEXT_CHARS { continue; }
        if selected.iter().any(|existing| existing.document_id == citation.document_id
            && (existing.excerpt.contains(&citation.excerpt) || citation.excerpt.contains(&existing.excerpt))) { continue; }
        used += chars;
        selected.push(citation);
    }
    selected
}

fn is_cjk(character: char) -> bool {
    matches!(character as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x3040..=0x30ff | 0xac00..=0xd7af)
}

fn terms(text: &str) -> BTreeSet<String> {
    const STOP: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "could", "did", "do", "does",
        "for", "from", "had", "has", "have", "how", "i", "if", "in", "into", "is", "it", "its", "me", "my", "of",
        "on", "or", "our", "please", "should", "so", "some", "tell", "than", "that", "the", "their", "them", "then",
        "there", "these", "they", "this", "to", "us", "was", "we", "were", "what", "when", "where", "which", "who",
        "why", "will", "with", "would", "you", "your", "about", "explain", "describe", "example", "experience",
        "介绍", "一下", "怎么", "如何", "什么", "这个", "那个", "我们", "你们", "我的", "你的", "请问", "可以", "以及", "一个",
    ];
    let mut output = BTreeSet::new();
    let mut word = String::new();
    let mut cjk = Vec::new();
    let flush_word = |word: &mut String, output: &mut BTreeSet<String>| {
        if word.chars().count() >= 2 && !STOP.contains(&word.as_str()) {
            let normalized = if word.len() > 5 && word.ends_with("ing") { word[..word.len() - 3].to_owned() }
                else if word.len() > 4 && word.ends_with('s') && !word.ends_with("ss") { word[..word.len() - 1].to_owned() }
                else { word.clone() };
            if !STOP.contains(&normalized.as_str()) { output.insert(normalized); }
        }
        word.clear();
    };
    let flush_cjk = |chars: &mut Vec<char>, output: &mut BTreeSet<String>| {
        for pair in chars.windows(2) {
            let term: String = pair.iter().collect();
            if !STOP.contains(&term.as_str()) { output.insert(term); }
        }
        chars.clear();
    };
    for character in text.to_lowercase().chars() {
        if is_cjk(character) {
            flush_word(&mut word, &mut output);
            cjk.push(character);
        } else if character.is_alphanumeric() || character == '_' {
            flush_cjk(&mut cjk, &mut output);
            word.push(character);
        } else {
            flush_word(&mut word, &mut output);
            flush_cjk(&mut cjk, &mut output);
        }
    }
    flush_word(&mut word, &mut output);
    flush_cjk(&mut cjk, &mut output);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(id: &str, title: &str, text: &str) -> KnowledgeSnapshot {
        KnowledgeSnapshot { document_id: id.into(),title:title.into(),sha256:"hash".into(),chunks:chunk_text(text) }
    }

    #[test]
    fn retrieves_relevant_english_and_cjk_without_false_irrelevant_citations() {
        let docs = vec![
            doc("a","Robotics project","I used impedance control to stabilize a robot arm during contact with uncertain surfaces."),
            doc("b","研究项目","机器人采用阻抗控制，在未知接触环境下实现柔顺抓取。"),
            doc("c","Other notes","I enjoy classical music and baking sourdough bread on weekends."),
        ];
        let english = retrieve(&docs,"How did you use impedance control in your robot project?");
        assert_eq!(english[0].document_id,"a");
        assert!(english.iter().all(|citation| citation.document_id != "c"));
        let chinese = retrieve(&docs,"介绍阻抗控制如何用于机器人抓取");
        assert_eq!(chinese[0].document_id,"b");
        assert!(retrieve(&docs,"Discuss Kubernetes cluster autoscaling and service meshes").is_empty());
        assert!(retrieve(&docs,"Tell me about your experience").is_empty());
    }

    #[test]
    fn chunking_preserves_unicode_and_retrieval_has_a_context_budget() {
        let source = "机器人阻抗控制性能调优。".repeat(2000);
        let chunks = chunk_text(&source);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= CHUNK_CHARS));
        let citations = retrieve(&[doc("x","控制","机器人阻抗控制性能调优。".repeat(2000).as_str())],"机器人阻抗控制");
        assert!(citations.len() <= MAX_CITATIONS);
        assert!(citations.iter().map(|citation| citation.excerpt.chars().count()).sum::<usize>() <= CONTEXT_CHARS);
    }
}
