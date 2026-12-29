/// Maximum number of characters shown for one release's notes in the UI.
pub const MAX_RELEASE_NOTES_CHARS: usize = 8000;

/// Converts GitHub's Markdown release body into readable plain text for Slint.
pub fn format_release_notes(markdown: &str) -> String {
    let normalized = markdown.replace("\r\n", "\n").replace('\r', "\n");
    let without_comments = remove_html_comments(&normalized);
    let with_breaks = replace_br_tags(&without_comments);
    let without_tags = strip_html_tags(&with_breaks);

    let mut output: Vec<String> = Vec::new();
    let mut in_code_block = false;
    for raw_line in without_tags.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_block = !in_code_block;
            continue;
        }
        if in_code_block {
            output.push(raw_line.trim_end().to_string());
            continue;
        }
        if is_horizontal_rule(trimmed) {
            output.push(String::new());
            continue;
        }
        if is_table_separator(trimmed) {
            continue;
        }

        let leading_len = raw_line.len() - raw_line.trim_start().len();
        let indent = " ".repeat(leading_len.min(8));
        let mut content = raw_line.trim().to_string();
        if let Some(rest) = strip_heading(&content) {
            content = rest.to_string();
        }
        while content.starts_with('>') {
            content = content[1..].trim_start().to_string();
        }
        if let Some(rest) = strip_bullet(&content) {
            content = format!("• {rest}");
        }
        let content = replace_inline_markdown(&content);
        let line = if content.trim().is_empty() {
            String::new()
        } else if indent.is_empty() || content.starts_with('•') && leading_len == 0 {
            content.trim().to_string()
        } else {
            format!("{indent}{}", content.trim())
        };
        output.push(line);
    }

    let mut cleaned: Vec<String> = Vec::new();
    for line in output {
        if line.is_empty() {
            if cleaned.last().is_some_and(String::is_empty) {
                continue;
            }
        }
        cleaned.push(line);
    }
    while cleaned.first().is_some_and(String::is_empty) {
        cleaned.remove(0);
    }
    while cleaned.last().is_some_and(String::is_empty) {
        cleaned.pop();
    }

    let text = cleaned.join("\n");
    truncate_notes(text.trim(), MAX_RELEASE_NOTES_CHARS)
}

fn remove_html_comments(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        result.push_str(&rest[..start]);
        if let Some(end) = rest[start + 4..].find("-->") {
            rest = &rest[start + 4 + end + 3..];
        } else {
            rest = "";
            break;
        }
    }
    result.push_str(rest);
    result
}

fn replace_br_tags(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut result = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text.as_bytes()[i] == b'<' && lower[i..].starts_with("<br") {
            let rest = &lower[i + 3..];
            let tag_end = if rest.starts_with('/') {
                rest[1..].find('>').map(|p| p + 1)
            } else {
                rest.find('>')
            };
            if let Some(end) = tag_end {
                result.push('\n');
                i += 3 + end + 1;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        result.push(ch);
        i += ch.len_utf8();
    }
    result
}

fn strip_html_tags(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('>') else {
            result.push_str(rest);
            return result;
        };
        let tag = &after[..end];
        let is_autolink = tag.starts_with("http://") || tag.starts_with("https://");
        let looks_like_tag = !tag.is_empty()
            && !is_autolink
            && tag
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '/' || c == '!');
        if looks_like_tag {
            result.push_str(&rest[..start]);
            rest = &after[end + 1..];
        } else {
            result.push_str(&rest[..=start]);
            rest = after;
        }
    }
    result.push_str(rest);
    result
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3
        && (trimmed.chars().all(|c| c == '-')
            || trimmed.chars().all(|c| c == '*')
            || trimmed.chars().all(|c| c == '_'))
}

fn is_table_separator(line: &str) -> bool {
    line.contains('|')
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn strip_heading(line: &str) -> Option<&str> {
    let hashes = line.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) {
        let rest = &line[hashes..];
        if rest.is_empty() || rest.starts_with([' ', '\t']) {
            return Some(rest.trim());
        }
    }
    None
}

fn strip_bullet(line: &str) -> Option<&str> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return Some(rest.trim_start());
        }
    }
    None
}

fn replace_inline_markdown(line: &str) -> String {
    let mut text = replace_images(line);
    text = replace_links(&text);
    for token in ["**", "__", "~~", "`"] {
        text = text.replace(token, "");
    }
    text = text.replace('|', " ");
    text = text
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let mut collapsed = String::with_capacity(text.len());
    let mut previous_space = false;
    for ch in text.chars() {
        if ch == ' ' || ch == '\t' {
            if !previous_space {
                collapsed.push(' ');
            }
            previous_space = true;
        } else {
            collapsed.push(ch);
            previous_space = false;
        }
    }
    collapsed.trim().to_string()
}

fn replace_images(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("![") {
        result.push_str(&rest[..start]);
        let after_alt = &rest[start + 2..];
        let Some(alt_end) = after_alt.find("](") else {
            result.push_str(&rest[start..]);
            return result;
        };
        let after_url = &after_alt[alt_end + 2..];
        let Some(url_end) = after_url.find(')') else {
            result.push_str(&rest[start..]);
            return result;
        };
        rest = &after_url[url_end + 1..];
    }
    result.push_str(rest);
    result
}

fn replace_links(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        result.push_str(&rest[..start]);
        let after_label = &rest[start + 1..];
        let Some(label_end) = after_label.find("](") else {
            result.push_str(&rest[start..]);
            return result;
        };
        let label = &after_label[..label_end];
        let after_url = &after_label[label_end + 2..];
        let Some(url_end) = after_url.find(')') else {
            result.push_str(&rest[start..]);
            return result;
        };
        let url = after_url[..url_end].trim();
        if label.trim().is_empty() || label.eq_ignore_ascii_case(url) {
            result.push_str(url);
        } else {
            result.push_str(label);
            if !url.is_empty() {
                result.push_str(" (");
                result.push_str(url);
                result.push(')');
            }
        }
        rest = &after_url[url_end + 1..];
    }
    result.push_str(rest);
    result
}

fn truncate_notes(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let byte_limit = text
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let slice = &text[..byte_limit];
    let cut = slice
        .rfind('\n')
        .filter(|&idx| idx > slice.len() * 2 / 3)
        .unwrap_or(slice.len());
    format!("{}…", slice[..cut].trim_end())
}

#[cfg(test)]
mod tests {
    use super::{MAX_RELEASE_NOTES_CHARS, format_release_notes};

    #[test]
    fn strips_markdown_and_keeps_readable_text() {
        let body = "## Highlights\n\n- **Fast** startup\n- Fixed [issue](https://example.invalid/1)\n\n```\ncode block\n```\n\n![logo](https://example.invalid/a.png)\nVisit <https://example.invalid>\n";
        let text = format_release_notes(body);
        assert!(text.contains("Highlights"), "{text}");
        assert!(text.contains("• Fast startup"), "{text}");
        assert!(text.contains("• Fixed issue (https://example.invalid/1)"), "{text}");
        assert!(text.contains("code block"), "{text}");
        assert!(!text.contains("```"), "{text}");
        assert!(!text.contains("**"), "{text}");
        assert!(!text.contains('!'), "{text}");
        assert!(text.contains("Visit <https://example.invalid>"), "{text}");
    }

    #[test]
    fn converts_html_breaks_and_removes_tags_and_comments() {
        let body = "First<br/>Second<br>Third\n<!-- hidden -->\n<b>Bold</b> &amp; ready";
        let text = format_release_notes(body);
        assert_eq!(text, "First\nSecond\nThird\n\nBold & ready");
    }

    #[test]
    fn empty_or_markup_only_notes_become_empty() {
        assert_eq!(format_release_notes(""), "");
        assert_eq!(format_release_notes("   \n\n "), "");
        assert_eq!(format_release_notes("![img](https://example.invalid/x.png)"), "");
        assert_eq!(format_release_notes("<!-- only comment -->"), "");
    }

    #[test]
    fn long_notes_are_truncated_on_a_character_boundary() {
        let body = format!("{}\n{}", "a".repeat(500), "é".repeat(MAX_RELEASE_NOTES_CHARS));
        let text = format_release_notes(&body);
        assert!(text.ends_with('…'));
        assert!(text.chars().count() <= MAX_RELEASE_NOTES_CHARS + 1);
    }

    #[test]
    fn normal_paragraphs_keep_blank_lines_and_indentation() {
        let body = "Line one\n\n  indented text\n\n\nLine two";
        assert_eq!(
            format_release_notes(body),
            "Line one\n\n  indented text\n\nLine two"
        );
    }
}
