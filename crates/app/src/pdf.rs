//! PDF pages as pictures.
//!
//! A pure-Rust CPU rasterizer (`hayro`) turns one page of a PDF into an [`RgbaImage`], which
//! the image viewer shows like any other picture (Kitty graphics, or half-blocks). Both the
//! PDF viewer tab (`items/image.rs`) and Markdown `![](file.pdf)` images use it.
//!
//! The document is kept as bytes and parsed again for every page: parsing is cheap next to
//! rasterizing, and it keeps [`PdfSource`] `Send + Sync` so a page can be drawn on a
//! background thread (`Project::spawn`) without blocking the UI.

use std::path::Path;
use std::sync::Arc;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{render, PixmapSettings, RenderCache, RenderSettings};
use image::RgbaImage;

/// The longest side, in pixels, a page is rasterized to. Enough that a full page stays
/// sharp on a HiDPI terminal, and below the largest picture the Kitty path will send.
pub const PAGE_LONG_SIDE: u32 = 3000;
/// The biggest scale a page is drawn at, so a tiny page box does not become a huge bitmap.
const MAX_SCALE: f32 = 8.0;
/// Pixmaps are addressed with `u16`, so no side may pass this.
const MAX_SIDE: f32 = 16_000.0;

/// True if `path` has a `.pdf` extension (any case).
pub fn is_pdf(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

/// A PDF file's bytes plus its page count. Cheap to clone and safe to move to a thread.
#[derive(Clone)]
pub struct PdfSource {
    bytes: Arc<Vec<u8>>,
    pages: usize,
}

impl PdfSource {
    /// Parse `bytes` as a PDF. Fails with a one-line message for something that is not a PDF,
    /// is damaged beyond reading, is password protected, or has no pages.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<PdfSource, String> {
        let pdf = Pdf::new(bytes.clone()).map_err(|e| format!("could not read PDF: {e:?}"))?;
        let pages = pdf.pages().len();
        if pages == 0 {
            return Err("the PDF has no pages".to_string());
        }
        Ok(PdfSource { bytes: Arc::new(bytes), pages })
    }

    /// Read and parse the PDF at `path`.
    pub fn open(path: &Path) -> Result<PdfSource, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("could not read {}: {e}", path.display()))?;
        PdfSource::from_bytes(bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// How many pages the document has (at least 1).
    pub fn page_count(&self) -> usize {
        self.pages
    }

    /// Size of the file in bytes.
    pub fn byte_len(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// Rasterize page `index` (0-based, clamped to the last page) on a white background so
    /// that its longest side is `long_side` pixels. A page that cannot be drawn is an error.
    pub fn render_page(&self, index: usize, long_side: u32) -> Result<RgbaImage, String> {
        let pdf = Pdf::new(self.bytes.as_ref().clone()).map_err(|e| format!("could not read PDF: {e:?}"))?;
        let pages = pdf.pages();
        let page = pages.get(index.min(self.pages - 1)).ok_or("the page is missing")?;
        let (width, height) = page.render_dimensions();
        if width <= 0.0 || height <= 0.0 {
            return Err("the page has no size".to_string());
        }
        let scale = (long_side.max(64) as f32 / width.max(height))
            .min(MAX_SCALE)
            .min(MAX_SIDE / width.max(height))
            .max(0.05);
        let cache = RenderCache::new();
        let pixmap = render(
            page,
            &cache,
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE },
        );
        // The background is opaque white, so premultiplied and straight alpha agree.
        RgbaImage::from_raw(pixmap.width() as u32, pixmap.height() as u32, pixmap.data_as_u8_slice().to_vec())
            .ok_or_else(|| "the page bitmap has the wrong size".to_string())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A one-page PDF (200 × 100 pt) with a red rectangle on the left half, built by hand so
    /// the test needs no fixture file. Offsets in the xref table are computed, not guessed.
    pub(crate) fn tiny_pdf() -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R /Resources << >> >>".to_string(),
            {
                let content = "1 0 0 rg 0 0 100 100 re f";
                format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len())
            },
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for offset in &offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
        );
        out
    }

    #[test]
    fn recognises_pdf_extensions() {
        assert!(is_pdf(Path::new("a/b/Paper.PDF")));
        assert!(is_pdf(Path::new("x.pdf")));
        assert!(!is_pdf(Path::new("x.png")));
        assert!(!is_pdf(Path::new("pdf")));
    }

    #[test]
    fn renders_a_page_to_the_asked_size_with_its_content() {
        let source = PdfSource::from_bytes(tiny_pdf()).expect("a valid pdf");
        assert_eq!(source.page_count(), 1);
        let page = source.render_page(0, 400).expect("page renders");
        assert_eq!((page.width(), page.height()), (400, 200));
        let left = page.get_pixel(100, 100).0;
        let right = page.get_pixel(300, 100).0;
        assert!(left[0] > 200 && left[1] < 60 && left[2] < 60, "left half is red: {left:?}");
        assert!(right[0] > 240 && right[1] > 240 && right[2] > 240, "right half is white: {right:?}");
    }

    #[test]
    fn rejects_what_is_not_a_pdf() {
        assert!(PdfSource::from_bytes(b"hello world".to_vec()).is_err());
        assert!(PdfSource::from_bytes(Vec::new()).is_err());
    }
}
