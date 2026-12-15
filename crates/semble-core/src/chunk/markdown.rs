//! Splits Markdown at section boundaries while keeping fenced examples indivisible.

use super::ChunkBoundary;

fn unindent(line: &str) -> Option<&str> {
    let text = line.trim_start_matches(' ');
    (line.len() - text.len() <= 3).then_some(text.trim_end())
}

fn atx(line: &str) -> Option<(usize, &str)> {
    let text = unindent(line)?;
    let title = text.trim_start_matches('#');
    let level = text.len() - title.len();
    if !(1..=6).contains(&level) || (!title.is_empty() && !title.starts_with([' ', '\t'])) {
        return None;
    }
    let trimmed = title.trim_end_matches('#');
    Some((
        level,
        if trimmed.ends_with([' ', '\t']) {
            trimmed
        } else {
            title
        }
        .trim(),
    ))
}

fn setext(line: &str) -> Option<usize> {
    let text = unindent(line)?;
    let marker = *text.as_bytes().first()?;
    if !matches!(marker, b'=' | b'-') || !text.bytes().all(|b| b == marker) {
        return None;
    }
    Some(if marker == b'=' { 1 } else { 2 })
}

fn fence(line: &str) -> Option<(u8, usize, &str)> {
    let text = unindent(line)?;
    let marker = *text.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let width = text.bytes().take_while(|b| *b == marker).count();
    (width >= 3).then(|| (marker, width, &text[width..]))
}

fn strip_quote(line: &str) -> Option<&str> {
    let rest = unindent(line)?.strip_prefix('>')?;
    Some(rest.strip_prefix([' ', '\t']).unwrap_or(rest))
}

fn list_marker(word: &str) -> bool {
    matches!(word, "-" | "+" | "*")
        || word.strip_suffix(['.', ')']).is_some_and(|digits| {
            (1..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        })
}

fn fenced_bytes<'a>(
    line: &str,
    lines: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
) -> Option<usize> {
    let mut content = line.trim_end();
    let mut quotes = 0;
    while let Some(inner) = strip_quote(content) {
        content = inner;
        quotes += 1;
    }
    let text = unindent(content)?;
    let (padding, opener) = match text.split_once([' ', '\t']) {
        Some((word, rest)) if list_marker(word) => {
            let rest = rest.trim_start_matches(' ');
            (content.len() - rest.len(), rest)
        }
        _ => (0, text),
    };
    let (marker, width, info) = fence(opener)?;
    if marker == b'`' && info.contains('`') {
        return None;
    }

    let mut size = line.len();
    while let Some(&line) = lines.peek() {
        // Leaving the containing quote or list closes an otherwise unclosed fence.
        // A fence inside a quote must never swallow the next top-level section.
        let Some(body) = (0..quotes).try_fold(line.trim_end(), |s, _| strip_quote(s)) else {
            break;
        };
        let body = if padding == 0 || body.is_empty() {
            body
        } else if body.len() - body.trim_start_matches(' ').len() >= padding {
            &body[padding..]
        } else {
            break;
        };
        size += line.len();
        lines.next();
        if fence(body).is_some_and(|(m, n, rest)| m == marker && n >= width && rest.is_empty()) {
            break;
        }
    }
    Some(size)
}

pub(super) fn sections(source: &str, desired: usize) -> Vec<(ChunkBoundary, String)> {
    let mut spans = Vec::new();
    let mut lines = source.split_inclusive('\n').peekable();
    let mut headings: Vec<(usize, &str)> = Vec::new();
    let (mut start, mut end) = (0, 0);
    let emit = |spans: &mut Vec<_>, start, end, headings: &[(usize, &str)]| {
        let chain = headings
            .iter()
            .map(|(_, h)| *h)
            .collect::<Vec<_>>()
            .join(" > ");
        spans.push((ChunkBoundary { start, end }, chain));
    };

    while let Some(line) = lines.next() {
        let mut size = line.len();
        let mut heading = atx(line);
        if let Some(bytes) = fenced_bytes(line, &mut lines) {
            size = bytes;
        } else if heading.is_none()
            && unindent(line).is_some_and(|s| !s.is_empty() && !s.starts_with('\t'))
        {
            if let Some(level) = lines.peek().and_then(|next| setext(next)) {
                size += lines.next().expect("peeked underline").len();
                heading = Some((level, line.trim()));
            }
        }

        if end > start && (heading.is_some() || end - start + size > desired) {
            emit(&mut spans, start, end, &headings);
            start = end;
        }
        if let Some((level, title)) = heading {
            headings.retain(|(ancestor, _)| *ancestor < level);
            // A generated single-line title must not be copied unboundedly into every embedding.
            let bound = title.char_indices().nth(96).map_or(title.len(), |(i, _)| i);
            headings.push((level, &title[..bound]));
        }
        end += size;
    }
    if end > start {
        emit(&mut spans, start, end, &headings);
    }
    spans
}
