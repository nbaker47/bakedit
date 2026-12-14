//! Lightweight Markdown renderer for NAV mode in the editor and diff views.
//!
//! Renders headings, lists, task checkboxes, blockquotes, horizontal rules, GFM pipe
//! tables (with aligned columns, box-drawing borders, and in-cell wrapping), code-fence
//! dividers, inline code, bold, italic, strikethrough, and `[label](url)` links into
//! styled runs while leaving fenced code-block interiors untouched for tree-sitter.

use std::collections::HashMap;

use bakedit_core::{Rgb, Theme};
use bakedit_text::Buffer;

use crate::ui::{self, Canvas, Style};

/// One styled run of rendered Markdown text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

/// One styled run that may also carry a link target (`#anchor`, URL, or file path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RichSpan {
    pub text: String,
    pub style: Style,
    pub link: Option<String>,
}

/// A clickable link region on a single rendered row (display column range `start_col..end_col`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan {
    pub start_col: usize,
    pub end_col: usize,
    pub target: String,
}

/// One visual row of rendered Markdown, with its styled spans and clickable link hitboxes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedMdRow {
    pub spans: Vec<Span>,
    pub links: Vec<LinkSpan>,
}

/// Column alignment parsed from a GFM table delimiter row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// Which kind of row a line occupies inside a detected GFM table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableRowKind {
    Header,
    Delimiter,
    Body,
}

/// Computed layout for a contiguous GFM pipe table covering `start..end`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSpec {
    pub start: usize,
    pub end: usize,
    pub indent: usize,
    pub alignments: Vec<Align>,
    pub widths: Vec<usize>,
}

impl TableSpec {
    /// Classify a line index within `self.start..self.end`.
    pub fn row_kind(&self, line_idx: usize) -> TableRowKind {
        if line_idx == self.start {
            TableRowKind::Header
        } else if line_idx == self.start + 1 {
            TableRowKind::Delimiter
        } else {
            TableRowKind::Body
        }
    }
}

/// True if `line` opens or closes a fenced code block (``` or ~~~).
pub fn is_fence(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// Optional language label after an opening fence (e.g. ```` ```rust ```` -> `Some("rust")`).
pub fn fence_lang(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed
        .strip_prefix("```")
        .or_else(|| trimmed.strip_prefix("~~~"))?
        .trim();
    if rest.is_empty() { None } else { Some(rest) }
}

/// Render a single Markdown line (outside a code fence, or a fence delimiter itself) into
/// styled runs.
pub fn render_line(line: &str, bg: Rgb, theme: &Theme, width: usize, is_closing_fence: bool) -> Vec<Span> {
    let (rich, _) = render_rich_line(line, bg, theme, width, is_closing_fence);
    rich_to_spans(&rich)
}

/// Render a Markdown line (or joined multi-line paragraph/list item) into rich spans with
/// link targets and a hanging indent (in display columns) for wrapped continuation rows.
pub fn render_rich_line(
    line: &str,
    bg: Rgb,
    theme: &Theme,
    width: usize,
    is_closing_fence: bool,
) -> (Vec<RichSpan>, usize) {
    let plain = |text: String, style: Style| RichSpan { text, style, link: None };
    let trimmed = line.trim();
    if is_fence(line) {
        let rule_style = Style::colors(theme.border, bg);
        if is_closing_fence {
            return (vec![plain("─".repeat(width.min(48).max(8)), rule_style)], 0);
        }
        if let Some(lang) = fence_lang(line) {
            let lead = "── ";
            let tail_len = width.min(48).saturating_sub(lead.len() + lang.len() + 1).max(4);
            return (
                vec![
                    plain(lead.to_string(), rule_style),
                    plain(lang.to_string(), Style::colors(theme.text_muted, bg).italic()),
                    plain(format!(" {}", "─".repeat(tail_len)), rule_style),
                ],
                0,
            );
        }
        return (vec![plain("─".repeat(width.min(48).max(8)), rule_style)], 0);
    }

    // Horizontal rule: ---, ***, ___ (3+ chars, optional spaces).
    if is_hr(trimmed) {
        return (vec![plain("─".repeat(width.max(4)), Style::colors(theme.border, bg))], 0);
    }

    // ATX Headings: # .. ######
    if let Some((level, rest)) = strip_heading(line) {
        let color = match level {
            1 => theme.panel_focused_border,
            2 => theme.text_accent,
            _ => theme.editor_fg,
        };
        let mut base = Style::colors(color, bg).bold();
        if level == 1 {
            base = base.underline();
        }
        return (parse_inline_rich(rest, base, bg, theme, None), 0);
    }

    // Blockquote: > ...
    let leading_ws = line.len() - line.trim_start().len();
    let after_ws = &line[leading_ws..];
    if let Some(rest) = after_ws.strip_prefix("> ").or_else(|| if after_ws == ">" { Some("") } else { None }) {
        let mut out = Vec::new();
        if leading_ws > 0 {
            out.push(plain(line[..leading_ws].to_string(), Style::colors(theme.editor_fg, bg)));
        }
        out.push(plain("▎ ".to_string(), Style::colors(theme.text_accent, bg).bold()));
        let base = Style::colors(theme.text_muted, bg).italic();
        out.extend(parse_inline_rich(rest, base, bg, theme, None));
        return (out, leading_ws + 2);
    }

    // Task list & unordered bullet list: - [ ] / - [x] / - / * / +
    if let Some((prefix_text, prefix_color, rest)) = strip_list_marker(after_ws, leading_ws, theme) {
        let mut out = Vec::new();
        if leading_ws > 0 {
            out.push(plain(line[..leading_ws].to_string(), Style::colors(theme.editor_fg, bg)));
        }
        out.push(plain(prefix_text.to_string(), Style::colors(prefix_color, bg).bold()));
        let base = Style::colors(theme.editor_fg, bg);
        out.extend(parse_inline_rich(rest, base, bg, theme, None));
        return (out, leading_ws + 2);
    }

    // Ordered list: "1. foo"
    if let Some((num_marker, rest)) = strip_ordered_marker(after_ws) {
        let mut out = Vec::new();
        if leading_ws > 0 {
            out.push(plain(line[..leading_ws].to_string(), Style::colors(theme.editor_fg, bg)));
        }
        let marker = format!("{num_marker} ");
        let indent = leading_ws + marker.len();
        out.push(plain(marker, Style::colors(theme.text_accent, bg).bold()));
        let base = Style::colors(theme.editor_fg, bg);
        out.extend(parse_inline_rich(rest, base, bg, theme, None));
        return (out, indent);
    }

    (parse_inline_rich(line, Style::colors(theme.editor_fg, bg), bg, theme, None), leading_ws)
}

/// GitHub-style blockquote alert kind (`> [!NOTE]`, `> [!TIP]`, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    /// Icon, display title, and accent color matching GitHub's alert callouts.
    pub fn style_info(self, theme: &Theme) -> (&'static str, &'static str, Rgb) {
        match self {
            AlertKind::Note => ("ⓘ", "Note", theme.text_accent),
            AlertKind::Tip => ("✦", "Tip", theme.created),
            AlertKind::Important => ("◈", "Important", theme.ansi[5]),
            AlertKind::Warning => ("▲", "Warning", theme.ansi[3]),
            AlertKind::Caution => ("⊘", "Caution", theme.deleted),
        }
    }
}

/// Parse a GitHub alert marker (`[!NOTE]`, `[!TIP]`, `[!IMPORTANT]`, `[!WARNING]`,
/// `[!CAUTION]`) from the text after `>` on the first line of a blockquote.
pub fn parse_alert_marker(after_gt: &str) -> Option<AlertKind> {
    match after_gt.trim().to_ascii_uppercase().as_str() {
        "[!NOTE]" => Some(AlertKind::Note),
        "[!TIP]" => Some(AlertKind::Tip),
        "[!IMPORTANT]" => Some(AlertKind::Important),
        "[!WARNING]" => Some(AlertKind::Warning),
        "[!CAUTION]" => Some(AlertKind::Caution),
        _ => None,
    }
}

/// Render the header row of a GitHub alert callout (e.g. `▎ ✦ Tip`).
pub fn render_alert_header(kind: AlertKind, bg: Rgb, theme: &Theme) -> RenderedMdRow {
    let (icon, title, color) = kind.style_info(theme);
    let st = Style::colors(color, bg).bold();
    RenderedMdRow {
        spans: vec![
            Span { text: "▎ ".to_string(), style: st },
            Span { text: format!("{icon} {title}"), style: st },
        ],
        links: Vec::new(),
    }
}

/// Render one blockquote or GitHub-alert body item (which may be blank, a paragraph, or a
/// nested list item) into wrapped visual rows, each prefixed with the colored `▎ ` bar.
pub fn render_blockquote_rows(
    inner: &str,
    alert: Option<AlertKind>,
    width: usize,
    bg: Rgb,
    theme: &Theme,
) -> Vec<RenderedMdRow> {
    let bar_color = alert.map(|a| a.style_info(theme).2).unwrap_or(theme.text_accent);
    let bar_style = Style::colors(bar_color, bg).bold();
    if inner.trim().is_empty() {
        return vec![RenderedMdRow {
            spans: vec![Span { text: "▎ ".to_string(), style: bar_style }],
            links: Vec::new(),
        }];
    }
    let inner_width = width.saturating_sub(2).max(1);
    let (rich, indent) = if alert.is_some() {
        render_rich_line(inner, bg, theme, inner_width, false)
    } else {
        let base = Style::colors(theme.text_muted, bg).italic();
        (parse_inline_rich(inner.trim_start(), base, bg, theme, None), 0)
    };
    let fg = if alert.is_some() { theme.editor_fg } else { theme.text_muted };
    let mut rows = wrap_rich_spans(&rich, inner_width, indent, bg, fg);
    for row in &mut rows {
        row.spans.insert(0, Span { text: "▎ ".to_string(), style: bar_style });
        for link in &mut row.links {
            link.start_col += 2;
            link.end_col += 2;
        }
    }
    rows
}

/// Render a `<details>` summary header line (`▶ Summary` or `▼ Summary`).
pub fn render_summary_line(
    summary: &str,
    expanded: bool,
    hidden_lines: usize,
    bg: Rgb,
    theme: &Theme,
) -> (Vec<RichSpan>, usize) {
    let icon = if expanded { "▼ " } else { "▶ " };
    let mut out = vec![RichSpan {
        text: icon.to_string(),
        style: Style::colors(theme.text_accent, bg).bold(),
        link: None,
    }];
    let base = Style::colors(theme.editor_fg, bg).bold();
    out.extend(parse_inline_rich(summary, base, bg, theme, None));
    if !expanded && hidden_lines > 0 {
        let label = if hidden_lines == 1 {
            "  (1 line)".to_string()
        } else {
            format!("  ({hidden_lines} lines)")
        };
        out.push(RichSpan {
            text: label,
            style: Style::colors(theme.text_muted, bg).italic(),
            link: None,
        });
    }
    (out, 2)
}

/// True if `line` starts a standalone Markdown block (blank, heading, HR, fence, blockquote,
/// list item, table row, image, or `<details>`/`</details>`/`<summary>` tag) and therefore
/// must NOT be joined onto a preceding paragraph or list item.
pub fn is_block_starter(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || is_fence(line)
        || is_hr(trimmed)
        || strip_heading(line).is_some()
        || trimmed.starts_with('>')
        || trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || strip_ordered_marker(trimmed).is_some()
        || crate::mdimage::looks_like_image(line)
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("<details")
        || lower.starts_with("</details")
        || lower.starts_with("<summary")
        || lower.starts_with("</summary")
    {
        return true;
    }
    if trimmed.starts_with('|') && has_unescaped_pipe(trimmed) {
        return true;
    }
    false
}

/// Compute the GitHub-style `#anchor` slug for a Markdown heading's text (the part after `# `).
pub fn github_heading_slug(heading_text: &str) -> String {
    let plain = strip_inline_markup(heading_text);
    let mut slug = String::with_capacity(plain.len());
    for ch in plain.trim().chars() {
        for lc in ch.to_lowercase() {
            if lc == ' ' {
                slug.push('-');
            } else if lc.is_alphanumeric() || lc == '-' || lc == '_' {
                slug.push(lc);
            }
        }
    }
    slug
}

/// Find the 0-based line number of the Markdown heading in `buffer` matching a GitHub
/// `#anchor` fragment (e.g. `"#1-image-changes"` or `"1-image-changes"`).
pub fn find_heading_line(buffer: &Buffer, anchor: &str) -> Option<usize> {
    let want = anchor.trim().trim_start_matches('#').to_ascii_lowercase();
    if want.is_empty() {
        return None;
    }
    let mut in_fence = false;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for line in 0..buffer.len_lines() {
        let text = buffer.line_text(line);
        if is_fence(&text) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some((_, rest)) = strip_heading(&text) {
            let base = github_heading_slug(rest);
            let n = counts.entry(base.clone()).or_insert(0);
            let candidate = if *n == 0 { base } else { format!("{base}-{n}") };
            *n += 1;
            if candidate == want {
                return Some(line);
            }
        }
    }
    None
}

fn strip_inline_markup(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1].is_ascii_punctuation() {
            out.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let delim = &text[i..i + ticks];
            if let Some(rel_end) = text[i + ticks..].find(delim) {
                out.push_str(&text[i + ticks..i + ticks + rel_end]);
                i += ticks + rel_end + ticks;
                continue;
            }
        }
        if bytes[i] == b'[' {
            if let Some((label, _, end)) = parse_md_link(text, i) {
                out.push_str(&strip_inline_markup(label));
                i = end;
                continue;
            }
        }
        if bytes[i] == b'<' {
            if let Some(rel_gt) = text[i + 1..].find('>') {
                let inside = &text[i + 1..i + 1 + rel_gt];
                if !inside.is_empty() && !inside.starts_with(' ') && (inside.starts_with('/') || inside.as_bytes()[0].is_ascii_alphabetic()) {
                    i += rel_gt + 2;
                    continue;
                }
            }
        }
        if i + 1 < len && matches!(&text[i..i + 2], "**" | "__" | "~~") {
            i += 2;
            continue;
        }
        if bytes[i] == b'*' {
            i += 1;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn rich_to_spans(rich: &[RichSpan]) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::with_capacity(rich.len());
    for r in rich {
        if let Some(last) = out.last_mut() {
            if last.style == r.style {
                last.text.push_str(&r.text);
                continue;
            }
        }
        out.push(Span { text: r.text.clone(), style: r.style });
    }
    out
}

/// Word-wrap `rich` spans into visual rows of at most `max_width` display columns,
/// prefixing wrapped continuation rows with `hanging_indent` spaces and computing exact
/// display-column link hitboxes per row.
pub fn wrap_rich_spans(
    rich: &[RichSpan],
    max_width: usize,
    hanging_indent: usize,
    bg: Rgb,
    fg: Rgb,
) -> Vec<RenderedMdRow> {
    let max_width = max_width.max(1);
    let indent = hanging_indent.min(max_width.saturating_sub(4));
    let mut chars: Vec<(char, Style, Option<String>, usize)> = Vec::new();
    for span in rich {
        for ch in span.text.chars() {
            chars.push((ch, span.style, span.link.clone(), char_display_width(ch)));
        }
    }
    if chars.is_empty() {
        return vec![RenderedMdRow { spans: Vec::new(), links: Vec::new() }];
    }

    let mut rows = Vec::new();
    let mut start = 0usize;
    let indent_style = Style::colors(fg, bg);
    while start < chars.len() {
        let is_cont = !rows.is_empty();
        if is_cont {
            while start < chars.len() && chars[start].0 == ' ' {
                start += 1;
            }
            if start >= chars.len() {
                break;
            }
        }
        let avail = if is_cont { max_width.saturating_sub(indent).max(1) } else { max_width };
        let mut end = start;
        let mut col = 0usize;
        let mut last_space: Option<usize> = None;
        while end < chars.len() {
            let (ch, _, _, w) = chars[end];
            if col + w > avail {
                break;
            }
            if ch == ' ' {
                last_space = Some(end);
            }
            col += w;
            end += 1;
        }
        if end == start {
            end += 1;
        } else if end < chars.len() {
            if let Some(sp) = last_space {
                if sp > start {
                    end = sp;
                }
            }
        }
        let mut slice_end = end;
        while slice_end > start && chars[slice_end - 1].0 == ' ' {
            slice_end -= 1;
        }

        let mut spans: Vec<Span> = Vec::new();
        let mut links: Vec<LinkSpan> = Vec::new();
        let mut cur_col = 0usize;
        if is_cont && indent > 0 {
            spans.push(Span { text: " ".repeat(indent), style: indent_style });
            cur_col = indent;
        }
        for (ch, style, link, w) in &chars[start..slice_end] {
            if let Some(last) = spans.last_mut() {
                if last.style == *style {
                    last.text.push(*ch);
                } else {
                    spans.push(Span { text: ch.to_string(), style: *style });
                }
            } else {
                spans.push(Span { text: ch.to_string(), style: *style });
            }
            if let Some(target) = link {
                if let Some(last_link) = links.last_mut() {
                    if last_link.target == *target && last_link.end_col == cur_col {
                        last_link.end_col = cur_col + *w;
                    } else {
                        links.push(LinkSpan {
                            start_col: cur_col,
                            end_col: cur_col + *w,
                            target: target.clone(),
                        });
                    }
                } else {
                    links.push(LinkSpan {
                        start_col: cur_col,
                        end_col: cur_col + *w,
                        target: target.clone(),
                    });
                }
            }
            cur_col += *w;
        }
        rows.push(RenderedMdRow { spans, links });
        start = end;
    }
    if rows.is_empty() {
        rows.push(RenderedMdRow { spans: Vec::new(), links: Vec::new() });
    }
    rows
}

/// Draw a rendered Markdown line into `canvas` at `(x, y)` within `width` columns,
/// respecting horizontal scroll `left`.
pub fn draw_line(
    canvas: &mut Canvas<'_>,
    x: u16,
    y: u16,
    width: u16,
    left: usize,
    line: &str,
    bg: Rgb,
    theme: &Theme,
    is_closing_fence: bool,
) {
    if width == 0 {
        return;
    }
    let spans = render_line(line, bg, theme, width as usize, is_closing_fence);
    draw_spans(canvas, x, y, width, left, &spans, bg);
}

/// Detect whether `line_idx` belongs to a GFM pipe table and compute its column widths.
///
/// `line_at` returns `None` outside the document or across hard boundaries (such as diff
/// file/hunk headers). Scanning stops automatically at blank lines, code fences, headings,
/// blockquotes, and lines without an unescaped `|`.
pub fn detect_table_at<F>(
    line_idx: usize,
    line_count: usize,
    max_width: usize,
    theme: &Theme,
    line_at: F,
) -> Option<TableSpec>
where
    F: Fn(usize) -> Option<String>,
{
    const MAX_SCAN: usize = 512;
    if line_idx >= line_count {
        return None;
    }
    let cur = line_at(line_idx)?;
    if !is_table_line(&cur) {
        return None;
    }

    // Collect the contiguous run of pipe-bearing lines surrounding `line_idx`.
    let mut run_start = line_idx;
    while run_start > 0 && line_idx - run_start < MAX_SCAN {
        let Some(prev) = line_at(run_start - 1) else { break };
        if !is_table_line(&prev) {
            break;
        }
        run_start -= 1;
    }
    let mut run_end = line_idx + 1;
    while run_end < line_count && run_end - line_idx < MAX_SCAN {
        let Some(next) = line_at(run_end) else { break };
        if !is_table_line(&next) {
            break;
        }
        run_end += 1;
    }
    if run_end - run_start < 2 {
        return None;
    }

    let lines: Vec<String> = (run_start..run_end).filter_map(&line_at).collect();
    if lines.len() != run_end - run_start {
        return None;
    }

    // Find every delimiter row inside the run (must have a header row immediately before it).
    let mut delim_positions: Vec<(usize, Vec<Align>)> = Vec::new();
    for offset in 1..lines.len() {
        if let Some(aligns) = parse_delimiter_row(&lines[offset]) {
            if !split_table_cells(&lines[offset - 1]).is_empty() {
                delim_positions.push((run_start + offset, aligns));
            }
        }
    }
    if delim_positions.is_empty() {
        return None;
    }

    // Pick the table whose range [delim - 1, next_table_start) contains `line_idx`.
    let mut chosen: Option<(usize, usize, Vec<Align>)> = None;
    for (i, (delim_idx, aligns)) in delim_positions.iter().enumerate() {
        let t_start = delim_idx - 1;
        let t_end = if i + 1 < delim_positions.len() {
            delim_positions[i + 1].0 - 1
        } else {
            run_end
        };
        if line_idx >= t_start && line_idx < t_end {
            chosen = Some((t_start, t_end, aligns.clone()));
            break;
        }
    }
    let (start, end, mut alignments) = chosen?;

    let header_line = &lines[start - run_start];
    let indent = header_line.bytes().take_while(|&b| b == b' ').count();

    let mut num_cols = alignments.len();
    let mut parsed_rows: Vec<Vec<String>> = Vec::with_capacity(end - start);
    for idx in start..end {
        if idx == start + 1 {
            continue;
        }
        let cells = split_table_cells(&lines[idx - run_start]);
        num_cols = num_cols.max(cells.len());
        parsed_rows.push(cells);
    }
    if num_cols == 0 {
        return None;
    }
    while alignments.len() < num_cols {
        alignments.push(Align::Left);
    }

    // Measure natural display width of each column using rendered inline Markdown spans.
    let base = Style::colors(theme.editor_fg, theme.editor_bg);
    let mut widths = vec![3usize; num_cols];
    for row in &parsed_rows {
        for (c, cell) in row.iter().enumerate() {
            let spans = parse_inline(cell, base, theme.editor_bg, theme);
            let w = spans_display_width(&spans);
            if w > widths[c] {
                widths[c] = w;
            }
        }
    }

    // Fit columns inside `max_width` by shrinking only the widest columns (water-filling).
    // Total width = indent + sum(widths) + num_cols * 3 + 1.
    let chrome = indent + num_cols * 3 + 1;
    if max_width > chrome {
        let avail = max_width - chrome;
        let min_col = 3usize;
        if avail >= num_cols * min_col {
            let mut total: usize = widths.iter().sum();
            while total > avail {
                let max_w = widths.iter().copied().max().unwrap_or(0);
                if max_w <= min_col {
                    break;
                }
                for w in &mut widths {
                    if *w == max_w && total > avail {
                        *w -= 1;
                        total -= 1;
                    }
                }
            }
        }
    }

    Some(TableSpec { start, end, indent, alignments, widths })
}

/// Render one visual sub-row (`row_index` of `max_rows`) of a GFM table line into styled spans.
///
/// Returns an empty `Vec` for continuation rows (`row_index > 0`) when the table row has no
/// wrapped cell content remaining on that sub-row.
pub fn render_table_row(
    line: &str,
    spec: &TableSpec,
    kind: TableRowKind,
    row_index: usize,
    max_rows: usize,
    bg: Rgb,
    theme: &Theme,
) -> Vec<Span> {
    let border_style = Style::colors(theme.border, bg);
    let indent_span = (spec.indent > 0).then(|| Span {
        text: " ".repeat(spec.indent),
        style: Style::colors(theme.editor_fg, bg),
    });

    if kind == TableRowKind::Delimiter {
        if row_index > 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(ind) = indent_span {
            out.push(ind);
        }
        let mut rule = String::from("├");
        for (c, &w) in spec.widths.iter().enumerate() {
            if c > 0 {
                rule.push('┼');
            }
            for _ in 0..(w + 2) {
                rule.push('─');
            }
        }
        rule.push('┤');
        out.push(Span { text: rule, style: border_style });
        return out;
    }

    let cells = split_table_cells(line);
    let cell_base = match kind {
        TableRowKind::Header => Style::colors(theme.text_accent, bg).bold(),
        TableRowKind::Body => Style::colors(theme.editor_fg, bg),
        TableRowKind::Delimiter => unreachable!(),
    };

    let wrapped_cells: Vec<Vec<Vec<Span>>> = (0..spec.widths.len())
        .map(|c| {
            let raw = cells.get(c).map(String::as_str).unwrap_or("");
            let spans = parse_inline(raw, cell_base, bg, theme);
            wrap_spans(&spans, spec.widths[c])
        })
        .collect();

    if row_index > 0 && wrapped_cells.iter().all(|lines| row_index >= lines.len()) {
        return Vec::new();
    }

    let mut out = Vec::new();
    if let Some(ind) = indent_span {
        out.push(ind);
    }

    let pad_style = Style::colors(theme.editor_fg, bg);
    let ellipsis_style = Style::colors(theme.text_muted, bg);
    let is_last_row = row_index + 1 >= max_rows.max(1);

    for (c, &col_w) in spec.widths.iter().enumerate() {
        out.push(Span { text: "│".to_string(), style: border_style });
        out.push(Span { text: " ".to_string(), style: pad_style });

        let cell_lines = &wrapped_cells[c];
        let has_more = is_last_row && cell_lines.len() > row_index + 1;
        let mut row_spans: Vec<Span> = cell_lines.get(row_index).cloned().unwrap_or_default();
        if has_more {
            let mut combined = row_spans;
            for extra in &cell_lines[row_index + 1..] {
                if !combined.is_empty() && !extra.is_empty() {
                    combined.push(Span { text: " ".to_string(), style: cell_base });
                }
                combined.extend(extra.iter().cloned());
            }
            row_spans = truncate_spans_with_ellipsis(&combined, col_w, ellipsis_style);
        }
        let used = spans_display_width(&row_spans);
        let pad = col_w.saturating_sub(used);
        let (left_pad, right_pad) = match spec.alignments.get(c).copied().unwrap_or(Align::Left) {
            Align::Left => (0, pad),
            Align::Right => (pad, 0),
            Align::Center => (pad / 2, pad - pad / 2),
        };
        if left_pad > 0 {
            out.push(Span { text: " ".repeat(left_pad), style: pad_style });
        }
        out.extend(row_spans);
        if right_pad > 0 {
            out.push(Span { text: " ".repeat(right_pad), style: pad_style });
        }
        out.push(Span { text: " ".to_string(), style: pad_style });
    }
    out.push(Span { text: "│".to_string(), style: border_style });
    out
}

/// Draw one visual sub-row of a GFM table line into `canvas`.
#[allow(clippy::too_many_arguments)]
pub fn draw_table_row(
    canvas: &mut Canvas<'_>,
    x: u16,
    y: u16,
    width: u16,
    left: usize,
    line: &str,
    spec: &TableSpec,
    kind: TableRowKind,
    row_index: usize,
    max_rows: usize,
    bg: Rgb,
    theme: &Theme,
) {
    if width == 0 {
        return;
    }
    let spans = render_table_row(line, spec, kind, row_index, max_rows, bg, theme);
    if !spans.is_empty() {
        draw_spans(canvas, x, y, width, left, &spans, bg);
    }
}

/// Find search-match display-column ranges per visual row of a rendered Markdown block.
/// Joining wrapped rows with a single space allows matches that span a soft wrap (e.g.
/// `"after they\nmerge"`) to highlight cleanly across both rows.
pub fn find_rendered_matches(
    rows: &[RenderedMdRow],
    search: &bakedit_text::Search,
) -> Vec<Vec<std::ops::Range<usize>>> {
    let mut joined = String::new();
    let mut char_map: Vec<Option<(usize, usize, usize)>> = Vec::new();
    for (row_idx, row) in rows.iter().enumerate() {
        if row_idx > 0 {
            joined.push(' ');
            char_map.push(None);
        }
        let mut col = 0usize;
        let mut seen_non_space = row_idx == 0;
        for span in &row.spans {
            for ch in span.text.chars() {
                let w = char_display_width(ch);
                if !seen_non_space {
                    if ch == ' ' || ch == '▎' {
                        col += w;
                        continue;
                    }
                    seen_non_space = true;
                }
                joined.push(ch);
                char_map.push(Some((row_idx, col, col + w)));
                col += w;
            }
        }
    }
    let mut per_row: Vec<Vec<std::ops::Range<usize>>> = vec![Vec::new(); rows.len()];
    if joined.is_empty() {
        return per_row;
    }
    let buf = Buffer::from_str(&joined);
    for m in search.find_all(buf.rope(), 0..buf.len_chars()) {
        for idx in m.start..m.end {
            if let Some(Some((r, c0, c1))) = char_map.get(idx).copied() {
                let list = &mut per_row[r];
                if let Some(last) = list.last_mut() {
                    if last.end == c0 {
                        last.end = c1;
                        continue;
                    }
                }
                list.push(c0..c1);
            }
        }
    }
    per_row
}

pub fn draw_spans(canvas: &mut Canvas<'_>, x: u16, y: u16, width: u16, left: usize, spans: &[Span], bg: Rgb) {
    draw_spans_with_bg(canvas, x, y, width, left, spans, bg, bg);
}

/// Draw `spans` on `row_bg`, remapping any span whose background equals `default_bg` to
/// `row_bg` so cached spans highlight cleanly on the active line while keeping inline-code
/// pill backgrounds intact.
pub fn draw_spans_with_bg(
    canvas: &mut Canvas<'_>,
    x: u16,
    y: u16,
    width: u16,
    left: usize,
    spans: &[Span],
    default_bg: Rgb,
    row_bg: Rgb,
) {
    draw_spans_with_highlights(canvas, x, y, width, left, spans, default_bg, row_bg, &[], row_bg);
}

/// Draw `spans` on `row_bg`, painting any cell whose display column falls inside
/// `highlights` with `highlight_bg`.
#[allow(clippy::too_many_arguments)]
pub fn draw_spans_with_highlights(
    canvas: &mut Canvas<'_>,
    x: u16,
    y: u16,
    width: u16,
    left: usize,
    spans: &[Span],
    default_bg: Rgb,
    row_bg: Rgb,
    highlights: &[std::ops::Range<usize>],
    highlight_bg: Rgb,
) {
    let right = left + width as usize;
    let mut col = 0usize;
    for span in spans {
        let base_style = if span.style.bg == Some(default_bg) && row_bg != default_bg {
            let mut s = span.style;
            s.bg = Some(row_bg);
            s
        } else {
            span.style
        };
        for ch in span.text.chars() {
            if col >= right {
                return;
            }
            let mut buf = [0u8; 4];
            let s: &str = ch.encode_utf8(&mut buf);
            let cells = if ch == '\t' { 4 - (col % 4) } else { ui::width(s).max(1) };
            for c in 0..cells {
                let cell_col = col + c;
                if cell_col < left || cell_col >= right {
                    continue;
                }
                let highlighted = highlights.iter().any(|r| r.contains(&cell_col));
                let mut style = base_style;
                if highlighted {
                    style.bg = Some(highlight_bg);
                }
                if c == 0 && col >= left && col + cells <= right {
                    let shown = if ch == '\t' { " " } else { s };
                    canvas.put(x + (cell_col - left) as u16, y, shown, style);
                } else {
                    let fill_bg = if highlighted { highlight_bg } else { row_bg };
                    canvas.put(x + (cell_col - left) as u16, y, " ", Style::new().on(fill_bg));
                }
            }
            col += cells;
        }
    }
}

fn is_table_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || is_fence(line) || is_hr(trimmed) || strip_heading(line).is_some() {
        return false;
    }
    if trimmed.starts_with("> ") || trimmed == ">" {
        return false;
    }
    has_unescaped_pipe(trimmed)
}

fn has_unescaped_pipe(s: &str) -> bool {
    let mut chars = s.chars().peekable();
    let mut in_code = false;
    while let Some(ch) = chars.next() {
        if ch == '`' {
            in_code = !in_code;
        } else if !in_code && ch == '\\' {
            let _ = chars.next();
        } else if !in_code && ch == '|' {
            return true;
        }
    }
    false
}

fn split_table_cells(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    if s.ends_with('|') && !ends_with_escaped_pipe(s) {
        s = &s[..s.len() - 1];
    }

    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    let mut in_code = false;
    while let Some(ch) = chars.next() {
        if ch == '`' {
            in_code = !in_code;
            cur.push(ch);
        } else if !in_code && ch == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            cur.push('|');
        } else if !in_code && ch == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn ends_with_escaped_pipe(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.last() != Some(&b'|') {
        return false;
    }
    let backslashes = bytes[..bytes.len() - 1].iter().rev().take_while(|&&b| b == b'\\').count();
    backslashes % 2 == 1
}

fn parse_delimiter_row(line: &str) -> Option<Vec<Align>> {
    if !has_unescaped_pipe(line.trim()) {
        return None;
    }
    let cells = split_table_cells(line);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in &cells {
        let t = cell.trim();
        if t.is_empty() {
            return None;
        }
        let left_colon = t.starts_with(':');
        let right_colon = t.ends_with(':');
        let mid = t.strip_prefix(':').unwrap_or(t);
        let mid = mid.strip_suffix(':').unwrap_or(mid);
        if mid.is_empty() || !mid.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        };
        aligns.push(align);
    }
    Some(aligns)
}

fn char_display_width(ch: char) -> usize {
    let mut buf = [0u8; 4];
    ui::width(ch.encode_utf8(&mut buf)).max(1)
}

fn spans_display_width(spans: &[Span]) -> usize {
    spans.iter().flat_map(|s| s.text.chars()).map(char_display_width).sum()
}

/// Word-wrap styled spans to fit within `max_width` display columns.
fn wrap_spans(spans: &[Span], max_width: usize) -> Vec<Vec<Span>> {
    if max_width == 0 {
        return vec![Vec::new()];
    }
    let total = spans_display_width(spans);
    if total <= max_width {
        return vec![spans.to_vec()];
    }

    // Flatten into (char, style, width) tokens so we can break cleanly at spaces.
    let mut chars: Vec<(char, Style, usize)> = Vec::new();
    for span in spans {
        for ch in span.text.chars() {
            chars.push((ch, span.style, char_display_width(ch)));
        }
    }

    let mut lines: Vec<Vec<Span>> = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        while start < chars.len() && !lines.is_empty() && chars[start].0 == ' ' {
            start += 1;
        }
        if start >= chars.len() {
            break;
        }
        let mut end = start;
        let mut col = 0usize;
        let mut last_space: Option<usize> = None;
        while end < chars.len() {
            let (ch, _, w) = chars[end];
            if col + w > max_width {
                break;
            }
            if ch == ' ' {
                last_space = Some(end);
            }
            col += w;
            end += 1;
        }
        if end == start {
            // Single character wider than max_width: force progress.
            end += 1;
        } else if end < chars.len() {
            if let Some(sp) = last_space {
                if sp > start {
                    end = sp;
                }
            }
        }
        // Trim trailing spaces on wrapped lines.
        let mut slice_end = end;
        while slice_end > start && chars[slice_end - 1].0 == ' ' {
            slice_end -= 1;
        }
        lines.push(coalesce_styled_chars(&chars[start..slice_end]));
        start = end;
    }
    if lines.is_empty() {
        lines.push(Vec::new());
    }
    lines
}

fn coalesce_styled_chars(chars: &[(char, Style, usize)]) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for &(ch, style, _) in chars {
        if let Some(last) = out.last_mut() {
            if last.style == style {
                last.text.push(ch);
                continue;
            }
        }
        out.push(Span { text: ch.to_string(), style });
    }
    out
}

fn truncate_spans_with_ellipsis(spans: &[Span], max_width: usize, ellipsis_style: Style) -> Vec<Span> {
    if max_width == 0 {
        return Vec::new();
    }
    let limit = max_width.saturating_sub(1);
    let mut out: Vec<Span> = Vec::new();
    let mut col = 0usize;
    for span in spans {
        let mut buf = String::new();
        for ch in span.text.chars() {
            let w = char_display_width(ch);
            if col + w > limit {
                if !buf.is_empty() {
                    out.push(Span { text: buf, style: span.style });
                }
                out.push(Span { text: "…".to_string(), style: ellipsis_style });
                return out;
            }
            buf.push(ch);
            col += w;
        }
        if !buf.is_empty() {
            out.push(Span { text: buf, style: span.style });
        }
    }
    out.push(Span { text: "…".to_string(), style: ellipsis_style });
    out
}

pub fn is_hr(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let first = trimmed.as_bytes()[0];
    if !matches!(first, b'-' | b'*' | b'_') {
        return false;
    }
    let count = trimmed.bytes().filter(|&b| b == first).count();
    count >= 3 && trimmed.bytes().all(|b| b == first || b == b' ')
}

fn strip_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if let Some(after) = rest.strip_prefix(' ') {
            return Some((hashes, after));
        }
    }
    None
}

fn strip_list_marker<'a>(s: &'a str, leading_ws: usize, theme: &Theme) -> Option<(&'static str, Rgb, &'a str)> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = s.strip_prefix(marker) {
            if let Some(task) = rest.strip_prefix("[ ] ") {
                return Some(("☐ ", theme.text_muted, task));
            }
            if let Some(task) = rest.strip_prefix("[x] ").or_else(|| rest.strip_prefix("[X] ")) {
                return Some(("☑ ", theme.created, task));
            }
            let bullet = if leading_ws >= 2 { "◦ " } else { "• " };
            return Some((bullet, theme.text_accent, rest));
        }
    }
    None
}

fn strip_ordered_marker(s: &str) -> Option<(&str, &str)> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let rest = &s[digits..];
    if let Some(after) = rest.strip_prefix(". ") {
        return Some((&s[..digits + 1], after));
    }
    None
}

/// Find the closing `delim` starting at `start` in `text`, skipping over inline `` `...` ``
/// code spans so delimiters inside code do not prematurely close emphasis.
fn find_delim_outside_code(text: &str, start: usize, delim: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let dbytes = delim.as_bytes();
    let mut i = start;
    while i + dbytes.len() <= bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let tick_delim = &text[i..i + ticks];
            if let Some(rel_end) = text[i + ticks..].find(tick_delim) {
                i += ticks + rel_end + ticks;
                continue;
            }
        }
        if &bytes[i..i + dbytes.len()] == dbytes {
            return Some(i - start);
        }
        i += 1;
    }
    None
}

/// Parse a Markdown `[label](url)` link starting at byte offset `start` (where `bytes[start] == b'['`).
/// Handles inline backticks inside `label`, nested `[...]` brackets, and balanced `(...)` in `url`.
fn parse_md_link(text: &str, start: usize) -> Option<(&str, &str, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut i = start + 1;
    let mut bracket_depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let tick_delim = &text[i..i + ticks];
            if let Some(rel_end) = text[i + ticks..].find(tick_delim) {
                i += ticks + rel_end + ticks;
                continue;
            }
        }
        if bytes[i] == b'[' {
            bracket_depth += 1;
        } else if bytes[i] == b']' {
            bracket_depth -= 1;
            if bracket_depth == 0 {
                break;
            }
        }
        i += 1;
    }
    if bracket_depth != 0 {
        return None;
    }
    let label = &text[start + 1..i];
    if label.is_empty() {
        return None;
    }
    let paren_open = i + 1;
    if bytes.get(paren_open) != Some(&b'(') {
        return None;
    }
    let mut j = paren_open + 1;
    let mut paren_depth = 1usize;
    while j < bytes.len() {
        if bytes[j] == b'\\' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        if bytes[j] == b'(' {
            paren_depth += 1;
        } else if bytes[j] == b')' {
            paren_depth -= 1;
            if paren_depth == 0 {
                break;
            }
        }
        j += 1;
    }
    if paren_depth != 0 {
        return None;
    }
    let raw_dest = text[paren_open + 1..j].trim();
    if raw_dest.is_empty() {
        return None;
    }
    // Strip optional title (`url "title"`) and angle brackets (`<url>`).
    let url = if let Some(angled) = raw_dest.strip_prefix('<') {
        angled.split_once('>').map(|(u, _)| u).unwrap_or(raw_dest)
    } else {
        raw_dest.split_whitespace().next().unwrap_or(raw_dest)
    };
    Some((label, url, j + 1))
}

/// Parse inline Markdown (`code`, **bold**, *italic*, ~~strike~~, [label](url)) into `Span`s.
fn parse_inline(text: &str, base: Style, bg: Rgb, theme: &Theme) -> Vec<Span> {
    rich_to_spans(&parse_inline_rich(text, base, bg, theme, None))
}

/// Parse inline Markdown into rich spans preserving nested styles and clickable link targets.
pub fn parse_inline_rich(
    text: &str,
    base: Style,
    bg: Rgb,
    theme: &Theme,
    active_link: Option<&str>,
) -> Vec<RichSpan> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out: Vec<RichSpan> = Vec::new();
    let mut plain = String::new();
    let mut i = 0usize;

    let flush = |plain: &mut String, out: &mut Vec<RichSpan>, style: Style, link: Option<&str>| {
        if !plain.is_empty() {
            out.push(RichSpan {
                text: std::mem::take(plain),
                style,
                link: link.map(str::to_string),
            });
        }
    };

    while i < len {
        // Backslash escape for ASCII punctuation (\*, \[, \`, \\, etc.)
        if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1].is_ascii_punctuation() {
            plain.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        // Inline code: `...` or ``...``
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let delim = &text[i..i + ticks];
            if let Some(rel_end) = text[i + ticks..].find(delim) {
                let code = &text[i + ticks..i + ticks + rel_end];
                if !code.is_empty() {
                    flush(&mut plain, &mut out, base, active_link);
                    let code_bg = theme.elevated_surface.lerp(bg, 0.35);
                    let code_fg = if active_link.is_some() { theme.text_accent } else { theme.ansi[2] };
                    let mut st = Style::colors(code_fg, code_bg);
                    if base.bold {
                        st = st.bold();
                    }
                    if base.underline {
                        st = st.underline();
                    }
                    out.push(RichSpan {
                        text: code.to_string(),
                        style: st,
                        link: active_link.map(str::to_string),
                    });
                    i += ticks + rel_end + ticks;
                    continue;
                }
            }
        }
        // Markdown link: [label](url) — recursively renders nested `code`, **bold**, etc.
        if bytes[i] == b'[' {
            if let Some((label, url, end)) = parse_md_link(text, i) {
                flush(&mut plain, &mut out, base, active_link);
                let mut link_style = Style::colors(theme.text_accent, bg).underline();
                if base.bold {
                    link_style = link_style.bold();
                }
                if base.italic {
                    link_style = link_style.italic();
                }
                out.extend(parse_inline_rich(label, link_style, bg, theme, Some(url)));
                i = end;
                continue;
            }
        }
        // Autolink: <https://...> or <http://...>
        if bytes[i] == b'<' {
            if let Some(rel_gt) = text[i + 1..].find('>') {
                let inside = &text[i + 1..i + 1 + rel_gt];
                if inside.starts_with("https://") || inside.starts_with("http://") {
                    flush(&mut plain, &mut out, base, active_link);
                    let mut st = Style::colors(theme.text_accent, bg).underline();
                    if base.bold {
                        st = st.bold();
                    }
                    out.push(RichSpan {
                        text: inside.to_string(),
                        style: st,
                        link: Some(inside.to_string()),
                    });
                    i += rel_gt + 2;
                    continue;
                }
            }
            // Common inline HTML tags: <code>, <kbd>, <b>, <strong>, <i>, <em>
            if let Some((inner, tag, end)) = parse_inline_html_tag(text, i) {
                flush(&mut plain, &mut out, base, active_link);
                match tag {
                    "code" | "kbd" => {
                        let code_bg = theme.elevated_surface.lerp(bg, 0.35);
                        let code_fg = if active_link.is_some() { theme.text_accent } else { theme.ansi[2] };
                        let mut st = Style::colors(code_fg, code_bg);
                        if base.bold {
                            st = st.bold();
                        }
                        out.push(RichSpan {
                            text: inner.to_string(),
                            style: st,
                            link: active_link.map(str::to_string),
                        });
                    }
                    "b" | "strong" => out.extend(parse_inline_rich(inner, base.bold(), bg, theme, active_link)),
                    "i" | "em" => out.extend(parse_inline_rich(inner, base.italic(), bg, theme, active_link)),
                    _ => {}
                }
                i = end;
                continue;
            }
        }
        // Bold: **...** or __...__
        if i + 1 < len && ((bytes[i] == b'*' && bytes[i + 1] == b'*') || (bytes[i] == b'_' && bytes[i + 1] == b'_')) {
            let delim = &text[i..i + 2];
            if let Some(rel_end) = find_delim_outside_code(text, i + 2, delim) {
                let inner = &text[i + 2..i + 2 + rel_end];
                if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') {
                    flush(&mut plain, &mut out, base, active_link);
                    out.extend(parse_inline_rich(inner, base.bold(), bg, theme, active_link));
                    i += rel_end + 4;
                    continue;
                }
            }
        }
        // Strikethrough: ~~...~~
        if i + 1 < len && bytes[i] == b'~' && bytes[i + 1] == b'~' {
            if let Some(rel_end) = find_delim_outside_code(text, i + 2, "~~") {
                let inner = &text[i + 2..i + 2 + rel_end];
                if !inner.is_empty() {
                    flush(&mut plain, &mut out, base, active_link);
                    let mut st = Style::colors(theme.text_muted, bg);
                    st.strike = true;
                    out.extend(parse_inline_rich(inner, st, bg, theme, active_link));
                    i += rel_end + 4;
                    continue;
                }
            }
        }
        // Italic: *...* (single asterisk, not followed by space)
        if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] != b'*' && bytes[i + 1] != b' ' {
            if let Some(rel_end) = find_delim_outside_code(text, i + 1, "*") {
                let inner = &text[i + 1..i + 1 + rel_end];
                if !inner.is_empty() && !inner.ends_with(' ') {
                    flush(&mut plain, &mut out, base, active_link);
                    out.extend(parse_inline_rich(inner, base.italic(), bg, theme, active_link));
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        // Word-boundary italic: _..._ (avoids matching snake_case identifiers)
        if bytes[i] == b'_'
            && i + 1 < len
            && bytes[i + 1] != b'_'
            && bytes[i + 1] != b' '
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            if let Some(rel_end) = find_delim_outside_code(text, i + 1, "_") {
                let close = i + 1 + rel_end;
                let after_ok = close + 1 >= len || !bytes[close + 1].is_ascii_alphanumeric();
                let inner = &text[i + 1..close];
                if after_ok && !inner.is_empty() && !inner.ends_with(' ') {
                    flush(&mut plain, &mut out, base, active_link);
                    out.extend(parse_inline_rich(inner, base.italic(), bg, theme, active_link));
                    i = close + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        plain.push(ch);
        i += ch.len_utf8();
    }
    flush(&mut plain, &mut out, base, active_link);
    out
}

fn parse_inline_html_tag(text: &str, start: usize) -> Option<(&str, &'static str, usize)> {
    let rest = &text[start..];
    for tag in ["code", "kbd", "strong", "em", "b", "i"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if rest.len() >= open.len() && rest[..open.len()].eq_ignore_ascii_case(&open) {
            let after_open = &rest[open.len()..];
            if let Some(rel_close) = after_open.to_ascii_lowercase().find(&close) {
                let inner = &after_open[..rel_close];
                let end = start + open.len() + rel_close + close.len();
                return Some((inner, tag, end));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_lists_links_and_inline_styles() {
        let theme = Theme::builtin();
        let bg = theme.editor_bg;

        let h1 = render_line("# Hello **world**", bg, &theme, 80, false);
        assert_eq!(h1.iter().map(|s| s.text.as_str()).collect::<String>(), "Hello world");
        assert!(h1[0].style.bold && h1[0].style.underline);

        let bullet = render_line("  - [x] Ship `bakedit` via [docs](https://example.com)", bg, &theme, 80, false);
        let joined: String = bullet.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "  ☑ Ship bakedit via docs");
    }

    fn text_of(spans: &[Span]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn renders_aligned_gfm_table_with_inline_markdown() {
        let theme = Theme::builtin();
        let bg = theme.editor_bg;
        let lines = [
            "| Crate | Count | Status |",
            "| :--- | :---: | ---: |",
            "| `core` | **12** | [ok](https://example.com/very/long/url) |",
            "| `app` | 3 | ready |",
        ];

        let spec = detect_table_at(0, lines.len(), 80, &theme, |i| lines.get(i).map(|s| (*s).to_string()))
            .expect("table detected");
        assert_eq!(spec.start, 0);
        assert_eq!(spec.end, 4);
        assert_eq!(spec.alignments, vec![Align::Left, Align::Center, Align::Right]);
        // Rendered widths: Crate(5)/core(4)/app(3) -> 5; Count(5)/12(2)/3(1) -> 5; Status(6)/ok(2)/ready(5) -> 6.
        assert_eq!(spec.widths, vec![5, 5, 6]);

        let r0 = render_table_row(lines[0], &spec, spec.row_kind(0), 0, 1, bg, &theme);
        let r1 = render_table_row(lines[1], &spec, spec.row_kind(1), 0, 1, bg, &theme);
        let r2 = render_table_row(lines[2], &spec, spec.row_kind(2), 0, 1, bg, &theme);
        let r3 = render_table_row(lines[3], &spec, spec.row_kind(3), 0, 1, bg, &theme);

        assert_eq!(text_of(&r0), "│ Crate │ Count │ Status │");
        assert_eq!(text_of(&r1), "├───────┼───────┼────────┤");
        assert_eq!(text_of(&r2), "│ core  │  12   │     ok │");
        assert_eq!(text_of(&r3), "│ app   │   3   │  ready │");
    }

    #[test]
    fn handles_escaped_and_code_pipes_and_outer_pipeless_rows() {
        let theme = Theme::builtin();
        let bg = theme.editor_bg;
        let lines = [
            "Expr | Meaning",
            "---|---",
            "`a | b` | bitwise \\| or",
        ];

        let spec = detect_table_at(2, lines.len(), 80, &theme, |i| lines.get(i).map(|s| (*s).to_string()))
            .expect("table detected");
        assert_eq!(spec.widths, vec![5, 12]);
        let r2 = render_table_row(lines[2], &spec, spec.row_kind(2), 0, 1, bg, &theme);
        assert_eq!(text_of(&r2), "│ a | b │ bitwise | or │");
    }

    #[test]
    fn does_not_misclassify_horizontal_rule_as_table() {
        let theme = Theme::builtin();
        let lines = ["Heading text", "---", "Paragraph"];
        assert!(detect_table_at(1, lines.len(), 80, &theme, |i| lines.get(i).map(|s| (*s).to_string())).is_none());
    }

    #[test]
    fn shrinks_widest_column_and_wraps_or_truncates_cells() {
        let theme = Theme::builtin();
        let bg = theme.editor_bg;
        let lines = [
            "| Key | Description |",
            "|---|---|",
            "| `a` | alpha beta gamma delta |",
        ];
        // Total chrome for 2 cols = 2 * 3 + 1 = 7. With max_width = 24, avail = 17.
        // Key stays at 3, Description shrinks from 22 to 14.
        let spec = detect_table_at(0, lines.len(), 24, &theme, |i| lines.get(i).map(|s| (*s).to_string()))
            .expect("table detected");
        assert_eq!(spec.widths, vec![3, 14]);

        // Single-row mode (e.g. diff view) truncates with ellipsis.
        let single = render_table_row(lines[2], &spec, TableRowKind::Body, 0, 1, bg, &theme);
        assert_eq!(text_of(&single), "│ a   │ alpha beta ga… │");

        // Multi-row mode (soft-wrapped editor) wraps cleanly inside the column borders.
        let sub0 = render_table_row(lines[2], &spec, TableRowKind::Body, 0, 2, bg, &theme);
        let sub1 = render_table_row(lines[2], &spec, TableRowKind::Body, 1, 2, bg, &theme);
        assert_eq!(text_of(&sub0), "│ a   │ alpha beta     │");
        assert_eq!(text_of(&sub1), "│     │ gamma delta    │");
    }
}
