//! Markdown images in the editor: which lines are images, their pixels (read and scaled off
//! the UI thread), how many rows each takes, and where the last draw put them.
//!
//! Only nav-mode Markdown shows images (the same rule as tables and diagrams): in edit mode
//! the line is plain text again. An image line counts as one engine row (`unwrapped_lines`)
//! and `rows` screen rows for scrolling; `render.rs` paints the rows and records a
//! [`Placement`] for each image on screen, which the app turns into Kitty graphics.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use bakedit_core::{Rgb, Theme};
use bakedit_text::Buffer;
use image::RgbaImage;
use ratatui::layout::Rect;

use crate::background::Task;
use crate::mdimage::{self, Fit, ImageRef};
use crate::project::Project;
use crate::ui::{Canvas, Style};

/// Files with more lines than this are not scanned for images.
const MAX_SCAN_LINES: usize = 2_000_000;
/// The most rendered sizes kept per image before the old ones are dropped.
const MAX_RENDERS: usize = 4;
/// An image is never taller than this share of the visible rows.
const MAX_ROWS_PERCENT: usize = 85;

/// One image line.
struct ImageLine {
    key: u64,
    image: ImageRef,
}

/// A size an image is rendered at: cells and the cell size in hundredths of a pixel.
type RenderKey = (u16, u16, u32, u32);

/// What a background render produced.
struct Rendered {
    /// PNG of the picture on a cell-exact canvas (Kitty path only).
    png: Option<Arc<Vec<u8>>>,
    /// Half-block cells (fallback path only).
    blocks: Option<Arc<Vec<(Rgb, Rgb)>>>,
}

enum Render {
    Pending(Task<Rendered>),
    Ready(Rendered),
}

enum Decode {
    Loading(Task<Result<Arc<RgbaImage>, String>>),
    Ready(Arc<RgbaImage>),
    Failed(String),
}

struct Entry {
    decode: Decode,
    renders: HashMap<RenderKey, Render>,
}

/// How a line is drawn, as far as the screen is concerned.
pub(super) struct Block {
    pub rows: u16,
    pub cols: u16,
    /// The picture is ready to show at this size.
    pub shown: BlockShown,
    /// What to write on the first row when there is no picture.
    pub note: Option<String>,
}

pub(super) enum BlockShown {
    /// The terminal draws it from a PNG (Kitty graphics): leave the cells blank.
    Kitty(Arc<Vec<u8>>),
    /// Draw these half-block cells.
    Cells(Arc<Vec<(Rgb, Rgb)>>),
    /// Nothing to draw yet or ever: only the note.
    None,
}

/// Where one image was drawn by the last frame.
#[derive(Clone)]
pub struct Placement {
    /// The picture, and the size it is rendered at: what the Kitty image is keyed on.
    pub key: u64,
    pub render: RenderKey,
    /// The buffer line, to tell two copies of one picture apart.
    pub line: usize,
    /// The cells showing it (the part of it on screen).
    pub rect: Rect,
    /// How many of the image's rows are scrolled off above `rect`.
    pub top_rows: u16,
    /// The image's rows in all.
    pub rows: u16,
    pub cols: u16,
    pub png: Arc<Vec<u8>>,
    /// The cell size (pixels) the PNG was drawn for.
    pub cell: (f32, f32),
}

/// An image the terminal should draw over the editor's blank rows (Kitty graphics): the
/// whole picture's PNG and which part of it shows.
#[derive(Clone)]
pub struct MdKittyImage {
    /// Kitty image id: the same for the same picture at the same size.
    pub id: u32,
    /// Kitty placement id: tells two copies of one picture apart.
    pub placement: u32,
    /// The cells to draw in (the part of the picture on screen).
    pub rect: Rect,
    /// The picture, as PNG bytes (shared; compare with `Arc::ptr_eq`).
    pub png: Arc<Vec<u8>>,
    /// Which pixels of the PNG show: the rows scrolled off above are cut away.
    pub crop_y_px: u32,
    pub crop_h_px: u32,
    pub width_px: u32,
}

/// The sizes the last draw laid images out for.
#[derive(Clone, Copy, PartialEq)]
struct Layout {
    text_width: u16,
    view_rows: u16,
    cell: (f32, f32),
}

pub(super) struct MdImages {
    /// The text version, mode, graphics flag and background the lines were found for.
    scanned: Option<(u64, bool, bool, Rgb)>,
    lines: BTreeMap<usize, ImageLine>,
    /// Continuation lines of a Kitty-rendered Mermaid fence, mapped to the anchor line
    /// (`open + 1`) that holds the rendered diagram.
    hidden: HashMap<usize, usize>,
    entries: HashMap<u64, Entry>,
    layout: Layout,
    /// Kitty graphics (a PNG the terminal draws), not half-block cells.
    kitty: bool,
    /// Pretend the terminal has Kitty graphics, for tests (the test terminal has none).
    pub force_kitty: bool,
    bg: Rgb,
    /// What the last draw put on screen.
    pub placements: Vec<Placement>,
}

impl MdImages {
    pub fn new() -> MdImages {
        MdImages {
            scanned: None,
            lines: BTreeMap::new(),
            hidden: HashMap::new(),
            entries: HashMap::new(),
            layout: Layout { text_width: 0, view_rows: 0, cell: (10.0, 20.0) },
            kitty: false,
            force_kitty: false,
            bg: Rgb::new(0, 0, 0),
            placements: Vec::new(),
        }
    }

    /// Whether any image line or hidden diagram continuation line is on show.
    pub fn any(&self) -> bool {
        !self.lines.is_empty() || !self.hidden.is_empty()
    }

    /// True if `line` is a continuation line hidden behind a Kitty-rendered Mermaid diagram.
    pub fn is_hidden(&self, line: usize) -> bool {
        self.hidden.contains_key(&line)
    }

    /// For a hidden Mermaid continuation line, return the anchor line that owns the image;
    /// otherwise return `line` unchanged.
    pub fn anchor_for(&self, line: usize) -> usize {
        self.hidden.get(&line).copied().unwrap_or(line)
    }

    /// The image lines (and hidden diagram lines), in order: lines the engine must not wrap.
    pub fn lines(&self) -> Vec<usize> {
        let mut all: Vec<usize> = self.lines.keys().chain(self.hidden.keys()).copied().collect();
        all.sort_unstable();
        all.dedup();
        all
    }

    /// Look for image lines (and, when Kitty graphics are active, Mermaid fenced blocks)
    /// again if the text, mode, graphics flag or theme background changed. `enabled` is
    /// false in edit mode and outside Markdown: no line is an image then. `base_dir` is the
    /// folder relative paths start from. Call `set_layout` first so `kitty` and `bg` are set.
    pub fn refresh(&mut self, enabled: bool, buffer: &Buffer, base_dir: Option<&Path>) {
        let stamp = (buffer.version(), enabled, self.kitty, self.bg);
        if self.scanned == Some(stamp) {
            return;
        }
        self.scanned = Some(stamp);
        self.lines.clear();
        self.hidden.clear();
        self.placements.clear();
        if !enabled || buffer.len_lines() > MAX_SCAN_LINES {
            return;
        }
        let mut in_fence = false;
        let mut mermaid_open: Option<usize> = None;
        let line_count = buffer.len_lines();
        for line in 0..line_count {
            let text = buffer.line_text(line);
            if crate::markdown::is_fence(&text) {
                if in_fence {
                    if let Some(open) = mermaid_open.take() {
                        self.register_mermaid(buffer, open, line);
                    }
                    in_fence = false;
                } else {
                    in_fence = true;
                    let is_mermaid = crate::markdown::fence_lang(&text)
                        .is_some_and(|l| l.eq_ignore_ascii_case("mermaid"));
                    mermaid_open = if self.kitty && is_mermaid { Some(line) } else { None };
                }
                continue;
            }
            if in_fence || !mdimage::looks_like_image(&text) {
                continue;
            }
            if let Some(image) = mdimage::parse_line(&text, base_dir) {
                self.lines.insert(line, ImageLine { key: image.key(), image });
            }
        }
        if let Some(open) = mermaid_open.take() {
            self.register_mermaid(buffer, open, line_count);
        }
        // Pictures no line shows any more are forgotten.
        let keys: Vec<u64> = self.lines.values().map(|l| l.key).collect();
        self.entries.retain(|key, _| keys.contains(key));
    }

    fn register_mermaid(&mut self, buffer: &Buffer, open: usize, close: usize) {
        if close <= open + 1 {
            return;
        }
        let mut source = String::new();
        for l in (open + 1)..close {
            if l > open + 1 {
                source.push('\n');
            }
            source.push_str(&buffer.line_text(l));
        }
        if source.trim().is_empty() {
            return;
        }
        let anchor = open + 1;
        let image = ImageRef {
            alt: "mermaid".to_string(),
            src: mdimage::ImageSrc::Mermaid { source: Arc::from(source), bg: self.bg },
        };
        self.lines.insert(anchor, ImageLine { key: image.key(), image });
        for h in (anchor + 1)..close {
            self.hidden.insert(h, anchor);
        }
    }

    /// Tell the images how much room there is. Call before asking for rows.
    pub fn set_layout(&mut self, text_width: u16, view_rows: u16, cell: (f32, f32), kitty: bool, bg: Rgb) {
        self.layout = Layout { text_width, view_rows, cell };
        self.kitty = kitty || self.force_kitty;
        self.bg = bg;
    }

    /// How many screen rows `line` takes if it is an image line (or `0` for hidden Mermaid
    /// continuation lines).
    pub fn rows(&self, line: usize) -> Option<usize> {
        if self.hidden.contains_key(&line) {
            return Some(0);
        }
        self.block(line).map(|block| block.rows as usize)
    }

    /// The fit for a decoded picture in the current layout.
    fn fit_for(&self, pixels: &RgbaImage) -> Fit {
        let max_rows = ((self.layout.view_rows as usize * MAX_ROWS_PERCENT / 100).max(4)) as u16;
        mdimage::fit(pixels.width(), pixels.height(), self.layout.text_width.max(1), max_rows, self.layout.cell)
    }

    fn render_key(&self, fit: Fit) -> RenderKey {
        (fit.cols, fit.rows, (self.layout.cell.0 * 100.0).round() as u32, (self.layout.cell.1 * 100.0).round() as u32)
    }

    /// How `line` is drawn, or `None` if it is not an image line.
    pub fn block(&self, line: usize) -> Option<Block> {
        let image_line = self.lines.get(&line)?;
        let note = |text: String| Some(Block { rows: 1, cols: 1, shown: BlockShown::None, note: Some(text) });
        let label = image_line.image.label();
        if let mdimage::ImageSrc::Remote(_) = image_line.image.src {
            return note(format!("[image] {label} (remote images are not downloaded)"));
        }
        let Some(entry) = self.entries.get(&image_line.key) else {
            return note(format!("[image] {label} (loading…)"));
        };
        match &entry.decode {
            Decode::Loading(_) => note(format!("[image] {label} (loading…)")),
            Decode::Failed(error) => note(format!("[image] {label} ({error})")),
            Decode::Ready(pixels) => {
                let fit = self.fit_for(pixels);
                let shown = match entry.renders.get(&self.render_key(fit)) {
                    Some(Render::Ready(rendered)) => match (&rendered.png, &rendered.blocks) {
                        (Some(png), _) if self.kitty => BlockShown::Kitty(png.clone()),
                        (_, Some(blocks)) if !self.kitty => BlockShown::Cells(blocks.clone()),
                        _ => BlockShown::None,
                    },
                    _ => BlockShown::None,
                };
                Some(Block { rows: fit.rows, cols: fit.cols, shown, note: None })
            }
        }
    }

    /// Start whatever the image on `line` still needs: reading it, then drawing it at the
    /// size the layout wants. Call for every image line on screen.
    pub fn ensure(&mut self, line: usize, project: &Project) {
        let Some(image_line) = self.lines.get(&line) else { return };
        let key = image_line.key;
        if let mdimage::ImageSrc::Remote(_) = image_line.image.src {
            return;
        }
        if !self.entries.contains_key(&key) {
            let src = image_line.image.src.clone();
            let task = project.spawn(move || mdimage::load(&src).map(Arc::new));
            self.entries.insert(key, Entry { decode: Decode::Loading(task), renders: HashMap::new() });
            return;
        }
        let pixels = match self.entries.get(&key).map(|e| &e.decode) {
            Some(Decode::Ready(pixels)) => pixels.clone(),
            _ => return,
        };
        let fit = self.fit_for(&pixels);
        let render_key = self.render_key(fit);
        let (kitty, cell, bg) = (self.kitty, self.layout.cell, self.bg);
        let Some(entry) = self.entries.get_mut(&key) else { return };
        if entry.renders.contains_key(&render_key) {
            return;
        }
        if entry.renders.len() >= MAX_RENDERS {
            entry.renders.clear();
        }
        let task = project.spawn(move || {
            if kitty {
                Rendered { png: mdimage::scaled_png(&pixels, fit, cell).map(Arc::new), blocks: None }
            } else {
                Rendered { png: None, blocks: Some(Arc::new(mdimage::half_blocks(&pixels, fit, bg))) }
            }
        });
        entry.renders.insert(render_key, Render::Pending(task));
    }

    /// Collect finished work. True when something finished and the screen should be redrawn.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        for entry in self.entries.values_mut() {
            if let Decode::Loading(task) = &mut entry.decode {
                if let Some(result) = task.poll() {
                    entry.decode = match result {
                        Ok(pixels) => Decode::Ready(pixels),
                        Err(error) => Decode::Failed(error),
                    };
                    changed = true;
                } else if task.is_finished() {
                    entry.decode = Decode::Failed("the image could not be read".to_string());
                    changed = true;
                }
            }
            for render in entry.renders.values_mut() {
                if let Render::Pending(task) = render {
                    if let Some(rendered) = task.poll() {
                        *render = Render::Ready(rendered);
                        changed = true;
                    } else if task.is_finished() {
                        *render = Render::Ready(Rendered { png: None, blocks: None });
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// Forget the placements of the last frame (a new frame is about to record its own).
    pub fn begin_frame(&mut self) {
        self.placements.clear();
    }

    /// The picture key and render key of `line` (for a [`Placement`]).
    pub fn placement_keys(&self, line: usize) -> Option<(u64, RenderKey)> {
        let image_line = self.lines.get(&line)?;
        let entry = self.entries.get(&image_line.key)?;
        let Decode::Ready(pixels) = &entry.decode else { return None };
        Some((image_line.key, self.render_key(self.fit_for(pixels))))
    }
}

/// Paint row `row` of an image block at (`x`, `y`): the note on the first row when there is
/// no picture, the half-block cells when the terminal has no graphics, nothing when the
/// terminal draws the picture itself (the caller has already filled the row with `bg`).
pub(super) fn draw_row(canvas: &mut Canvas<'_>, x: u16, y: u16, width: u16, block: &Block, row: usize, bg: Rgb, theme: &Theme) {
    match &block.shown {
        BlockShown::Kitty(_) => {}
        BlockShown::Cells(cells) => {
            let cols = block.cols as usize;
            for col in 0..cols.min(width as usize) {
                if let Some((top, bottom)) = cells.get(row * cols + col) {
                    canvas.put(x + col as u16, y, "▀", Style::colors(*top, *bottom));
                }
            }
        }
        BlockShown::None => {
            if let (0, Some(note)) = (row, &block.note) {
                canvas.text_truncated(x, y, note, Style::colors(theme.text_muted, bg).italic(), width);
            }
        }
    }
}

impl MdImages {
    /// The images the terminal should draw for the last frame.
    pub fn kitty_images(&self) -> Vec<MdKittyImage> {
        use std::hash::{Hash, Hasher};
        self.placements
            .iter()
            .map(|p| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                (p.key, p.render).hash(&mut hasher);
                // Ids stay clear of 42, which the image tab uses, and of 0, which means none.
                let id = (hasher.finish() % 0x3fff_0000) as u32 + 0x1000;
                let ch = p.cell.1;
                MdKittyImage {
                    id,
                    placement: (p.line % 60_000) as u32 + 1,
                    rect: p.rect,
                    png: p.png.clone(),
                    crop_y_px: (p.top_rows as f32 * ch).round() as u32,
                    crop_h_px: (p.rect.height as f32 * ch).round() as u32,
                    width_px: (p.cols as f32 * p.cell.0).round() as u32,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_default_to_one_row_note_until_loaded() {
        let mut images = MdImages::new();
        images.lines.insert(3, ImageLine { key: 1, image: mdimage::parse_line("![alt](a.png)", None).unwrap() });
        images.set_layout(80, 40, (10.0, 20.0), false, Rgb::new(0, 0, 0));
        assert_eq!(images.rows(3), Some(1));
        assert_eq!(images.rows(4), None);
        let block = images.block(3).unwrap();
        assert!(block.note.unwrap().contains("loading"));
    }
}
