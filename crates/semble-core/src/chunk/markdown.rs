//! Markdown section chunking driven by headings instead of raw line counts.
//!
//! 纯按行切会把一个章节拦腰截断：检索命中的片段前半段没有标题、后半段没有正文起点，
//! 嵌入向量里也就丢了"这段在讲哪一节"的信息。这里按 ATX / Setext 标题切章节，并为每个
//! 章节记录面包屑（`H1 > H2 > H3`），供 embedding 与词法索引补上下文；超长章节再在
//! 段落边界二次切分，围栏代码块除非自身超长否则不拆。

use super::ChunkBoundary;

/// 单级标题在面包屑里最多占多少字符（按 `char` 计，CJK 标题也不会被切半个字）。
const MAX_HEADING_CHARS: usize = 96;

/// 一个 Markdown 章节：字节范围 + 标题面包屑（可能为空，如正文开头的无标题段落）。
pub(super) struct Section {
    pub boundary: ChunkBoundary,
    pub heading: String,
}

pub(super) fn sections(source: &str, desired: usize) -> Vec<Section> {
    if source.trim().is_empty() {
        return Vec::new();
    }
    let lines = line_offsets(source);
    let headings = scan_headings(source, &lines);
    let mut output = Vec::new();
    let mut crumbs: Vec<(usize, String)> = Vec::new();
    let mut start = 0;
    for heading in &headings {
        if heading.start > start {
            let path = breadcrumb(&crumbs);
            push_split(source, start, heading.start, &path, desired, &mut output);
        }
        crumbs.retain(|(level, _)| *level < heading.level);
        crumbs.push((heading.level, heading.text.clone()));
        // 标题行留在新章节里：片段被单独取出来时也要看得见它在讲哪一节。
        start = heading.start;
    }
    if start < source.len() {
        let path = breadcrumb(&crumbs);
        push_split(source, start, source.len(), &path, desired, &mut output);
    }
    output
}

struct Heading {
    /// 标题行的起始字节：它既是上一个章节的终点，也是新章节的起点。
    start: usize,
    level: usize,
    text: String,
}

fn breadcrumb(crumbs: &[(usize, String)]) -> String {
    crumbs
        .iter()
        .map(|(_, text)| text.as_str())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" > ")
}

/// 每行的 `(起始字节, 结束字节)`，结束字节包含换行符。
fn line_offsets(source: &str) -> Vec<(usize, usize)> {
    let mut offsets = Vec::new();
    let mut start = 0;
    for line in source.split_inclusive('\n') {
        start += line.len();
        offsets.push((start - line.len(), start));
    }
    offsets
}

fn line_text(source: &str, line: (usize, usize)) -> &str {
    source[line.0..line.1].trim_end_matches(['\n', '\r'])
}

/// 围栏代码块的开始标记：返回 `(字符, 长度)`，如 `('`', 3)`。允许引用/列表缩进。
fn fence_open(line: &str) -> Option<(char, usize)> {
    let trimmed = strip_quote_and_indent(line);
    let marker = trimmed.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let length = trimmed.chars().take_while(|c| *c == marker).count();
    (length >= 3).then_some((marker, length))
}

fn fence_closes(line: &str, marker: char, length: usize) -> bool {
    let trimmed = strip_quote_and_indent(line);
    let count = trimmed.chars().take_while(|c| *c == marker).count();
    count >= length && trimmed[count..].trim().is_empty()
}

/// 去掉 `>` 引用前缀与行首缩进，让引用块里的围栏/标题也能被识别。
fn strip_quote_and_indent(line: &str) -> &str {
    let mut rest = line.trim_start();
    while let Some(stripped) = rest.strip_prefix('>') {
        rest = stripped.trim_start();
    }
    rest
}

fn atx_heading(line: &str) -> Option<(usize, String)> {
    let trimmed = strip_quote_and_indent(line);
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    // `#hashtag` 不是标题：ATX 要求 `#` 后是空格或行尾。
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    Some((level, text.to_owned()))
}

/// Setext 下划线：`===` 为 H1，`---` 为 H2。
fn setext_underline(line: &str) -> Option<usize> {
    let trimmed = strip_quote_and_indent(line).trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().all(|c| c == '=') {
        return Some(1);
    }
    if trimmed.chars().all(|c| c == '-') {
        return Some(2);
    }
    None
}

fn scan_headings(source: &str, lines: &[(usize, usize)]) -> Vec<Heading> {
    let mut headings = Vec::new();
    let mut index = 0;
    let mut fence: Option<(char, usize)> = None;
    while index < lines.len() {
        let text = line_text(source, lines[index]);
        if let Some((marker, length)) = fence {
            if fence_closes(text, marker, length) {
                fence = None;
            }
            index += 1;
            continue;
        }
        if let Some(open) = fence_open(text) {
            fence = Some(open);
            index += 1;
            continue;
        }
        if let Some((level, text)) = atx_heading(text) {
            headings.push(Heading {
                start: lines[index].0,
                level,
                text: truncate_heading(&text),
            });
            index += 1;
            continue;
        }
        // Setext：当前行是标题文本，下一行是下划线。
        if index + 1 < lines.len() {
            let current = text.trim();
            if !current.is_empty() && !current.starts_with('#') {
                if let Some(level) = setext_underline(line_text(source, lines[index + 1])) {
                    headings.push(Heading {
                        start: lines[index].0,
                        level,
                        text: truncate_heading(current),
                    });
                    index += 2;
                    continue;
                }
            }
        }
        index += 1;
    }
    headings
}

fn truncate_heading(text: &str) -> String {
    if text.chars().count() <= MAX_HEADING_CHARS {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(MAX_HEADING_CHARS).collect();
    truncated.push('…');
    truncated
}

/// 把 `[start, end)` 切成不超过 `desired` 的块，优先在段落边界断开，
/// 其次在围栏块之外的行首断开；围栏块内部的行不作为断点。
fn push_split(
    source: &str,
    start: usize,
    end: usize,
    heading: &str,
    desired: usize,
    output: &mut Vec<Section>,
) {
    let end = trim_piece_end(source, start, end);
    if start >= end {
        return;
    }
    for (piece_start, piece_end) in split_range(source, start, end, desired) {
        output.push(Section {
            boundary: ChunkBoundary {
                start: piece_start,
                end: piece_end,
            },
            heading: heading.to_owned(),
        });
    }
}

fn split_range(source: &str, start: usize, end: usize, desired: usize) -> Vec<(usize, usize)> {
    let desired = desired.max(64);
    if end - start <= desired {
        return vec![(start, end)];
    }
    let breakpoints = breakpoints(source, start, end);
    let mut output = Vec::new();
    let mut cursor = start;
    while cursor < end {
        if end - cursor <= desired {
            output.push((cursor, end));
            break;
        }
        let limit = cursor + desired;
        let chosen = breakpoints
            .iter()
            .copied()
            .rfind(|point| *point > cursor && *point <= limit)
            .or_else(|| {
                // 没有合适断点（例如一整个超长围栏块）：退到字符边界硬切。
                Some(floor_char_boundary(source, limit))
            })
            .filter(|point| *point > cursor);
        let Some(point) = chosen else {
            break;
        };
        let piece_end = trim_piece_end(source, cursor, point);
        if piece_end > cursor {
            output.push((cursor, piece_end));
        }
        cursor = skip_leading_whitespace(source, point, end);
    }
    if cursor < end && output.last().is_none_or(|(_, last)| *last < end) {
        output.push((cursor, end));
    }
    output
}

fn trim_piece_end(source: &str, start: usize, end: usize) -> usize {
    let mut trimmed = end;
    while trimmed > start {
        match source[..trimmed].chars().next_back() {
            Some(c) if c.is_whitespace() => trimmed -= c.len_utf8(),
            _ => break,
        }
    }
    if trimmed == start {
        end
    } else {
        trimmed
    }
}

fn skip_leading_whitespace(source: &str, start: usize, end: usize) -> usize {
    let mut cursor = start;
    while cursor < end {
        match source[cursor..].chars().next() {
            Some(c) if c.is_whitespace() => cursor += c.len_utf8(),
            _ => break,
        }
    }
    cursor
}

fn floor_char_boundary(source: &str, mut index: usize) -> usize {
    index = index.min(source.len());
    while index > 0 && !source.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// 候选断点（按升序）：围栏块之外的行首——空行（段落边界）之后的行首自然包含在内。
fn breakpoints(source: &str, start: usize, end: usize) -> Vec<usize> {
    let mut points = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut cursor = start;
    while cursor < end {
        let line_end = source[cursor..end]
            .find('\n')
            .map_or(end, |offset| cursor + offset + 1);
        let text = source[cursor..line_end].trim_end_matches(['\n', '\r']);
        match fence {
            Some((marker, length)) => {
                if fence_closes(text, marker, length) {
                    fence = None;
                    if line_end < end {
                        points.push(line_end);
                    }
                }
            }
            None => {
                if let Some(open) = fence_open(text) {
                    fence = Some(open);
                } else if line_end < end {
                    points.push(line_end);
                }
            }
        }
        cursor = line_end;
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headings(source: &str) -> Vec<(String, usize)> {
        sections(source, 10_000)
            .into_iter()
            .map(|section| {
                let line = source[..section.boundary.start]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1;
                (section.heading, line)
            })
            .collect()
    }

    #[test]
    fn atx_headings_produce_sections_with_breadcrumbs() {
        let source =
            "前言。\n\n# 顶层\n\n引言正文。\n\n## 小节一\n\n内容一。\n\n### 深层\n\n内容二。\n";
        let sections = headings(source);
        assert_eq!(
            sections,
            vec![
                (String::new(), 1),
                ("顶层".to_owned(), 3),
                ("顶层 > 小节一".to_owned(), 7),
                ("顶层 > 小节一 > 深层".to_owned(), 11),
            ]
        );
        // 每个章节都包含自己的标题行，片段单独返回时也看得见它在讲哪一节。
        let chunks = super::sections(source, 10_000);
        assert!(source[chunks[0].boundary.start..chunks[0].boundary.end].contains("前言"));
        assert!(source[chunks[1].boundary.start..chunks[1].boundary.end].starts_with("# 顶层"));
    }

    #[test]
    fn setext_headings_are_detected() {
        let source = "文档标题\n========\n\n正文。\n\n子标题\n------\n\n更多。\n";
        let sections = headings(source);
        assert_eq!(
            sections,
            vec![
                ("文档标题".to_owned(), 1),
                ("文档标题 > 子标题".to_owned(), 6),
            ]
        );
    }

    #[test]
    fn hashes_inside_fenced_code_are_not_headings() {
        let source = "# 真正的标题\n\n```sh\n# 这是 shell 注释\necho hi\n```\n\n结尾。\n";
        let sections = headings(source);
        assert_eq!(sections.len(), 1, "{sections:?}");
        assert_eq!(sections[0].0, "真正的标题");
    }

    #[test]
    fn a_fence_is_never_split_while_it_fits() {
        let fence = "```\nlet a = 1;\nlet b = 2;\nlet c = 3;\n```\n";
        let body = "说明文字。\n".repeat(20);
        let source = format!("# 代码\n\n{fence}\n{body}");
        let chunks = sections(&source, fence.len() + 8);
        assert!(chunks.len() > 1);
        for section in &chunks {
            let text = &source[section.boundary.start..section.boundary.end];
            assert_eq!(
                text.matches("```").count() % 2,
                0,
                "chunk cuts a fence open: {text:?}"
            );
        }
        // 每个子块都继承章节面包屑。
        assert!(chunks.iter().all(|section| section.heading == "代码"));
    }

    #[test]
    fn boundaries_land_on_char_boundaries() {
        let source =
            "## 中文标题\n\n这是一段用于验证多字节边界的中文正文，不应该在字符中间被打断。\n";
        let chunks = sections(source, 20);
        assert!(!chunks.is_empty());
        for section in &chunks {
            assert!(source.is_char_boundary(section.boundary.start));
            assert!(source.is_char_boundary(section.boundary.end));
            assert!(!source[section.boundary.start..section.boundary.end].is_empty());
        }
    }

    #[test]
    fn long_headings_are_truncated_on_a_char_boundary() {
        let long = "很长的标题".repeat(40);
        let source = format!("## {long}\n\n内容。\n");
        let chunks = sections(&source, 10_000);
        let heading = &chunks.last().expect("section").heading;
        assert!(
            heading.chars().count() <= MAX_HEADING_CHARS + 1,
            "{heading}"
        );
        assert!(heading.ends_with('…'));
    }

    #[test]
    fn blank_markdown_has_no_sections() {
        assert!(sections("   \n\n", 100).is_empty());
    }
}
