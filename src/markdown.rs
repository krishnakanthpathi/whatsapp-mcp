//! GitHub-flavored Markdown -> WhatsApp-native formatter and message chunker.

const MAX_TABLE_WIDTH: usize = 52;
const DEFAULT_CHUNK_LEN: usize = 3800;

/// Convert GitHub Markdown into WhatsApp formatting while keeping code blocks intact
/// and turning tables into monospace blocks (compact) or bullet lines (wide).
pub fn format_whatsapp_markdown(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }

    let mut code_blocks: Vec<String> = Vec::new();
    let mut inline_codes: Vec<String> = Vec::new();
    let mut bolds: Vec<String> = Vec::new();
    let mut strikes: Vec<String> = Vec::new();

    let text = input.replace("\r\n", "\n");
    let text = extract_code_blocks(&text, &mut code_blocks);
    let text = extract_inline_code(&text, &mut inline_codes);
    let text = format_markdown_tables(&text, &inline_codes, &mut code_blocks);
    let text = convert_links_and_images(&text);
    let text = convert_headings_and_rules(&text, &mut bolds);
    let text = normalize_bullet_markers(&text);
    let text = protect_bold_and_strike(&text, &mut bolds, &mut strikes);
    let text = convert_single_star_italic(&text);
    let text = restore_placeholders(&text, &strikes, &bolds, &inline_codes, &code_blocks);

    collapse_blank_lines(&text).trim().to_string()
}

/// Split formatted text into WhatsApp-friendly chunks without breaking mid-line if avoidable.
pub fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let limit = if max_chars == 0 {
        DEFAULT_CHUNK_LEN
    } else {
        max_chars
    };
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = text;
    while remaining.chars().count() > limit {
        let byte_limit = char_to_byte_idx(remaining, limit);
        let slice = &remaining[..byte_limit];
        let min_break = byte_limit * 2 / 5;
        let split_at = slice
            .rfind('\n')
            .filter(|&i| i >= min_break)
            .or_else(|| slice.rfind(' ').filter(|&i| i >= min_break))
            .unwrap_or(byte_limit);
        let head = remaining[..split_at].trim_end();
        if !head.is_empty() {
            chunks.push(head.to_string());
        }
        remaining = remaining[split_at..].trim_start();
    }
    if !remaining.is_empty() {
        chunks.push(remaining.to_string());
    }
    chunks
}

fn char_to_byte_idx(s: &str, char_limit: usize) -> usize {
    s.char_indices()
        .nth(char_limit)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn token(prefix: &str, idx: usize) -> String {
    format!("\x00{prefix}{idx}\x00")
}

fn extract_code_blocks(input: &str, store: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("```") {
        out.push_str(&rest[..start]);
        let after_ticks = &rest[start + 3..];
        let Some(nl) = after_ticks.find('\n') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let after_lang = &after_ticks[nl + 1..];
        let Some(end) = after_lang.find("```") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let body = after_lang[..end].trim_end_matches('\n');
        let idx = store.len();
        store.push(format!("```\n{body}\n```"));
        out.push_str(&token("CB", idx));
        rest = &after_lang[end + 3..];
    }
    out.push_str(rest);
    out
}

fn extract_inline_code(input: &str, store: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.split_inclusive('\n') {
        let mut rest = line;
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            if let Some(end) = after.find('`') {
                out.push_str(&rest[..start]);
                let span = &rest[start..start + 1 + end + 1];
                let idx = store.len();
                store.push(span.to_string());
                out.push_str(&token("IC", idx));
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
        out.push_str(rest);
    }
    out
}

fn is_table_row(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.ends_with('|') && t.len() >= 2
}

fn is_separator_row(line: &str) -> bool {
    let t = line.trim();
    if !is_table_row(t) {
        return false;
    }
    let inner = &t[1..t.len() - 1];
    let mut saw_cell = false;
    for cell in inner.split('|') {
        let c = cell.trim();
        let core = c.trim_start_matches(':').trim_end_matches(':');
        if core.len() < 3 || !core.chars().all(|ch| ch == '-') {
            return false;
        }
        saw_cell = true;
    }
    saw_cell
}

fn split_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let inner = t.strip_prefix('|').unwrap_or(t);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    inner.split('|').map(|c| c.trim().to_string()).collect()
}

fn restore_cell(cell: &str, inline_codes: &[String]) -> String {
    let mut out = replace_tokens(cell, "IC", |idx| {
        inline_codes
            .get(idx)
            .map(|s| s.trim_matches('`').to_string())
            .unwrap_or_default()
    });
    out = unwrap_pairs(&out, "**");
    out = out.replace('`', "");
    out.trim().to_string()
}

fn format_markdown_tables(
    input: &str,
    inline_codes: &[String],
    code_blocks: &mut Vec<String>,
) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;

    while i < lines.len() {
        if i + 1 < lines.len() && is_table_row(lines[i]) && is_separator_row(lines[i + 1]) {
            let headers = split_cells(lines[i]);
            let mut rows: Vec<Vec<String>> = Vec::new();
            i += 2;
            while i < lines.len() && is_table_row(lines[i]) {
                rows.push(split_cells(lines[i]));
                i += 1;
            }

            let clean_headers: Vec<String> = headers
                .iter()
                .map(|h| restore_cell(h, inline_codes))
                .collect();
            let clean_rows: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    (0..clean_headers.len())
                        .map(|idx| restore_cell(r.get(idx).map(String::as_str).unwrap_or(""), inline_codes))
                        .collect()
                })
                .collect();

            let widths: Vec<usize> = (0..clean_headers.len())
                .map(|idx| {
                    let h_len = clean_headers[idx].chars().count();
                    let r_len = clean_rows
                        .iter()
                        .map(|r| r[idx].chars().count())
                        .max()
                        .unwrap_or(0);
                    h_len.max(r_len)
                })
                .collect();

            let sep_cols = widths.len().saturating_sub(1) * 3;
            let total_width: usize = widths.iter().sum::<usize>() + sep_cols;

            if total_width <= MAX_TABLE_WIDTH && clean_headers.len() >= 2 {
                let fmt_row = |cells: &[String]| -> String {
                    cells
                        .iter()
                        .enumerate()
                        .map(|(idx, val)| {
                            let pad = widths[idx].saturating_sub(val.chars().count());
                            format!("{val}{}", " ".repeat(pad))
                        })
                        .collect::<Vec<_>>()
                        .join(" | ")
                        .trim_end()
                        .to_string()
                };
                let sep_line = widths
                    .iter()
                    .map(|&w| "-".repeat(w))
                    .collect::<Vec<_>>()
                    .join("-+-");
                let mut block_lines = Vec::with_capacity(2 + clean_rows.len());
                block_lines.push(fmt_row(&clean_headers));
                block_lines.push(sep_line);
                for r in &clean_rows {
                    block_lines.push(fmt_row(r));
                }
                let idx = code_blocks.len();
                code_blocks.push(format!("```\n{}\n```", block_lines.join("\n")));
                out.push(token("CB", idx));
            } else {
                for row in &rows {
                    let first = row
                        .first()
                        .map(|s| s.trim_matches('*').trim())
                        .unwrap_or("");
                    if row.len() == 2 {
                        out.push(format!("- **{first}**: {}", row[1]));
                    } else if !row.is_empty() {
                        let rest: Vec<String> = row
                            .iter()
                            .enumerate()
                            .skip(1)
                            .map(|(idx, val)| match headers.get(idx) {
                                Some(h) if !h.is_empty() => format!("{h}: {val}"),
                                _ => val.clone(),
                            })
                            .collect();
                        if rest.is_empty() {
                            out.push(format!("- {first}"));
                        } else {
                            out.push(format!("- **{first}** - {}", rest.join(" | ")));
                        }
                    }
                }
            }
            if i < lines.len() && !lines[i].trim().is_empty() {
                out.push(String::new());
            }
            continue;
        }
        out.push(lines[i].to_string());
        i += 1;
    }

    out.join("\n")
}

fn convert_links_and_images(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let is_img = bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[');
        let is_link = bytes[i] == b'[';
        if (is_img || is_link)
            && let Some((label, url, next_i)) = parse_md_link(input, i + usize::from(is_img))
        {
            let clean_label = label.trim();
            let clean_url = url.trim();
            if clean_label.is_empty() || clean_label == clean_url {
                out.push_str(clean_url);
            } else {
                out.push_str(&format!("{clean_label} ({clean_url})"));
            }
            i = next_i;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_md_link(input: &str, bracket_pos: usize) -> Option<(&str, &str, usize)> {
    let rest = &input[bracket_pos + 1..];
    let close_bracket = rest.find(']')?;
    let label = &rest[..close_bracket];
    if label.contains('\n') {
        return None;
    }
    let after_bracket = &rest[close_bracket + 1..];
    if !after_bracket.starts_with('(') {
        return None;
    }
    let url_part = &after_bracket[1..];
    let close_paren = url_part.find(')')?;
    let url = &url_part[..close_paren];
    if url.contains(char::is_whitespace) {
        return None;
    }
    let consumed = bracket_pos + 1 + close_bracket + 1 + 1 + close_paren + 1;
    Some((label, url, consumed))
}

fn convert_headings_and_rules(input: &str, bolds: &mut Vec<String>) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in input.split('\n') {
        let trimmed = line.trim();
        if is_horizontal_rule(trimmed) {
            out.push(String::new());
            continue;
        }
        let hashes = line
            .trim_start_matches(' ')
            .chars()
            .take_while(|&c| c == '#')
            .count();
        if (1..=6).contains(&hashes) {
            let after_hashes = &line.trim_start_matches(' ')[hashes..];
            if after_hashes.starts_with(' ') || after_hashes.starts_with('\t') {
                let title = after_hashes.trim().trim_end_matches('#').trim();
                let clean = title
                    .strip_prefix("**")
                    .and_then(|s| s.strip_suffix("**"))
                    .unwrap_or(title)
                    .trim();
                if !clean.is_empty() {
                    let idx = bolds.len();
                    bolds.push(format!("*{clean}*"));
                    out.push(token("B", idx));
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    out.join("\n")
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    trimmed.chars().count() >= 3 && trimmed.chars().all(|c| c == first)
}

fn normalize_bullet_markers(input: &str) -> String {
    input
        .split('\n')
        .map(|line| {
            let spaces = line.len() - line.trim_start_matches([' ', '\t']).len();
            let rest = &line[spaces..];
            if let Some(after) = rest.strip_prefix('*')
                && (after.starts_with(' ') || after.starts_with('\t'))
            {
                return format!("{}- {}", &line[..spaces], after.trim_start_matches([' ', '\t']));
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn protect_bold_and_strike(
    input: &str,
    bolds: &mut Vec<String>,
    strikes: &mut Vec<String>,
) -> String {
    let pass1 = replace_delimited(input, "**", false, |inner| {
        let idx = bolds.len();
        bolds.push(format!("*{inner}*"));
        token("B", idx)
    });
    let pass2 = replace_delimited(&pass1, "__", true, |inner| {
        let idx = bolds.len();
        bolds.push(format!("*{inner}*"));
        token("B", idx)
    });
    replace_delimited(&pass2, "~~", false, |inner| {
        let idx = strikes.len();
        strikes.push(format!("~{inner}~"));
        token("S", idx)
    })
}

fn replace_delimited(
    input: &str,
    delim: &str,
    word_boundary: bool,
    mut build: impl FnMut(&str) -> String,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(delim) {
        if word_boundary && pos > 0 {
            let prev = rest[..pos].chars().next_back().unwrap();
            if prev.is_alphanumeric() || prev == '_' {
                out.push_str(&rest[..pos + delim.len()]);
                rest = &rest[pos + delim.len()..];
                continue;
            }
        }
        let after = &rest[pos + delim.len()..];
        let Some(end) = after.find(delim) else {
            break;
        };
        let inner = &after[..end];
        if inner.is_empty() || inner.contains('\n') {
            out.push_str(&rest[..pos + delim.len()]);
            rest = after;
            continue;
        }
        if word_boundary {
            let next = after[end + delim.len()..].chars().next();
            if next.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                out.push_str(&rest[..pos + delim.len()]);
                rest = after;
                continue;
            }
        }
        out.push_str(&rest[..pos]);
        out.push_str(&build(inner));
        rest = &after[end + delim.len()..];
    }
    out.push_str(rest);
    out
}

fn convert_single_star_italic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('*') {
        let valid_before = pos == 0
            || matches!(
                rest[..pos].chars().next_back(),
                Some(c) if c.is_whitespace() || matches!(c, '(' | '>')
            );
        if !valid_before {
            out.push_str(&rest[..pos + 1]);
            rest = &rest[pos + 1..];
            continue;
        }
        let after = &rest[pos + 1..];
        let Some(end) = after.find('*') else {
            break;
        };
        let inner = &after[..end];
        if inner.is_empty() || inner.contains('\n') || inner.starts_with(' ') || inner.ends_with(' ') {
            out.push_str(&rest[..pos + 1]);
            rest = after;
            continue;
        }
        let next = after[end + 1..].chars().next();
        let valid_after = next.is_none()
            || matches!(next, Some(c) if c.is_whitespace() || matches!(c, ')' | '.' | ',' | '!' | '?' | ':' | ';' | '<'));
        if !valid_after {
            out.push_str(&rest[..pos + 1]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..pos]);
        out.push('_');
        out.push_str(inner);
        out.push('_');
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn restore_placeholders(
    input: &str,
    strikes: &[String],
    bolds: &[String],
    inline_codes: &[String],
    code_blocks: &[String],
) -> String {
    let s1 = replace_tokens(input, "S", |i| strikes.get(i).cloned().unwrap_or_default());
    let s2 = replace_tokens(&s1, "B", |i| bolds.get(i).cloned().unwrap_or_default());
    let s3 = replace_tokens(&s2, "IC", |i| inline_codes.get(i).cloned().unwrap_or_default());
    replace_tokens(&s3, "CB", |i| code_blocks.get(i).cloned().unwrap_or_default())
}

fn replace_tokens(input: &str, prefix: &str, mut lookup: impl FnMut(usize) -> String) -> String {
    let needle = format!("\x00{prefix}");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(&needle) {
        let after = &rest[pos + needle.len()..];
        if let Some(end) = after.find('\x00')
            && let Ok(idx) = after[..end].parse::<usize>()
        {
            out.push_str(&rest[..pos]);
            out.push_str(&lookup(idx));
            rest = &after[end + 1..];
            continue;
        }
        out.push_str(&rest[..pos + needle.len()]);
        rest = after;
    }
    out.push_str(rest);
    out
}

fn unwrap_pairs(input: &str, marker: &str) -> String {
    replace_delimited(input, marker, false, |inner| inner.to_string())
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut newlines = 0;
    for ch in input.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push(ch);
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_headings_bold_links_and_compact_tables() {
        let src = "## Models\n\nCheck **DeepSeek** and *italic* + ~~old~~ via [site](https://example.com).\n\n| Name | Ctx |\n|---|---|\n| A | 200K |\n";
        let got = format_whatsapp_markdown(src);
        assert!(got.contains("*Models*"));
        assert!(got.contains("*DeepSeek*"));
        assert!(got.contains("_italic_"));
        assert!(got.contains("~old~"));
        assert!(got.contains("site (https://example.com)"));
        assert!(got.contains("```\nName | Ctx\n-----+-----\nA    | 200K\n```"));
    }

    #[test]
    fn converts_wide_table_to_bullets_and_preserves_code_blocks() {
        let src = "```rust\nlet x = **not_bold**;\n```\n\n| Model Name With Many Characters | Description Column Extra Wide | Notes |\n|---|---|---|\n| FooModel | Some very long description text here | OK |\n";
        let got = format_whatsapp_markdown(src);
        assert!(got.contains("```\nlet x = **not_bold**;\n```"));
        assert!(got.contains("- *FooModel* - Description Column Extra Wide: Some very long description text here | Notes: OK"));
    }

    #[test]
    fn chunk_text_splits_cleanly() {
        let text = "line1\nline2\nline3\nline4";
        let chunks = chunk_text(text, 12);
        assert_eq!(chunks, vec!["line1\nline2", "line3\nline4"]);
    }
}
