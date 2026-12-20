use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nokhwa::pixel_format::RgbFormat;
use nokhwa::utils::{CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType};
use nokhwa::Camera;
use tracing::{info, warn};

use crate::media::video_conv::{rgb24_to_i420_letterbox, I420Frame};
use crate::state::{FRAME_HEIGHT, FRAME_WIDTH};

/// Enumerates OS cameras (Media Foundation on Windows, V4L2 on Linux) by human-readable name.
pub fn list_camera_devices() -> Vec<String> {
    match nokhwa::query(nokhwa::utils::ApiBackend::Auto) {
        Ok(infos) => infos.into_iter().map(|i| i.human_name()).collect(),
        Err(err) => {
            warn!("Camera enumeration failed: {err}");
            Vec::new()
        }
    }
}

fn hash_venue_label(label: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for b in label.as_bytes() {
        h ^= u32::from(*b);
        h = h.wrapping_mul(16777619);
    }
    h
}

/// Animated SMPTE-style color bar generator with a moving horizontal sweep bar
/// for headless Linux testing and pre-event signal verification.
pub struct TestPatternGenerator {
    frame_index: u64,
    palette_index: usize,
}

impl TestPatternGenerator {
    pub fn new(venue_label: &str) -> Self {
        let lower = venue_label.to_ascii_lowercase();
        let palette_index = if lower == "venue-a" {
            0
        } else if lower == "venue-b" || lower.contains('b') {
            1
        } else if lower.contains('a') {
            0
        } else {
            (hash_venue_label(&lower) as usize) % 4
        };
        Self {
            frame_index: 0,
            palette_index,
        }
    }

    pub fn next_frame(&mut self, dst: &mut I420Frame) {
        if dst.width != FRAME_WIDTH || dst.height != FRAME_HEIGHT {
            *dst = I420Frame::new(FRAME_WIDTH, FRAME_HEIGHT);
        }

        // Standard 8-bar SMPTE color bars in BT.709 limited-range YUV (Y, U, V)
        const PALETTES: [[(u8, u8, u8); 8]; 4] = [
            [
                (235, 128, 128), // White
                (210, 16, 146),  // Yellow
                (170, 166, 16),  // Cyan
                (145, 54, 34),   // Green
                (106, 202, 222), // Magenta
                (81, 90, 240),   // Red
                (41, 240, 110),  // Blue
                (16, 128, 128),  // Black
            ],
            [
                (170, 166, 16),  // Cyan
                (235, 128, 128), // White
                (210, 16, 146),  // Yellow
                (106, 202, 222), // Magenta
                (145, 54, 34),   // Green
                (41, 240, 110),  // Blue
                (81, 90, 240),   // Red
                (16, 128, 128),  // Black
            ],
            [
                (145, 54, 34),   // Green
                (170, 166, 16),  // Cyan
                (235, 128, 128), // White
                (81, 90, 240),   // Red
                (210, 16, 146),  // Yellow
                (106, 202, 222), // Magenta
                (41, 240, 110),  // Blue
                (16, 128, 128),  // Black
            ],
            [
                (106, 202, 222), // Magenta
                (145, 54, 34),   // Green
                (41, 240, 110),  // Blue
                (235, 128, 128), // White
                (170, 166, 16),  // Cyan
                (210, 16, 146),  // Yellow
                (81, 90, 240),   // Red
                (16, 128, 128),  // Black
            ],
        ];
        let bars = &PALETTES[self.palette_index % PALETTES.len()];

        let bar_w = FRAME_WIDTH / 8;
        let sweep_x = ((self.frame_index as usize * 12) % FRAME_WIDTH) & !1;
        let half_w = FRAME_WIDTH / 2;

        // Top 75%: color bars
        let bar_end_y = (FRAME_HEIGHT * 3) / 4;
        for y in 0..FRAME_HEIGHT {
            let y_row = &mut dst.y[y * FRAME_WIDTH..(y + 1) * FRAME_WIDTH];
            let write_uv = (y & 1) == 0;
            let uv_row_base = (y / 2) * half_w;

            if y < bar_end_y {
                for b in 0..8 {
                    let x0 = b * bar_w;
                    let x1 = if b == 7 { FRAME_WIDTH } else { x0 + bar_w };
                    let (yy, uu, vv) = bars[b];
                    y_row[x0..x1].fill(yy);
                    if write_uv {
                        let u0 = x0 / 2;
                        let u1 = x1 / 2;
                        dst.u[uv_row_base + u0..uv_row_base + u1].fill(uu);
                        dst.v[uv_row_base + u0..uv_row_base + u1].fill(vv);
                    }
                }
            } else {
                // Bottom 25%: dark slate band with moving white sweep block + binary frame counter
                y_row.fill(28);
                if write_uv {
                    dst.u[uv_row_base..uv_row_base + half_w].fill(128);
                    dst.v[uv_row_base..uv_row_base + half_w].fill(128);
                }

                // Moving bounce bar proves live motion & latency
                let block_start = sweep_x;
                let block_end = (sweep_x + 96).min(FRAME_WIDTH);
                y_row[block_start..block_end].fill(230);

                // Visual 16-bit frame counter ticks near bottom edge
                if (640..672).contains(&y) {
                    for bit in 0..16 {
                        let bx0 = 80 + bit * 36;
                        let bx1 = bx0 + 24;
                        let on = ((self.frame_index >> (15 - bit)) & 1) == 1;
                        y_row[bx0..bx1].fill(if on { 220 } else { 52 });
                    }
                }

                // Pulsing border flash every 30 frames (1 Hz)
                if (self.frame_index % 30) < 3 && (680..704).contains(&y) {
                    y_row[20..120].fill(200);
                    if write_uv {
                        dst.u[uv_row_base + 10..uv_row_base + 60].fill(90);
                        dst.v[uv_row_base + 10..uv_row_base + 60].fill(240);
                    }
                }
            }
        }

        self.frame_index = self.frame_index.wrapping_add(1);
    }
}

/// Optional soft modulated 440 Hz (Venue A) / 554 Hz (Venue B) sine tone generator for test mode.
pub struct TestToneGenerator {
    phase: f64,
    env_phase: f64,
    freq_hz: f64,
    base_amplitude: f32,
}

impl TestToneGenerator {
    pub fn new(venue_label: &str) -> Self {
        const SCALE: [f64; 6] = [440.0, 554.37, 329.63, 392.0, 493.88, 659.25];
        let lower = venue_label.to_ascii_lowercase();
        let freq_hz = if lower == "venue-a" {
            440.0 // A4
        } else if lower == "venue-b" || lower.contains('b') {
            554.37 // C#5
        } else if lower.contains('a') {
            440.0
        } else {
            SCALE[(hash_venue_label(&lower) as usize) % SCALE.len()]
        };
        Self {
            phase: 0.0,
            env_phase: 0.0,
            freq_hz,
            base_amplitude: 0.08, // Gentle ~-22 dBFS center with smooth breathing envelope
        }
    }

    pub fn fill_i16(&mut self, out: &mut [i16], sample_rate: u32) {
        let two_pi = 2.0 * std::f64::consts::PI;
        let step = two_pi * self.freq_hz / sample_rate as f64;
        // Gentle 0.75 Hz cadence so VU meters visibly breathe and peak-hold activates
        let env_step = two_pi * 0.75 / sample_rate as f64;
        for sample in out.iter_mut() {
            let env = self.base_amplitude + 0.045 * (self.env_phase.sin() as f32);
            let v = (self.phase.sin() as f32 * env * i16::MAX as f32) as i16;
            *sample = v;
            self.phase += step;
            if self.phase >= two_pi {
                self.phase -= two_pi;
            }
            self.env_phase += env_step;
            if self.env_phase >= two_pi {
                self.env_phase -= two_pi;
            }
        }
    }
}

/// Opens an OS camera matching `preferred_name` (or the first available camera if empty).
pub fn open_os_camera(preferred_name: &str) -> Option<Camera> {
    let infos = match nokhwa::query(nokhwa::utils::ApiBackend::Auto) {
        Ok(list) => list,
        Err(err) => {
            warn!("Could not query OS cameras: {err}");
            return None;
        }
    };

    let selected = if preferred_name.trim().is_empty() {
        infos.first()
    } else {
        infos
            .iter()
            .find(|i| i.human_name().eq_ignore_ascii_case(preferred_name.trim()))
            .or_else(|| {
                infos
                    .iter()
                    .find(|i| i.human_name().contains(preferred_name.trim()))
            })
    };

    let info = selected?;
    let index: CameraIndex = info.index().clone();
    let requested =
        RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate);

    match Camera::new(index, requested) {
        Ok(mut cam) => {
            if let Err(err) = cam.open_stream() {
                warn!("Failed to open OS camera '{}': {err}", info.human_name());
                return None;
            }
            info!("Opened OS camera '{}'", info.human_name());
            Some(cam)
        }
        Err(err) => {
            warn!("Failed to initialize OS camera '{}': {err}", info.human_name());
            None
        }
    }
}

fn decode_camera_buffer(buf: &nokhwa::Buffer, dst: &mut I420Frame) -> bool {
    if buf.source_frame_format() == FrameFormat::MJPEG {
        match image::load_from_memory_with_format(buf.buffer(), image::ImageFormat::Jpeg) {
            Ok(dyn_img) => {
                let rgb = dyn_img.to_rgb8();
                let w = rgb.width() as usize;
                let h = rgb.height() as usize;
                rgb24_to_i420_letterbox(rgb.as_raw(), w, h, dst);
                true
            }
            Err(err) => {
                warn!("Camera MJPEG decode error: {err}");
                false
            }
        }
    } else {
        match buf.decode_image::<RgbFormat>() {
            Ok(img) => {
                let w = img.width() as usize;
                let h = img.height() as usize;
                rgb24_to_i420_letterbox(img.as_raw(), w, h, dst);
                true
            }
            Err(err) => {
                warn!("Camera frame decode error: {err}");
                false
            }
        }
    }
}

/// Pulls a single frame from an active `nokhwa::Camera` and converts/letterboxes it to I420.
pub fn capture_camera_frame(cam: &mut Camera, dst: &mut I420Frame) -> bool {
    match cam.frame() {
        Ok(buf) => decode_camera_buffer(&buf, dst),
        Err(err) => {
            warn!("Camera capture error: {err}");
            false
        }
    }
}

/// Helper for automatic 2-second retry throttling when a camera disconnects.
pub struct ReconnectThrottle {
    last_attempt: Option<Instant>,
    interval: Duration,
}

impl ReconnectThrottle {
    pub fn new(interval: Duration) -> Self {
        Self {
            last_attempt: None,
            interval,
        }
    }

    pub fn should_attempt(&mut self) -> bool {
        match self.last_attempt {
            None => {
                self.last_attempt = Some(Instant::now());
                true
            }
            Some(prev) if prev.elapsed() >= self.interval => {
                self.last_attempt = Some(Instant::now());
                true
            }
            Some(_) => false,
        }
    }

    pub fn reset(&mut self) {
        self.last_attempt = None;
    }
}

/// Runs a simple cancellation-aware helper check.
#[allow(dead_code)]
pub fn is_stopped(flag: &Arc<AtomicBool>) -> bool {
    flag.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_produces_valid_720p_i420() {
        let mut pattern_gen = TestPatternGenerator::new("venue-a");
        let mut frame = I420Frame::new(FRAME_WIDTH, FRAME_HEIGHT);
        pattern_gen.next_frame(&mut frame);
        assert_eq!(frame.y.len(), FRAME_WIDTH * FRAME_HEIGHT);
        assert_eq!(frame.u.len(), (FRAME_WIDTH / 2) * (FRAME_HEIGHT / 2));
        assert_eq!(frame.v.len(), (FRAME_WIDTH / 2) * (FRAME_HEIGHT / 2));
        // First bar is white (Y=235)
        assert_eq!(frame.y[0], 235);
    }

    #[test]
    fn test_tone_generator_produces_nonzero_sine() {
        let mut tone = TestToneGenerator::new("venue-a");
        let mut samples = vec![0i16; 1600];
        tone.fill_i16(&mut samples, 48_000);
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak > 1000 && peak < 5000);
    }

    #[test]
    fn mjpeg_buffer_decodes_without_mozjpeg() {
        use std::io::Cursor;

        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([235, 235, 235]));
        let mut jpeg_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut jpeg_bytes), image::ImageFormat::Jpeg)
            .unwrap();

        let buf = nokhwa::Buffer::new(
            nokhwa::utils::Resolution::new(16, 16),
            &jpeg_bytes,
            FrameFormat::MJPEG,
        );
        let mut dst = I420Frame::new(FRAME_WIDTH, FRAME_HEIGHT);
        assert!(decode_camera_buffer(&buf, &mut dst));
        // Center pixel of the letterboxed white square should have bright luma
        let center_y = dst.y[(FRAME_HEIGHT / 2) * FRAME_WIDTH + (FRAME_WIDTH / 2)];
        assert!(center_y > 200, "expected bright center luma, got {center_y}");
    }
}
