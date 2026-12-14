//! Drawing the editor: breadcrumbs, the find bar, the gutter, the text rows, the minimap
//! and the scrollbar. Only the rows on screen are looked at.

use std::cell::RefCell;
use std::ops::Range;

use bakedit_core::{Rgb, Theme};
use bakedit_git::LineHunkKind;
use bakedit_syntax::{CaptureId, StyleCache, SyntaxResult};
use bakedit_text::Editor;
use ratatui::layout::Rect;

use super::images::{self, BlockShown, Placement};
use super::layout::{Geometry, Scroll, ShownRow};
use super::shift::ShiftLog;
use super::EditorItem;
use crate::minimap::{self, MinimapSource};
use crate::paint::{self, GutterInfo, PaintOptions, Row, ScrollMarks};
use crate::settings::{MinimapShow, Settings};
use crate::ui::{self, Canvas, Style};
use crate::view::{Cursor, CursorShape, RenderCx};

/// How far below a blank line to look for the indentation its guides follow.
const GUIDE_LOOKAHEAD: usize = 64;
/// The narrowest text area that still gets a minimap.
const MINIMAP_MIN_TEXT: u16 = 50;
/// Scrollbar marks for search matches are thinned to this many.
const MATCH_MARKS: usize = 2000;

fn syntax_style(styles: &mut StyleCache, theme: &Theme, capture: CaptureId) -> Style {
    let mut style = Style::new();
    if let Some(syntax) = styles.style(theme, capture) {
        style.fg = syntax.color;
        style.italic = syntax.italic;
        style.bold = syntax.bold;
    }
    style
}

/// The highlight spans of `line` (`len` bytes) of the current text: the newest ones if they
/// are for this text, the older ones shifted into place otherwise.
fn spans_of(shifts: &ShiftLog, result: &SyntaxResult, line: usize, len: usize) -> Vec<(Range<usize>, CaptureId)> {
    if shifts.is_empty() {
        result.lines.spans_for_line(line).to_vec()
    } else {
        shifts.spans_for_line(line, len, &result.lines)
    }
}

/// What the minimap reads: the text, coloured by the (possibly older) highlights.
struct MapSource<'a> {
    editor: &'a Editor,
    result: Option<&'a SyntaxResult>,
    shifts: &'a ShiftLog,
    styles: RefCell<&'a mut StyleCache>,
    theme: &'a Theme,
    tab: usize,
}

impl MinimapSource for MapSource<'_> {
    fn line_count(&self) -> usize {
        self.editor.buffer().len_lines()
    }

    fn runs(&self, line: usize, out: &mut Vec<(usize, usize, Rgb)>) {
        let text = self.editor.buffer().line_text(line);
        let spans = self.result.map(|result| spans_of(self.shifts, result, line, text.len())).unwrap_or_default();
        let mut styles = self.styles.borrow_mut();
        let mut span = 0;
        let mut col = 0usize;
        let mut run: Option<(usize, Rgb)> = None;
        for (byte, ch) in text.char_indices() {
            while span < spans.len() && spans[span].0.end <= byte {
                span += 1;
            }
            let cells = if ch == '\t' { self.tab - col % self.tab } else { ui::width(ch.encode_utf8(&mut [0; 4])).max(1) };
            if ch.is_whitespace() {
                if let Some((start, color)) = run.take() {
                    out.push((start, col, color));
                }
            } else {
                let color = match spans.get(span) {
                    Some((range, capture)) if range.start <= byte => syntax_style(&mut styles, self.theme, *capture).fg,
                    _ => None,
                }
                .unwrap_or(self.theme.editor_fg);
                match run {
                    Some((_, current)) if current == color => {}
                    Some((start, current)) => {
                        out.push((start, col, current));
                        run = Some((col, color));
                    }
                    None => run = Some((col, color)),
                }
            }
            col += cells;
            if col > 400 {
                break;
            }
        }
        if let Some((start, color)) = run {
            out.push((start, col, color));
        }
    }
}

impl EditorItem {
    /// Whether the minimap is drawn in an editor `width` columns wide.
    pub(super) fn minimap_shown(&self, settings: &Settings, width: u16) -> bool {
        let wanted = match self.minimap_override {
            Some(wanted) => wanted,
            None => match settings.minimap {
                MinimapShow::Always => true,
                MinimapShow::Auto => width >= 100,
                MinimapShow::Never => false,
            },
        };
        wanted && width >= MINIMAP_MIN_TEXT + 12
    }

    /// How many indent guides a line gets: its own indent level, or for a blank line the
    /// level of the code below it.
    fn guide_level(&self, line: usize, tab: usize) -> usize {
        let buffer = self.editor.buffer();
        let line_count = buffer.len_lines();
        let level = |line: usize| self.editor.indent_of_line(line) / tab.max(1);
        if !buffer.line_text(line).trim().is_empty() {
            return level(line);
        }
        (line + 1..line_count.min(line + GUIDE_LOOKAHEAD)).find(|&l| !buffer.line_text(l).trim().is_empty()).map(level).unwrap_or(0)
    }

    /// The indent guide to highlight and the lines it runs over: the block the cursor is in.
    fn active_guide(&self, tab: usize, rows: usize) -> Option<(usize, Range<usize>)> {
        let cursor_line = self.cursor_line();
        let level = self.guide_level(cursor_line, tab);
        let first_visible = self.scroll.line;
        if level == 0 || cursor_line < first_visible || cursor_line >= first_visible + rows {
            return None;
        }
        let mut start = cursor_line;
        while start > first_visible && self.guide_level(start - 1, tab) >= level {
            start -= 1;
        }
        let line_count = self.editor.buffer().len_lines();
        let mut end = cursor_line;
        while end + 1 < line_count && end + 1 < first_visible + rows && self.guide_level(end + 1, tab) >= level {
            end += 1;
        }
        Some((level - 1, start..end + 1))
    }

    fn breadcrumb_text(&self, root: &std::path::Path) -> Option<String> {
        if self.kind != "editor" {
            return None;
        }
        match self.file_path() {
            Some(path) => {
                let shown = path.strip_prefix(root).unwrap_or(path);
                Some(shown.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join(" › "))
            }
            None => Some(self.title.clone()),
        }
    }

    fn draw_breadcrumbs(&self, canvas: &mut Canvas<'_>, rect: Rect, text: &str, now: i64, theme: &Theme) {
        canvas.fill(rect, theme.editor_bg);
        let muted = Style::colors(theme.text_muted, theme.editor_bg);
        let blame_text = if rect.width > 36 {
            self.blame.last_commit().map(|info| super::blame::format_blame_header(info, now))
        } else {
            None
        };
        let mut blame_reserve = 0usize;
        if let Some(ref label) = blame_text {
            let max_blame = (rect.width as usize / 2).min(52);
            let shown = if ui::width(label) > max_blame {
                ui::truncate_end(label, max_blame)
            } else {
                label.clone()
            };
            let w = ui::width(&shown);
            if w > 0 && w + 8 < rect.width as usize {
                let bx = rect.right().saturating_sub(1 + w as u16);
                let style = Style::colors(theme.text_muted, theme.editor_bg).italic();
                canvas.text(bx, rect.y, &shown, style, w as u16);
                blame_reserve = w + 2;
            }
        }
        let room = (rect.width.saturating_sub(2) as usize).saturating_sub(blame_reserve);
        if room == 0 {
            return;
        }
        if ui::width(text) > room {
            canvas.text(rect.x + 1, rect.y, &ui::truncate_start(text, room), muted, room as u16);
            return;
        }
        let max_right = rect.x + 1 + room as u16;
        let mut x = rect.x + 1;
        let parts: Vec<&str> = text.split(" › ").collect();
        for (index, part) in parts.iter().enumerate() {
            let last = index + 1 == parts.len();
            let style = if last { Style::colors(theme.text, theme.editor_bg) } else { muted };
            x += canvas.text(x, rect.y, part, style, max_right.saturating_sub(x));
            if !last {
                x += canvas.text(x, rect.y, " › ", muted, max_right.saturating_sub(x));
            }
        }
    }

    pub(super) fn draw(&mut self, canvas: &mut Canvas<'_>, area: Rect, cx: &RenderCx<'_>) -> Option<Cursor> {
        let theme = cx.theme;
        let settings = cx.settings;
        canvas.fill(area, theme.editor_bg);
        self.geo = Geometry { area, ..Geometry::default() };
        if area.width == 0 || area.height == 0 {
            return None;
        }
        if self.styles_theme != theme.name {
            self.styles = StyleCache::new();
            self.styles_theme = theme.name.clone();
        }
        self.request_highlights(cx.project);
        self.refresh_git_marks(cx.project);
        self.refresh_git_blame(cx.project);
        self.find_refresh_matches(cx.project);
        let now = super::blame::unix_now();
        let syntax = cx.project.syntax(self.doc_id);
        if let Some(result) = &syntax {
            self.shifts.prune(result.version);
        }
        self.shown_highlights = syntax.as_ref().map(|result| result.version);
        let tab = self.tab_size(settings);
        self.sync_engine(settings);

        // ---- layout -----------------------------------------------------------------
        let mut top = area.y;
        let mut left_rows = area.height;
        if let (true, Some(_)) = (settings.breadcrumbs && left_rows > 4, self.breadcrumb_text(cx.root)) {
            self.geo.breadcrumbs = Rect::new(area.x, top, area.width, 1);
            top += 1;
            left_rows -= 1;
        }
        let find_rows = self.find_rows().min(left_rows.saturating_sub(3));
        if find_rows > 0 {
            self.geo.find = Rect::new(area.x, top, area.width, find_rows);
            top += find_rows;
            left_rows -= find_rows;
        }
        let body = Rect::new(area.x, top, area.width, left_rows);
        let line_count = self.editor.buffer().len_lines();
        let numbers = self.numbers_override.unwrap_or(settings.line_numbers);
        let relative = self.relative_override.unwrap_or(settings.relative_line_numbers);
        let gutter_width = paint::gutter_width(line_count, numbers).min(body.width);
        let blame_width: u16 = if self.blame.gutter_enabled && body.width > gutter_width + 24 { 22 } else { 0 };
        let scrollbar = u16::from(body.width > gutter_width + blame_width + 4);
        let free = body.width - gutter_width - blame_width - scrollbar;
        let map_width = if self.minimap_shown(settings, free) { (free / 8).clamp(8, 16) } else { 0 };
        let text_width = free - map_width;
        self.geo.gutter = Rect::new(body.x, body.y, gutter_width + blame_width, body.height);
        self.geo.fold_col = (gutter_width > 0).then_some(body.x + gutter_width - 1);
        self.geo.text = Rect::new(body.x + gutter_width + blame_width, body.y, text_width, body.height);
        self.geo.minimap = Rect::new(body.x + gutter_width + blame_width + text_width, body.y, map_width, body.height);
        self.geo.scrollbar = Rect::new(body.right() - scrollbar, body.y, scrollbar, body.height);
        let rows = body.height as usize;

        let wrap = self.wrap_width(settings, text_width as usize);
        {
            let engine = self.editor.settings_mut();
            engine.wrap_width = wrap;
            engine.page_rows = rows.max(1);
        }
        if wrap.is_some() {
            self.left = 0;
        }
        // Markdown images (nav mode): find the image lines, tell them how much room there is,
        // and keep the engine from wrapping their (possibly megabyte-long) source text, so
        // that an image is one row of motion and `rows_in` says how tall it is on screen.
        let cell = crate::items::image::terminal_cell_pixels();
        let base_dir = self.file_path().and_then(|path| path.parent()).map(|path| path.to_path_buf());
        let renders_markdown = self.renders_markdown();
        self.images.begin_frame();
        self.images.set_layout(text_width, body.height, cell, crate::items::image::kitty_graphics_supported(), theme.editor_bg);
        self.images.refresh(renders_markdown, self.editor.buffer(), base_dir.as_deref());
        self.images.poll();
        self.folds.refresh(self.editor.buffer(), tab);
        self.mdview.refresh(renders_markdown, self.editor.buffer(), text_width, theme);
        // Auto-expand any collapsed fold or `<details>` containing the active find match.
        if let Some(am) = self.active_match() {
            let match_line = self.editor.buffer().char_to_line(am.start);
            self.folds.unfold_containing(match_line);
            if renders_markdown && self.mdview.expand_containing(match_line) {
                self.mdview.refresh(renders_markdown, self.editor.buffer(), text_width, theme);
            }
        }
        let mut unwrapped_lines = self.images.lines();
        unwrapped_lines.extend(self.mdview.managed_lines());
        unwrapped_lines.sort_unstable();
        unwrapped_lines.dedup();
        if self.editor.settings().unwrapped_lines != unwrapped_lines {
            self.editor.settings_mut().unwrapped_lines = unwrapped_lines;
        }
        self.apply_reveal(rows, settings.vertical_scroll_margin as usize);

        // Horizontal scroll: keep the cursor's column in view.
        let cursor_position = self.editor.display_position(self.cursor());
        if wrap.is_none() {
            let margin = (settings.horizontal_scroll_margin as usize).min((text_width as usize).saturating_sub(1) / 2);
            if cursor_position.col < self.left + margin {
                self.left = cursor_position.col.saturating_sub(margin);
            } else if text_width > 0 && cursor_position.col + margin + 1 > self.left + text_width as usize {
                self.left = cursor_position.col + margin + 1 - text_width as usize;
            }
        }

        // ---- what is the same for every row ----------------------------------------
        let cursor_line = self.cursor_line();
        let cursor_anchor = if renders_markdown { self.mdview.anchor_for(cursor_line) } else { cursor_line };
        let primary = self.editor.selections().primary_index();
        let selections: Vec<Range<usize>> = self.editor.selections().iter().filter(|s| !s.is_empty()).map(|s| s.range()).collect();
        let extra_cursors: Vec<usize> =
            self.editor.selections().iter().enumerate().filter(|(index, s)| *index != primary && s.is_empty()).map(|(_, s)| s.head).collect();
        let pair = self.editor.matching_bracket(self.cursor());
        let active_match = self.active_match();
        let active_match_anchor = active_match.as_ref().map(|m| {
            let l = self.editor.buffer().char_to_line(m.start);
            if renders_markdown { self.mdview.anchor_for(l) } else { l }
        });
        let active_guide = if settings.indent_guides { self.active_guide(tab, rows) } else { None };
        let options = PaintOptions {
            tab_size: tab,
            left: self.left,
            show_indent_guides: settings.indent_guides,
            colorize_brackets: settings.colorize_brackets,
            show_whitespace_in_selection: true,
        };

        // ---- rows ---------------------------------------------------------------------
        let render_md = self.language.id == "markdown" && self.modal && !self.insert;
        let mut in_fence = false;
        let mut fence_lang_cur: Option<String> = None;
        let mut fence_open_line: usize = 0;
        if render_md {
            let buffer = self.editor.buffer();
            for l in 0..self.scroll.line.min(line_count) {
                let lt = buffer.line_text(l);
                if crate::markdown::is_fence(&lt) {
                    if in_fence {
                        in_fence = false;
                        fence_lang_cur = None;
                    } else {
                        in_fence = true;
                        fence_open_line = l;
                        fence_lang_cur = crate::markdown::fence_lang(&lt).map(|s| s.to_ascii_lowercase());
                    }
                }
            }
        }
        let mut cached_table: Option<crate::markdown::TableSpec> = None;
        let mut cached_mermaid: Option<(usize, usize, crate::mermaid::RenderedDiagram)> = None;
        let mut shown: Vec<ShownRow> = Vec::with_capacity(rows);
        let mut scroll = self.scroll;
        scroll.row = scroll.row.min(self.rows_in(scroll.line).saturating_sub(1));
        let mut y = body.y;
        let current_line_on = settings.current_line_highlight;
        while y < body.bottom() {
            if scroll.line >= line_count {
                canvas.fill(Rect::new(body.x, y, gutter_width, 1), theme.gutter_bg);
                y += 1;
                continue;
            }
            let line = scroll.line;
            let buffer = self.editor.buffer();
            let text = buffer.line_text(line);
            let fence_line = render_md && crate::markdown::is_fence(&text);
            let was_in_fence = in_fence;
            if fence_line {
                if in_fence {
                    in_fence = false;
                    fence_lang_cur = None;
                } else {
                    in_fence = true;
                    fence_open_line = line;
                    fence_lang_cur = crate::markdown::fence_lang(&text).map(|s| s.to_ascii_lowercase());
                }
            }
            if self.folds.is_hidden(line) || (render_md && (self.mdview.is_hidden(line) || self.images.is_hidden(line))) {
                scroll = Scroll { line: line + 1, row: 0 };
                continue;
            }
            let md_block = if render_md { self.mdview.block(line).cloned() } else { None };
            let md_highlights: Vec<Vec<Range<usize>>> = match (&md_block, self.active_search()) {
                (Some(block), Some(search)) => crate::markdown::find_rendered_matches(&block.rows, search),
                _ => Vec::new(),
            };
            let md_highlight_bg = if active_match_anchor == Some(line) {
                theme.search_match_bg.lerp(theme.text_accent, 0.45)
            } else {
                theme.search_match_bg
            };
            let image_block = if render_md && md_block.is_none() { self.images.block(line) } else { None };
            if image_block.is_some() {
                self.images.ensure(line, cx.project);
            }
            let in_mermaid = render_md
                && image_block.is_none()
                && was_in_fence
                && !fence_line
                && fence_lang_cur.as_deref() == Some("mermaid");
            if in_mermaid {
                let valid = cached_mermaid.as_ref().is_some_and(|(o, c, _)| line > *o && line < *c);
                if !valid {
                    let mut close = line_count;
                    for l in (fence_open_line + 1)..line_count {
                        if crate::markdown::is_fence(&buffer.line_text(l)) {
                            close = l;
                            break;
                        }
                    }
                    let src: Vec<String> = ((fence_open_line + 1)..close).map(|l| buffer.line_text(l).into_owned()).collect();
                    cached_mermaid = crate::mermaid::render(&src, text_width as usize, theme.editor_bg, theme)
                        .map(|diag| (fence_open_line, close, diag));
                }
            } else {
                cached_mermaid = None;
            }
            let use_md = render_md && (!was_in_fence || fence_line);
            if use_md && !fence_line {
                let valid = cached_table.as_ref().is_some_and(|t| line >= t.start && line < t.end);
                if !valid {
                    cached_table = crate::markdown::detect_table_at(line, line_count, text_width as usize, theme, |l| {
                        Some(buffer.line_text(l).into_owned())
                    });
                }
            } else {
                cached_table = None;
            }
            let line_start = buffer.line_to_char(line);
            let line_len = buffer.line_len(line);
            let line_end = line_start + line_len;
            let mut image_first_y: Option<u16> = None;
            let mut image_first_row = 0usize;
            let mut image_rows_shown = 0u16;
            let ranges: Vec<Range<usize>> = if let Some(block) = &image_block {
                // One empty row per screen row the picture takes; the picture is drawn over them.
                vec![0..0; block.rows as usize]
            } else if let Some(block) = &md_block {
                vec![0..0; block.rows.len().max(1)]
            } else if in_mermaid && cached_mermaid.is_some() {
                vec![0..0]
            } else if wrap.is_some() {
                self.editor.line_rows(line)
            } else {
                std::iter::once(0..line_len).collect()
            };

            let spans: Vec<(Range<usize>, Style)> = match &syntax {
                Some(result) => {
                    let styles = &mut self.styles;
                    spans_of(&self.shifts, result, line, text.len()).into_iter().map(|(range, capture)| (range, syntax_style(styles, theme, capture))).collect()
                }
                None => Vec::new(),
            };
            let mut brackets: Vec<(usize, u16)> = Vec::new();
            if let (Some(result), true) = (&syntax, settings.colorize_brackets) {
                let start_byte = buffer.char_to_byte(line_start);
                let end_byte = start_byte + text.len();
                let mut marks: Vec<(usize, u16)> = Vec::new();
                if self.shifts.is_empty() {
                    let first = result.brackets.partition_point(|mark| mark.byte < start_byte);
                    marks.extend(result.brackets[first..].iter().take_while(|mark| mark.byte < end_byte).map(|mark| (mark.byte, mark.depth)));
                } else {
                    self.shifts.brackets_in(start_byte..end_byte, &result.brackets, &mut marks);
                }
                brackets = marks.into_iter().map(|(byte, depth)| (buffer.byte_to_char(byte) - line_start, depth)).collect();
            }
            let first_sel = selections.partition_point(|range| range.end <= line_start);
            let line_selections: Vec<Range<usize>> = selections[first_sel..]
                .iter()
                .take_while(|range| range.start <= line_end)
                .map(|range| range.start.saturating_sub(line_start)..(range.end - line_start).min(line_len + 1))
                .collect();
            let first_cursor = extra_cursors.partition_point(|&pos| pos < line_start);
            let cursors: Vec<usize> = extra_cursors[first_cursor..].iter().take_while(|&&pos| pos <= line_end).map(|pos| pos - line_start).collect();
            let matching: Vec<usize> = pair
                .map(|(open, close)| [open, close].into_iter().filter(|&p| p >= line_start && p < line_end).map(|p| p - line_start).collect())
                .unwrap_or_default();
            let matches: Vec<Range<usize>> =
                self.matches_in(line_start..line_end + 1).iter().map(|m| m.start.saturating_sub(line_start)..(m.end - line_start).min(line_len)).collect();
            let active = active_match.as_ref().filter(|m| m.start >= line_start && m.start <= line_end).map(|m| m.start - line_start..m.end - line_start);
            let guides = if settings.indent_guides { self.guide_level(line, tab) } else { 0 };
            let active_level = active_guide.as_ref().filter(|(_, lines)| lines.contains(&line)).map(|(level, _)| *level);
            let current = (line == cursor_line || line == cursor_anchor) && current_line_on;
            let git = self.git.mark(line, line_count);

            for (row_index, range) in ranges.iter().enumerate().skip(if line == self.scroll.line { scroll.row } else { 0 }) {
                if y >= body.bottom() {
                    break;
                }
                let number = if row_index == 0 {
                    Some(if relative && line != cursor_line { line.abs_diff(cursor_line) } else { line + 1 })
                } else {
                    None
                };
                let fold = if row_index == 0 { self.folds.mark(line) } else { None };
                paint::gutter(canvas, body.x, y, gutter_width, GutterInfo { number, current, git, fold }, numbers, theme);
                if blame_width > 0 {
                    let bx = body.x + gutter_width;
                    let bbg = if current { theme.active_line_bg } else { theme.gutter_bg };
                    canvas.fill(Rect::new(bx, y, blame_width, 1), bbg);
                    if row_index == 0 {
                        let dirty_line = matches!(git, Some(crate::paint::GitMark::Added | crate::paint::GitMark::Modified));
                        let (label, italic) = if dirty_line {
                            ("You · uncommitted".to_string(), true)
                        } else if let Some(info) = self.blame.line(line) {
                            if info.uncommitted {
                                ("You · uncommitted".to_string(), true)
                            } else {
                                let author = super::blame::short_author(&info.author, 11);
                                let age = bakedit_git::format_relative_time(info.timestamp, now);
                                (format!("{author:<11} {age:>6}"), false)
                            }
                        } else {
                            (String::new(), false)
                        };
                        let mut st = Style::colors(if current { theme.text } else { theme.text_muted }, bbg);
                        st.italic = italic;
                        canvas.text_truncated(bx + 1, y, &label, st, blame_width.saturating_sub(3));
                    }
                    let sep_style = Style::colors(theme.border_variant, bbg);
                    canvas.put(bx + blame_width - 1, y, "│", sep_style);
                }
                let row_bg = if current { theme.active_line_bg } else { theme.editor_bg };
                let mermaid_hit = if in_mermaid && row_index == 0 && line_selections.is_empty() && matches.is_empty() {
                    cached_mermaid.as_ref().filter(|(o, c, _)| line > *o && line < *c)
                } else {
                    None
                };
                let table_spec = if use_md && !fence_line {
                    cached_table.as_ref().filter(|t| line >= t.start && line < t.end)
                } else {
                    None
                };
                if let Some(block) = &image_block {
                    canvas.fill(Rect::new(self.geo.text.x, y, text_width, 1), row_bg);
                    images::draw_row(canvas, self.geo.text.x, y, text_width, block, row_index, row_bg, theme);
                    if image_first_y.is_none() {
                        image_first_y = Some(y);
                        image_first_row = row_index;
                    }
                    image_rows_shown += 1;
                } else if let Some((open_l, close_l, diag)) = mermaid_hit {
                    canvas.fill(Rect::new(self.geo.text.x, y, text_width, 1), row_bg);
                    let idx = line - (open_l + 1);
                    if let Some(drow) = diag.lines.get(idx) {
                        crate::mermaid::draw_diagram_row(canvas, self.geo.text.x, y, text_width, self.left, drow);
                    }
                    // If the rendered diagram is taller than the source fence interior, emit
                    // the remaining diagram rows right after the last interior line.
                    if line + 1 == *close_l {
                        let interior_len = close_l.saturating_sub(open_l + 1);
                        for extra in diag.lines.iter().skip(interior_len) {
                            y += 1;
                            if y >= body.bottom() {
                                break;
                            }
                            paint::gutter(canvas, body.x, y, gutter_width, GutterInfo { number: None, current: false, git: None, fold: None }, numbers, theme);
                            if blame_width > 0 {
                                let bx = body.x + gutter_width;
                                canvas.fill(Rect::new(bx, y, blame_width, 1), theme.gutter_bg);
                                canvas.put(bx + blame_width - 1, y, "│", Style::colors(theme.border_variant, theme.gutter_bg));
                            }
                            canvas.fill(Rect::new(self.geo.text.x, y, text_width, 1), theme.editor_bg);
                            crate::mermaid::draw_diagram_row(canvas, self.geo.text.x, y, text_width, self.left, extra);
                        }
                    }
                } else if let Some(spec) = table_spec.filter(|_| line_selections.is_empty() && matches.is_empty()) {
                    canvas.fill(Rect::new(self.geo.text.x, y, text_width, 1), row_bg);
                    let kind = spec.row_kind(line);
                    crate::markdown::draw_table_row(
                        canvas,
                        self.geo.text.x,
                        y,
                        text_width,
                        self.left,
                        &text,
                        spec,
                        kind,
                        row_index,
                        ranges.len(),
                        row_bg,
                        theme,
                    );
                } else if let Some(block) = &md_block {
                    canvas.fill(Rect::new(self.geo.text.x, y, text_width, 1), row_bg);
                    if let Some(drow) = block.rows.get(row_index) {
                        let hl = md_highlights.get(row_index).map(Vec::as_slice).unwrap_or(&[]);
                        crate::markdown::draw_spans_with_highlights(
                            canvas,
                            self.geo.text.x,
                            y,
                            text_width,
                            self.left,
                            &drow.spans,
                            self.mdview.bg(),
                            row_bg,
                            hl,
                            md_highlight_bg,
                        );
                    }
                } else if use_md && row_index == 0 && line_selections.is_empty() && matches.is_empty() {
                    canvas.fill(Rect::new(self.geo.text.x, y, text_width, 1), row_bg);
                    crate::markdown::draw_line(canvas, self.geo.text.x, y, text_width, self.left, &text, row_bg, theme, was_in_fence);
                } else {
                    let mut row = Row::plain(&text);
                    row.segment = range.clone();
                    row.syntax = &spans;
                    row.selections = &line_selections;
                    row.matches = &matches;
                    row.active_match = active.clone();
                    row.cursors = &cursors;
                    row.brackets = &brackets;
                    row.matching_brackets = &matching;
                    row.current_line = current;
                    row.indent_guides = guides;
                    row.active_guide = active_level;
                    paint::row(canvas, self.geo.text.x, y, text_width, &row, &options, theme);
                }
                if row_index == 0 {
                    if let Some(hidden_count) = self.folds.folded_count(line) {
                        let badge = if hidden_count == 1 {
                            " ⋯ 1 line ".to_string()
                        } else {
                            format!(" ⋯ {hidden_count} lines ")
                        };
                        let mut line_cols = 0usize;
                        for ch in text.chars() {
                            if ch == '\t' {
                                line_cols += tab - (line_cols % tab);
                            } else {
                                let mut buf = [0u8; 4];
                                line_cols += ui::width(ch.encode_utf8(&mut buf)).max(1);
                            }
                        }
                        let start_col = line_cols.saturating_sub(self.left) + 1;
                        if start_col + 4 < text_width as usize {
                            let avail = (text_width as usize - start_col) as u16;
                            let pill_bg = theme.elevated_surface.lerp(row_bg, 0.25);
                            let st = Style::colors(theme.text_accent, pill_bg);
                            canvas.text_truncated(self.geo.text.x + start_col as u16, y, &badge, st, avail);
                        }
                    }
                }
                if line == cursor_line && row_index == 0 && settings.inline_blame && blame_width == 0 && line_selections.is_empty() && self.folds.folded_count(line).is_none() {
                    let dirty_line = matches!(git, Some(crate::paint::GitMark::Added | crate::paint::GitMark::Modified));
                    let inline_text = if dirty_line {
                        Some("You, Uncommitted".to_string())
                    } else {
                        self.blame.line(line).map(|info| super::blame::format_blame_inline(info, now))
                    };
                    if let Some(blame_str) = inline_text {
                        let mut line_cols = 0usize;
                        for ch in text.chars() {
                            if ch == '\t' {
                                line_cols += tab - (line_cols % tab);
                            } else {
                                let mut buf = [0u8; 4];
                                line_cols += ui::width(ch.encode_utf8(&mut buf)).max(1);
                            }
                        }
                        let start_col = line_cols.saturating_sub(self.left) + 3;
                        if start_col + 6 < text_width as usize {
                            let avail = (text_width as usize - start_col) as u16;
                            let fg = theme.text_muted.lerp(row_bg, 0.2);
                            let st = Style::colors(fg, row_bg).italic();
                            canvas.text_truncated(self.geo.text.x + start_col as u16, y, &blame_str, st, avail);
                        }
                    }
                }
                shown.push(ShownRow { line, row: row_index });
                y += 1;
            }
            if let (Some(block), Some(first_y)) = (&image_block, image_first_y) {
                if let BlockShown::Kitty(png) = &block.shown {
                    if let Some((key, render)) = self.images.placement_keys(line) {
                        self.images.placements.push(Placement {
                            key,
                            render,
                            line,
                            rect: Rect::new(self.geo.text.x, first_y, block.cols.min(text_width), image_rows_shown),
                            top_rows: image_first_row as u16,
                            rows: block.rows,
                            cols: block.cols,
                            png: png.clone(),
                            cell,
                        });
                    }
                }
            }
            scroll = Scroll { line: line + 1, row: 0 };
        }
        let first_line = shown.first().map_or(0, |row| row.line);
        let last_line = shown.last().map_or(0, |row| row.line);
        self.geo.viewport_lines = (last_line + 1).saturating_sub(first_line).max(1);
        self.geo.rows = shown;

        // ---- minimap, scrollbar --------------------------------------------------------
        if map_width > 0 {
            let source = MapSource {
                editor: &self.editor,
                result: syntax.as_ref(),
                shifts: &self.shifts,
                styles: RefCell::new(&mut self.styles),
                theme,
                tab,
            };
            minimap::render(canvas, self.geo.minimap, &source, self.scroll.line, self.geo.viewport_lines, settings.minimap_max_columns as usize, theme);
        }
        if scrollbar == 1 {
            let mut marks: Vec<(usize, Rgb)> = self
                .git
                .hunks
                .iter()
                .map(|hunk| {
                    let color = match hunk.kind {
                        LineHunkKind::Added => theme.created,
                        LineHunkKind::Modified => theme.modified,
                        LineHunkKind::Deleted => theme.deleted,
                    };
                    (hunk.new_start, color)
                })
                .collect();
            let match_color = theme.search_match_bg.lerp(theme.text_accent, 0.45);
            marks.extend(self.match_lines(MATCH_MARKS).into_iter().map(|line| (line, match_color)));
            let marks = ScrollMarks { marks, cursor_line: Some(cursor_line) };
            // The track's scale is the view's height, so marks stay put while scrolling.
            paint::scrollbar(canvas, self.geo.scrollbar.x, body.y, body.height, line_count, self.scroll.line, body.height as usize, &marks, theme);
        }

        // ---- breadcrumbs and the find bar ---------------------------------------------
        if self.geo.breadcrumbs.height > 0 {
            if let Some(text) = self.breadcrumb_text(cx.root) {
                self.draw_breadcrumbs(canvas, self.geo.breadcrumbs, &text, now, theme);
            }
        }
        let find_cursor = if find_rows > 0 { self.draw_find(canvas, self.geo.find, cx) } else { None };
        if let Some(cursor) = find_cursor {
            return Some(cursor);
        }
        if self.find_focused() {
            return None;
        }

        let index = self.geo.rows.iter().position(|row| row.line == cursor_position.line && row.row == cursor_position.row)?;
        // The cursor of an image line stands at the picture's top-left corner.
        let on_image = render_md && self.images.rows(cursor_position.line).is_some();
        let col = if on_image { 0 } else { cursor_position.col.checked_sub(self.left).filter(|col| *col < text_width as usize)? };
        let shape = if self.modal && !self.insert { CursorShape::Block } else { CursorShape::Bar };
        Some(Cursor { col: self.geo.text.x + col as u16, row: body.y + index as u16, shape })
    }
}
