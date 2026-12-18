use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;
use tracing::{info, warn};

use crate::state::{AudioMeterAtomics, AUDIO_SAMPLE_RATE};

pub type AudioProd = ringbuf::HeapProd<f32>;
pub type AudioCons = ringbuf::HeapCons<f32>;

/// Enumerates OS audio input devices by human-readable name.
pub fn list_audio_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    match host.input_devices() {
        Ok(devs) => devs.map(|d| d.to_string()).collect(),
        Err(err) => {
            warn!("Failed to enumerate audio input devices: {err}");
            Vec::new()
        }
    }
}

/// Enumerates OS audio output devices by human-readable name.
pub fn list_audio_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    match host.output_devices() {
        Ok(devs) => devs.map(|d| d.to_string()).collect(),
        Err(err) => {
            warn!("Failed to enumerate audio output devices: {err}");
            Vec::new()
        }
    }
}

/// Creates a lock-free SPSC ring buffer for 48 kHz mono f32 audio.
pub fn create_audio_ring(capacity_samples: usize) -> (AudioProd, AudioCons) {
    HeapRb::<f32>::new(capacity_samples).split()
}

/// Simple streaming linear resampler from `src_rate` to `dst_rate` (zero allocations per call).
/// Handles arbitrary device rates (44.1 kHz, 96 kHz, 48 kHz passthrough) cleanly.
pub struct LinearResampler {
    src_rate: u32,
    dst_rate: u32,
    phase: f64,
    prev: f32,
}

impl LinearResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate.max(1),
            dst_rate: dst_rate.max(1),
            phase: 0.0,
            prev: 0.0,
        }
    }

    pub fn resample(&mut self, input: &[f32], output: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        if self.src_rate == self.dst_rate {
            output.extend_from_slice(input);
            self.prev = *input.last().unwrap_or(&0.0);
            return;
        }

        let step = self.src_rate as f64 / self.dst_rate as f64;
        while self.phase < input.len() as f64 {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - idx as f64) as f32;
            let s0 = if idx < 0 {
                self.prev
            } else {
                input[idx as usize]
            };
            let s1 = if idx + 1 < input.len() as isize {
                input[(idx + 1) as usize]
            } else {
                input[input.len() - 1]
            };
            output.push(s0 + (s1 - s0) * frac);
            self.phase += step;
        }
        self.phase -= input.len() as f64;
        self.prev = *input.last().unwrap_or(&0.0);
    }
}

/// Configurable audio delay line (0–500 ms at 48 kHz) used to lip-sync local Tesira
/// audio playback against the Magewell NDI-to-HDMI decoder latency.
pub struct AudioDelayLine {
    buf: VecDeque<f32>,
    target_samples: usize,
}

impl AudioDelayLine {
    pub fn new(delay_ms: u32, sample_rate: u32) -> Self {
        let target = Self::ms_to_samples(delay_ms, sample_rate);
        let mut buf = VecDeque::with_capacity(target.max(1024));
        buf.resize(target, 0.0);
        Self {
            buf,
            target_samples: target,
        }
    }

    pub fn ms_to_samples(delay_ms: u32, sample_rate: u32) -> usize {
        ((delay_ms.min(500) as u64 * sample_rate as u64) / 1000) as usize
    }

    pub fn set_delay_ms(&mut self, delay_ms: u32, sample_rate: u32) {
        let target = Self::ms_to_samples(delay_ms, sample_rate);
        if target == self.target_samples {
            return;
        }
        if target > self.target_samples {
            let add = target - self.target_samples;
            for _ in 0..add {
                self.buf.push_front(0.0);
            }
        } else {
            let drop_n = self.target_samples - target;
            for _ in 0..drop_n {
                self.buf.pop_front();
            }
        }
        self.target_samples = target;
    }

    pub fn process_sample(&mut self, input: f32) -> f32 {
        if self.target_samples == 0 {
            return input;
        }
        self.buf.push_back(input);
        self.buf.pop_front().unwrap_or(0.0)
    }

    pub fn clear(&mut self) {
        for s in self.buf.iter_mut() {
            *s = 0.0;
        }
    }
}

/// Deterministic echo-prevention state machine with configurable unmute guard delay.
///
/// When transitioning into receiving mode:
/// - Immediately mutes published mic (`mic_muted = true`).
/// - Enables local audio playback (`playback_enabled = true`).
///
/// When transitioning out of receiving mode (to broadcasting or standby):
/// - Immediately disables local audio playback (`playback_enabled = false`).
/// - Starts a `guard_duration` countdown (default 150 ms) for PA reverb decay.
/// - Only unmutes published mic after the countdown expires.
pub struct EchoGuard {
    mic_muted: bool,
    playback_enabled: bool,
    unmute_deadline: Option<Instant>,
    guard_duration: Duration,
}

impl EchoGuard {
    pub fn new(unmute_guard_ms: u64) -> Self {
        Self {
            mic_muted: false,
            playback_enabled: false,
            unmute_deadline: None,
            guard_duration: Duration::from_millis(unmute_guard_ms),
        }
    }

    pub fn set_guard_ms(&mut self, ms: u64) {
        self.guard_duration = Duration::from_millis(ms);
    }

    pub fn update(&mut self, is_receiving: bool, auto_mute_enabled: bool, local_blackout: bool, now: Instant) -> (bool, bool) {
        let should_playback = is_receiving && !local_blackout;
        let should_mute = is_receiving && auto_mute_enabled;

        if should_mute {
            // Mute mic BEFORE enabling playback.
            self.mic_muted = true;
            self.unmute_deadline = None;
            self.playback_enabled = should_playback;
        } else if self.mic_muted {
            // Immediately cut playback first, then wait guard_duration before unmuting mic.
            self.playback_enabled = should_playback;
            match self.unmute_deadline {
                None => {
                    self.unmute_deadline = Some(now + self.guard_duration);
                }
                Some(deadline) if now >= deadline => {
                    self.mic_muted = false;
                    self.unmute_deadline = None;
                }
                Some(_) => {}
            }
        } else {
            self.playback_enabled = should_playback;
            self.unmute_deadline = None;
        }

        (self.mic_muted, self.playback_enabled)
    }

    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted
    }

    pub fn is_playback_enabled(&self) -> bool {
        self.playback_enabled
    }
}

/// Active cpal input stream handle; dropping closes the stream cleanly.
pub struct AudioInputHandle {
    _stream: Stream,
    pub device_name: String,
    pub sample_rate: u32,
}

/// Active cpal output stream handle; dropping closes the stream cleanly.
pub struct AudioOutputHandle {
    _stream: Stream,
    pub device_name: String,
    pub sample_rate: u32,
}

/// Opens a `cpal` input stream selecting a single channel index (e.g. from a multi-channel
/// Biamp Tesira USB interface) and pushes 48 kHz mono f32 samples into `prod`.
pub fn open_audio_input(
    preferred_name: &str,
    channel_index: usize,
    mut prod: AudioProd,
    meter: Arc<AudioMeterAtomics>,
) -> Option<AudioInputHandle> {
    let host = cpal::default_host();
    let device = if preferred_name.trim().is_empty() {
        host.default_input_device()?
    } else {
        let target = preferred_name.trim();
        host.input_devices()
            .ok()?
            .find(|d| d.to_string().eq_ignore_ascii_case(target))
            .or_else(|| {
                host.input_devices()
                    .ok()?
                    .find(|d| d.to_string().contains(target))
            })
            .or_else(|| host.default_input_device())?
    };

    let device_name = device.to_string();
    let default_cfg = match device.default_input_config() {
        Ok(c) => c,
        Err(err) => {
            warn!("No default input config for '{device_name}': {err}");
            return None;
        }
    };

    let sample_format = default_cfg.sample_format();
    let stream_cfg: StreamConfig = default_cfg.into();
    let src_rate = stream_cfg.sample_rate;
    let channels = stream_cfg.channels as usize;
    let chosen_ch = channel_index.min(channels.saturating_sub(1));

    let err_fn = |err| {
        warn!("Audio input stream error: {err}");
    };

    let resampler = Arc::new(Mutex::new(LinearResampler::new(src_rate, AUDIO_SAMPLE_RATE)));
    let scratch_in = Arc::new(Mutex::new(Vec::<f32>::with_capacity(2048)));
    let scratch_out = Arc::new(Mutex::new(Vec::<f32>::with_capacity(2048)));

    let stream = match sample_format {
        SampleFormat::F32 => {
            let r = Arc::clone(&resampler);
            let si = Arc::clone(&scratch_in);
            let so = Arc::clone(&scratch_out);
            let m = Arc::clone(&meter);
            device.build_input_stream(
                stream_cfg,
                move |data: &[f32], _| {
                    push_mono_channel(data, channels, chosen_ch, &r, &si, &so, &mut prod, &m);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let r = Arc::clone(&resampler);
            let si = Arc::clone(&scratch_in);
            let so = Arc::clone(&scratch_out);
            let m = Arc::clone(&meter);
            device.build_input_stream(
                stream_cfg,
                move |data: &[i16], _| {
                    if let Ok(mut buf) = si.try_lock() {
                        buf.clear();
                        let inv = 1.0f32 / 32768.0f32;
                        for frame in data.chunks_exact(channels) {
                            buf.push(frame[chosen_ch] as f32 * inv);
                        }
                        if let (Ok(mut res), Ok(mut out)) = (r.try_lock(), so.try_lock()) {
                            out.clear();
                            res.resample(&buf, &mut out);
                            m.update_from_f32(&out);
                            for &s in out.iter() {
                                let _ = prod.try_push(s);
                            }
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        other => {
            warn!("Unsupported input sample format {other:?} on '{device_name}'");
            return None;
        }
    };

    match stream {
        Ok(s) => {
            if let Err(err) = s.play() {
                warn!("Failed to start audio input stream '{device_name}': {err}");
                return None;
            }
            info!("Opened audio input '{device_name}' ({src_rate} Hz, ch {chosen_ch}/{channels})");
            Some(AudioInputHandle {
                _stream: s,
                device_name,
                sample_rate: src_rate,
            })
        }
        Err(err) => {
            warn!("Failed to build audio input stream '{device_name}': {err}");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_mono_channel(
    data: &[f32],
    channels: usize,
    chosen_ch: usize,
    resampler: &Arc<Mutex<LinearResampler>>,
    scratch_in: &Arc<Mutex<Vec<f32>>>,
    scratch_out: &Arc<Mutex<Vec<f32>>>,
    prod: &mut AudioProd,
    meter: &Arc<AudioMeterAtomics>,
) {
    if let (Ok(mut input_buf), Ok(mut res), Ok(mut out)) = (
        scratch_in.try_lock(),
        resampler.try_lock(),
        scratch_out.try_lock(),
    ) {
        input_buf.clear();
        for frame in data.chunks_exact(channels) {
            input_buf.push(frame[chosen_ch]);
        }
        out.clear();
        res.resample(&input_buf, &mut out);
        meter.update_from_f32(&out);
        for &s in out.iter() {
            let _ = prod.try_push(s);
        }
    }
}

/// Opens a `cpal` output stream duplicating incoming 48 kHz mono f32 samples across all
/// output channels with an optional delay ring buffer (`delay_ms_atomic`, 0–500 ms).
pub fn open_audio_output(
    preferred_name: &str,
    mut cons: AudioCons,
    delay_ms_atomic: Arc<AtomicU32>,
    playback_enabled: Arc<std::sync::atomic::AtomicBool>,
) -> Option<AudioOutputHandle> {
    let host = cpal::default_host();
    let device = if preferred_name.trim().is_empty() {
        host.default_output_device()?
    } else {
        let target = preferred_name.trim();
        host.output_devices()
            .ok()?
            .find(|d| d.to_string().eq_ignore_ascii_case(target))
            .or_else(|| {
                host.output_devices()
                    .ok()?
                    .find(|d| d.to_string().contains(target))
            })
            .or_else(|| host.default_output_device())?
    };

    let device_name = device.to_string();
    let default_cfg = match device.default_output_config() {
        Ok(c) => c,
        Err(err) => {
            warn!("No default output config for '{device_name}': {err}");
            return None;
        }
    };

    let sample_format = default_cfg.sample_format();
    let stream_cfg: StreamConfig = default_cfg.into();
    let dst_rate = stream_cfg.sample_rate;
    let channels = stream_cfg.channels as usize;

    let initial_delay = delay_ms_atomic.load(Ordering::Relaxed);
    let mut delay_line = AudioDelayLine::new(initial_delay, dst_rate);
    let mut resampler_phase = 0.0f64;
    let mut cur_sample = 0.0f32;
    let step = AUDIO_SAMPLE_RATE as f64 / dst_rate as f64;

    let err_fn = |err| {
        warn!("Audio output stream error: {err}");
    };

    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            stream_cfg,
            move |data: &mut [f32], _| {
                let enabled = playback_enabled.load(Ordering::Relaxed);
                let target_delay = delay_ms_atomic.load(Ordering::Relaxed);
                delay_line.set_delay_ms(target_delay, dst_rate);

                if !enabled {
                    // Drain stale audio so resume has zero old buffer burst
                    while cons.occupied_len() > 4800 {
                        let _ = cons.try_pop();
                    }
                    delay_line.clear();
                    data.fill(0.0);
                    return;
                }

                for frame in data.chunks_exact_mut(channels) {
                    if dst_rate == AUDIO_SAMPLE_RATE {
                        cur_sample = cons.try_pop().unwrap_or(0.0);
                    } else {
                        while resampler_phase >= 1.0 {
                            cur_sample = cons.try_pop().unwrap_or(0.0);
                            resampler_phase -= 1.0;
                        }
                        resampler_phase += step;
                    }
                    let delayed = delay_line.process_sample(cur_sample);
                    frame.fill(delayed);
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => {
            let mut delay_line = AudioDelayLine::new(initial_delay, dst_rate);
            let mut resampler_phase = 0.0f64;
            let mut cur_sample = 0.0f32;
            device.build_output_stream(
                stream_cfg,
                move |data: &mut [i16], _| {
                    let enabled = playback_enabled.load(Ordering::Relaxed);
                    let target_delay = delay_ms_atomic.load(Ordering::Relaxed);
                    delay_line.set_delay_ms(target_delay, dst_rate);

                    if !enabled {
                        while cons.occupied_len() > 4800 {
                            let _ = cons.try_pop();
                        }
                        delay_line.clear();
                        data.fill(0);
                        return;
                    }

                    for frame in data.chunks_exact_mut(channels) {
                        if dst_rate == AUDIO_SAMPLE_RATE {
                            cur_sample = cons.try_pop().unwrap_or(0.0);
                        } else {
                            while resampler_phase >= 1.0 {
                                cur_sample = cons.try_pop().unwrap_or(0.0);
                                resampler_phase -= 1.0;
                            }
                            resampler_phase += step;
                        }
                        let delayed = delay_line.process_sample(cur_sample);
                        let s = (delayed.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                        frame.fill(s);
                    }
                },
                err_fn,
                None,
            )
        }
        other => {
            warn!("Unsupported output sample format {other:?} on '{device_name}'");
            return None;
        }
    };

    match stream {
        Ok(s) => {
            if let Err(err) = s.play() {
                warn!("Failed to start audio output stream '{device_name}': {err}");
                return None;
            }
            info!("Opened audio output '{device_name}' ({dst_rate} Hz, {channels} ch)");
            Some(AudioOutputHandle {
                _stream: s,
                device_name,
                sample_rate: dst_rate,
            })
        }
        Err(err) => {
            warn!("Failed to build audio output stream '{device_name}': {err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_guard_mutes_immediately_and_delays_unmute() {
        let mut guard = EchoGuard::new(150);
        let t0 = Instant::now();

        // Standby: mic unmuted, playback disabled
        let (muted, playback) = guard.update(false, true, false, t0);
        assert!(!muted);
        assert!(!playback);

        // Transition to receiving: mic muted immediately, playback enabled
        let (muted, playback) = guard.update(true, true, false, t0 + Duration::from_millis(10));
        assert!(muted);
        assert!(playback);

        // Transition back to standby: playback cuts immediately, mic stays muted during 150ms guard
        let t_switch = t0 + Duration::from_millis(500);
        let (muted, playback) = guard.update(false, true, false, t_switch);
        assert!(muted);
        assert!(!playback);

        // After 100ms, still muted
        let (muted, playback) = guard.update(false, true, false, t_switch + Duration::from_millis(100));
        assert!(muted);
        assert!(!playback);

        // After 160ms, mic unmuted
        let (muted, playback) = guard.update(false, true, false, t_switch + Duration::from_millis(160));
        assert!(!muted);
        assert!(!playback);
    }

    #[test]
    fn echo_guard_respects_local_blackout_and_automute_off() {
        let mut guard = EchoGuard::new(150);
        let t0 = Instant::now();
        // Receiving with autoMute disabled: mic stays live, playback on
        let (muted, playback) = guard.update(true, false, false, t0);
        assert!(!muted);
        assert!(playback);

        // Local blackout forces playback off
        let (muted, playback) = guard.update(true, true, true, t0 + Duration::from_millis(10));
        assert!(muted);
        assert!(!playback);
    }

    #[test]
    fn linear_resampler_passthrough_and_ratio() {
        let mut same = LinearResampler::new(48_000, 48_000);
        let mut out = Vec::new();
        same.resample(&[0.1, 0.2, 0.3], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3]);

        let mut up = LinearResampler::new(24_000, 48_000);
        let mut out_up = Vec::new();
        up.resample(&[0.0; 240], &mut out_up);
        assert!((out_up.len() as isize - 480).abs() <= 2);
    }

    #[test]
    fn audio_delay_line_delays_samples() {
        let mut dl = AudioDelayLine::new(10, 1000); // 10 samples delay
        for _ in 0..10 {
            assert_eq!(dl.process_sample(1.0), 0.0);
        }
        assert_eq!(dl.process_sample(0.0), 1.0);
    }
}
