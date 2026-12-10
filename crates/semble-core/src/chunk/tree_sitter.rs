//! Recursive Tree-sitter boundary selection and public chunk construction.

use tree_sitter::Node;

use crate::{language::parser_for, types::Chunk};

use super::{boundary::merge_adjacent, line_boundaries, markdown, ChunkBoundary};

const MAX_DEPTH: usize = 500;
const MIN_CHUNK_BYTES: usize = 50;

pub fn chunk_source(
    source: &str,
    file_path: &str,
    language: Option<&str>,
    desired: usize,
) -> Vec<Chunk> {
    sections(source, file_path, language, desired)
        .into_iter()
        .map(|(chunk, _)| chunk)
        .collect()
}

/// 与 [`chunk_source`] 相同，但额外返回适合嵌入与词法索引的文本：Markdown 章节带上
/// `路径 + 标题面包屑`，其他语言就是原文。`Chunk.content` 仍是纯原文切片，搜索返回的
///  snippet 不会被注入额外的标题行。
pub(crate) fn chunk_source_with_context(
    source: &str,
    file_path: &str,
    language: Option<&str>,
    desired: usize,
) -> Vec<(Chunk, String)> {
    sections(source, file_path, language, desired)
}

fn sections(
    source: &str,
    file_path: &str,
    language: Option<&str>,
    desired: usize,
) -> Vec<(Chunk, String)> {
    if source.trim().is_empty() {
        return Vec::new();
    }
    // Markdown 按标题切章节：行数切分会把一个章节拦腰截断，丢掉“这段在讲哪一节”。
    if language == Some("markdown") {
        return markdown::sections(source, desired)
            .into_iter()
            .filter_map(|section| {
                let chunk = build_chunk(source, file_path, language, section.boundary)?;
                let context = if section.heading.is_empty() {
                    chunk.content.clone()
                } else {
                    format!("{file_path}\n{}\n{}", section.heading, chunk.content)
                };
                Some((chunk, context))
            })
            .collect();
    }
    let boundaries = language
        .and_then(parser_for)
        .and_then(|mut parser| parser.parse(source, None))
        .map(|tree| merge_adjacent(split_node(tree.root_node(), desired, 0), desired))
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| line_boundaries(source, desired));
    boundaries
        .into_iter()
        .filter_map(|boundary| {
            let chunk = build_chunk(source, file_path, language, boundary)?;
            let context = chunk.content.clone();
            Some((chunk, context))
        })
        .collect()
}

fn build_chunk(
    source: &str,
    file_path: &str,
    language: Option<&str>,
    boundary: ChunkBoundary,
) -> Option<Chunk> {
    let content = source.get(boundary.start..boundary.end)?.to_owned();
    let start_line = source[..boundary.start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1;
    let end_line = start_line + content.lines().count().saturating_sub(1);
    Some(Chunk {
        file_path: file_path.to_owned(),
        start_line,
        end_line,
        language: language.map(str::to_owned),
        content,
    })
}

fn split_node(node: Node<'_>, desired: usize, depth: usize) -> Vec<ChunkBoundary> {
    if node.child_count() == 0
        || depth > MAX_DEPTH
        || node.end_byte().saturating_sub(node.start_byte()) < MIN_CHUNK_BYTES
    {
        return vec![ChunkBoundary {
            start: node.start_byte(),
            end: node.end_byte(),
        }];
    }
    let mut cursor = node.walk();
    let children = node.children(&mut cursor).collect::<Vec<_>>();
    let mut output = Vec::new();
    let mut index = 0;
    while index < children.len() {
        let child = children[index];
        index += 1;
        if child.end_byte().saturating_sub(child.start_byte()) > desired {
            output.extend(split_node(child, desired, depth + 1));
            continue;
        }
        let start = child.start_byte();
        let mut end = child.end_byte();
        while index < children.len() && children[index].end_byte().saturating_sub(start) <= desired
        {
            end = children[index].end_byte();
            index += 1;
        }
        output.push(ChunkBoundary { start, end });
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_chunks_keep_paths_lines_and_source_text() {
        let source =
            "fn first() {\n    println!(\"one\");\n}\n\nfn second() {\n    println!(\"two\");\n}\n";
        let chunks = chunk_source(source, "src/lib.rs", Some("rust"), 48);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].file_path, "src/lib.rs");
        assert_eq!(chunks[0].start_line, 1);
        assert!(chunks.iter().any(|chunk| chunk.content.contains("second")));
        assert!(chunks.iter().all(|chunk| !chunk.content.is_empty()));
    }

    #[test]
    fn unsupported_languages_fall_back_to_line_chunks() {
        let source = "alpha beta gamma\ndelta epsilon\nzeta eta theta\n";
        let chunks = chunk_source(source, "notes.unknown", None, 24);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks.last().unwrap().end_line, 3);
    }

    #[test]
    fn multibyte_character_at_a_chunk_boundary_does_not_panic() {
        let source = "// 中文说明。";
        let chunks = chunk_source(source, "src/lib.rs", Some("rust"), 750);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].content, source);
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks[0].end_line, 1);
    }

    #[test]
    fn markdown_chunks_follow_headings_and_keep_exact_lines() {
        let source = "前言。\n\n# 一\n\n正文一。\n\n## 一节\n\n正文二。\n";
        let chunks = chunk_source(source, "docs/a.md", Some("markdown"), 10_000);
        assert_eq!(chunks.len(), 3, "{chunks:#?}");
        assert_eq!((chunks[1].start_line, chunks[1].end_line), (3, 5));
        assert!(chunks[1].content.starts_with("# 一"));
        assert_eq!((chunks[2].start_line, chunks[2].end_line), (7, 9));
    }

    #[test]
    fn markdown_context_carries_the_heading_path_but_content_stays_raw() {
        let source = "# 顶层\n\n## 小节\n\n内容。\n";
        let sections = chunk_source_with_context(source, "docs/a.md", Some("markdown"), 10_000);
        let (chunk, context) = sections.last().expect("section");
        assert_eq!(chunk.content, "## 小节\n\n内容。");
        assert_eq!(context, "docs/a.md\n顶层 > 小节\n## 小节\n\n内容。");
    }
}
