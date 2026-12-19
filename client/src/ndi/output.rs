use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use grafton_ndi::{
    BorrowedAudioFrame, BorrowedVideoFrame, FrameRate, Ndi, PictureAspectRatio, PixelFormat,
    ScanType, Sender, SenderOptions,
};
use ringbuf::traits::{Consumer, Observer};
use tracing::{info, warn};

use crate::media::audio::AudioCons;
use crate::media::video_conv::default_black_uyvy_720p;
use crate::state::{
    FrameSlot, AUDIO_SAMPLES_PER_FRAME, AUDIO_SAMPLE_RATE, FRAME_HEIGHT, FRAME_INTERVAL,
    FRAME_WIDTH, STALE_FRAME_TIMEOUT,
};

/// Cap embedded NDI audio ring lag to ~200 ms (6 video frames) so long events
/// do not accumulate crystal-clock drift between remote sender and local NDI clock.
const MAX_NDI_AUDIO_RING_SAMPLES: usize = 9_600;
const TARGET_NDI_AUDIO_RING_SAMPLES: usize = 3_200;

pub struct NdiOutputWorkerConfig {
    pub stream_name: String,
    pub frame_slot: Arc<FrameSlot>,
    pub audio_cons: Option<AudioCons>,
    pub live_gate: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Independent gate for embedded NDI audio so brief video stalls do not cut
    /// live audio (while blackout / standby cleanly drain and output silence).
    pub audio_gate: Arc<dyn Fn() -> bool + Send + Sync>,
    pub embed_audio: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
}

/// Spawns a dedicated 30.0 fps NDI sender thread that continuously sends
/// either live 1280×720 UYVY frames or a pre-allocated BT.709 black frame (keeping
/// Magewell NDI-to-HDMI converters cleanly locked with zero "No Signal" banner),
/// plus 1600-sample (33.33 ms @ 48 kHz) planar stereo f32 audio or silence.
pub fn spawn_ndi_output_thread(
    ndi: Arc<Ndi>,
    cfg: NdiOutputWorkerConfig,
) -> Option<thread::JoinHandle<()>> {
    let name = cfg.stream_name.clone();
    let handle = thread::Builder::new()
        .name(format!("ndi-out-{name}"))
        .spawn(move || {
            let options = SenderOptions::new(&cfg.stream_name)
                // Use NDI SDK's high-precision video clocking to eliminate Windows
                // sleep-granularity jitter, with a monotonic fallback sleep below.
                .clock_video(true)
                .clock_audio(false);

            let sender = match Sender::new(&ndi, &options) {
                Ok(s) => s,
                Err(err) => {
                    warn!("Failed to create NDI Sender '{}': {err}", cfg.stream_name);
                    return;
                }
            };

            info!(
                "Started NDI output sender '{}' (1280x720@30 UYVY, zero-copy)",
                cfg.stream_name
            );

            let black_frame_bytes = default_black_uyvy_720p();
            let expected_video_len = black_frame_bytes.len();
            let mut audio_cons = cfg.audio_cons;
            let silence_planar = vec![0.0f32; AUDIO_SAMPLES_PER_FRAME * 2];
            let mut audio_planar = vec![0.0f32; AUDIO_SAMPLES_PER_FRAME * 2];

            let frame_rate = FrameRate::new(30, 1).expect("valid 30/1 frame rate");
            let aspect = PictureAspectRatio::new(16.0 / 9.0).expect("valid 16:9 aspect ratio");

            let mut next_tick = Instant::now();

            while !cfg.stop.load(Ordering::Relaxed) {
                let live_frame = if (cfg.live_gate)() {
                    cfg.frame_slot
                        .get_if_fresh(STALE_FRAME_TIMEOUT)
                        .filter(|buf| buf.len() == expected_video_len)
                } else {
                    None
                };

                let video_slice: &[u8] = match live_frame.as_deref() {
                    Some(buf) => buf.as_slice(),
                    None => black_frame_bytes.as_slice(),
                };

                match BorrowedVideoFrame::builder(
                    video_slice,
                    FRAME_WIDTH as u32,
                    FRAME_HEIGHT as u32,
                    PixelFormat::Uyvy,
                )
                .frame_rate(frame_rate)
                .picture_aspect_ratio(aspect)
                .scan_type(ScanType::Progressive)
                .build()
                {
                    Ok(vframe) => {
                        if let Err(err) = sender.send_video(&vframe) {
                            warn!("NDI send_video error on '{}': {err}", cfg.stream_name);
                        }
                    }
                    Err(err) => {
                        warn!(
                            "NDI BorrowedVideoFrame build error on '{}': {err}",
                            cfg.stream_name
                        );
                    }
                }

                // Audio packet: 1600 samples/ch @ 48 kHz planar stereo f32 (or silence)
                let embed = cfg.embed_audio.load(Ordering::Relaxed);
                if embed {
                    let audio_live = (cfg.audio_gate)();
                    let audio_slice: &[f32] = if audio_live {
                        if let Some(cons) = audio_cons.as_mut() {
                            if cons.occupied_len() > MAX_NDI_AUDIO_RING_SAMPLES {
                                let to_drop = cons
                                    .occupied_len()
                                    .saturating_sub(TARGET_NDI_AUDIO_RING_SAMPLES);
                                for _ in 0..to_drop {
                                    let _ = cons.try_pop();
                                }
                            }
                            for i in 0..AUDIO_SAMPLES_PER_FRAME {
                                let s = cons.try_pop().unwrap_or(0.0);
                                audio_planar[i] = s; // Left
                                audio_planar[AUDIO_SAMPLES_PER_FRAME + i] = s; // Right
                            }
                            &audio_planar
                        } else {
                            &silence_planar
                        }
                    } else {
                        // Drain stale audio while muted / in blackout
                        if let Some(cons) = audio_cons.as_mut() {
                            while cons.try_pop().is_some() {}
                        }
                        &silence_planar
                    };

                    if let Ok(aframe) = BorrowedAudioFrame::builder(
                        audio_slice,
                        AUDIO_SAMPLE_RATE,
                        2,
                        AUDIO_SAMPLES_PER_FRAME as u32,
                    )
                    .build()
                    {
                        sender.send_audio(&aframe);
                    }
                } else if let Some(cons) = audio_cons.as_mut() {
                    while cons.try_pop().is_some() {}
                }

                // Fallback pacing guard in case NDI returned early (e.g. error or unclocked).
                next_tick += FRAME_INTERVAL;
                let now = Instant::now();
                if next_tick > now + Duration::from_millis(2) {
                    thread::sleep(next_tick - now);
                } else if now.duration_since(next_tick) > Duration::from_millis(100) {
                    // Resync reference clock after NDI pacing or stalls without burst catch-up.
                    next_tick = now;
                }
            }

            info!("Stopped NDI output sender '{}'", cfg.stream_name);
        });

    match handle {
        Ok(h) => Some(h),
        Err(err) => {
            warn!("Failed to spawn NDI output thread '{name}': {err}");
            None
        }
    }
}
