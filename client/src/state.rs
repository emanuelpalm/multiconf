use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::{ClientConfig, OperatingMode, VideoCodecChoice, VideoSourceKind};

pub const FRAME_WIDTH: usize = 1280;
pub const FRAME_HEIGHT: usize = 720;
pub const TARGET_FPS: u32 = 30;
pub const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / TARGET_FPS as u64);
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_SAMPLES_PER_FRAME: usize = (AUDIO_SAMPLE_RATE / TARGET_FPS) as usize;
pub const STALE_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub const METER_STALE_TIMEOUT: Duration = Duration::from_millis(500);

/// Acquires a read lock without panicking if another thread panicked while holding the lock.
pub fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

/// Acquires a write lock without panicking if another thread panicked while holding the lock.
pub fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

/// Shared routing state stored in LiveKit Room Metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingState {
    pub active_venue: String,
    #[serde(default = "default_true")]
    pub auto_mute_receiving_venue: bool,
    #[serde(default)]
    pub updated_at: u64,
}

fn default_true() -> bool {
    true
}

impl Default for RoutingState {
    fn default() -> Self {
        Self {
            active_venue: "none".to_string(),
            auto_mute_receiving_venue: true,
            updated_at: 0,
        }
    }
}

impl RoutingState {
    pub fn from_metadata_json(raw: &str) -> Option<Self> {
        if raw.trim().is_empty() {
            return None;
        }
        serde_json::from_str::<Self>(raw).ok()
    }

    /// Returns true if the given venue is currently the **receiving** venue
    /// (i.e. some other venue is active).
    pub fn is_venue_receiving(&self, my_venue_id: &str) -> bool {
        self.active_venue != "none" && self.active_venue != my_venue_id
    }

    /// Returns true if the given venue should mute its outgoing microphone right now.
    pub fn should_auto_mute(&self, my_venue_id: &str) -> bool {
        self.auto_mute_receiving_venue && self.is_venue_receiving(my_venue_id)
    }

    /// Returns true if the given venue is currently broadcasting ON AIR.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn is_venue_broadcasting(&self, my_venue_id: &str) -> bool {
        self.active_venue == my_venue_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting { attempt: u32 },
    Error(String),
}

impl ConnectionStatus {
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn label(&self) -> String {
        match self {
            ConnectionStatus::Disconnected => "Disconnected".to_string(),
            ConnectionStatus::Connecting => "Connecting...".to_string(),
            ConnectionStatus::Connected => "Connected".to_string(),
            ConnectionStatus::Reconnecting { attempt } => {
                format!("Reconnecting (attempt {attempt})")
            }
            ConnectionStatus::Error(msg) => format!("Error: {msg}"),
        }
    }
}

/// Lock-free atomic audio level meter (RMS & peak linear values stored as f32 bits)
/// with automatic staleness decay so meters drop to silence if a stream stops or mutes.
#[derive(Debug)]
pub struct AudioMeterAtomics {
    rms_bits: AtomicU32,
    peak_bits: AtomicU32,
    last_updated_ms: AtomicU64,
    epoch: Instant,
}

impl Default for AudioMeterAtomics {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioMeterAtomics {
    pub fn new() -> Self {
        Self {
            rms_bits: AtomicU32::new(0),
            peak_bits: AtomicU32::new(0),
            last_updated_ms: AtomicU64::new(0),
            epoch: Instant::now(),
        }
    }

    pub fn update_from_f32(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut sum_sq = 0.0f64;
        let mut peak = 0.0f32;
        for &s in samples {
            let v = s.clamp(-1.0, 1.0);
            sum_sq += (v as f64) * (v as f64);
            let a = v.abs();
            if a > peak {
                peak = a;
            }
        }
        let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
        self.store(rms, peak);
    }

    pub fn update_from_i16(&self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        let mut sum_sq = 0.0f64;
        let mut peak = 0.0f32;
        let inv = 1.0f32 / 32768.0f32;
        for &s in samples {
            let v = s as f32 * inv;
            sum_sq += (v as f64) * (v as f64);
            let a = v.abs();
            if a > peak {
                peak = a;
            }
        }
        let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
        self.store(rms, peak);
    }

    pub fn store(&self, rms: f32, peak: f32) {
        self.rms_bits.store(rms.to_bits(), Ordering::Relaxed);
        self.peak_bits.store(peak.to_bits(), Ordering::Relaxed);
        let ms = self.epoch.elapsed().as_millis() as u64;
        self.last_updated_ms.store(ms.max(1), Ordering::Relaxed);
    }

    pub fn reset(&self) {
        self.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.last_updated_ms.store(0, Ordering::Relaxed);
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn is_fresh(&self, max_age: Duration) -> bool {
        let last = self.last_updated_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        Duration::from_millis(now_ms.saturating_sub(last)) < max_age
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn rms(&self) -> f32 {
        if !self.is_fresh(METER_STALE_TIMEOUT) {
            return 0.0;
        }
        f32::from_bits(self.rms_bits.load(Ordering::Relaxed))
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn peak(&self) -> f32 {
        if !self.is_fresh(METER_STALE_TIMEOUT) {
            return 0.0;
        }
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub fn rms_db(&self) -> f32 {
        linear_to_db(self.rms())
    }

    #[cfg(test)]
    pub fn peak_db(&self) -> f32 {
        linear_to_db(self.peak())
    }
}

#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn linear_to_db(val: f32) -> f32 {
    if val <= 1e-4 {
        -80.0
    } else {
        (20.0 * val.log10()).clamp(-80.0, 0.0)
    }
}

/// Thread-safe latest video frame slot holding an Arc-shared 1280x720 UYVY frame
/// so NDI output workers can borrow pixels without cloning 1.84 MB buffers.
pub struct FrameSlot {
    inner: Mutex<Option<StampedUyvyFrame>>,
    last_received_ms: AtomicU64,
    epoch: Instant,
    frame_count: AtomicU64,
}

pub struct StampedUyvyFrame {
    pub data: Arc<Vec<u8>>,
    #[allow(dead_code)]
    pub width: usize,
    #[allow(dead_code)]
    pub height: usize,
    pub received_at: Instant,
}

impl Default for FrameSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSlot {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            last_received_ms: AtomicU64::new(0),
            epoch: Instant::now(),
            frame_count: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub fn store(&self, data: Vec<u8>, width: usize, height: usize) {
        self.store_arc(Arc::new(data), width, height);
    }

    pub fn store_arc(&self, data: Arc<Vec<u8>>, width: usize, height: usize) -> Option<Arc<Vec<u8>>> {
        let now = Instant::now();
        let ms = now.saturating_duration_since(self.epoch).as_millis() as u64;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev = guard.replace(StampedUyvyFrame {
            data,
            width,
            height,
            received_at: now,
        });
        self.last_received_ms.store(ms.max(1), Ordering::Relaxed);
        self.frame_count.fetch_add(1, Ordering::Relaxed);
        prev.map(|f| f.data)
    }

    /// Returns a zero-copy `Arc<Vec<u8>>` handle to the latest frame if younger than `max_age`.
    pub fn get_if_fresh(&self, max_age: Duration) -> Option<Arc<Vec<u8>>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(frame) = guard.as_ref() {
            if frame.received_at.elapsed() < max_age {
                return Some(Arc::clone(&frame.data));
            }
        }
        None
    }

    /// Copies the latest frame into `dst` only if it is younger than `max_age`.
    /// Returns true if a live frame was copied, false if offline or stale.
    #[allow(dead_code)]
    pub fn copy_if_fresh(&self, dst: &mut Vec<u8>, max_age: Duration) -> bool {
        if let Some(data) = self.get_if_fresh(max_age) {
            dst.resize(data.len(), 0);
            dst.copy_from_slice(&data);
            return true;
        }
        false
    }

    pub fn is_fresh(&self, max_age: Duration) -> bool {
        let last = self.last_received_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        Duration::from_millis(now_ms.saturating_sub(last)) < max_age
    }

    #[cfg(test)]
    pub fn frame_count(&self) -> u64 {
        self.frame_count.load(Ordering::Relaxed)
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        self.last_received_ms.store(0, Ordering::Relaxed);
    }
}

/// Shared state accessed across UI, LiveKit async supervisor, and media threads.
pub struct AppState {
    pub config: RwLock<ClientConfig>,
    pub routing: RwLock<RoutingState>,
    pub connection: RwLock<ConnectionStatus>,
    /// Pinned mode/identity of the currently active LiveKit session so editing
    /// settings mid-session cannot cause split-brain routing before reconnect.
    pub active_session_mode: RwLock<Option<OperatingMode>>,
    pub active_venue_id: RwLock<Option<String>>,
    pub reconnect_required: AtomicBool,

    pub local_blackout: AtomicBool,
    pub mic_auto_muted: Arc<AtomicBool>,
    pub playback_enabled: AtomicBool,
    pub ndi_available: AtomicBool,

    // Meters
    pub mic_meter: Arc<AudioMeterAtomics>,
    pub incoming_meter: Arc<AudioMeterAtomics>,
    pub obs_meter_a: Arc<AudioMeterAtomics>,
    pub obs_meter_b: Arc<AudioMeterAtomics>,

    // Diagnostic counters
    pub outgoing_fps_x10: AtomicU32,
    pub obs_fps_a_x10: AtomicU32,
    pub obs_fps_b_x10: AtomicU32,
    pub obs_online_a: AtomicBool,
    pub obs_online_b: AtomicBool,
    pub obs_audio_connected_a: AtomicBool,
    pub obs_audio_connected_b: AtomicBool,
    pub capture_warning: RwLock<Option<String>>,
    pub audio_warning: RwLock<Option<String>>,
    pub ndi_sources: RwLock<Vec<String>>,
    pub camera_devices: RwLock<Vec<String>>,
    pub audio_inputs: RwLock<Vec<String>>,
    pub audio_outputs: RwLock<Vec<String>>,

    // Latest remote video frame slots (1280x720 UYVY)
    pub venue_remote_frame: Arc<FrameSlot>,
    pub obs_frame_a: Arc<FrameSlot>,
    pub obs_frame_b: Arc<FrameSlot>,
}

impl AppState {
    pub fn new(config: ClientConfig) -> Arc<Self> {
        Arc::new(Self {
            config: RwLock::new(config),
            routing: RwLock::new(RoutingState::default()),
            connection: RwLock::new(ConnectionStatus::Disconnected),
            active_session_mode: RwLock::new(None),
            active_venue_id: RwLock::new(None),
            reconnect_required: AtomicBool::new(false),
            local_blackout: AtomicBool::new(false),
            mic_auto_muted: Arc::new(AtomicBool::new(false)),
            playback_enabled: AtomicBool::new(false),
            ndi_available: AtomicBool::new(false),
            mic_meter: Arc::new(AudioMeterAtomics::new()),
            incoming_meter: Arc::new(AudioMeterAtomics::new()),
            obs_meter_a: Arc::new(AudioMeterAtomics::new()),
            obs_meter_b: Arc::new(AudioMeterAtomics::new()),
            outgoing_fps_x10: AtomicU32::new(0),
            obs_fps_a_x10: AtomicU32::new(0),
            obs_fps_b_x10: AtomicU32::new(0),
            obs_online_a: AtomicBool::new(false),
            obs_online_b: AtomicBool::new(false),
            obs_audio_connected_a: AtomicBool::new(false),
            obs_audio_connected_b: AtomicBool::new(false),
            capture_warning: RwLock::new(None),
            audio_warning: RwLock::new(None),
            ndi_sources: RwLock::new(Vec::new()),
            camera_devices: RwLock::new(Vec::new()),
            audio_inputs: RwLock::new(Vec::new()),
            audio_outputs: RwLock::new(Vec::new()),
            venue_remote_frame: Arc::new(FrameSlot::new()),
            obs_frame_a: Arc::new(FrameSlot::new()),
            obs_frame_b: Arc::new(FrameSlot::new()),
        })
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn snapshot(&self) -> StatusSnapshot {
        let cfg = read_lock(&self.config).clone();
        let routing = read_lock(&self.routing).clone();
        let connection = read_lock(&self.connection).clone();
        let active_session_mode = *read_lock(&self.active_session_mode);
        let active_venue_id = read_lock(&self.active_venue_id).clone();
        let capture_warning = read_lock(&self.capture_warning).clone();
        let audio_warning = read_lock(&self.audio_warning).clone();
        StatusSnapshot {
            mode: active_session_mode.unwrap_or(cfg.mode),
            active_venue_id,
            video_codec: cfg.video_codec,
            reconnect_required: self.reconnect_required.load(Ordering::Relaxed),
            routing,
            connection,
            local_blackout: self.local_blackout.load(Ordering::Relaxed),
            mic_auto_muted: self.mic_auto_muted.load(Ordering::Relaxed),
            playback_enabled: self.playback_enabled.load(Ordering::Relaxed),
            ndi_available: self.ndi_available.load(Ordering::Relaxed),
            mic_rms: self.mic_meter.rms(),
            mic_peak: self.mic_meter.peak(),
            incoming_rms: self.incoming_meter.rms(),
            incoming_peak: self.incoming_meter.peak(),
            obs_rms_a: self.obs_meter_a.rms(),
            obs_peak_a: self.obs_meter_a.peak(),
            obs_rms_b: self.obs_meter_b.rms(),
            obs_peak_b: self.obs_meter_b.peak(),
            outgoing_fps: self.outgoing_fps_x10.load(Ordering::Relaxed) as f32 / 10.0,
            obs_fps_a: self.obs_fps_a_x10.load(Ordering::Relaxed) as f32 / 10.0,
            obs_fps_b: self.obs_fps_b_x10.load(Ordering::Relaxed) as f32 / 10.0,
            obs_online_a: self.obs_online_a.load(Ordering::Relaxed),
            obs_online_b: self.obs_online_b.load(Ordering::Relaxed),
            capture_warning,
            audio_warning,
            ndi_sources: read_lock(&self.ndi_sources).clone(),
            camera_devices: read_lock(&self.camera_devices).clone(),
            audio_inputs: read_lock(&self.audio_inputs).clone(),
            audio_outputs: read_lock(&self.audio_outputs).clone(),
        }
    }

    /// Computes whether the Venue Mode NDI output should show the live remote
    /// feed right now (false = continuous black frame). Uses the active session's
    /// pinned identity so mid-session UI config edits never split-brain routing.
    pub fn should_output_live_venue_video(&self) -> bool {
        if self.local_blackout.load(Ordering::Relaxed) {
            return false;
        }
        let active_id = read_lock(&self.active_venue_id).clone();
        let my_id = match active_id {
            Some(id) => id,
            None => {
                let cfg = read_lock(&self.config);
                match cfg.mode.venue_id() {
                    Some(id) => id.to_string(),
                    None => return false,
                }
            }
        };
        let routing = read_lock(&self.routing);
        routing.is_venue_receiving(&my_id) && self.venue_remote_frame.is_fresh(STALE_FRAME_TIMEOUT)
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub struct StatusSnapshot {
    pub mode: OperatingMode,
    pub active_venue_id: Option<String>,
    pub video_codec: VideoCodecChoice,
    pub reconnect_required: bool,
    pub routing: RoutingState,
    pub connection: ConnectionStatus,
    pub local_blackout: bool,
    pub mic_auto_muted: bool,
    pub playback_enabled: bool,
    pub ndi_available: bool,
    pub mic_rms: f32,
    pub mic_peak: f32,
    pub incoming_rms: f32,
    pub incoming_peak: f32,
    pub obs_rms_a: f32,
    pub obs_peak_a: f32,
    pub obs_rms_b: f32,
    pub obs_peak_b: f32,
    pub outgoing_fps: f32,
    pub obs_fps_a: f32,
    pub obs_fps_b: f32,
    pub obs_online_a: bool,
    pub obs_online_b: bool,
    pub capture_warning: Option<String>,
    pub audio_warning: Option<String>,
    pub ndi_sources: Vec<String>,
    pub camera_devices: Vec<String>,
    pub audio_inputs: Vec<String>,
    pub audio_outputs: Vec<String>,
}

/// Commands sent from the GPUI-kit UI thread to the background Tokio supervisor.
#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub enum UiCommand {
    Connect,
    Disconnect,
    SetLocalBlackout(bool),
    UpdateConfig(ClientConfig),
    SetVideoSource {
        kind: VideoSourceKind,
        name: String,
    },
    RefreshDevices,
    Shutdown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_matrix_decisions() {
        let standby = RoutingState {
            active_venue: "none".into(),
            auto_mute_receiving_venue: true,
            updated_at: 1,
        };
        assert!(!standby.is_venue_receiving("venue-a"));
        assert!(!standby.should_auto_mute("venue-a"));
        assert!(!standby.is_venue_broadcasting("venue-a"));

        let a_live = RoutingState {
            active_venue: "venue-a".into(),
            auto_mute_receiving_venue: true,
            updated_at: 2,
        };
        assert!(a_live.is_venue_broadcasting("venue-a"));
        assert!(!a_live.should_auto_mute("venue-a"));
        assert!(a_live.is_venue_receiving("venue-b"));
        assert!(a_live.should_auto_mute("venue-b"));

        let a_live_no_automute = RoutingState {
            active_venue: "venue-a".into(),
            auto_mute_receiving_venue: false,
            updated_at: 3,
        };
        assert!(a_live_no_automute.is_venue_receiving("venue-b"));
        assert!(!a_live_no_automute.should_auto_mute("venue-b"));
    }

    #[test]
    fn metadata_parsing() {
        let json = r#"{"activeVenue":"venue-b","autoMuteReceivingVenue":true,"updatedAt":12345}"#;
        let state = RoutingState::from_metadata_json(json).unwrap();
        assert_eq!(state.active_venue, "venue-b");
        assert!(state.auto_mute_receiving_venue);
        assert_eq!(state.updated_at, 12345);
        assert!(RoutingState::from_metadata_json("").is_none());
        assert!(RoutingState::from_metadata_json("not json").is_none());
    }

    #[test]
    fn frame_slot_freshness() {
        let slot = FrameSlot::new();
        let mut out = Vec::new();
        assert!(!slot.is_fresh(Duration::from_secs(2)));
        assert!(!slot.copy_if_fresh(&mut out, Duration::from_secs(2)));

        slot.store(vec![0x80, 0x10, 0x80, 0x10], 2, 1);
        assert!(slot.is_fresh(Duration::from_secs(2)));
        assert!(slot.copy_if_fresh(&mut out, Duration::from_secs(2)));
        assert_eq!(out, vec![0x80, 0x10, 0x80, 0x10]);
        assert_eq!(slot.frame_count(), 1);
    }

    #[test]
    fn meter_atomics_compute_rms_and_peak_and_reset() {
        let meter = AudioMeterAtomics::new();
        assert_eq!(meter.rms(), 0.0);
        meter.update_from_f32(&[0.5, -0.5, 0.5, -0.5]);
        assert!((meter.rms() - 0.5).abs() < 1e-4);
        assert!((meter.peak() - 0.5).abs() < 1e-4);
        assert!((meter.rms_db() - (-6.0206)).abs() < 0.05);
        assert!((meter.peak_db() - (-6.0206)).abs() < 0.05);
        meter.reset();
        assert_eq!(meter.rms(), 0.0);
        assert_eq!(meter.peak(), 0.0);
    }
}
