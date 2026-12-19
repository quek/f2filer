use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use parking_lot::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

const MAX_PREVIEW_SIZE: u32 = 1920;
const CACHE_CAPACITY: usize = 20;
/// Maximum image file size to attempt decoding (200 MB).
const MAX_IMAGE_FILE_SIZE: u64 = 200 * 1024 * 1024;
/// A frame delay of 0 means "as fast as possible"; browsers use ~100ms, so do we.
const DEFAULT_FRAME_DELAY_MS: u32 = 100;
/// How often a waiting player checks whether it was stopped or its frame was shown.
const PLAYER_POLL: Duration = Duration::from_millis(20);

const TEXTURE_OPTIONS: egui::TextureOptions = egui::TextureOptions {
    magnification: egui::TextureFilter::Nearest,
    minification: egui::TextureFilter::Linear,
    wrap_mode: egui::TextureWrapMode::ClampToEdge,
    mipmap_mode: None,
};

struct DecodedFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    delay_ms: u32,
}

impl DecodedFrame {
    fn color_image(&self) -> egui::ColorImage {
        egui::ColorImage::from_rgba_unmultiplied(
            [self.width as usize, self.height as usize],
            &self.rgba,
        )
    }
}

/// What the loader thread hands back: the image, or the first frame of an
/// animation (the rest is decoded while it plays, see `Player`).
struct DecodedImage {
    path: PathBuf,
    frame: DecodedFrame,
    animated: bool,
}

/// Plays an animation on a background thread. Frames are decoded one at a
/// time as they are due, never all at once: a long animation is gigabytes of
/// pixels (531 frames of 960x540 are 1.1 GB) and decoding them all takes
/// seconds (tens of seconds in a debug build) before anything shows.
/// The player hands over one frame at a time and waits until the UI has
/// taken it, so a preview that is not on screen (another tab) costs nothing.
struct Player {
    next: Arc<Mutex<Option<DecodedFrame>>>,
    stop: Arc<AtomicBool>,
    texture: Option<egui::TextureHandle>,
}

impl Player {
    fn start(ctx: &egui::Context, path: &Path) -> Self {
        let next = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_next, thread_stop) = (Arc::clone(&next), Arc::clone(&stop));
        let (ctx, path) = (ctx.clone(), path.to_path_buf());
        thread::spawn(move || play(&ctx, &path, &thread_next, &thread_stop));
        Player { next, stop, texture: None }
    }

    /// The texture of the frame due now, if any frame arrived yet.
    fn texture(&mut self, ctx: &egui::Context) -> Option<&egui::TextureHandle> {
        if let Some(frame) = self.next.lock().take() {
            let image = frame.color_image();
            match &mut self.texture {
                Some(texture) => texture.set(image, TEXTURE_OPTIONS),
                None => self.texture = Some(ctx.load_texture("image_preview_anim", image, TEXTURE_OPTIONS)),
            }
        }
        self.texture.as_ref()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The player thread: decode the animation frame by frame, hand each frame
/// over when it is due, and loop until stopped.
fn play(ctx: &egui::Context, path: &Path, next: &Mutex<Option<DecodedFrame>>, stop: &AtomicBool) {
    let Some((data, ext)) = read_image_file(path) else { return };
    let mut due = Instant::now();
    loop {
        let Some(frames) = animation_frames(ext.as_deref(), &data) else { return };
        let mut played = 0;
        for frame in frames {
            let Ok(frame) = frame else { break };
            let frame = to_decoded_frame(&frame);
            // Wait until the frame is due and the previous one was taken
            loop {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let now = Instant::now();
                if due <= now && next.lock().is_none() {
                    break;
                }
                thread::sleep(due.saturating_duration_since(now).clamp(Duration::from_millis(1), PLAYER_POLL));
            }
            // Behind schedule (slow decode, or nobody was looking): carry on
            // from now instead of rushing through the missed frames
            due = due.max(Instant::now()) + Duration::from_millis(frame.delay_ms.into());
            *next.lock() = Some(frame);
            ctx.request_repaint();
            played += 1;
        }
        // A file that stopped decoding before its first frame would spin
        if played == 0 {
            return;
        }
    }
}

pub struct ImagePreview {
    pub title: String,
    texture: egui::TextureHandle,
    image_size: [f32; 2],
    player: Option<Player>,
}

pub struct ImageCache {
    entries: HashMap<PathBuf, CacheEntry>,
    order: Vec<PathBuf>,
    loading: Arc<Mutex<Option<DecodedImage>>>,
    loading_path: Option<PathBuf>,
    wanted_path: Option<PathBuf>,
    wanted_mtime: Option<std::time::SystemTime>,
}

/// The image, or the first frame of an animation (an animation is played
/// from the file each time it is shown, so only one frame is kept).
struct CacheEntry {
    texture: egui::TextureHandle,
    image_size: [f32; 2],
    animated: bool,
    mtime: Option<std::time::SystemTime>,
}

impl CacheEntry {
    fn preview(&self, ctx: &egui::Context, path: &Path) -> ImagePreview {
        ImagePreview {
            title: path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            texture: self.texture.clone(),
            image_size: self.image_size,
            player: self.animated.then(|| Player::start(ctx, path)),
        }
    }
}

impl ImageCache {
    pub fn new() -> Self {
        ImageCache {
            entries: HashMap::new(),
            order: Vec::new(),
            loading: Arc::new(Mutex::new(None)),
            loading_path: None,
            wanted_path: None,
            wanted_mtime: None,
        }
    }

    pub fn clear_wanted(&mut self) {
        self.wanted_path = None;
    }

    /// Request an image. Returns immediately from cache, or starts background load.
    pub fn get_or_load(&mut self, ctx: &egui::Context, path: &Path, mtime: Option<std::time::SystemTime>) -> Option<ImagePreview> {
        let key = path.to_path_buf();
        self.wanted_path = Some(key.clone());
        self.wanted_mtime = mtime;

        // Invalidate cache entry if mtime changed
        if self.entries.get(&key).is_some_and(|entry| entry.mtime != mtime) {
            self.entries.remove(&key);
            self.order.retain(|p| p != &key);
        }

        // Cache hit
        if let Some(entry) = self.entries.get(&key) {
            let preview = entry.preview(ctx, path);
            self.order.retain(|p| p != &key);
            self.order.push(key);
            return Some(preview);
        }

        // Already loading this path
        if self.loading_path.as_ref() == Some(&key) {
            return None;
        }

        // Start background load
        self.loading_path = Some(key.clone());
        let loading = Arc::clone(&self.loading);
        let path_clone = key;
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let result = decode_image(&path_clone);
            *loading.lock() = result;
            repaint_ctx.request_repaint();
        });

        None
    }

    /// Check if background loading finished. Call each frame.
    /// Only returns the preview if the loaded path matches what is currently wanted.
    pub fn poll_loaded(&mut self, ctx: &egui::Context) -> Option<ImagePreview> {
        let decoded = self.loading.lock().take()?;
        let path = decoded.path;
        let frame = &decoded.frame;
        let texture = ctx.load_texture(
            path.to_string_lossy(),
            frame.color_image(),
            TEXTURE_OPTIONS,
        );
        let entry = CacheEntry {
            texture,
            image_size: [frame.width as f32, frame.height as f32],
            animated: decoded.animated,
            mtime: self.wanted_mtime,
        };

        // Only show it if this is still what the user wants
        let preview = (self.wanted_path.as_ref() == Some(&path)).then(|| entry.preview(ctx, &path));

        // Cache it
        if self.order.len() >= CACHE_CAPACITY {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
        self.entries.insert(path.clone(), entry);
        self.order.push(path);
        self.loading_path = None;

        preview
    }
}

/// Read an image file for decoding, with its lowercased extension. Skips
/// files larger than MAX_IMAGE_FILE_SIZE to avoid excessive memory usage, and
/// anything that is not a regular file (a FIFO would block this thread).
fn read_image_file(path: &Path) -> Option<(Vec<u8>, Option<String>)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_FILE_SIZE {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());
    Some((data, ext))
}

fn decode_image(path: &Path) -> Option<DecodedImage> {
    let (data, ext) = read_image_file(path)?;

    // SVG
    if ext.as_deref() == Some("svg") {
        return decode_svg(path, &data);
    }

    // Animated GIF / WebP: the first frame now, the rest while playing
    if let Some(mut frames) = animation_frames(ext.as_deref(), &data)
        && let (Some(Ok(first)), Some(Ok(_))) = (frames.next(), frames.next())
    {
        return Some(DecodedImage {
            path: path.to_path_buf(),
            frame: to_decoded_frame(&first),
            animated: true,
        });
    }

    // Static image (or single-frame animation)
    let img = image::load_from_memory(&data).ok()?;
    let img = if img.width() > MAX_PREVIEW_SIZE || img.height() > MAX_PREVIEW_SIZE {
        img.thumbnail(MAX_PREVIEW_SIZE, MAX_PREVIEW_SIZE)
    } else {
        img
    };

    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();

    Some(DecodedImage {
        path: path.to_path_buf(),
        frame: DecodedFrame {
            width: w,
            height: h,
            rgba: rgba.into_raw(),
            delay_ms: 0,
        },
        animated: false,
    })
}

fn decode_svg(path: &Path, data: &[u8]) -> Option<DecodedImage> {
    let tree = resvg::usvg::Tree::from_data(data, &resvg::usvg::Options::default()).ok()?;
    let size = tree.size();
    let (orig_w, orig_h) = (size.width(), size.height());

    // Scale to fit within MAX_PREVIEW_SIZE
    let scale = if orig_w > MAX_PREVIEW_SIZE as f32 || orig_h > MAX_PREVIEW_SIZE as f32 {
        (MAX_PREVIEW_SIZE as f32 / orig_w).min(MAX_PREVIEW_SIZE as f32 / orig_h)
    } else {
        1.0
    };

    let w = (orig_w * scale).ceil() as u32;
    let h = (orig_h * scale).ceil() as u32;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)?;
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // tiny-skia outputs premultiplied RGBA; convert to straight RGBA
    let mut rgba = pixmap.take();
    for pixel in rgba.chunks_exact_mut(4) {
        let a = pixel[3] as u16;
        if a > 0 && a < 255 {
            pixel[0] = ((pixel[0] as u16 * 255) / a).min(255) as u8;
            pixel[1] = ((pixel[1] as u16 * 255) / a).min(255) as u8;
            pixel[2] = ((pixel[2] as u16 * 255) / a).min(255) as u8;
        }
    }

    Some(DecodedImage {
        path: path.to_path_buf(),
        frame: DecodedFrame {
            width: w,
            height: h,
            rgba,
            delay_ms: 0,
        },
        animated: false,
    })
}

/// The frames of a GIF or WebP, decoded lazily as the iterator advances.
/// `None` for other formats and for still WebP images.
fn animation_frames<'a>(ext: Option<&str>, data: &'a [u8]) -> Option<image::Frames<'a>> {
    use image::AnimationDecoder;
    use image::codecs::gif::GifDecoder;
    use image::codecs::webp::WebPDecoder;

    match ext? {
        "gif" => Some(GifDecoder::new(Cursor::new(data)).ok()?.into_frames()),
        "webp" => {
            let decoder = WebPDecoder::new(Cursor::new(data)).ok()?;
            // image-webp's read_frame asserts the image is animated
            decoder.has_animation().then(|| decoder.into_frames())
        }
        _ => None,
    }
}

/// A composited animation frame, scaled down to MAX_PREVIEW_SIZE.
fn to_decoded_frame(frame: &image::Frame) -> DecodedFrame {
    let (num, den) = frame.delay().numer_denom_ms();
    let delay_ms = match num.checked_div(den) {
        None | Some(0) => DEFAULT_FRAME_DELAY_MS,
        Some(ms) => ms,
    };

    let buffer = frame.buffer();
    let (w, h) = buffer.dimensions();
    let (width, height, rgba) = if w > MAX_PREVIEW_SIZE || h > MAX_PREVIEW_SIZE {
        let img = image::DynamicImage::ImageRgba8(buffer.clone());
        let buf = img.thumbnail(MAX_PREVIEW_SIZE, MAX_PREVIEW_SIZE).to_rgba8();
        let (rw, rh) = buf.dimensions();
        (rw, rh, buf.into_raw())
    } else {
        (w, h, buffer.as_raw().clone())
    };

    DecodedFrame { width, height, rgba, delay_ms }
}

impl ImagePreview {
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        // An animation shows its first frame until the player has one
        let texture = self
            .player
            .as_mut()
            .and_then(|p| p.texture(ui.ctx()))
            .unwrap_or(&self.texture)
            .id();

        ui.vertical(|ui| {
            ui.strong(&self.title);
            ui.separator();

            egui::ScrollArea::both().show(ui, |ui| {
                let available = ui.available_size();
                let scale_x = available.x / self.image_size[0];
                let scale_y = available.y / self.image_size[1];
                let scale = scale_x.min(scale_y);

                let display_size = egui::vec2(
                    self.image_size[0] * scale,
                    self.image_size[1] * scale,
                );

                ui.image(egui::load::SizedTexture::new(texture, display_size));
            });
        });
    }
}

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "webp", "ico", "svg",
];

pub fn is_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A still lossless WebP of a single colour.
    fn still_webp(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let pixels: Vec<u8> = rgba.repeat((w * h) as usize);
        let mut out = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut out)
            .encode(&pixels, w, h, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    fn chunk(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut c = fourcc.to_vec();
        c.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        c.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

    fn u24(v: u32) -> [u8; 3] {
        let b = v.to_le_bytes();
        [b[0], b[1], b[2]]
    }

    /// The VP8L chunk (header included) of a still WebP.
    fn vp8l_chunk(webp: &[u8]) -> Vec<u8> {
        let mut pos = 12;
        while pos + 8 <= webp.len() {
            let len = u32::from_le_bytes(webp[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let end = pos + 8 + len + len % 2;
            if &webp[pos..pos + 4] == b"VP8L" {
                return webp[pos..end.min(webp.len())].to_vec();
            }
            pos = end;
        }
        panic!("no VP8L chunk");
    }

    /// An animated WebP whose frames are full-canvas single-colour images.
    fn animated_webp(w: u32, h: u32, frames: &[([u8; 4], u32)]) -> Vec<u8> {
        let mut vp8x = vec![0x10 | 0x02, 0, 0, 0]; // alpha + animation
        vp8x.extend_from_slice(&u24(w - 1));
        vp8x.extend_from_slice(&u24(h - 1));
        let mut body = b"WEBP".to_vec();
        body.extend(chunk(b"VP8X", &vp8x));
        body.extend(chunk(b"ANIM", &[0, 0, 0, 0, 0, 0]));
        for &(rgba, duration) in frames {
            let mut anmf = Vec::new();
            anmf.extend_from_slice(&u24(0));
            anmf.extend_from_slice(&u24(0));
            anmf.extend_from_slice(&u24(w - 1));
            anmf.extend_from_slice(&u24(h - 1));
            anmf.extend_from_slice(&u24(duration));
            anmf.push(0);
            anmf.extend(vp8l_chunk(&still_webp(w, h, rgba)));
            body.extend(chunk(b"ANMF", &anmf));
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    /// image-webp blends frames onto the canvas, which may round by one
    fn near(px: &[u8], want: [u8; 4]) -> bool {
        px.iter().zip(want).all(|(&a, b)| a.abs_diff(b) <= 1)
    }

    #[test]
    fn animated_webp_decodes_every_frame() {
        let data = animated_webp(4, 3, &[(RED, 50), (BLUE, 0)]);
        let frames: Vec<_> = animation_frames(Some("webp"), &data)
            .unwrap()
            .map(|f| to_decoded_frame(&f.unwrap()))
            .collect();
        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].width, frames[0].height, frames[0].delay_ms), (4, 3, 50));
        assert!(near(&frames[0].rgba[..4], RED), "{:?}", &frames[0].rgba[..4]);
        assert_eq!(frames[1].delay_ms, DEFAULT_FRAME_DELAY_MS);
        assert!(near(&frames[1].rgba[..4], BLUE), "{:?}", &frames[1].rgba[..4]);
    }

    #[test]
    fn loader_decodes_only_what_it_shows() {
        let dir = tempfile::tempdir().unwrap();
        let anim = dir.path().join("a.WEBP");
        std::fs::write(&anim, animated_webp(4, 3, &[(RED, 50), (BLUE, 50)])).unwrap();
        let decoded = decode_image(&anim).unwrap();
        assert!(decoded.animated);
        assert!(near(&decoded.frame.rgba[..4], RED));

        // read_frame asserts on a still image, so this must not reach into_frames
        let still = dir.path().join("s.webp");
        std::fs::write(&still, still_webp(2, 2, BLUE)).unwrap();
        assert!(animation_frames(Some("webp"), &std::fs::read(&still).unwrap()).is_none());
        let decoded = decode_image(&still).unwrap();
        assert!(!decoded.animated);
        assert_eq!((decoded.frame.width, decoded.frame.height), (2, 2));
    }

    /// The frame the player hands over next, waiting up to a second for it.
    fn next_frame(player: &Player) -> DecodedFrame {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(frame) = player.next.lock().take() {
                return frame;
            }
            assert!(Instant::now() < deadline, "no frame from the player");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn player_hands_over_frames_in_order_and_loops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.webp");
        std::fs::write(&path, animated_webp(4, 3, &[(RED, 20), (BLUE, 20)])).unwrap();
        let player = Player::start(&egui::Context::default(), &path);
        for want in [RED, BLUE, RED, BLUE] {
            let frame = next_frame(&player);
            assert!(near(&frame.rgba[..4], want), "{:?}", &frame.rgba[..4]);
        }

        // Waits for the frame to be taken instead of decoding ahead
        thread::sleep(Duration::from_millis(100));
        let frame = player.next.lock().take().unwrap();
        assert!(near(&frame.rgba[..4], RED));
        assert!(player.next.lock().is_none());

        // Dropping the preview stops the thread: no frame arrives any more
        let next = Arc::clone(&player.next);
        drop(player);
        thread::sleep(Duration::from_millis(100));
        next.lock().take();
        thread::sleep(Duration::from_millis(100));
        assert!(next.lock().is_none());
    }
}
