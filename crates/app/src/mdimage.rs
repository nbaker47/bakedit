//! Markdown images: finding them in the text, reading their pixels, and sizing them for the
//! terminal. Nothing here touches the screen or the editor; `editor/images.rs` holds the
//! state and `editor/render.rs` draws.
//!
//! An image is a line that is nothing but `![alt](src)` (or one `<img src="...">` tag). The
//! source is one of
//!
//! * a `data:` URI, base64 (`data:image/png;base64,...`), which is what pasting into a
//!   Google Doc export or a notes app leaves behind,
//! * a path (relative to the Markdown file, absolute, `file://`, `%20`-escaped), or
//! * a `http(s)` URL, which is never fetched: the line shows its alt text instead.
//!
//! A PNG, JPEG, GIF, WebP, BMP, ICO or TIFF is decoded with the `image` crate; a PDF (by its
//! `%PDF` bytes, not its name) shows its first page, drawn by [`crate::pdf`].

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use bakedit_core::Rgb;
use image::imageops::FilterType;
use image::{GenericImageView, RgbaImage};

use crate::items::image::encode_fast_png;
use crate::pdf::{PdfSource, PAGE_LONG_SIDE};

/// The longest side a PDF's first page is drawn at when it is shown inside Markdown.
const INLINE_PDF_SIDE: u32 = 1800;
/// Images bigger than this many bytes (as files or data URIs) are not read.
const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;

/// Where an image's bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSrc {
    /// The base64 text of a `data:` URI (everything after the first comma).
    Data(Arc<str>),
    /// A file on this machine.
    Path(PathBuf),
    /// A web address; shown as text, never downloaded.
    Remote(String),
    /// A fenced Mermaid diagram rendered to pixels off the UI thread.
    Mermaid { source: Arc<str>, bg: Rgb },
}

/// One image found in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    pub alt: String,
    pub src: ImageSrc,
}

impl ImageRef {
    /// A number that is the same for the same picture: the data, or the path with the file's
    /// size and modification time (so an edited file is read again). Cheap enough to call
    /// once per image per change of the text.
    pub fn key(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        match &self.src {
            ImageSrc::Data(data) => {
                0u8.hash(&mut hasher);
                data.hash(&mut hasher);
            }
            ImageSrc::Path(path) => {
                1u8.hash(&mut hasher);
                path.hash(&mut hasher);
                if let Ok(meta) = std::fs::metadata(path) {
                    meta.len().hash(&mut hasher);
                    meta.modified().ok().hash(&mut hasher);
                }
            }
            ImageSrc::Remote(url) => {
                2u8.hash(&mut hasher);
                url.hash(&mut hasher);
            }
            ImageSrc::Mermaid { source, bg } => {
                3u8.hash(&mut hasher);
                source.hash(&mut hasher);
                (bg.r, bg.g, bg.b).hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// A short name for the placeholder shown while the picture is not (or cannot be) drawn.
    pub fn label(&self) -> String {
        if !self.alt.trim().is_empty() {
            return self.alt.trim().to_string();
        }
        match &self.src {
            ImageSrc::Path(path) => path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            ImageSrc::Remote(url) => url.clone(),
            ImageSrc::Data(_) => "embedded image".to_string(),
            ImageSrc::Mermaid { .. } => "mermaid diagram".to_string(),
        }
    }
}

/// True if `line` could be an image line: cheap, so the editor can skip every other line
/// without parsing it.
pub fn looks_like_image(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("![") || trimmed.starts_with("<img")
}

/// The image `line` is made of, if it is nothing else. `base_dir` is the folder of the
/// Markdown file, which relative paths are taken from (`None`: they are taken as they are).
pub fn parse_line(line: &str, base_dir: Option<&Path>) -> Option<ImageRef> {
    let line = line.trim();
    let (alt, dest) = parse_markdown_image(line).or_else(|| parse_img_tag(line))?;
    let src = classify(&dest, base_dir)?;
    Some(ImageRef { alt, src })
}

/// `![alt](dest "title")` spanning the whole line.
fn parse_markdown_image(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("![")?;
    let close = rest.find("](")?;
    let alt = rest[..close].to_string();
    let inner = rest[close + 2..].strip_suffix(')')?.trim();
    if inner.is_empty() {
        return None;
    }
    // `<dest with spaces>` keeps its spaces; otherwise the destination ends at the first
    // space and anything after it is the title.
    let dest = if let Some(angled) = inner.strip_prefix('<') {
        angled.split_once('>')?.0
    } else if inner.starts_with("data:") {
        inner
    } else {
        inner.split_whitespace().next()?
    };
    Some((alt, dest.to_string()))
}

/// `<img src="dest" alt="alt" ...>` spanning the whole line (either quote style).
fn parse_img_tag(line: &str) -> Option<(String, String)> {
    if !line.starts_with("<img") || !line.ends_with('>') {
        return None;
    }
    let attr = |name: &str| -> Option<String> {
        let needle = format!("{name}=");
        let start = line.find(&needle)? + needle.len();
        let rest = &line[start..];
        let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let inner = &rest[1..];
        Some(inner[..inner.find(quote)?].to_string())
    };
    Some((attr("alt").unwrap_or_default(), attr("src")?))
}

fn classify(dest: &str, base_dir: Option<&Path>) -> Option<ImageSrc> {
    let dest = dest.trim();
    if let Some(rest) = dest.strip_prefix("data:") {
        let (_, data) = rest.split_once(',')?;
        return Some(ImageSrc::Data(Arc::from(data)));
    }
    if dest.starts_with("http://") || dest.starts_with("https://") {
        return Some(ImageSrc::Remote(dest.to_string()));
    }
    let path = dest.strip_prefix("file://").unwrap_or(dest);
    let path = percent_decode(path);
    let path = if let Some(home) = path.strip_prefix("~/") {
        dirs::home_dir()?.join(home)
    } else {
        PathBuf::from(path)
    };
    Some(ImageSrc::Path(match base_dir {
        Some(base) if path.is_relative() => base.join(path),
        _ => path,
    }))
}

/// `%20` and friends turned back into characters; a malformed escape is left as it is.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Read the pixels of `src`. Slow (a big PNG, a PDF page): call it off the UI thread.
/// The error is one line for the placeholder.
pub fn load(src: &ImageSrc) -> Result<RgbaImage, String> {
    let bytes = match src {
        ImageSrc::Data(data) => {
            let compact: String = data.chars().filter(|c| !c.is_whitespace()).collect();
            let engine = base64::engine::general_purpose::STANDARD;
            engine
                .decode(compact.as_bytes())
                .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(compact.trim_end_matches('=').as_bytes()))
                .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(compact.trim_end_matches('=').as_bytes()))
                .map_err(|_| "the embedded image is not valid base64".to_string())?
        }
        ImageSrc::Path(path) => {
            let meta = std::fs::metadata(path).map_err(|_| format!("{} not found", path.display()))?;
            if meta.len() as usize > MAX_IMAGE_BYTES {
                return Err("the image file is too big".to_string());
            }
            std::fs::read(path).map_err(|e| format!("could not read {}: {e}", path.display()))?
        }
        ImageSrc::Remote(_) => return Err("remote images are not downloaded".to_string()),
        ImageSrc::Mermaid { source, bg } => return crate::mermaid::render_image(source, *bg),
    };
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err("the image is too big".to_string());
    }
    if bytes.starts_with(b"%PDF") {
        let source = PdfSource::from_bytes(bytes)?;
        return source.render_page(0, INLINE_PDF_SIDE.min(PAGE_LONG_SIDE));
    }
    let looks_svg = bytes.iter().take(512).copied().collect::<Vec<u8>>();
    if String::from_utf8_lossy(&looks_svg).contains("<svg") {
        return Err("SVG images are not supported".to_string());
    }
    image::load_from_memory(&bytes).map(|img| img.to_rgba8()).map_err(|e| format!("could not decode image: {e}"))
}

/// How big an image is drawn: whole cells, and the pixels that fill them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fit {
    pub cols: u16,
    pub rows: u16,
    /// The picture itself, in pixels, after scaling. Smaller than `cols × cell` by the
    /// rounding up to whole cells.
    pub px_w: u32,
    pub px_h: u32,
}

/// The size to draw a `width × height` picture at: its own size if it fits in `max_cols ×
/// max_rows` cells (a cell is `cell` pixels), scaled down to fit otherwise. Never scaled up,
/// never smaller than one cell.
pub fn fit(width: u32, height: u32, max_cols: u16, max_rows: u16, cell: (f32, f32)) -> Fit {
    let (cw, ch) = (cell.0.max(1.0), cell.1.max(1.0));
    let max_cols = max_cols.max(1);
    let max_rows = max_rows.max(1);
    let (w, h) = (width.max(1) as f32, height.max(1) as f32);
    let scale = 1.0_f32.min(max_cols as f32 * cw / w).min(max_rows as f32 * ch / h);
    let px_w = (w * scale).round().max(1.0);
    let px_h = (h * scale).round().max(1.0);
    Fit {
        cols: ((px_w / cw).ceil() as u16).clamp(1, max_cols),
        rows: ((px_h / ch).ceil() as u16).clamp(1, max_rows),
        px_w: px_w as u32,
        px_h: px_h as u32,
    }
}

/// The picture scaled to `fit` and placed top-left on a transparent canvas of exactly
/// `cols × rows` cells, as PNG bytes for the Kitty graphics protocol. Each cell row is
/// `cell.1` pixels, so a row crop of the image is a whole number of cell rows.
pub fn scaled_png(pixels: &RgbaImage, fit: Fit, cell: (f32, f32)) -> Option<Vec<u8>> {
    let canvas_w = (fit.cols as f32 * cell.0).round().max(1.0) as u32;
    let canvas_h = (fit.rows as f32 * cell.1).round().max(1.0) as u32;
    let target_w = fit.px_w.min(canvas_w).max(1);
    let target_h = fit.px_h.min(canvas_h).max(1);
    let scaled = if pixels.dimensions() == (target_w, target_h) {
        pixels.clone()
    } else {
        image::imageops::resize(pixels, target_w, target_h, FilterType::Lanczos3)
    };
    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, image::Rgba([0, 0, 0, 0]));
    image::imageops::replace(&mut canvas, &scaled, 0, 0);
    encode_fast_png(&canvas)
}

/// The picture as half-block cells for a terminal without graphics: `cols × rows` cells,
/// row-major, each the colour of its upper and lower half (`▀` with the upper as the
/// foreground). Transparent pixels show `bg`.
pub fn half_blocks(pixels: &RgbaImage, fit: Fit, bg: Rgb) -> Vec<(Rgb, Rgb)> {
    let (cols, rows) = (fit.cols as u32, fit.rows as u32);
    // Cells are about twice as tall as wide, so a picture drawn in `cols × 2·rows` samples
    // keeps its shape; scale it into the part of that grid it should cover.
    let grid_w = ((fit.px_w as f32 / fit.px_h.max(1) as f32) * (rows * 2) as f32).round().clamp(1.0, cols as f32) as u32;
    let grid_h = rows * 2;
    let scaled = image::imageops::resize(pixels, grid_w, grid_h, FilterType::Triangle);
    let sample = |x: u32, y: u32| -> Rgb {
        if x >= grid_w {
            return bg;
        }
        let [r, g, b, a] = scaled.get_pixel(x, y).0;
        let alpha = a as f32 / 255.0;
        bg.lerp(Rgb::new(r, g, b), alpha)
    };
    let mut cells = Vec::with_capacity((cols * rows) as usize);
    for row in 0..rows {
        for col in 0..cols {
            cells.push((sample(col, row * 2), sample(col, row * 2 + 1)));
        }
    }
    cells
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_markdown_image_line() {
        let image = parse_line("![A chart](chart.png)", Some(Path::new("/docs"))).unwrap();
        assert_eq!(image.alt, "A chart");
        assert_eq!(image.src, ImageSrc::Path(PathBuf::from("/docs/chart.png")));
    }

    #[test]
    fn ignores_a_line_with_text_around_the_image() {
        assert!(parse_line("see ![a](b.png) here", None).is_none());
        assert!(parse_line("![a](b.png) and more", None).is_none());
        assert!(parse_line("# ![a](b.png)", None).is_none());
        assert!(parse_line("![empty]()", None).is_none());
    }

    #[test]
    fn takes_the_destination_before_a_title_and_decodes_escapes() {
        let image = parse_line("![x](my%20pic.png \"The title\")", Some(Path::new("/d"))).unwrap();
        assert_eq!(image.src, ImageSrc::Path(PathBuf::from("/d/my pic.png")));
        let image = parse_line("![x](<my pic.png>)", Some(Path::new("/d"))).unwrap();
        assert_eq!(image.src, ImageSrc::Path(PathBuf::from("/d/my pic.png")));
        let image = parse_line("![x](/abs/p.png)", Some(Path::new("/d"))).unwrap();
        assert_eq!(image.src, ImageSrc::Path(PathBuf::from("/abs/p.png")));
        let image = parse_line("![x](file:///abs/p.png)", Some(Path::new("/d"))).unwrap();
        assert_eq!(image.src, ImageSrc::Path(PathBuf::from("/abs/p.png")));
    }

    #[test]
    fn parses_data_uris_and_remote_urls() {
        let image = parse_line("![](data:image/png;base64,AAAA)", None).unwrap();
        assert_eq!(image.src, ImageSrc::Data(Arc::from("AAAA")));
        let image = parse_line("![logo](https://example.com/a.png)", None).unwrap();
        assert_eq!(image.src, ImageSrc::Remote("https://example.com/a.png".to_string()));
        assert_eq!(image.label(), "logo");
    }

    #[test]
    fn parses_an_img_tag_line() {
        let image = parse_line("<img src=\"a b.png\" alt='Pic' width=\"200\">", Some(Path::new("/d"))).unwrap();
        assert_eq!(image.alt, "Pic");
        assert_eq!(image.src, ImageSrc::Path(PathBuf::from("/d/a b.png")));
        assert!(parse_line("<img alt=\"no source\">", None).is_none());
    }

    #[test]
    fn loads_a_base64_png_and_reports_bad_data() {
        let mut png = Vec::new();
        let img = RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let loaded = load(&ImageSrc::Data(Arc::from(data.as_str()))).unwrap();
        assert_eq!(loaded.dimensions(), (3, 2));
        assert!(load(&ImageSrc::Data(Arc::from("!!!not base64"))).is_err());
        assert!(load(&ImageSrc::Remote("https://x/y.png".into())).is_err());
        assert!(load(&ImageSrc::Path(PathBuf::from("/definitely/not/here.png"))).is_err());
    }

    #[test]
    fn loads_the_first_page_of_a_pdf() {
        let data = base64::engine::general_purpose::STANDARD.encode(crate::pdf::tests::tiny_pdf());
        let loaded = load(&ImageSrc::Data(Arc::from(data.as_str()))).unwrap();
        assert!(loaded.width() > loaded.height(), "the page is landscape: {:?}", loaded.dimensions());
    }

    #[test]
    fn fit_keeps_small_images_and_shrinks_big_ones_in_whole_cells() {
        let cell = (10.0, 20.0);
        let small = fit(100, 40, 80, 30, cell);
        assert_eq!((small.cols, small.rows, small.px_w, small.px_h), (10, 2, 100, 40));
        let wide = fit(2000, 1000, 80, 30, cell);
        assert_eq!((wide.cols, wide.rows), (80, 20), "{wide:?}");
        let tall = fit(500, 4000, 80, 30, cell);
        assert_eq!(tall.rows, 30);
        assert!(tall.cols <= 80);
        let tiny = fit(1, 1, 80, 30, cell);
        assert_eq!((tiny.cols, tiny.rows), (1, 1));
    }

    #[test]
    fn scaled_png_is_exactly_the_cell_grid() {
        let pixels = RgbaImage::from_pixel(100, 40, image::Rgba([200, 0, 0, 255]));
        let fit = fit(100, 40, 80, 30, (10.0, 20.0));
        let png = scaled_png(&pixels, fit, (10.0, 20.0)).unwrap();
        let decoded = image::load_from_memory(&png).unwrap();
        assert_eq!(decoded.dimensions(), (fit.cols as u32 * 10, fit.rows as u32 * 20));
    }

    #[test]
    fn half_blocks_cover_the_cells_and_show_the_colours() {
        let pixels = RgbaImage::from_pixel(40, 40, image::Rgba([255, 0, 0, 255]));
        let fit = fit(40, 40, 20, 10, (10.0, 20.0));
        let cells = half_blocks(&pixels, fit, Rgb::new(0, 0, 0));
        assert_eq!(cells.len(), fit.cols as usize * fit.rows as usize);
        assert_eq!(cells[0].0, Rgb::new(255, 0, 0));
    }
}
