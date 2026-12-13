//! The label that follows the cursor while files are dragged out on Wayland:
//! the file's name, or how many items, drawn with the UI's own fonts. A
//! Wayland drag shows nothing of its own (the compositor keeps the cursor as
//! it was), so without it a drag that started looks like one that did not.

use std::path::PathBuf;
use std::sync::Arc;

use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont};
use eframe::egui;

use crate::panel::{BASELINE_BELOW_CENTER_EM, truncate_middle_px};

/// Widest label, in logical pixels: longer names are shortened in the middle.
const MAX_TEXT_WIDTH: f32 = 360.0;
const PAD_X: f32 = 8.0;
/// Label height, in em of the text size.
const HEIGHT_EM: f32 = 1.6;
const RADIUS: f32 = 4.0;
const BORDER_WIDTH: f32 = 1.0;
/// The colours of the cursor row in the file list.
const BACKGROUND: [f32; 3] = [50.0, 80.0, 140.0];
const BORDER: [f32; 3] = [80.0, 150.0, 255.0];
const TEXT: [f32; 3] = [220.0, 220.0, 220.0];

/// An image for a `wl_shm` buffer.
pub struct IconImage {
    /// Size in buffer pixels: whole multiples of `scale`.
    pub width: i32,
    pub height: i32,
    /// Buffer pixels per logical pixel (`wl_surface.set_buffer_scale`).
    pub scale: i32,
    /// Premultiplied `argb8888`, little-endian: B, G, R, A for each pixel.
    pub pixels: Vec<u8>,
}

/// The icon for dragging `paths`, in the fonts and text size of the UI.
pub fn for_paths(ctx: &egui::Context, paths: &[PathBuf]) -> Option<IconImage> {
    let fonts: Vec<Arc<egui::FontData>> = ctx.fonts(|f| {
        let defs = f.definitions();
        defs.families
            .get(&egui::FontFamily::Proportional)
            .into_iter()
            .flatten()
            .filter_map(|name| defs.font_data.get(name).cloned())
            .collect()
    });
    let points = ctx.style().text_styles.get(&egui::TextStyle::Body).map_or(16.0, |f| f.size);
    // egui's zoom makes a point more than one logical pixel
    let native = ctx.native_pixels_per_point().unwrap_or(1.0);
    let size = points * ctx.pixels_per_point() / native;
    // A whole buffer scale at or above the screen's: the compositor scales
    // down for a fractional one
    let scale = native.ceil().clamp(1.0, 8.0) as i32;
    render(&label(paths), &fonts, size, scale)
}

fn label(paths: &[PathBuf]) -> String {
    match paths {
        [one] => one
            .file_name()
            .map_or_else(|| one.display().to_string(), |name| name.to_string_lossy().into_owned()),
        many => format!("{} items", many.len()),
    }
}

/// One font of the fallback chain, scaled so that its em is the text size
/// (as egui scales them).
struct LabelFont<'a> {
    font: FontRef<'a>,
    /// Glyph scale for one pixel of em
    unit: f32,
}

impl LabelFont<'_> {
    fn scale(&self, em: f32) -> PxScale {
        PxScale::from(em * self.unit)
    }
}

/// `text` on one line in a rounded box, `size` logical pixels high (em),
/// rendered at `scale` buffer pixels per logical pixel.
fn render(text: &str, fonts: &[Arc<egui::FontData>], size: f32, scale: i32) -> Option<IconImage> {
    let fonts: Vec<LabelFont> = fonts
        .iter()
        .filter_map(|data| {
            let font = FontRef::try_from_slice_and_index(&data.font, data.index).ok()?;
            let unit = font.height_unscaled() / font.units_per_em()?;
            Some(LabelFont { font, unit })
        })
        .collect();
    if fonts.is_empty() || !size.is_finite() || size <= 0.0 {
        return None;
    }
    // Each character from the first font that has it, as egui does
    let glyph = |c: char| -> (&LabelFont, GlyphId) {
        fonts
            .iter()
            .find_map(|f| Some((f, f.font.glyph_id(c))).filter(|(_, id)| id.0 != 0))
            .unwrap_or((&fonts[0], fonts[0].font.glyph_id(c)))
    };
    let advance = |c: char, em: f32| {
        let (f, id) = glyph(c);
        f.font.as_scaled(f.scale(em)).h_advance(id)
    };
    let text = truncate_middle_px(text, MAX_TEXT_WIDTH, |c| advance(c, size));
    let text_width: f32 = text.chars().map(|c| advance(c, size)).sum();

    let s = scale as f32;
    let width_logical = (text_width + 2.0 * PAD_X).ceil();
    let height_logical = (size * HEIGHT_EM).ceil();
    let (w, h) = (width_logical * s, height_logical * s);
    let (width, height) = (w as usize, h as usize);

    // Text coverage, in buffer pixels
    let mut coverage = vec![0.0f32; width * height];
    let em = size * s;
    let baseline = h / 2.0 + em * BASELINE_BELOW_CENTER_EM;
    let mut x = PAD_X * s;
    for c in text.chars() {
        let (f, id) = glyph(c);
        let glyph_scale = f.scale(em);
        let positioned = id.with_scale_and_position(glyph_scale, ab_glyph::point(x, baseline));
        if let Some(outlined) = f.font.outline_glyph(positioned) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, c| {
                let px = bounds.min.x as i64 + i64::from(gx);
                let py = bounds.min.y as i64 + i64::from(gy);
                if (0..width as i64).contains(&px) && (0..height as i64).contains(&py) {
                    let cell = &mut coverage[py as usize * width + px as usize];
                    *cell = (*cell + c).min(1.0);
                }
            });
        }
        x += f.font.as_scaled(glyph_scale).h_advance(id);
    }

    let (radius, border) = (RADIUS * s, BORDER_WIDTH * s);
    let mut pixels = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let outer = rounded_rect_coverage(px, py, w, h, radius);
            let inner = rounded_rect_coverage(px - border, py - border, w - 2.0 * border, h - 2.0 * border, radius - border);
            // Premultiplied "over": the border, the fill inside it, the text on top
            let mut rgba = [0.0f32; 4];
            for (color, alpha) in [(BORDER, outer), (BACKGROUND, inner), (TEXT, coverage[y * width + x])] {
                for i in 0..3 {
                    rgba[i] = color[i] * alpha + rgba[i] * (1.0 - alpha);
                }
                rgba[3] = 255.0 * alpha + rgba[3] * (1.0 - alpha);
            }
            let [r, g, b, a] = rgba.map(|v| v.round().clamp(0.0, 255.0) as u8);
            pixels.extend_from_slice(&[b, g, r, a]);
        }
    }
    Some(IconImage { width: width as i32, height: height as i32, scale, pixels })
}

/// How much of the pixel centred on (`x`, `y`) lies inside the rectangle
/// from the origin to (`w`, `h`) with corners rounded by `r`.
fn rounded_rect_coverage(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let qx = (x - w / 2.0).abs() - (w / 2.0 - r);
    let qy = (y - h / 2.0).abs() - (h / 2.0 - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    let distance = outside + inside - r;
    (0.5 - distance).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_fonts() -> Vec<Arc<egui::FontData>> {
        let defs = egui::FontDefinitions::default();
        defs.families[&egui::FontFamily::Proportional]
            .iter()
            .map(|name| defs.font_data[name].clone())
            .collect()
    }

    fn pixel(image: &IconImage, x: i32, y: i32) -> [u8; 4] {
        let i = ((y * image.width + x) * 4) as usize;
        let [b, g, r, a] = image.pixels[i..i + 4] else { unreachable!() };
        [r, g, b, a]
    }

    #[test]
    fn label_names_one_item_and_counts_several() {
        assert_eq!(label(&[PathBuf::from("/home/u/日本 語.txt")]), "日本 語.txt");
        assert_eq!(label(&[PathBuf::from("/a"), PathBuf::from("/b/c")]), "2 items");
        assert_eq!(label(&[PathBuf::from("/")]), "/");
    }

    #[test]
    fn renders_a_box_with_text_at_the_buffer_scale() {
        let fonts = default_fonts();
        let one = render("a.txt", &fonts, 16.0, 1).unwrap();
        let two = render("a.txt", &fonts, 16.0, 2).unwrap();
        assert_eq!((two.width, two.height), (one.width * 2, one.height * 2));
        assert_eq!(two.pixels.len(), (two.width * two.height * 4) as usize);
        assert_eq!(one.height, 26); // 1.6 em

        // Inside: the fill, opaque; the rounded corner: transparent
        assert_eq!(pixel(&one, one.width - 4, one.height / 2), [50, 80, 140, 255]);
        assert_eq!(pixel(&one, 0, 0)[3], 0);
        // The text is there, lighter than the fill
        let lit = (0..one.height)
            .flat_map(|y| (0..one.width).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel(&one, x, y)[0] > 150)
            .count();
        assert!(lit > 20, "{lit} text pixels");
    }

    #[test]
    fn long_names_are_shortened_to_the_maximum_width() {
        let fonts = default_fonts();
        let image = render(&"long name ".repeat(40), &fonts, 16.0, 1).unwrap();
        assert!(image.width as f32 <= MAX_TEXT_WIDTH + 2.0 * PAD_X + 1.0, "{}", image.width);
    }

    #[test]
    fn no_usable_font_means_no_icon() {
        let broken = Arc::new(egui::FontData::from_static(b"not a font"));
        assert!(render("a", &[broken], 16.0, 1).is_none());
        assert!(render("a", &default_fonts(), 0.0, 1).is_none());
    }
}
