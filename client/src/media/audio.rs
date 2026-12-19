use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig, I24};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;
use tracing::{info, warn};

use crate::state::{AudioMeterAtomics, AUDIO_SAMPLE_RATE};

pub type AudioProd = ringbuf::HeapProd<f32>;
pub type AudioCons = ringbuf::HeapCons<f32>;

const MAX_DELAY_MS: u32 = 500;
/// Cap playback ring latency to ~100 ms to prevent gradual crystal clock drift
/// from accumulating into noticeable lip-sync offset over multi-hour events.
const MAX_OUTPUT_RING_SAMPLES: usize = 4_800; // 100 ms @ 48 kHz
const TARGET_OUTPUT_RING_SAMPLES: usize = 960; // 20 ms @ 48 kHz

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

/// Pull-based streaming linear interpolator for output callbacks (`src_rate` -> `dst_rate`)
/// with zero heap allocations.
pub struct LinearOutputPuller {
    src_rate: u32,
    dst_rate: u32,
    step: f64,
    phase: f64,
    prev: f32,
    next: f32,
    primed: bool,
}

impl LinearOutputPuller {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let sr = src_rate.max(1);
        let dr = dst_rate.max(1);
        Self {
            src_rate: sr,
            dst_rate: dr,
            step: sr as f64 / dr as f64,
            phase: 0.0,
            prev: 0.0,
            next: 0.0,
            primed: false,
        }
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.prev = 0.0;
        self.next = 0.0;
        self.primed = false;
    }

    #[inline]
    pub fn next_sample(&mut self, mut pull: impl FnMut() -> f32) -> f32 {
        if self.src_rate == self.dst_rate {
            return pull();
        }
        if !self.primed {
            self.prev = pull();
            self.next = pull();
            self.phase = 0.0;
            self.primed = true;
        }
        let frac = self.phase as f32;
        let out = self.prev + (self.next - self.prev) * frac;
        self.phase += self.step;
        while self.phase >= 1.0 {
            self.prev = self.next;
            self.next = pull();
            self.phase -= 1.0;
        }
        out
    }
}

/// Configurable audio delay line (0–500 ms) pre-allocated at construction so
/// adjusting delay at runtime inside a real-time audio callback never reallocates.
pub struct AudioDelayLine {
    buf: VecDeque<f32>,
    target_samples: usize,
}

impl AudioDelayLine {
    pub fn new(delay_ms: u32, sample_rate: u32) -> Self {
        let max_capacity = Self::ms_to_samples(MAX_DELAY_MS, sample_rate).max(1024);
        let target = Self::ms_to_samples(delay_ms, sample_rate);
        let mut buf = VecDeque::with_capacity(max_capacity);
        buf.resize(target, 0.0);
        Self {
            buf,
            target_samples: target,
        }
    }

    pub fn ms_to_samples(delay_ms: u32, sample_rate: u32) -> usize {
        ((delay_ms.min(MAX_DELAY_MS) as u64 * sample_rate as u64) / 1000) as usize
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
    #[cfg(test)]
    pub fn new(unmute_guard_ms: u64) -> Self {
        Self {
            mic_muted: false,
            playback_enabled: false,
            unmute_deadline: None,
            guard_duration: Duration::from_millis(unmute_guard_ms),
        }
    }

    pub fn new_with_initial_state(unmute_guard_ms: u64, initial_muted: bool) -> Self {
        Self {
            mic_muted: initial_muted,
            playback_enabled: false,
            unmute_deadline: None,
            guard_duration: Duration::from_millis(unmute_guard_ms),
        }
    }

    #[allow(dead_code)]
    pub fn set_guard_ms(&mut self, ms: u64) {
        self.guard_duration = Duration::from_millis(ms);
    }

    pub fn update(
        &mut self,
        is_receiving: bool,
        auto_mute_enabled: bool,
        local_blackout: bool,
        now: Instant,
    ) -> (bool, bool) {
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

    #[allow(dead_code)]
    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted
    }

    #[allow(dead_code)]
    pub fn is_playback_enabled(&self) -> bool {
        self.playback_enabled
    }
}

/// Active cpal input stream handle; dropping closes the stream cleanly.
pub struct AudioInputHandle {
    _stream: Stream,
    #[allow(dead_code)]
    pub device_name: String,
    #[allow(dead_code)]
    pub sample_rate: u32,
    pub errored: Arc<AtomicBool>,
    #[allow(dead_code)]
    pub warning: Option<String>,
}

/// Active cpal output stream handle; dropping closes the stream cleanly.
pub struct AudioOutputHandle {
    _stream: Stream,
    #[allow(dead_code)]
    pub device_name: String,
    #[allow(dead_code)]
    pub sample_rate: u32,
    pub errored: Arc<AtomicBool>,
    #[allow(dead_code)]
    pub warning: Option<String>,
}

fn build_typed_input_stream<T>(
    device: &cpal::Device,
    stream_cfg: StreamConfig,
    channels: usize,
    chosen_ch: usize,
    src_rate: u32,
    mut prod: AudioProd,
    meter: Arc<AudioMeterAtomics>,
    auto_muted: Arc<AtomicBool>,
    errored: Arc<AtomicBool>,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample + Sample,
    f32: FromSample<T>,
{
    let mut resampler = LinearResampler::new(src_rate, AUDIO_SAMPLE_RATE);
    let mut scratch_in = Vec::<f32>::with_capacity(8192);
    let mut scratch_out = Vec::<f32>::with_capacity(8192);
    let err_flag = Arc::clone(&errored);

    device.build_input_stream(
        stream_cfg,
        move |data: &[T], _| {
            if auto_muted.load(Ordering::Relaxed) {
                meter.reset();
                return;
            }
            scratch_in.clear();
            for frame in data.chunks_exact(channels) {
                scratch_in.push(f32::from_sample(frame[chosen_ch]));
            }
            scratch_out.clear();
            resampler.resample(&scratch_in, &mut scratch_out);
            meter.update_from_f32(&scratch_out);
            for &s in &scratch_out {
                let _ = prod.try_push(s);
            }
        },
        move |err| {
            warn!("Audio input stream error: {err}");
            err_flag.store(true, Ordering::Relaxed);
        },
        None,
    )
}

fn build_typed_output_stream<T>(
    device: &cpal::Device,
    stream_cfg: StreamConfig,
    channels: usize,
    dst_rate: u32,
    mut cons: AudioCons,
    delay_ms_atomic: Arc<AtomicU32>,
    playback_enabled: Arc<AtomicBool>,
    errored: Arc<AtomicBool>,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample + Sample + FromSample<f32>,
{
    let initial_delay = delay_ms_atomic.load(Ordering::Relaxed);
    let mut delay_line = AudioDelayLine::new(initial_delay, dst_rate);
    let mut puller = LinearOutputPuller::new(AUDIO_SAMPLE_RATE, dst_rate);
    let err_flag = Arc::clone(&errored);

    device.build_output_stream(
        stream_cfg,
        move |data: &mut [T], _| {
            let enabled = playback_enabled.load(Ordering::Relaxed);
            let target_delay = delay_ms_atomic.load(Ordering::Relaxed);
            delay_line.set_delay_ms(target_delay, dst_rate);

            if !enabled {
                // Fully drain stale audio so resume has zero old buffer burst or lag.
                while cons.try_pop().is_some() {}
                delay_line.clear();
                puller.reset();
                data.fill(T::EQUILIBRIUM);
                return;
            }

            // Cap accumulated clock-drift latency in the ring buffer.
            if cons.occupied_len() > MAX_OUTPUT_RING_SAMPLES {
                let to_drop = cons.occupied_len().saturating_sub(TARGET_OUTPUT_RING_SAMPLES);
                for _ in 0..to_drop {
                    let _ = cons.try_pop();
                }
            }

            for frame in data.chunks_exact_mut(channels) {
                let sample = puller.next_sample(|| cons.try_pop().unwrap_or(0.0));
                let delayed = delay_line.process_sample(sample).clamp(-1.0, 1.0);
                frame.fill(T::from_sample(delayed));
            }
        },
        move |err| {
            warn!("Audio output stream error: {err}");
            err_flag.store(true, Ordering::Relaxed);
        },
        None,
    )
}

/// Opens a `cpal` input stream selecting a single channel index (e.g. from a multi-channel
/// Biamp Tesira USB interface) and pushes 48 kHz mono f32 samples into `prod`.
/// Returns `(Option<AudioInputHandle>, Option<warning_message>)`.
pub fn open_audio_input(
    preferred_name: &str,
    channel_index: usize,
    prod: AudioProd,
    meter: Arc<AudioMeterAtomics>,
    auto_muted: Arc<AtomicBool>,
) -> (Option<AudioInputHandle>, Option<String>) {
    let host = cpal::default_host();
    let mut fallback_warning: Option<String> = None;

    let device = if preferred_name.trim().is_empty() {
        match host.default_input_device() {
            Some(d) => d,
            None => return (None, Some("No audio input device available".to_string())),
        }
    } else {
        let target = preferred_name.trim();
        let matched = host
            .input_devices()
            .ok()
            .and_then(|mut devs| devs.find(|d| d.to_string().eq_ignore_ascii_case(target)))
            .or_else(|| {
                host.input_devices()
                    .ok()
                    .and_then(|mut devs| devs.find(|d| d.to_string().contains(target)))
            });
        match matched {
            Some(d) => d,
            None => match host.default_input_device() {
                Some(def) => {
                    let msg = format!(
                        "Configured audio input '{target}' not found — fell back to '{}'",
                        def
                    );
                    warn!("{msg}");
                    fallback_warning = Some(msg);
                    def
                }
                None => {
                    return (
                        None,
                        Some(format!("Configured audio input '{target}' not found and no default input available")),
                    )
                }
            },
        }
    };

    let device_name = device.to_string();
    let default_cfg = match device.default_input_config() {
        Ok(c) => c,
        Err(err) => {
            let msg = format!("No default input config for '{device_name}': {err}");
            warn!("{msg}");
            return (None, Some(msg));
        }
    };

    let sample_format = default_cfg.sample_format();
    let stream_cfg: StreamConfig = default_cfg.into();
    let src_rate = stream_cfg.sample_rate;
    let channels = (stream_cfg.channels as usize).max(1);
    let chosen_ch = channel_index.min(channels.saturating_sub(1));
    let errored = Arc::new(AtomicBool::new(false));

    let stream = match sample_format {
        SampleFormat::F32 => build_typed_input_stream::<f32>(
            &device,
            stream_cfg,
            channels,
            chosen_ch,
            src_rate,
            prod,
            meter,
            auto_muted,
            Arc::clone(&errored),
        ),
        SampleFormat::F64 => build_typed_input_stream::<f64>(
            &device,
            stream_cfg,
            channels,
            chosen_ch,
            src_rate,
            prod,
            meter,
            auto_muted,
            Arc::clone(&errored),
        ),
        SampleFormat::I16 => build_typed_input_stream::<i16>(
            &device,
            stream_cfg,
            channels,
            chosen_ch,
            src_rate,
            prod,
            meter,
            auto_muted,
            Arc::clone(&errored),
        ),
        SampleFormat::I24 => build_typed_input_stream::<I24>(
            &device,
            stream_cfg,
            channels,
            chosen_ch,
            src_rate,
            prod,
            meter,
            auto_muted,
            Arc::clone(&errored),
        ),
        SampleFormat::I32 => build_typed_input_stream::<i32>(
            &device,
            stream_cfg,
            channels,
            chosen_ch,
            src_rate,
            prod,
            meter,
            auto_muted,
            Arc::clone(&errored),
        ),
        SampleFormat::U16 => build_typed_input_stream::<u16>(
            &device,
            stream_cfg,
            channels,
            chosen_ch,
            src_rate,
            prod,
            meter,
            auto_muted,
            Arc::clone(&errored),
        ),
        SampleFormat::U8 => build_typed_input_stream::<u8>(
            &device,
            stream_cfg,
            channels,
            chosen_ch,
            src_rate,
            prod,
            meter,
            auto_muted,
            Arc::clone(&errored),
        ),
        SampleFormat::I8 => build_typed_input_stream::<i8>(
            &device,
            stream_cfg,
            channels,
            chosen_ch,
            src_rate,
            prod,
            meter,
            auto_muted,
            Arc::clone(&errored),
        ),
        other => {
            let msg = format!("Unsupported input sample format {other:?} on '{device_name}'");
            warn!("{msg}");
            return (None, Some(msg));
        }
    };

    match stream {
        Ok(s) => {
            if let Err(err) = s.play() {
                let msg = format!("Failed to start audio input stream '{device_name}': {err}");
                warn!("{msg}");
                return (None, Some(msg));
            }
            info!(
                "Opened audio input '{device_name}' ({src_rate} Hz, {sample_format:?}, ch {chosen_ch}/{channels})"
            );
            (
                Some(AudioInputHandle {
                    _stream: s,
                    device_name,
                    sample_rate: src_rate,
                    errored,
                    warning: fallback_warning.clone(),
                }),
                fallback_warning,
            )
        }
        Err(err) => {
            let msg = format!("Failed to build audio input stream '{device_name}': {err}");
            warn!("{msg}");
            (None, Some(msg))
        }
    }
}

/// Opens a `cpal` output stream duplicating incoming 48 kHz mono f32 samples across all
/// output channels with linear resampling and a pre-allocated delay ring buffer (0–500 ms).
/// Returns `(Option<AudioOutputHandle>, Option<warning_message>)`.
pub fn open_audio_output(
    preferred_name: &str,
    cons: AudioCons,
    delay_ms_atomic: Arc<AtomicU32>,
    playback_enabled: Arc<AtomicBool>,
) -> (Option<AudioOutputHandle>, Option<String>) {
    let host = cpal::default_host();
    let mut fallback_warning: Option<String> = None;

    let device = if preferred_name.trim().is_empty() {
        match host.default_output_device() {
            Some(d) => d,
            None => return (None, Some("No audio output device available".to_string())),
        }
    } else {
        let target = preferred_name.trim();
        let matched = host
            .output_devices()
            .ok()
            .and_then(|mut devs| devs.find(|d| d.to_string().eq_ignore_ascii_case(target)))
            .or_else(|| {
                host.output_devices()
                    .ok()
                    .and_then(|mut devs| devs.find(|d| d.to_string().contains(target)))
            });
        match matched {
            Some(d) => d,
            None => match host.default_output_device() {
                Some(def) => {
                    let msg = format!(
                        "Configured audio output '{target}' not found — fell back to '{}'",
                        def
                    );
                    warn!("{msg}");
                    fallback_warning = Some(msg);
                    def
                }
                None => {
                    return (
                        None,
                        Some(format!("Configured audio output '{target}' not found and no default output available")),
                    )
                }
            },
        }
    };

    let device_name = device.to_string();
    let default_cfg = match device.default_output_config() {
        Ok(c) => c,
        Err(err) => {
            let msg = format!("No default output config for '{device_name}': {err}");
            warn!("{msg}");
            return (None, Some(msg));
        }
    };

    let sample_format = default_cfg.sample_format();
    let stream_cfg: StreamConfig = default_cfg.into();
    let dst_rate = stream_cfg.sample_rate;
    let channels = (stream_cfg.channels as usize).max(1);
    let errored = Arc::new(AtomicBool::new(false));

    let stream = match sample_format {
        SampleFormat::F32 => build_typed_output_stream::<f32>(
            &device,
            stream_cfg,
            channels,
            dst_rate,
            cons,
            delay_ms_atomic,
            playback_enabled,
            Arc::clone(&errored),
        ),
        SampleFormat::F64 => build_typed_output_stream::<f64>(
            &device,
            stream_cfg,
            channels,
            dst_rate,
            cons,
            delay_ms_atomic,
            playback_enabled,
            Arc::clone(&errored),
        ),
        SampleFormat::I16 => build_typed_output_stream::<i16>(
            &device,
            stream_cfg,
            channels,
            dst_rate,
            cons,
            delay_ms_atomic,
            playback_enabled,
            Arc::clone(&errored),
        ),
        SampleFormat::I24 => build_typed_output_stream::<I24>(
            &device,
            stream_cfg,
            channels,
            dst_rate,
            cons,
            delay_ms_atomic,
            playback_enabled,
            Arc::clone(&errored),
        ),
        SampleFormat::I32 => build_typed_output_stream::<i32>(
            &device,
            stream_cfg,
            channels,
            dst_rate,
            cons,
            delay_ms_atomic,
            playback_enabled,
            Arc::clone(&errored),
        ),
        SampleFormat::U16 => build_typed_output_stream::<u16>(
            &device,
            stream_cfg,
            channels,
            dst_rate,
            cons,
            delay_ms_atomic,
            playback_enabled,
            Arc::clone(&errored),
        ),
        SampleFormat::U8 => build_typed_output_stream::<u8>(
            &device,
            stream_cfg,
            channels,
            dst_rate,
            cons,
            delay_ms_atomic,
            playback_enabled,
            Arc::clone(&errored),
        ),
        SampleFormat::I8 => build_typed_output_stream::<i8>(
            &device,
            stream_cfg,
            channels,
            dst_rate,
            cons,
            delay_ms_atomic,
            playback_enabled,
            Arc::clone(&errored),
        ),
        other => {
            let msg = format!("Unsupported output sample format {other:?} on '{device_name}'");
            warn!("{msg}");
            return (None, Some(msg));
        }
    };

    match stream {
        Ok(s) => {
            if let Err(err) = s.play() {
                let msg = format!("Failed to start audio output stream '{device_name}': {err}");
                warn!("{msg}");
                return (None, Some(msg));
            }
            info!(
                "Opened audio output '{device_name}' ({dst_rate} Hz, {sample_format:?}, {channels} ch)"
            );
            (
                Some(AudioOutputHandle {
                    _stream: s,
                    device_name,
                    sample_rate: dst_rate,
                    errored,
                    warning: fallback_warning.clone(),
                }),
                fallback_warning,
            )
        }
        Err(err) => {
            let msg = format!("Failed to build audio output stream '{device_name}': {err}");
            warn!("{msg}");
            (None, Some(msg))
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
    fn linear_output_puller_interpolates_smoothly() {
        // Upsample 24 kHz -> 48 kHz: linear ramp [0.0, 1.0, 2.0] should produce 0.0, 0.5, 1.0, 1.5
        let mut puller = LinearOutputPuller::new(24_000, 48_000);
        let input = [0.0f32, 1.0, 2.0, 3.0];
        let mut idx = 0usize;
        let mut out = Vec::new();
        for _ in 0..4 {
            out.push(puller.next_sample(|| {
                let v = *input.get(idx).unwrap_or(&0.0);
                idx += 1;
                v
            }));
        }
        assert!((out[0] - 0.0).abs() < 1e-5);
        assert!((out[1] - 0.5).abs() < 1e-5);
        assert!((out[2] - 1.0).abs() < 1e-5);
        assert!((out[3] - 1.5).abs() < 1e-5);
    }

    #[test]
    fn audio_delay_line_delays_samples_without_reallocating() {
        let mut dl = AudioDelayLine::new(0, 48_000);
        let cap_before = dl.buf.capacity();
        dl.set_delay_ms(500, 48_000);
        assert_eq!(dl.buf.capacity(), cap_before);

        let mut small = AudioDelayLine::new(10, 1000); // 10 samples delay
        for _ in 0..10 {
            assert_eq!(small.process_sample(1.0), 0.0);
        }
        assert_eq!(small.process_sample(0.0), 1.0);
    }
}
