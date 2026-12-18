use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use grafton_ndi::{
    AudioFrame, FrameRate, Ndi, PictureAspectRatio, PixelFormat, ScanType, Sender,
    SenderOptions, VideoFrame,
};
use ringbuf::traits::Consumer;
use tracing::{info, warn};

use crate::media::audio::AudioCons;
use crate::media::video_conv::default_black_uyvy_720p;
use crate::state::{
    FrameSlot, AUDIO_SAMPLES_PER_FRAME, AUDIO_SAMPLE_RATE, FRAME_HEIGHT, FRAME_INTERVAL,
    FRAME_WIDTH, STALE_FRAME_TIMEOUT,
};

pub struct NdiOutputWorkerConfig {
    pub stream_name: String,
    pub frame_slot: Arc<FrameSlot>,
    pub audio_cons: Option<AudioCons>,
    pub live_gate: Arc<dyn Fn() -> bool + Send + Sync>,
    pub embed_audio: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
}

/// Spawns a dedicated 30.0 fps monotonic pacemaker thread that continuously sends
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
                .clock_video(false) // We drive exact 33.333ms monotonic pacing
                .clock_audio(false);

            let sender = match Sender::new(&ndi, &options) {
                Ok(s) => s,
                Err(err) => {
                    warn!("Failed to create NDI Sender '{}': {err}", cfg.stream_name);
                    return;
                }
            };

            info!("Started NDI output sender '{}' (1280x720@30 UYVY)", cfg.stream_name);

            let black_frame_bytes = default_black_uyvy_720p();
            let mut live_scratch = Vec::with_capacity(FRAME_WIDTH * FRAME_HEIGHT * 2);
            let mut audio_cons = cfg.audio_cons;
            let silence_planar = vec![0.0f32; AUDIO_SAMPLES_PER_FRAME * 2];
            let mut audio_planar = vec![0.0f32; AUDIO_SAMPLES_PER_FRAME * 2];

            let frame_rate = FrameRate::new(30, 1).expect("valid 30/1 frame rate");
            let aspect = PictureAspectRatio::new(16.0 / 9.0).expect("valid 16:9 aspect ratio");

            let mut next_tick = Instant::now();

            while !cfg.stop.load(Ordering::Relaxed) {
                let is_live = (cfg.live_gate)()
                    && cfg.frame_slot.copy_if_fresh(&mut live_scratch, STALE_FRAME_TIMEOUT)
                    && live_scratch.len() == black_frame_bytes.len();

                let video_bytes = if is_live {
                    live_scratch.clone()
                } else {
                    black_frame_bytes.clone()
                };

                match VideoFrame::builder()
                    .resolution(FRAME_WIDTH as u32, FRAME_HEIGHT as u32)
                    .pixel_format(PixelFormat::Uyvy)
                    .frame_rate(frame_rate)
                    .picture_aspect_ratio(aspect)
                    .scan_type(ScanType::Progressive)
                    .data(video_bytes)
                    .build()
                {
                    Ok(vframe) => {
                        if let Err(err) = sender.send_video(&vframe) {
                            warn!("NDI send_video error on '{}': {err}", cfg.stream_name);
                        }
                    }
                    Err(rejected) => {
                        warn!(
                            "NDI VideoFrame build error on '{}': {}",
                            cfg.stream_name,
                            rejected.error()
                        );
                    }
                }

                // Audio packet: 1600 samples/ch @ 48 kHz planar stereo f32 (or silence)
                let embed = cfg.embed_audio.load(Ordering::Relaxed);
                if embed {
                    let samples = if is_live {
                        if let Some(cons) = audio_cons.as_mut() {
                            for i in 0..AUDIO_SAMPLES_PER_FRAME {
                                let s = cons.try_pop().unwrap_or(0.0);
                                audio_planar[i] = s; // Left
                                audio_planar[AUDIO_SAMPLES_PER_FRAME + i] = s; // Right
                            }
                            audio_planar.clone()
                        } else {
                            silence_planar.clone()
                        }
                    } else {
                        // Drain stale audio while in blackout
                        if let Some(cons) = audio_cons.as_mut() {
                            while cons.try_pop().is_some() {}
                        }
                        silence_planar.clone()
                    };

                    if let Ok(aframe) = AudioFrame::builder()
                        .sample_rate(AUDIO_SAMPLE_RATE)
                        .num_channels(2)
                        .num_samples(AUDIO_SAMPLES_PER_FRAME as u32)
                        .data(samples)
                        .build()
                    {
                        sender.send_audio(&aframe);
                    }
                } else if let Some(cons) = audio_cons.as_mut() {
                    while cons.try_pop().is_some() {}
                }

                next_tick += FRAME_INTERVAL;
                let now = Instant::now();
                if next_tick > now {
                    thread::sleep(next_tick - now);
                } else if now.duration_since(next_tick) > Duration::from_millis(200) {
                    // Reset clock if thread stalled heavily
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
