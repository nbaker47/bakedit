//! Nav-mode Markdown view state: collapsible `<details><summary>` blocks, multi-line
//! paragraph/list-item joining (so hard-wrapped `**[label](url)**` links render as a single
//! GitHub-style block), and clickable link hitboxes per rendered visual row.
//!
//! Only active in nav-mode Markdown (`enabled == true`). In edit mode (`enabled == false`),
//! everything clears so the raw buffer lines are shown untouched.

use std::collections::{BTreeMap, HashMap, HashSet};

use bakedit_core::{Rgb, Theme};
use bakedit_text::Buffer;

use crate::markdown::{self, RenderedMdRow};

/// Files with more lines than this are not scanned for multi-line Markdown layout.
const MAX_SCAN_LINES: usize = 50_000;

/// One `<details>...</details>` section found in the buffer.
#[derive(Debug, Clone)]
pub(super) struct DetailsBlock {
    pub open_line: usize,
    pub summary_line: usize,
    pub close_line: usize,
    pub summary: String,
    pub default_open: bool,
}

/// What a single anchor line renders to in nav-mode Markdown.
#[derive(Debug, Clone)]
pub(super) struct MdBlock {
    pub rows: Vec<RenderedMdRow>,
    pub is_summary: bool,
}

pub(super) struct MdView {
    /// Cache key for the last scan: `(buffer_version, enabled, text_width, bg, toggle_gen)`.
    stamp: Option<(u64, bool, u16, Rgb, u64)>,
    /// Incremented whenever the user toggles a `<details>` block.
    toggle_gen: u64,
    /// `open_line`s toggled away from their `default_open` state.
    toggled: HashSet<usize>,
    /// All `<details>` blocks found in the last scan.
    details: Vec<DetailsBlock>,
    /// Anchor line -> rendered visual rows (with clickable link hitboxes).
    blocks: BTreeMap<usize, MdBlock>,
    /// Hidden lines (collapsed `<details>` bodies, `<details>`/`</details>` tag lines, and
    /// joined continuation lines of multi-line paragraphs/list items) mapped to their anchor.
    hidden: HashMap<usize, usize>,
    /// Default background colour baked into `blocks` spans (for active-line tinting).
    bg: Rgb,
}

impl MdView {
    pub fn new() -> MdView {
        MdView {
            stamp: None,
            toggle_gen: 0,
            toggled: HashSet::new(),
            details: Vec::new(),
            blocks: BTreeMap::new(),
            hidden: HashMap::new(),
            bg: Rgb::new(0, 0, 0),
        }
    }

    /// True if any Markdown block or hidden line is active (so layout uses per-line row counts).
    pub fn any(&self) -> bool {
        !self.blocks.is_empty() || !self.hidden.is_empty()
    }

    /// True if `line` is hidden (inside a collapsed `<details>`, a `<details>`/`</details>`
    /// wrapper line, or a continuation line joined into a preceding flow block).
    pub fn is_hidden(&self, line: usize) -> bool {
        self.hidden.contains_key(&line)
    }

    /// Map a hidden line to its visible anchor line; returns `line` unchanged if not hidden.
    pub fn anchor_for(&self, line: usize) -> usize {
        self.hidden.get(&line).copied().unwrap_or(line)
    }

    /// Screen row count for `line` if managed by `MdView` (`0` for hidden lines, `rows.len()`
    /// for rendered blocks), or `None` for lines handled elsewhere (fences, tables, images).
    pub fn rows(&self, line: usize) -> Option<usize> {
        if self.hidden.contains_key(&line) {
            return Some(0);
        }
        self.blocks.get(&line).map(|b| b.rows.len().max(1))
    }

    /// All lines managed by `MdView` (anchors + hidden lines) so the engine does not soft-wrap
    /// them redundantly.
    pub fn managed_lines(&self) -> impl Iterator<Item = usize> + '_ {
        self.blocks.keys().chain(self.hidden.keys()).copied()
    }

    /// Rendered visual rows for `line`, if managed by `MdView`.
    pub fn block(&self, line: usize) -> Option<&MdBlock> {
        self.blocks.get(&line)
    }

    /// Default editor background the cached spans were built against.
    pub fn bg(&self) -> Rgb {
        self.bg
    }

    /// True if `line` is a `<details>` summary header line.
    pub fn is_summary(&self, line: usize) -> bool {
        self.blocks.get(&line).is_some_and(|b| b.is_summary)
    }

    /// Toggle the `<details>` block whose summary (or opening tag) is on `line`.
    /// Returns `true` if a block was toggled.
    pub fn toggle_at(&mut self, line: usize) -> bool {
        let anchor = self.anchor_for(line);
        let Some(open_line) = self
            .details
            .iter()
            .find(|d| d.summary_line == anchor || d.open_line == anchor)
            .map(|d| d.open_line)
        else {
            return false;
        };
        if !self.toggled.remove(&open_line) {
            self.toggled.insert(open_line);
        }
        self.toggle_gen = self.toggle_gen.wrapping_add(1);
        self.stamp = None;
        true
    }

    /// Ensure the `<details>` block(s) enclosing `target_line` are expanded so jumping to an
    /// `#anchor` heading inside a collapsed `<details>` reveals it.
    pub fn expand_containing(&mut self, target_line: usize) -> bool {
        let mut changed = false;
        for d in &self.details {
            if target_line > d.summary_line && target_line <= d.close_line {
                let expanded = d.default_open ^ self.toggled.contains(&d.open_line);
                if !expanded {
                    if !self.toggled.remove(&d.open_line) {
                        self.toggled.insert(d.open_line);
                    }
                    changed = true;
                }
            }
        }
        if changed {
            self.toggle_gen = self.toggle_gen.wrapping_add(1);
            self.stamp = None;
        }
        changed
    }

    /// Link target at display column `col` on `(line, sub_row)`, if any.
    pub fn link_at(&self, line: usize, sub_row: usize, col: usize) -> Option<&str> {
        let block = self.blocks.get(&line)?;
        let row = block.rows.get(sub_row)?;
        row.links
            .iter()
            .find(|l| col >= l.start_col && col < l.end_col)
            .map(|l| l.target.as_str())
    }

    /// First link target on `line` (used when pressing Enter/Space with the cursor on a link
    /// line without clicking a specific column).
    pub fn first_link_on(&self, line: usize) -> Option<&str> {
        let anchor = self.anchor_for(line);
        let block = self.blocks.get(&anchor)?;
        block.rows.iter().find_map(|r| r.links.first().map(|l| l.target.as_str()))
    }

    /// Re-scan the buffer and rebuild cached blocks when the text, mode, width, theme
    /// background, or `<details>` toggle state changes.
    pub fn refresh(
        &mut self,
        enabled: bool,
        buffer: &Buffer,
        text_width: u16,
        theme: &Theme,
    ) {
        let bg = theme.editor_bg;
        let width = text_width.max(1);
        let stamp = (buffer.version(), enabled, width, bg, self.toggle_gen);
        if self.stamp == Some(stamp) {
            return;
        }
        self.stamp = Some(stamp);
        self.bg = bg;
        self.blocks.clear();
        self.hidden.clear();
        self.details.clear();

        let line_count = buffer.len_lines();
        if !enabled || line_count > MAX_SCAN_LINES {
            return;
        }

        let table_lines = collect_table_lines(buffer, theme, width as usize);

        // 1. Scan `<details>...</details>` blocks (ignoring code fences).
        self.details = scan_details(buffer);

        // 2. Apply `<details>` visibility & summary rows (outer blocks first so collapsed
        //    outer blocks hide inner blocks cleanly).
        for block in &self.details {
            if self.hidden.contains_key(&block.open_line) {
                continue;
            }
            let expanded = block.default_open ^ self.toggled.contains(&block.open_line);
            if block.open_line != block.summary_line {
                self.hidden.insert(block.open_line, block.summary_line);
            }
            let body_lines = block.close_line.saturating_sub(block.summary_line + 1);
            let (rich, indent) = markdown::render_summary_line(&block.summary, expanded, body_lines, bg, theme);
            let rows = markdown::wrap_rich_spans(&rich, width as usize, indent, bg, theme.editor_fg);
            self.blocks.insert(block.summary_line, MdBlock { rows, is_summary: true });
            if !expanded {
                for l in (block.summary_line + 1)..=block.close_line {
                    self.hidden.insert(l, block.summary_line);
                }
            } else {
                // Hide the closing `</details>` tag line itself, like GitHub.
                if block.close_line > block.summary_line {
                    self.hidden.insert(block.close_line, block.summary_line);
                }
            }
        }

        // 3. Scan visible non-fence, non-table, non-image lines and group multi-line
        //    paragraphs / list items / blockquotes / GitHub alerts into cleanly wrapped blocks.
        let mut in_fence = false;
        let mut active_alert: Option<markdown::AlertKind> = None;
        let mut line = 0usize;
        while line < line_count {
            let text = buffer.line_text(line);
            if markdown::is_fence(&text) {
                in_fence = !in_fence;
                active_alert = None;
                line += 1;
                continue;
            }
            if in_fence
                || self.hidden.contains_key(&line)
                || self.blocks.contains_key(&line)
                || table_lines.contains(&line)
                || crate::mdimage::looks_like_image(&text)
            {
                active_alert = None;
                line += 1;
                continue;
            }
            let trimmed = text.trim();
            if trimmed.is_empty() {
                active_alert = None;
                line += 1;
                continue;
            }

            if let Some(inner) = strip_blockquote_prefix(&text) {
                if active_alert.is_none() {
                    if let Some(kind) = markdown::parse_alert_marker(inner) {
                        active_alert = Some(kind);
                        let row = markdown::render_alert_header(kind, bg, theme);
                        self.blocks.insert(line, MdBlock { rows: vec![row], is_summary: false });
                        line += 1;
                        continue;
                    }
                }
                if inner.trim().is_empty() {
                    let rows = markdown::render_blockquote_rows("", active_alert, width as usize, bg, theme);
                    self.blocks.insert(line, MdBlock { rows, is_summary: false });
                    line += 1;
                    continue;
                }
                let mut end = line + 1;
                let inner_trim = inner.trim();
                let joinable = !markdown::is_hr(inner_trim) && !inner_trim.starts_with('#');
                if joinable {
                    while end < line_count {
                        if self.hidden.contains_key(&end)
                            || self.blocks.contains_key(&end)
                            || table_lines.contains(&end)
                        {
                            break;
                        }
                        let next = buffer.line_text(end);
                        let Some(next_inner) = strip_blockquote_prefix(&next) else { break };
                        if next_inner.trim().is_empty()
                            || markdown::is_block_starter(next_inner)
                            || markdown::parse_alert_marker(next_inner).is_some()
                        {
                            break;
                        }
                        end += 1;
                    }
                }
                let joined_inner = if end == line + 1 {
                    inner.to_string()
                } else {
                    let mut buf = inner.to_string();
                    for cont in (line + 1)..end {
                        let ct = buffer.line_text(cont);
                        if let Some(ci) = strip_blockquote_prefix(&ct) {
                            let piece = ci.trim();
                            if !piece.is_empty() {
                                if !buf.ends_with(' ') {
                                    buf.push(' ');
                                }
                                buf.push_str(piece);
                            }
                        }
                        self.hidden.insert(cont, line);
                    }
                    buf
                };
                let rows = markdown::render_blockquote_rows(&joined_inner, active_alert, width as usize, bg, theme);
                self.blocks.insert(line, MdBlock { rows, is_summary: false });
                line = end;
                continue;
            }

            active_alert = None;

            // Can this line have hard-wrapped continuation lines joined onto it?
            let joinable = !markdown::is_hr(trimmed)
                && !trimmed.starts_with('#')
                && !is_details_tag(trimmed);

            let mut end = line + 1;
            if joinable {
                while end < line_count {
                    if self.hidden.contains_key(&end)
                        || self.blocks.contains_key(&end)
                        || table_lines.contains(&end)
                    {
                        break;
                    }
                    let next = buffer.line_text(end);
                    if markdown::is_block_starter(&next) {
                        break;
                    }
                    end += 1;
                }
            }

            let joined = if end == line + 1 {
                text.into_owned()
            } else {
                let mut buf = text.into_owned();
                for cont in (line + 1)..end {
                    let ct = buffer.line_text(cont);
                    let piece = ct.trim();
                    if !piece.is_empty() {
                        if !buf.ends_with(' ') {
                            buf.push(' ');
                        }
                        buf.push_str(piece);
                    }
                    self.hidden.insert(cont, line);
                }
                buf
            };

            let (rich, indent) = markdown::render_rich_line(&joined, bg, theme, width as usize, false);
            let rows = markdown::wrap_rich_spans(&rich, width as usize, indent, bg, theme.editor_fg);
            self.blocks.insert(line, MdBlock { rows, is_summary: false });
            line = end;
        }
    }
}

/// Collect line numbers that belong to GFM pipe tables (outside code fences) so `MdView`
/// leaves them for `markdown::draw_table_row`.
pub(super) fn collect_table_lines(buffer: &Buffer, theme: &Theme, max_width: usize) -> HashSet<usize> {
    let mut out = HashSet::new();
    let line_count = buffer.len_lines();
    if line_count > MAX_SCAN_LINES {
        return out;
    }
    let mut in_fence = false;
    let mut line = 0usize;
    while line < line_count {
        let text = buffer.line_text(line);
        if markdown::is_fence(&text) {
            in_fence = !in_fence;
            line += 1;
            continue;
        }
        if !in_fence && text.contains('|') {
            if let Some(spec) = markdown::detect_table_at(line, line_count, max_width, theme, |l| {
                Some(buffer.line_text(l).into_owned())
            }) {
                for tl in spec.start..spec.end {
                    out.insert(tl);
                }
                line = spec.end;
                continue;
            }
        }
        line += 1;
    }
    out
}

fn strip_blockquote_prefix(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let after = trimmed.strip_prefix('>')?;
    Some(after.strip_prefix(' ').unwrap_or(after))
}

fn is_details_tag(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("<details")
        || lower.starts_with("</details")
        || lower.starts_with("<summary")
        || lower.starts_with("</summary")
}

/// Scan `buffer` (outside code fences) for balanced `<details>...</details>` blocks.
fn scan_details(buffer: &Buffer) -> Vec<DetailsBlock> {
    let line_count = buffer.len_lines();
    let mut in_fence = false;
    // Stack of `(open_line, default_open, summary_line_opt, summary_text_opt)`.
    let mut stack: Vec<(usize, bool, Option<usize>, Option<String>)> = Vec::new();
    let mut blocks: Vec<DetailsBlock> = Vec::new();

    for line in 0..line_count {
        let text = buffer.line_text(line);
        if markdown::is_fence(&text) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let trimmed = text.trim();
        let lower = trimmed.to_ascii_lowercase();

        if lower.starts_with("<details") && (lower.len() == 8 || matches!(lower.as_bytes()[8], b'>' | b' ' | b'\t')) {
            let open_tag_end = lower.find('>').unwrap_or(lower.len());
            let attrs = &lower[8..open_tag_end];
            let default_open = attrs.split_whitespace().any(|tok| tok == "open" || tok.starts_with("open="));
            // Check for inline `<summary>...</summary>` on the same line.
            let inline_summary = extract_summary_on_line(trimmed);
            let summary_line = inline_summary.as_ref().map(|_| line);
            stack.push((line, default_open, summary_line, inline_summary));
            // Handle single-line `<details><summary>...</summary>...</details>` gracefully.
            if lower.contains("</details>") {
                if let Some((open_line, default_open, sline, stext)) = stack.pop() {
                    blocks.push(DetailsBlock {
                        open_line,
                        summary_line: sline.unwrap_or(open_line),
                        close_line: line,
                        summary: stext.unwrap_or_else(|| "Details".to_string()),
                        default_open,
                    });
                }
            }
            continue;
        }

        if let Some(top) = stack.last_mut() {
            if top.3.is_none() && lower.contains("<summary") {
                if let Some(summary) = extract_summary_on_line(trimmed) {
                    top.2 = Some(line);
                    top.3 = Some(summary);
                    continue;
                }
            }
        }

        if lower.starts_with("</details>") || lower.contains("</details>") {
            if let Some((open_line, default_open, sline, stext)) = stack.pop() {
                blocks.push(DetailsBlock {
                    open_line,
                    summary_line: sline.unwrap_or(open_line),
                    close_line: line,
                    summary: stext.unwrap_or_else(|| "Details".to_string()),
                    default_open,
                });
            }
        }
    }

    // Sort outer-first by `open_line`.
    blocks.sort_by_key(|b| b.open_line);
    blocks
}

fn extract_summary_on_line(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let start = lower.find("<summary")?;
    let after_open = start + lower[start..].find('>')? + 1;
    let close = lower[after_open..].find("</summary>")?;
    let inner = line[after_open..after_open + close].trim();
    if inner.is_empty() {
        Some("Details".to_string())
    } else {
        Some(inner.to_string())
    }
}
