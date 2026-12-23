use super::MAX_DOCUMENT_CHARS;
use anyhow::{bail, Context, Result};
use std::{collections::BTreeMap, io::{Cursor, Read}};

const MAX_XML_BYTES: usize = 12 * 1024 * 1024;
const MAX_ARCHIVE_XML_BYTES: usize = 32 * 1024 * 1024;

pub(super) fn extract(bytes: &[u8], extension: &str) -> Result<String> {
    let text = match extension {
        "txt" | "md" | "markdown" | "csv" => String::from_utf8(bytes.to_vec()).context("文本文件需使用 UTF-8 编码")?,
        "pdf" => {
            let document = lopdf::Document::load_mem(bytes).context("PDF 无法解析；加密或损坏文件需先导出为普通 PDF")?;
            let pages: Vec<u32> = document.get_pages().keys().copied().collect();
            if pages.len() > 1000 { bail!("PDF 超过 1000 页，请拆分后导入"); }
            document.extract_text(&pages).context("PDF 正文提取失败")?
        },
        "docx" | "pptx" | "xlsx" => extract_office(bytes, extension)?,
        _ => bail!("支持 TXT、Markdown、CSV、PDF、DOCX、PPTX、XLSX；旧版 Office 文件请另存为上述格式"),
    };
    let text = text.trim_start_matches('\u{feff}').replace('\0', "");
    if text.trim().is_empty() { bail!("文档中没有可提取文字；扫描 PDF 请先进行 OCR 或粘贴识别后的正文"); }
    if text.chars().count() > MAX_DOCUMENT_CHARS { bail!("提取正文超过 100 万字符，请拆分后导入"); }
    Ok(text.trim().to_owned())
}

fn extract_office(bytes: &[u8], extension: &str) -> Result<String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).context("Office 文档不是有效的压缩格式")?;
    if archive.len() > 10_000 { bail!("Office 文档条目过多"); }
    let mut names = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        let name = entry.name().to_owned();
        let selected = match extension {
            "docx" => name == "word/document.xml",
            "pptx" => numbered_xml(&name, "ppt/slides/slide").is_some(),
            "xlsx" => name == "xl/sharedStrings.xml" || numbered_xml(&name, "xl/worksheets/sheet").is_some(),
            _ => false,
        };
        if selected {
            if entry.size() > MAX_XML_BYTES as u64 { bail!("文档中的 XML 正文过大"); }
            names.push(name);
        }
    }
    names.sort_by_key(|name| {
        if name == "xl/sharedStrings.xml" { 0 }
        else { numbered_xml(name,"ppt/slides/slide").or_else(|| numbered_xml(name,"xl/worksheets/sheet")).unwrap_or(0) + 1 }
    });
    let mut shared_strings = Vec::new();
    let mut sections = Vec::new();
    let mut total_bytes = 0;
    for name in names {
        let mut entry = archive.by_name(&name)?;
        let mut bytes = Vec::new();
        (&mut entry).take(MAX_XML_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        total_bytes += bytes.len();
        if bytes.len() > MAX_XML_BYTES || total_bytes > MAX_ARCHIVE_XML_BYTES { bail!("文档展开正文超过安全大小限制"); }
        let xml = String::from_utf8(bytes).context("Office 正文 XML 编码无效")?;
        if name == "xl/sharedStrings.xml" {
            shared_strings = shared_values(&xml)?;
        } else if extension == "xlsx" {
            sections.push(sheet_values(&xml, &shared_strings)?);
        } else {
            sections.push(text_xml(&xml)?);
        }
    }
    if sections.is_empty() { bail!("Office 文档缺少可读取的正文部分"); }
    Ok(sections.join("\n\n"))
}

fn numbered_xml(name: &str, prefix: &str) -> Option<usize> {
    let number = name.strip_prefix(prefix)?.strip_suffix(".xml")?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
    number.parse().ok()
}

#[derive(Debug)]
enum Token<'a> {
    Start { name: &'a str, attributes: &'a str, closed: bool },
    End(&'a str),
    Text(&'a str),
}

/// Tokenize only known XML parts; do not resolve entities, DTDs or external content.
fn tokenize(xml: &str) -> Result<Vec<Token<'_>>> {
    if xml.contains("<!DOCTYPE") || xml.contains("<!ENTITY") { bail!("文档 XML 不允许外部实体或 DTD"); }
    let mut tokens = Vec::new();
    let mut rest = xml;
    while !rest.is_empty() {
        if !rest.starts_with('<') {
            let end = rest.find('<').unwrap_or(rest.len());
            tokens.push(Token::Text(&rest[..end]));
            rest = &rest[end..];
            continue;
        }
        if rest.starts_with("<!--") {
            let end = rest.find("-->").context("XML 注释未闭合")? + 3;
            rest = &rest[end..];
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            let end = rest.find("]]>").context("XML CDATA 未闭合")?;
            tokens.push(Token::Text(&rest[9..end]));
            rest = &rest[end + 3..];
            continue;
        }
        // Tag boundaries may contain > inside a quoted attribute.
        let mut quote = None;
        let mut end = None;
        for (index, character) in rest.char_indices().skip(1) {
            if matches!(character,'\''|'"') {
                if quote == Some(character) { quote = None; }
                else if quote.is_none() { quote = Some(character); }
            } else if character == '>' && quote.is_none() { end = Some(index); break; }
        }
        let end = end.context("XML 标签未闭合")?;
        let content = rest[1..end].trim();
        rest = &rest[end + 1..];
        if content.starts_with('?') || content.starts_with('!') { continue; }
        if let Some(name) = content.strip_prefix('/') {
            tokens.push(Token::End(local_name(name.trim())));
        } else {
            let closed = content.ends_with('/');
            let content = content.trim_end_matches('/').trim();
            let boundary = content.find(char::is_whitespace).unwrap_or(content.len());
            tokens.push(Token::Start { name:local_name(&content[..boundary]),attributes:&content[boundary..],closed });
        }
    }
    Ok(tokens)
}

fn local_name(name: &str) -> &str { name.rsplit(':').next().unwrap_or(name) }

fn text_xml(xml: &str) -> Result<String> {
    let mut output = String::new();
    let mut in_text = false;
    for token in tokenize(xml)? {
        match token {
            Token::Start { name:"t",closed,.. } => in_text = !closed,
            Token::End("t") => in_text = false,
            Token::Text(text) if in_text => output.push_str(&entities(text)?),
            Token::Start { name:"tab",.. } => output.push('\t'),
            Token::Start { name:"br"|"cr",.. } | Token::End("p"|"tr") => output.push('\n'),
            Token::End("tc") => output.push('\t'),
            _ => (),
        }
        if output.len() > MAX_DOCUMENT_CHARS * 4 { bail!("文档提取正文过大"); }
    }
    Ok(output)
}

fn shared_values(xml: &str) -> Result<Vec<String>> {
    let mut values = Vec::new();
    let mut current = String::new();
    let mut in_value = false;
    let mut in_text = false;
    for token in tokenize(xml)? {
        match token {
            Token::Start { name:"si",closed,.. } => { current.clear(); in_value = !closed; if closed { values.push(String::new()); } },
            Token::Start { name:"t",closed,.. } if in_value => in_text = !closed,
            Token::Text(text) if in_text => current.push_str(&entities(text)?),
            Token::End("t") => in_text = false,
            Token::End("si") => { values.push(std::mem::take(&mut current)); in_value = false; },
            _ => (),
        }
    }
    Ok(values)
}

fn attributes(text: &str) -> Result<BTreeMap<&str, &str>> {
    let mut rest = text.trim();
    let mut attributes = BTreeMap::new();
    while !rest.is_empty() {
        let equals = rest.find('=').context("XML 属性无效")?;
        let name = rest[..equals].trim();
        rest = rest[equals + 1..].trim_start();
        let quote = rest.chars().next().context("XML 属性缺少值")?;
        if !matches!(quote,'\''|'"') { bail!("XML 属性必须加引号"); }
        rest = &rest[1..];
        let end = rest.find(quote).context("XML 属性未闭合")?;
        attributes.insert(local_name(name), &rest[..end]);
        rest = rest[end + 1..].trim_start();
    }
    Ok(attributes)
}

fn sheet_values(xml: &str, shared: &[String]) -> Result<String> {
    let mut output = String::new();
    let mut value = String::new();
    let mut kind = "";
    let mut in_value = false;
    let mut in_cell = false;
    for token in tokenize(xml)? {
        match token {
            Token::Start { name:"c",attributes:raw,closed } => {
                let attributes = attributes(raw)?;
                kind = attributes.get("t").copied().unwrap_or("");
                value.clear(); in_cell = !closed;
            },
            Token::Start { name:"v"|"t",closed,.. } if in_cell => in_value = !closed,
            Token::Text(text) if in_value => value.push_str(&entities(text)?),
            Token::End("v"|"t") => in_value = false,
            Token::End("c") => {
                if kind == "s" {
                    let index = value.trim().parse::<usize>().context("表格共享字符串索引无效")?;
                    output.push_str(shared.get(index).context("表格共享字符串索引越界")?);
                } else if kind == "b" { output.push_str(if value == "1" { "true" } else { "false" }); }
                else { output.push_str(&value); }
                output.push('\t'); in_cell = false;
            },
            Token::End("row") => output.push('\n'),
            _ => (),
        }
    }
    Ok(output)
}

fn entities(text: &str) -> Result<String> {
    let mut output = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        output.push_str(&rest[..start]);
        let tail = &rest[start + 1..];
        let end = tail.find(';').context("XML 实体未闭合")?;
        let entity = &tail[..end];
        let character = match entity {
            "amp" => '&', "lt" => '<', "gt" => '>', "quot" => '"', "apos" => '\'',
            _ if entity.starts_with("#x") => u32::from_str_radix(&entity[2..],16).ok().and_then(char::from_u32).context("XML 字符实体无效")?,
            _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32).context("XML 字符实体无效")?,
            _ => bail!("XML 包含不支持的实体"),
        };
        output.push(character);
        rest = &tail[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn office(parts: &[(&str,&str)]) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(cursor);
        for (name,body) in parts {
            zip.start_file(*name,zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn office_reads_visible_text_and_shared_cells_without_metadata() {
        let docx = office(&[("word/document.xml",r#"<w:document><w:p><w:r><w:t>Robot &amp; vision</w:t></w:r></w:p><w:p><w:r><w:t>中文&#x6D4B;试</w:t></w:r></w:p></w:document>"#)]);
        let text = extract(&docx,"docx").unwrap();
        assert!(text.contains("Robot & vision\n中文测试"));
        let xlsx = office(&[
            ("xl/sharedStrings.xml","<sst><si><t>robotics</t></si><si><r><t>视觉</t></r><r><t>控制</t></r></si></sst>"),
            ("xl/worksheets/sheet1.xml","<worksheet><row><c t='s'><v>0</v></c><c t='s'><v>1</v></c><c><v>42</v></c></row></worksheet>"),
        ]);
        assert_eq!(extract(&xlsx,"xlsx").unwrap(),"robotics\t视觉控制\t42");
        let pptx = office(&[("ppt/slides/slide2.xml","<a:p><a:r><a:t>second slide</a:t></a:r></a:p>"),("ppt/slides/slide1.xml","<a:p><a:r><a:t>first slide</a:t></a:r></a:p>")]);
        assert!(extract(&pptx,"pptx").unwrap().starts_with("first slide"));
    }

    #[test]
    fn rejects_unreadable_inputs_and_external_xml_entities() {
        assert!(extract(&[0xff,0xfe],"txt").is_err());
        assert!(extract(b"binary","doc").is_err());
        assert!(extract(b"not pdf","pdf").is_err());
        assert!(extract(&office(&[("word/document.xml","<!DOCTYPE x [<!ENTITY x SYSTEM 'file:///tmp/private'>]><t>&x;</t>")]),"docx").is_err());
    }
}
