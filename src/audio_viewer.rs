use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use parking_lot::Mutex;
use std::time::{Duration, Instant};

use eframe::egui;
use rodio::Source;

const SILENCE_THRESHOLD: f32 = 0.01;

pub struct AudioPreview {
    pub title: String,
    path: PathBuf,
    waveform: Arc<Mutex<Vec<f32>>>, // populated by background thread
    waveform_ready: bool,
    sample_rate: u32,
    duration_secs: f32,
    silence_skip_secs: f32,
    sink: Option<rodio::Player>,
    _stream: Option<rodio::MixerDeviceSink>,
    playing: bool,
    /// The file being opened to play again (the Play button).
    opening: Option<mpsc::Receiver<PlaybackSource>>,
    play_start: Option<Instant>,
    pause_offset: f32,
}

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_lowercase().as_str(), "wav" | "ogg" | "aif" | "aiff"))
        .unwrap_or(false)
}

fn is_wav(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("wav"))
        .unwrap_or(false)
}

/// Scan audio file header and detect initial silence duration.
/// Returns (silence_secs, sample_rate, channels, duration_secs).
fn scan_header_and_silence(path: &Path) -> Option<(f32, u32, u16, f32)> {
    if is_wav(path) {
        scan_wav_header_and_silence(path)
    } else {
        scan_generic_header_and_silence(path)
    }
}

/// WAV-specific scan using hound (fast header reading).
fn scan_wav_header_and_silence(path: &Path) -> Option<(f32, u32, u16, f32)> {
    let reader = hound::WavReader::open(path).ok()?;
    let spec = reader.spec();
    let sample_rate = spec.sample_rate;
    let channels = spec.channels;
    if sample_rate == 0 || channels == 0 {
        return None;
    }
    let total_samples = reader.duration(); // per channel
    let duration_secs = total_samples as f32 / sample_rate as f32;

    // Scan for first non-silent sample (read at most first 5 seconds)
    let max_scan = (sample_rate as usize * channels as usize * 5).min(total_samples as usize * channels as usize);
    let mut silent_frames = 0u64;

    match spec.sample_format {
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample;
            if bits == 0 || bits > 32 {
                return None;
            }
            let max_val = (1u32 << (bits - 1)) as f32;
            let mut count = 0usize;
            let mut frame_max: f32 = 0.0;
            for sample in reader.into_samples::<i32>() {
                if count >= max_scan {
                    break;
                }
                let s = sample.ok()? as f32 / max_val;
                frame_max = frame_max.max(s.abs());
                count += 1;
                if count % channels as usize == 0 {
                    if frame_max > SILENCE_THRESHOLD {
                        break;
                    }
                    silent_frames += 1;
                    frame_max = 0.0;
                }
            }
        }
        hound::SampleFormat::Float => {
            let mut count = 0usize;
            let mut frame_max: f32 = 0.0;
            for sample in reader.into_samples::<f32>() {
                if count >= max_scan {
                    break;
                }
                let s = sample.ok()?;
                frame_max = frame_max.max(s.abs());
                count += 1;
                if count % channels as usize == 0 {
                    if frame_max > SILENCE_THRESHOLD {
                        break;
                    }
                    silent_frames += 1;
                    frame_max = 0.0;
                }
            }
        }
    }

    let silence_secs = silent_frames as f32 / sample_rate as f32;
    Some((silence_secs, sample_rate, channels, duration_secs))
}

/// Generic scan using rodio::Decoder for OGG/AIFF etc.
/// Only scans first 5 seconds for silence detection (playback waits for this scan).
/// Duration is computed later from waveform data when background loading completes.
fn scan_generic_header_and_silence(path: &Path) -> Option<(f32, u32, u16, f32)> {
    let file = std::fs::File::open(path).ok()?;
    let decoder = rodio::Decoder::new(BufReader::new(file)).ok()?;
    let sample_rate = decoder.sample_rate().get();
    let channels = decoder.channels().get();

    // Only scan first 5 seconds to detect initial silence.
    let max_scan = sample_rate as usize * channels as usize * 5;
    let mut silent_frames = 0u64;
    let mut count = 0usize;
    let mut frame_max: f32 = 0.0;

    for sample in decoder {
        if count >= max_scan {
            break;
        }
        frame_max = frame_max.max(sample.abs());
        count += 1;
        if count % channels as usize == 0 {
            if frame_max > SILENCE_THRESHOLD {
                break;
            }
            silent_frames += 1;
            frame_max = 0.0;
        }
    }

    let silence_secs = silent_frames as f32 / sample_rate as f32;
    // Duration unknown — will be computed from waveform in background thread
    Some((silence_secs, sample_rate, channels, 0.0))
}

/// Load samples for waveform display in background thread.
fn load_waveform_background(
    path: PathBuf,
    waveform: Arc<Mutex<Vec<f32>>>,
    ctx: egui::Context,
) {
    std::thread::spawn(move || {
        if is_wav(&path) {
            load_waveform_wav(&path, &waveform);
        } else {
            load_waveform_generic(&path, &waveform);
        }
        ctx.request_repaint();
    });
}

/// WAV waveform loading using hound.
fn load_waveform_wav(path: &Path, waveform: &Arc<Mutex<Vec<f32>>>) {
    let Ok(reader) = hound::WavReader::open(path) else { return };
    let spec = reader.spec();
    let channels = spec.channels as usize;
    if channels == 0 {
        return;
    }

    let raw_samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample;
            if bits == 0 || bits > 32 {
                return;
            }
            let max_val = (1u32 << (bits - 1)) as f32;
            reader
                .into_samples::<i32>()
                .filter_map(|s| s.ok())
                .map(|s| s as f32 / max_val)
                .collect()
        }
        hound::SampleFormat::Float => reader
            .into_samples::<f32>()
            .filter_map(|s| s.ok())
            .collect(),
    };

    let mono: Vec<f32> = if channels > 1 {
        raw_samples
            .chunks(channels)
            .map(|chunk| chunk.iter().sum::<f32>() / channels as f32)
            .collect()
    } else {
        raw_samples
    };

    *waveform.lock() = mono;
}

/// Generic waveform loading using rodio::Decoder for OGG/AIFF etc.
fn load_waveform_generic(path: &Path, waveform: &Arc<Mutex<Vec<f32>>>) {
    let Ok(file) = std::fs::File::open(path) else { return };
    let Ok(decoder) = rodio::Decoder::new(BufReader::new(file)) else { return };
    let channels = decoder.channels().get() as usize;

    let raw_samples: Vec<f32> = decoder.collect();

    let mono: Vec<f32> = if channels > 1 {
        raw_samples
            .chunks(channels)
            .map(|chunk| chunk.iter().sum::<f32>() / channels as f32)
            .collect()
    } else {
        raw_samples
    };

    *waveform.lock() = mono;
}

/// Open the default audio output, or None if there is no usable device.
pub(crate) fn open_audio_output() -> Option<rodio::MixerDeviceSink> {
    // Tests preview audio and video files: never through the user's sound
    // device (unless an experiment asks for one, see `tests`)
    if cfg!(test) && std::env::var_os("F2FILER_TEST_AUDIO_OUTPUT").is_none() {
        return None;
    }
    let mut sink = rodio::DeviceSinkBuilder::open_default_sink().ok()?;
    // Otherwise every preview change prints "Dropping DeviceSink…" to stderr
    sink.log_on_drop(false);
    Some(sink)
}

/// A file opened for playback, its initial silence already skipped.
type PlaybackSource = rodio::source::SkipDuration<rodio::Decoder<BufReader<std::fs::File>>>;

/// What `probe` reads from an audio file, for `start`.
pub struct AudioProbe {
    silence_secs: f32,
    sample_rate: u32,
    duration_secs: f32,
    /// The file opened for playback.
    source: Option<PlaybackSource>,
}

/// Read the header and the initial silence of `path` (only the beginning of
/// the file), and open it for playback. Blocking file I/O, through a symlink
/// into whatever filesystem it points to: call it off the UI thread.
pub fn probe(path: &Path) -> Option<AudioProbe> {
    let (silence_secs, sample_rate, _channels, duration_secs) =
        scan_header_and_silence(path)?;
    let source = open_for_playback(path, silence_secs);
    Some(AudioProbe { silence_secs, sample_rate, duration_secs, source })
}

/// Open `path` to play from the end of its initial silence. rodio decodes
/// what it skips right away (`skip_duration` reads up to the 5 s scan limit
/// before it returns), so this is blocking file I/O: call it off the UI thread.
fn open_for_playback(path: &Path, silence_secs: f32) -> Option<PlaybackSource> {
    let file = std::fs::File::open(path).ok()?;
    let source = rodio::Decoder::new(BufReader::new(file)).ok()?;
    let skip = if silence_secs > 0.01 {
        Duration::from_secs_f32(silence_secs)
    } else {
        Duration::ZERO
    };
    Some(source.skip_duration(skip))
}

/// Preview `path` from what `probe` read: play it at once (skipping the
/// initial silence) and load the waveform in the background.
pub fn start(path: &Path, probe: AudioProbe, ctx: &egui::Context) -> AudioPreview {
    let title = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    // Initialize audio output stream
    let stream = open_audio_output();

    // Start background waveform loading
    let waveform = Arc::new(Mutex::new(Vec::new()));
    load_waveform_background(path.to_path_buf(), Arc::clone(&waveform), ctx.clone());

    let mut preview = AudioPreview {
        title,
        path: path.to_path_buf(),
        waveform,
        waveform_ready: false,
        sample_rate: probe.sample_rate,
        duration_secs: probe.duration_secs,
        silence_skip_secs: probe.silence_secs,
        sink: None,
        _stream: stream,
        playing: false,
        opening: None,
        play_start: None,
        pause_offset: 0.0,
    };

    if let Some(source) = probe.source {
        preview.play(source);
    }
    preview
}

impl AudioPreview {
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        self.poll_opening();

        // Check if waveform data arrived from background thread
        if !self.waveform_ready {
            let len = self.waveform.lock().len();
            if len > 0 {
                self.waveform_ready = true;
                // Compute exact duration from waveform samples (mono, so len = total frames)
                if self.sample_rate > 0 {
                    self.duration_secs = len as f32 / self.sample_rate as f32;
                }
            }
        }

        ui.vertical(|ui| {
            ui.strong(&self.title);
            let skip_info = if self.silence_skip_secs > 0.01 {
                format!(" (skip {:.2}s silence)", self.silence_skip_secs)
            } else {
                String::new()
            };
            let dur_str = if self.duration_secs > 0.0 {
                format!("{:.1}s", self.duration_secs)
            } else {
                "---".to_string()
            };
            ui.label(format!("{}Hz / {}{}", self.sample_rate, dur_str, skip_info));
            ui.separator();

            // Waveform area
            let available = ui.available_size();
            let waveform_height = (available.y - 50.0).max(60.0);
            let waveform_width = available.x;

            let (rect, _response) = ui.allocate_exact_size(
                egui::vec2(waveform_width, waveform_height),
                egui::Sense::click(),
            );

            self.draw_waveform(ui, rect);

            ui.add_space(8.0);

            // Controls
            ui.horizontal(|ui| {
                let btn_text = if self.playing || self.opening.is_some() { "■ Stop" } else { "▶ Play" };
                if ui.button(btn_text).clicked() {
                    self.toggle_play(ui.ctx());
                }

                let current = self.current_position();
                let total = self.duration_secs;
                ui.label(format!(
                    "{} / {}",
                    format_time(current),
                    format_time(total)
                ));
            });

            // Check if playback finished
            if self.playing {
                if let Some(sink) = &self.sink {
                    if sink.empty() {
                        self.playing = false;
                        self.play_start = None;
                        self.pause_offset = 0.0;
                        self.sink = None;
                    }
                }
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(30));
            }
        });
    }

    fn draw_waveform(&self, ui: &egui::Ui, rect: egui::Rect) {
        let painter = ui.painter_at(rect);

        // Background
        painter.rect_filled(rect, 0.0, egui::Color32::from_rgb(20, 20, 30));

        // Center line
        let center_y = rect.center().y;
        painter.line_segment(
            [
                egui::pos2(rect.left(), center_y),
                egui::pos2(rect.right(), center_y),
            ],
            egui::Stroke::new(0.5_f32, egui::Color32::from_rgb(60, 60, 80)),
        );

        let samples = {
            let lock = self.waveform.lock();
            if lock.is_empty() {
                // Still loading - show message
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Loading waveform...",
                    egui::FontId::monospace(12.0),
                    egui::Color32::GRAY,
                );
                return;
            }
            lock.clone()
        };

        let width = rect.width() as usize;
        if width == 0 {
            return;
        }

        let half_height = rect.height() / 2.0;
        let waveform_color = egui::Color32::from_rgb(80, 200, 120);

        let samples_per_pixel = samples.len() as f32 / width as f32;

        for px in 0..width {
            let start_idx = (px as f32 * samples_per_pixel) as usize;
            let end_idx =
                (((px + 1) as f32 * samples_per_pixel) as usize).min(samples.len());

            if start_idx >= end_idx {
                continue;
            }

            let mut min_val = f32::MAX;
            let mut max_val = f32::MIN;
            for i in start_idx..end_idx {
                let s = samples[i];
                if s < min_val {
                    min_val = s;
                }
                if s > max_val {
                    max_val = s;
                }
            }

            let x = rect.left() + px as f32;
            let y_top = center_y - max_val * half_height;
            let y_bottom = center_y - min_val * half_height;

            painter.line_segment(
                [egui::pos2(x, y_top), egui::pos2(x, y_bottom)],
                egui::Stroke::new(1.0_f32, waveform_color),
            );
        }

        // Silence skip marker
        if self.silence_skip_secs > 0.01 && self.duration_secs > 0.0 {
            let ratio = (self.silence_skip_secs / self.duration_secs).clamp(0.0, 1.0);
            let x = rect.left() + ratio * rect.width();
            painter.line_segment(
                [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(255, 200, 50)),
            );
        }

        // Playback position indicator
        if self.playing || self.pause_offset > 0.0 {
            let pos = self.current_position();
            if self.duration_secs > 0.0 {
                let ratio = (pos / self.duration_secs).clamp(0.0, 1.0);
                let x = rect.left() + ratio * rect.width();
                painter.line_segment(
                    [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                    egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(255, 80, 80)),
                );
            }
        }
    }

    fn toggle_play(&mut self, ctx: &egui::Context) {
        if self.opening.take().is_some() {
            // Stop pressed while the file is still being opened: it will not
            // play once it is
        } else if self.playing {
            if let Some(sink) = &self.sink {
                sink.stop();
            }
            self.pause_offset = self.current_position();
            self.playing = false;
            self.play_start = None;
            self.sink = None;
        } else {
            self.start_playback(ctx);
        }
    }

    /// Play again (the Play button). Opened in the background like the first
    /// time (`probe`): the file's filesystem may have stopped answering since.
    fn start_playback(&mut self, ctx: &egui::Context) {
        if self._stream.is_none() {
            return;
        }
        let (tx, opening) = mpsc::channel();
        let (path, silence_secs, ctx) = (self.path.clone(), self.silence_skip_secs, ctx.clone());
        std::thread::spawn(move || {
            // Fails if stopped meanwhile
            if let Some(source) = open_for_playback(&path, silence_secs)
                && tx.send(source).is_ok()
            {
                ctx.request_repaint();
            }
        });
        self.opening = Some(opening);
    }

    /// Play the file `start_playback` opened, once it is open.
    fn poll_opening(&mut self) {
        let Some(opening) = &self.opening else { return };
        match opening.try_recv() {
            Ok(source) => {
                self.opening = None;
                self.play(source);
            }
            Err(mpsc::TryRecvError::Disconnected) => self.opening = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Play what `open_for_playback` opened. No file I/O here: the output
    /// thread decodes the rest as it plays.
    fn play(&mut self, source: PlaybackSource) {
        let Some(stream) = &self._stream else { return };
        let sink = rodio::Player::connect_new(stream.mixer());
        sink.append(source);

        self.sink = Some(sink);
        self.playing = true;
        self.play_start = Some(Instant::now());
        self.pause_offset = self.silence_skip_secs;
    }

    fn current_position(&self) -> f32 {
        if self.playing {
            if let Some(start) = self.play_start {
                let elapsed = start.elapsed().as_secs_f32() + self.pause_offset;
                return elapsed.min(self.duration_secs);
            }
        }
        self.pause_offset
    }

    pub fn stop(&mut self) {
        self.opening = None;
        if let Some(sink) = &self.sink {
            sink.stop();
        }
        self.sink = None;
        self.playing = false;
        self.play_start = None;
        self.pause_offset = 0.0;
    }
}

fn format_time(secs: f32) -> String {
    let total = secs as u32;
    let m = total / 60;
    let s = total % 60;
    format!("{}:{:02}", m, s)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A mono 16-bit WAV: `silent` frames of silence, then `loud` frames at
    /// about 0.3 of full scale.
    pub(crate) fn write_wav(path: &Path, sample_rate: u32, silent: usize, loud: usize) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..silent {
            writer.write_sample(0i16).unwrap();
        }
        for _ in 0..loud {
            writer.write_sample(10_000i16).unwrap();
        }
        writer.finalize().unwrap();
    }

    #[test]
    fn the_initial_silence_is_skipped_while_probing() {
        // rodio's skip_duration decodes what it skips right away (up to the
        // 5 s scan limit): that must happen in `probe`, off the UI thread,
        // not when `start` plays the source on the UI thread
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        write_wav(&path, 8000, 4000, 4000);
        let probe = probe(&path).unwrap();
        assert!((probe.silence_secs - 0.5).abs() < 0.01, "silence {}", probe.silence_secs);
        let first = probe.source.unwrap().next().unwrap();
        assert!(first > SILENCE_THRESHOLD, "playback starts in the silence: {first}");
    }

    /// Experiment: once `probe` has run, neither `start` nor the Play button
    /// (both on the UI thread) may wait for the file. Needs a FUSE mount whose
    /// daemon can be stopped and an output device, so not run by default.
    /// With a WAV that starts with a few seconds of silence in SRC:
    ///   bindfs --no-allow-other SRC MNT
    ///   printf 'pcm.!default { type null }\nctl.!default { type null }\n' > null.conf
    ///   ALSA_CONFIG_PATH=null.conf F2FILER_TEST_AUDIO_OUTPUT=1 \
    ///   F2FILER_AUDIO_ON_MOUNT=MNT/x.wav F2FILER_MOUNT_PID=<bindfs pid> \
    ///     cargo test audio_start_on_a_hung_mount -- --ignored --nocapture
    /// The daemon is stopped after `probe` and resumed before the end; unmount
    /// with `fusermount3 -u MNT` afterwards.
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn audio_start_on_a_hung_mount() {
        let Some(path) = std::env::var_os("F2FILER_AUDIO_ON_MOUNT") else { return };
        let pid = std::env::var("F2FILER_MOUNT_PID").unwrap();
        let signal = |sig: &str| {
            std::process::Command::new("kill").args([sig, &pid]).status().unwrap();
        };
        let path = PathBuf::from(path);
        let probe = probe(&path).expect("probe");
        assert!(probe.silence_secs > 1.0, "needs a file that starts with silence");
        assert!(open_audio_output().is_some(), "needs an output device");
        signal("-STOP");
        let (tx, rx) = mpsc::channel();
        let (resumed_tx, resumed_rx) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let ctx = egui::Context::default();
            let started = Instant::now();
            let mut preview = start(&path, probe, &ctx);
            let _ = tx.send(("start", started.elapsed(), preview.playing));
            // Stop, then Play again: the file is opened anew
            preview.toggle_play(&ctx);
            let started = Instant::now();
            preview.toggle_play(&ctx);
            let _ = tx.send(("Play button", started.elapsed(), preview.opening.is_some()));
            let _ = resumed_rx.recv();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !preview.playing && Instant::now() < deadline {
                preview.poll_opening();
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = tx.send(("playing again once the mount answers", started.elapsed(), preview.playing));
            // Dropping it would wait for the output thread, which may be
            // reading the mount
            std::mem::forget(preview);
        });
        let started = rx.recv_timeout(Duration::from_secs(4));
        let replay = rx.recv_timeout(Duration::from_secs(4));
        signal("-CONT");
        let _ = resumed_tx.send(());
        let played = rx.recv_timeout(Duration::from_secs(15));
        for result in [&started, &replay, &played] {
            eprintln!("{result:?}");
        }
        let (_, _, playing) = started.expect("start (the UI thread) waited for the stopped mount");
        assert!(playing);
        let (_, _, opening) = replay.expect("the Play button (the UI thread) waited for the stopped mount");
        assert!(opening);
        assert!(played.expect("never played again").2);
    }
}
