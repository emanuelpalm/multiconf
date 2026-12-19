use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use futures::StreamExt;
use livekit::options::{
    AudioEncoding, FecProtection, TrackPublishOptions, VideoCodec, VideoEncoding,
};
use livekit::prelude::*;
use livekit::track::VideoQuality;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::peer_connection_factory::{IceTransportsType, RtcConfiguration};
use livekit::webrtc::prelude::{
    AudioFrame, AudioSourceOptions, BoxVideoFrame, I420Buffer, VideoBuffer, VideoFrame,
    VideoResolution, VideoRotation,
};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::RtcVideoSource;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use ringbuf::traits::{Consumer, Observer, Producer};
use serde::Deserialize;
use tracing::{error, info, warn};

use crate::config::{ClientConfig, OperatingMode, VideoCodecChoice, VideoSourceKind};
use crate::media::audio::{
    create_audio_ring, open_audio_input, open_audio_output, AudioCons, AudioInputHandle,
    AudioOutputHandle, AudioProd, EchoGuard,
};
use crate::media::camera::{
    capture_camera_frame, open_os_camera, ReconnectThrottle, TestPatternGenerator,
    TestToneGenerator,
};
use crate::media::video_conv::{i420_to_uyvy_letterbox, I420Frame};
use crate::ndi::input::NdiInputSession;
use crate::ndi::output::{spawn_ndi_output_thread, NdiOutputWorkerConfig};
use crate::state::{
    read_lock, write_lock, AppState, ConnectionStatus, FrameSlot, RoutingState, AUDIO_SAMPLE_RATE,
    FRAME_HEIGHT, FRAME_INTERVAL, FRAME_WIDTH, STALE_FRAME_TIMEOUT,
};

const BACKOFF_SECS: [u64; 5] = [1, 2, 4, 8, 15];
const AUDIO_RING_CAPACITY: usize = 48_000; // 1 second buffer
const MAX_MIC_RING_SAMPLES: usize = 4_800; // 100 ms @ 48 kHz
const TARGET_MIC_RING_SAMPLES: usize = 960; // 20 ms @ 48 kHz
const NDI_DEAD_SOURCE_MISS_LIMIT: u32 = 60; // 2 seconds @ 30 fps

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenResponse {
    token: String,
    livekit_url: String,
    room_name: String,
    identity: String,
    role: String,
    #[serde(default)]
    state: Option<RoutingState>,
}

enum TokenFetchError {
    /// Non-retryable auth or configuration error (400/401/403).
    Fatal(String),
    /// Retryable network or server error (5xx, timeout, DNS, connection refused).
    Transient(String),
}

enum SessionEnd {
    Reconnect,
    Fatal(String),
}

struct TrackTaskEntry {
    participant_id: String,
    kind: TrackKind,
    handle: tokio::task::JoinHandle<()>,
}

fn extract_error_detail(body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(msg) = val.get("error").and_then(|v| v.as_str()) {
            return msg.to_string();
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "empty response".to_string()
    } else {
        trimmed.chars().take(160).collect()
    }
}

/// Fetches a fresh LiveKit JWT from `POST /api/token` using `x-api-key`.
async fn fetch_token(
    http: &reqwest::Client,
    cfg: &ClientConfig,
) -> Result<TokenResponse, TokenFetchError> {
    let base = cfg.server_url.trim().trim_end_matches('/');
    if base.is_empty() || (!base.starts_with("http://") && !base.starts_with("https://")) {
        return Err(TokenFetchError::Fatal(
            "Server URL must start with http:// or https://".to_string(),
        ));
    }

    let url = format!("{base}/api/token");
    let resp = http
        .post(&url)
        .header("x-api-key", cfg.api_key.trim())
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|err| TokenFetchError::Transient(format!("Token request failed: {err}")))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let detail = extract_error_detail(&body);
        if status.as_u16() == 400 || status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(TokenFetchError::Fatal(format!(
                "HTTP {}: {detail}",
                status.as_u16()
            )));
        }
        return Err(TokenFetchError::Transient(format!(
            "Token endpoint returned HTTP {status}: {detail}"
        )));
    }

    resp.json::<TokenResponse>()
        .await
        .map_err(|err| TokenFetchError::Transient(format!("Invalid token response JSON: {err}")))
}

/// Validates that the server-issued role & identity match the selected client operating mode.
fn validate_token_identity(cfg: &ClientConfig, token: &TokenResponse) -> Result<(), String> {
    match cfg.mode {
        OperatingMode::ObsBridge => {
            if token.role != "obs-bridge" {
                return Err(format!(
                    "API key role is '{}', but client mode is OBS Bridge",
                    token.role
                ));
            }
        }
        OperatingMode::VenueA | OperatingMode::VenueB => {
            if token.role != "venue" {
                return Err(format!(
                    "API key role is '{}', but client mode is {}",
                    token.role,
                    cfg.mode.display_name()
                ));
            }
            // Reject obvious Venue A / Venue B key mixups while still allowing custom
            // N-venue IDs (e.g. "hall-3") configured on the server.
            if cfg.mode.other_venue_id() == Some(token.identity.as_str()) {
                return Err(format!(
                    "API key belongs to '{}', but client mode is '{}'",
                    token.identity,
                    cfg.mode.as_str()
                ));
            }
        }
    }
    Ok(())
}

/// Determines whether a remote venue participant's track should currently feed
/// the local Venue Mode video/audio output (supports both 2-venue <50ms warm
/// standby and N-venue routing without interleaving multiple remotes).
fn is_selected_remote_venue(
    participant_id: &str,
    my_venue_id: &str,
    default_other_venue_id: Option<&str>,
    routing: &RoutingState,
) -> bool {
    if participant_id == my_venue_id {
        return false;
    }
    if routing.is_venue_receiving(my_venue_id) {
        routing.active_venue == participant_id
    } else {
        default_other_venue_id == Some(participant_id)
    }
}

fn combine_warnings(a: &Option<String>, b: &Option<String>) -> Option<String> {
    match (a, b) {
        (Some(x), Some(y)) => Some(format!("{x} | {y}")),
        (Some(x), None) => Some(x.clone()),
        (None, Some(y)) => Some(y.clone()),
        (None, None) => None,
    }
}

/// Supervises the LiveKit connection lifecycle with exponential backoff reconnect
/// (1s -> 2s -> 4s -> 8s -> 15s cap). Runs until `stop` is set to `true` or a
/// fatal configuration/authentication/duplicate-identity error occurs.
pub async fn run_livekit_supervisor(
    state: Arc<AppState>,
    ndi: Option<Arc<grafton_ndi::Ndi>>,
    stop: Arc<AtomicBool>,
) {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let mut attempt: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        let cfg = read_lock(&state.config).clone();
        if cfg.api_key.trim().is_empty() {
            *write_lock(&state.connection) =
                ConnectionStatus::Error("API key is required".to_string());
            return;
        }

        if attempt == 0 {
            *write_lock(&state.connection) = ConnectionStatus::Connecting;
        } else {
            *write_lock(&state.connection) = ConnectionStatus::Reconnecting { attempt };
        }

        info!(
            "Fetching token from {} (mode={}, attempt={})",
            cfg.server_url,
            cfg.mode.as_str(),
            attempt
        );

        let token_resp = match fetch_token(&http, &cfg).await {
            Ok(t) => t,
            Err(TokenFetchError::Fatal(msg)) => {
                error!("Fatal token error: {msg}");
                *write_lock(&state.connection) = ConnectionStatus::Error(msg);
                return;
            }
            Err(TokenFetchError::Transient(err)) => {
                warn!("Token fetch failed: {err}");
                attempt = attempt.saturating_add(1);
                let delay = BACKOFF_SECS[(attempt as usize - 1).min(BACKOFF_SECS.len() - 1)];
                *write_lock(&state.connection) = ConnectionStatus::Reconnecting { attempt };
                sleep_with_stop(Duration::from_secs(delay), &stop).await;
                continue;
            }
        };

        if let Err(mismatch_msg) = validate_token_identity(&cfg, &token_resp) {
            error!("API key / mode mismatch: {mismatch_msg}");
            *write_lock(&state.connection) = ConnectionStatus::Error(mismatch_msg);
            return;
        }

        if let Some(initial_state) = token_resp.state {
            *write_lock(&state.routing) = initial_state;
        }

        info!(
            "Connecting to LiveKit {} room={} as {} ({})",
            token_resp.livekit_url, token_resp.room_name, token_resp.identity, token_resp.role
        );

        let mut room_opts = RoomOptions::default();
        room_opts.auto_subscribe = true;
        room_opts.adaptive_stream = false;
        room_opts.dynacast = false;
        if cfg.force_relay {
            let mut rtc = RtcConfiguration::default();
            rtc.ice_transport_type = IceTransportsType::Relay;
            room_opts.rtc_config = rtc;
        }

        let (room, events) =
            match Room::connect(&token_resp.livekit_url, &token_resp.token, room_opts).await {
                Ok(res) => res,
                Err(err) => {
                    warn!("LiveKit connect failed: {err}");
                    attempt = attempt.saturating_add(1);
                    let delay = BACKOFF_SECS[(attempt as usize - 1).min(BACKOFF_SECS.len() - 1)];
                    *write_lock(&state.connection) = ConnectionStatus::Reconnecting { attempt };
                    sleep_with_stop(Duration::from_secs(delay), &stop).await;
                    continue;
                }
            };

        attempt = 0;
        *write_lock(&state.active_session_mode) = Some(cfg.mode);
        *write_lock(&state.active_venue_id) = if cfg.mode == OperatingMode::ObsBridge {
            None
        } else {
            Some(token_resp.identity.clone())
        };
        state.reconnect_required.store(false, Ordering::Relaxed);
        *write_lock(&state.audio_warning) = None;
        *write_lock(&state.connection) = ConnectionStatus::Connected;
        if let Some(parsed) = RoutingState::from_metadata_json(&room.metadata()) {
            *write_lock(&state.routing) = parsed;
        }

        info!("Connected to room '{}' as '{}'", room.name(), token_resp.identity);

        let session_stop = Arc::new(AtomicBool::new(false));
        let combined_stop = Arc::clone(&session_stop);
        let outer_stop = Arc::clone(&stop);
        let stop_watcher = tokio::spawn(async move {
            while !combined_stop.load(Ordering::Relaxed) {
                if outer_stop.load(Ordering::Relaxed) {
                    combined_stop.store(true, Ordering::Relaxed);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });

        let session_end = run_active_session(
            room,
            events,
            &cfg,
            token_resp.identity.clone(),
            Arc::clone(&state),
            ndi.clone(),
            Arc::clone(&session_stop),
        )
        .await;

        session_stop.store(true, Ordering::Relaxed);
        stop_watcher.abort();
        let _ = stop_watcher.await;

        *write_lock(&state.active_session_mode) = None;
        *write_lock(&state.active_venue_id) = None;
        state.reconnect_required.store(false, Ordering::Relaxed);
        *write_lock(&state.audio_warning) = None;
        *write_lock(&state.capture_warning) = None;
        state.venue_remote_frame.clear();
        state.obs_frame_a.clear();
        state.obs_frame_b.clear();
        state.obs_online_a.store(false, Ordering::Relaxed);
        state.obs_online_b.store(false, Ordering::Relaxed);
        state.obs_audio_connected_a.store(false, Ordering::Relaxed);
        state.obs_audio_connected_b.store(false, Ordering::Relaxed);
        state.obs_fps_a_x10.store(0, Ordering::Relaxed);
        state.obs_fps_b_x10.store(0, Ordering::Relaxed);
        state.outgoing_fps_x10.store(0, Ordering::Relaxed);
        state.playback_enabled.store(false, Ordering::Relaxed);
        state.mic_auto_muted.store(false, Ordering::Relaxed);
        state.mic_meter.reset();
        state.incoming_meter.reset();
        state.obs_meter_a.reset();
        state.obs_meter_b.reset();

        if stop.load(Ordering::Relaxed) {
            break;
        }

        if let SessionEnd::Fatal(msg) = session_end {
            error!("Fatal LiveKit session end: {msg}");
            *write_lock(&state.connection) = ConnectionStatus::Error(msg);
            return;
        }

        attempt = attempt.saturating_add(1);
        let delay = BACKOFF_SECS[(attempt as usize - 1).min(BACKOFF_SECS.len() - 1)];
        *write_lock(&state.connection) = ConnectionStatus::Reconnecting { attempt };
        warn!("LiveKit session ended; reconnecting in {delay}s...");
        sleep_with_stop(Duration::from_secs(delay), &stop).await;
    }

    *write_lock(&state.connection) = ConnectionStatus::Disconnected;
}

async fn sleep_with_stop(dur: Duration, stop: &Arc<AtomicBool>) {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn run_active_session(
    room: Room,
    mut events: tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
    cfg: &ClientConfig,
    session_identity: String,
    state: Arc<AppState>,
    ndi: Option<Arc<grafton_ndi::Ndi>>,
    stop: Arc<AtomicBool>,
) -> SessionEnd {
    let is_obs = cfg.mode == OperatingMode::ObsBridge;
    let embed_audio_flag = Arc::new(AtomicBool::new(if is_obs {
        true
    } else {
        cfg.embed_audio_in_ndi
    }));
    let delay_ms_atomic = Arc::new(AtomicU32::new(cfg.audio_delay_ms));
    let playback_flag = Arc::new(AtomicBool::new(false));
    let use_tone_flag = Arc::new(AtomicBool::new(
        cfg.video_source_kind == VideoSourceKind::TestPattern && cfg.test_pattern_tone,
    ));

    // Audio fan-out producers for playback & NDI output
    let cpal_out_prod: Arc<std::sync::Mutex<Option<AudioProd>>> =
        Arc::new(std::sync::Mutex::new(None));
    let venue_ndi_audio_prod: Arc<std::sync::Mutex<Option<AudioProd>>> =
        Arc::new(std::sync::Mutex::new(None));
    let obs_ndi_audio_prod_a: Arc<std::sync::Mutex<Option<AudioProd>>> =
        Arc::new(std::sync::Mutex::new(None));
    let obs_ndi_audio_prod_b: Arc<std::sync::Mutex<Option<AudioProd>>> =
        Arc::new(std::sync::Mutex::new(None));
    let in_cons_shared: Arc<std::sync::Mutex<Option<AudioCons>>> =
        Arc::new(std::sync::Mutex::new(None));

    let mut audio_out_handle: Option<AudioOutputHandle> = None;
    let mut audio_in_handle: Option<AudioInputHandle> = None;
    let mut audio_in_warn: Option<String> = None;
    let mut audio_out_warn: Option<String> = None;
    let mut active_audio_in_dev = cfg.audio_input_device.clone();
    let mut active_audio_in_ch = cfg.audio_input_channel;
    let mut active_audio_out_dev = cfg.audio_output_device.clone();
    let mut active_use_tone = use_tone_flag.load(Ordering::Relaxed);
    let mut audio_in_retry = ReconnectThrottle::new(Duration::from_secs(2));
    let mut audio_out_retry = ReconnectThrottle::new(Duration::from_secs(2));

    let mut ndi_threads = Vec::new();
    let mut local_threads = Vec::new();
    let mut session_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let mut active_tracks: HashMap<TrackSid, TrackTaskEntry> = HashMap::new();

    // Shared audio ringbufs & NDI outputs
    if is_obs {
        let (pa, ca) = create_audio_ring(AUDIO_RING_CAPACITY);
        let (pb, cb) = create_audio_ring(AUDIO_RING_CAPACITY);
        *obs_ndi_audio_prod_a.lock().unwrap_or_else(|e| e.into_inner()) = Some(pa);
        *obs_ndi_audio_prod_b.lock().unwrap_or_else(|e| e.into_inner()) = Some(pb);

        if let Some(ndi_rt) = ndi.clone() {
            let slot_a = Arc::clone(&state.obs_frame_a);
            let slot_a_gate = Arc::clone(&slot_a);
            let audio_a_gate = Arc::clone(&state);
            if let Some(h) = spawn_ndi_output_thread(
                Arc::clone(&ndi_rt),
                NdiOutputWorkerConfig {
                    stream_name: cfg.obs_ndi_name_a.clone(),
                    frame_slot: slot_a,
                    audio_cons: Some(ca),
                    live_gate: Arc::new(move || slot_a_gate.is_fresh(STALE_FRAME_TIMEOUT)),
                    audio_gate: Arc::new(move || {
                        audio_a_gate.obs_audio_connected_a.load(Ordering::Relaxed)
                    }),
                    embed_audio: Arc::new(AtomicBool::new(true)),
                    stop: Arc::clone(&stop),
                },
            ) {
                ndi_threads.push(h);
            }

            let slot_b = Arc::clone(&state.obs_frame_b);
            let slot_b_gate = Arc::clone(&slot_b);
            let audio_b_gate = Arc::clone(&state);
            if let Some(h) = spawn_ndi_output_thread(
                ndi_rt,
                NdiOutputWorkerConfig {
                    stream_name: cfg.obs_ndi_name_b.clone(),
                    frame_slot: slot_b,
                    audio_cons: Some(cb),
                    live_gate: Arc::new(move || slot_b_gate.is_fresh(STALE_FRAME_TIMEOUT)),
                    audio_gate: Arc::new(move || {
                        audio_b_gate.obs_audio_connected_b.load(Ordering::Relaxed)
                    }),
                    embed_audio: Arc::new(AtomicBool::new(true)),
                    stop: Arc::clone(&stop),
                },
            ) {
                ndi_threads.push(h);
            }
        }
    } else {
        // Venue mode: local cpal output (unless --no-audio-io) + single NDI output
        if !cfg.no_audio_io {
            let (p_cpal, c_cpal) = create_audio_ring(AUDIO_RING_CAPACITY);
            *cpal_out_prod.lock().unwrap_or_else(|e| e.into_inner()) = Some(p_cpal);

            let (out_handle, out_warn) = open_audio_output(
                &cfg.audio_output_device,
                c_cpal,
                Arc::clone(&delay_ms_atomic),
                Arc::clone(&playback_flag),
            );
            audio_out_handle = out_handle;
            audio_out_warn = out_warn;
        } else {
            info!("Host audio I/O disabled (--no-audio-io)");
        }

        let (p_ndi, c_ndi) = create_audio_ring(AUDIO_RING_CAPACITY);
        *venue_ndi_audio_prod
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(p_ndi);

        if let Some(ndi_rt) = ndi.clone() {
            let state_gate = Arc::clone(&state);
            let ndi_audio_gate = Arc::clone(&playback_flag);
            if let Some(h) = spawn_ndi_output_thread(
                ndi_rt,
                NdiOutputWorkerConfig {
                    stream_name: cfg.ndi_output_name.clone(),
                    frame_slot: Arc::clone(&state.venue_remote_frame),
                    audio_cons: Some(c_ndi),
                    live_gate: Arc::new(move || state_gate.should_output_live_venue_video()),
                    audio_gate: Arc::new(move || ndi_audio_gate.load(Ordering::Relaxed)),
                    embed_audio: Arc::clone(&embed_audio_flag),
                    stop: Arc::clone(&stop),
                },
            ) {
                ndi_threads.push(h);
            }
        }

        // EchoGuard uses the server-issued venue identity for this session.
        let guard_state = Arc::clone(&state);
        let guard_stop = Arc::clone(&stop);
        let guard_playback = Arc::clone(&playback_flag);
        let my_venue_id = session_identity.clone();
        let unmute_guard_ms = cfg.unmute_guard_ms;

        // Publish local video & audio tracks
        let video_source = NativeVideoSource::new(
            VideoResolution {
                width: FRAME_WIDTH as u32,
                height: FRAME_HEIGHT as u32,
            },
            false,
        );
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions {
                echo_cancellation: false, // Intentionally disabled for Biamp Tesira
                noise_suppression: false,
                auto_gain_control: false,
            },
            AUDIO_SAMPLE_RATE,
            1,
            100, // Keep internal WebRTC audio queue compact (100 ms) for tight mute/unmute transitions
        );

        let local_video = LocalVideoTrack::create_video_track(
            "venue-video",
            RtcVideoSource::Native(video_source.clone()),
        );
        let local_audio = LocalAudioTrack::create_audio_track(
            "venue-audio",
            RtcAudioSource::Native(audio_source.clone()),
        );

        let codec = match cfg.video_codec {
            VideoCodecChoice::Vp8 => VideoCodec::VP8,
            VideoCodecChoice::H264 => VideoCodec::H264,
        };

        let video_opts = TrackPublishOptions {
            source: TrackSource::Camera,
            video_codec: codec,
            simulcast: true,
            fec: FecProtection::DISABLED, // FlexFEC disabled on simulcast tracks
            video_encoding: Some(VideoEncoding {
                max_bitrate: 2_500_000,
                max_framerate: 30.0,
            }),
            ..Default::default()
        };

        let audio_opts = TrackPublishOptions {
            source: TrackSource::Microphone,
            audio_encoding: Some(AudioEncoding {
                max_bitrate: 64_000,
            }),
            dtx: false,
            red: true,
            ..Default::default()
        };

        if let Err(err) = room
            .local_participant()
            .publish_track(LocalTrack::Video(local_video), video_opts)
            .await
        {
            error!("Failed to publish local video track: {err}");
        }

        let audio_pub = match room
            .local_participant()
            .publish_track(LocalTrack::Audio(local_audio), audio_opts)
            .await
        {
            Ok(p) => Some(p),
            Err(err) => {
                error!("Failed to publish local audio track: {err}");
                None
            }
        };

        // If another venue is already live when we join, mute immediately BEFORE
        // starting audio capture or enabling playback to prevent any feedback burst.
        let initial_routing = read_lock(&state.routing).clone();
        let initial_muted = initial_routing.should_auto_mute(&my_venue_id);
        if initial_muted {
            state.mic_auto_muted.store(true, Ordering::Relaxed);
            if let Some(ref pub_handle) = audio_pub {
                pub_handle.mute();
                info!("Auto-muted local mic immediately on join (receiving active remote venue)");
            }
        }

        // Start dedicated video capture thread (NDI / OS Camera / Test Pattern)
        let cap_state = Arc::clone(&state);
        let cap_stop = Arc::clone(&stop);
        let cap_ndi = ndi.clone();
        let cap_cfg = cfg.clone();
        let cap_label = session_identity.clone();
        if let Ok(vh) = thread::Builder::new()
            .name("video-capture".to_string())
            .spawn(move || {
                run_video_capture_loop(
                    video_source,
                    cap_cfg,
                    cap_label,
                    cap_state,
                    cap_ndi,
                    cap_stop,
                );
            })
        {
            local_threads.push(vh);
        }

        // Start cpal mic input capture (unless synthetic test tone or --no-audio-io is active)
        if !active_use_tone && !cfg.no_audio_io {
            let (in_prod, in_cons) = create_audio_ring(AUDIO_RING_CAPACITY);
            *in_cons_shared.lock().unwrap_or_else(|e| e.into_inner()) = Some(in_cons);
            let (in_handle, in_warn) = open_audio_input(
                &cfg.audio_input_device,
                cfg.audio_input_channel,
                in_prod,
                Arc::clone(&state.mic_meter),
                Arc::clone(&state.mic_auto_muted),
            );
            audio_in_handle = in_handle;
            audio_in_warn = in_warn;
        }
        *write_lock(&state.audio_warning) = combine_warnings(&audio_in_warn, &audio_out_warn);

        // Mic publish loop: driven by cpal's hardware clock when live (no dual-clock
        // drift), with clean 10ms monotonic pacing during mute / test tone / missing mic.
        let mic_state = Arc::clone(&state);
        let mic_stop = Arc::clone(&stop);
        let mic_mode_label = session_identity.clone();
        let mic_audio_source = audio_source.clone();
        let mic_in_cons = Arc::clone(&in_cons_shared);
        let mic_use_tone = Arc::clone(&use_tone_flag);
        session_tasks.push(tokio::spawn(async move {
            let mut tone = TestToneGenerator::new(&mic_mode_label);
            let mut frame_i16 = vec![0i16; 480]; // 10ms @ 48kHz
            let silence_i16 = vec![0i16; 480];
            let mut next_paced_tick = tokio::time::Instant::now();
            let mut last_live_frame_at = Instant::now();
            let mut was_live_mic = false;

            while !mic_stop.load(Ordering::Relaxed) {
                let auto_muted = mic_state.mic_auto_muted.load(Ordering::Relaxed);
                let use_tone = mic_use_tone.load(Ordering::Relaxed);

                if auto_muted {
                    was_live_mic = false;
                    mic_state.mic_meter.reset();
                    {
                        let mut guard = mic_in_cons.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(cons) = guard.as_mut() {
                            while cons.try_pop().is_some() {}
                        }
                    }

                    let af = AudioFrame {
                        data: silence_i16.as_slice().into(),
                        sample_rate: AUDIO_SAMPLE_RATE,
                        num_channels: 1,
                        samples_per_channel: 480,
                    };
                    let _ = mic_audio_source.capture_frame(&af).await;
                    advance_10ms_tick(&mut next_paced_tick).await;
                    continue;
                }

                if use_tone {
                    was_live_mic = false;
                    {
                        let mut guard = mic_in_cons.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(cons) = guard.as_mut() {
                            while cons.try_pop().is_some() {}
                        }
                    }
                    tone.fill_i16(&mut frame_i16, AUDIO_SAMPLE_RATE);
                    mic_state.mic_meter.update_from_i16(&frame_i16);

                    let af = AudioFrame {
                        data: frame_i16.as_slice().into(),
                        sample_rate: AUDIO_SAMPLE_RATE,
                        num_channels: 1,
                        samples_per_channel: 480,
                    };
                    let _ = mic_audio_source.capture_frame(&af).await;
                    advance_10ms_tick(&mut next_paced_tick).await;
                    continue;
                }

                if !was_live_mic {
                    was_live_mic = true;
                    last_live_frame_at = Instant::now();
                }

                let pulled_480 = {
                    let mut guard = mic_in_cons.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cons) = guard.as_mut() {
                        if cons.occupied_len() > MAX_MIC_RING_SAMPLES {
                            let to_drop = cons
                                .occupied_len()
                                .saturating_sub(TARGET_MIC_RING_SAMPLES);
                            for _ in 0..to_drop {
                                let _ = cons.try_pop();
                            }
                        }
                        if cons.occupied_len() >= 480 {
                            for s in frame_i16.iter_mut() {
                                let f = cons.try_pop().unwrap_or(0.0);
                                *s = (f.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                            }
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };

                if pulled_480 {
                    last_live_frame_at = Instant::now();
                    let af = AudioFrame {
                        data: frame_i16.as_slice().into(),
                        sample_rate: AUDIO_SAMPLE_RATE,
                        num_channels: 1,
                        samples_per_channel: 480,
                    };
                    let _ = mic_audio_source.capture_frame(&af).await;
                } else if last_live_frame_at.elapsed() >= Duration::from_millis(25) {
                    // Fallback keepalive silence when no mic device is producing samples
                    last_live_frame_at = Instant::now();
                    let af = AudioFrame {
                        data: silence_i16.as_slice().into(),
                        sample_rate: AUDIO_SAMPLE_RATE,
                        num_channels: 1,
                        samples_per_channel: 480,
                    };
                    let _ = mic_audio_source.capture_frame(&af).await;
                } else {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }));

        // Deterministic echo-prevention + unmute guard loop (10ms resolution)
        let guard_audio_source = audio_source.clone();
        session_tasks.push(tokio::spawn(async move {
            let mut guard = EchoGuard::new_with_initial_state(unmute_guard_ms, initial_muted);
            let mut last_muted = initial_muted;
            let mut ticker = tokio::time::interval(Duration::from_millis(10));
            while !guard_stop.load(Ordering::Relaxed) {
                ticker.tick().await;
                let routing = read_lock(&guard_state.routing).clone();
                let local_blackout = guard_state.local_blackout.load(Ordering::Relaxed);
                let is_receiving = routing.is_venue_receiving(&my_venue_id);
                let (mic_muted, playback_on) = guard.update(
                    is_receiving,
                    routing.auto_mute_receiving_venue,
                    local_blackout,
                    Instant::now(),
                );

                // Strictly order transitions:
                // 1) Entering receiving mode: mute published mic BEFORE enabling PA playback.
                if mic_muted && !last_muted {
                    guard_state.mic_auto_muted.store(true, Ordering::Relaxed);
                    guard_audio_source.clear_buffer();
                    if let Some(ref pub_handle) = audio_pub {
                        pub_handle.mute();
                        info!("Auto-muted local mic (receiving active remote venue)");
                    }
                    last_muted = true;
                }

                // 2) Update local PA & NDI playback gate.
                guard_state
                    .playback_enabled
                    .store(playback_on, Ordering::Relaxed);
                guard_playback.store(playback_on, Ordering::Relaxed);

                // 3) Leaving receiving mode: unmute mic ONLY after playback was cut and guard elapsed.
                if !mic_muted && last_muted {
                    guard_state.mic_auto_muted.store(false, Ordering::Relaxed);
                    guard_audio_source.clear_buffer();
                    if let Some(ref pub_handle) = audio_pub {
                        pub_handle.unmute();
                        info!("Unmuted local mic after {unmute_guard_ms}ms PA guard");
                    }
                    last_muted = false;
                }
            }
        }));
    }

    // Subscribe to existing participants' tracks on join (deduplicated by TrackSid)
    for participant in room.remote_participants().values() {
        let pid = participant.identity().to_string();
        for pub_handle in participant.track_publications().values() {
            if pub_handle.kind() == TrackKind::Video {
                pub_handle.set_video_quality(VideoQuality::High);
            }
            if let Some(track) = pub_handle.track() {
                register_remote_track_task(
                    &mut active_tracks,
                    pub_handle.sid(),
                    pid.clone(),
                    track,
                    cfg,
                    &session_identity,
                    &state,
                    &stop,
                    &cpal_out_prod,
                    &venue_ndi_audio_prod,
                    &obs_ndi_audio_prod_a,
                    &obs_ndi_audio_prod_b,
                );
            }
        }
    }

    let mut session_end = SessionEnd::Reconnect;

    // Main room event loop
    while !stop.load(Ordering::Relaxed) {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                // Keep live config flags synced and detect non-hot-reloadable changes
                let cur = read_lock(&state.config).clone();
                delay_ms_atomic.store(cur.audio_delay_ms, Ordering::Relaxed);

                let needs_reconnect = cur.mode != cfg.mode
                    || cur.server_url.trim() != cfg.server_url.trim()
                    || cur.api_key.trim() != cfg.api_key.trim()
                    || cur.force_relay != cfg.force_relay
                    || if is_obs {
                        cur.obs_ndi_name_a != cfg.obs_ndi_name_a
                            || cur.obs_ndi_name_b != cfg.obs_ndi_name_b
                            || cur.obs_venue_a_id != cfg.obs_venue_a_id
                            || cur.obs_venue_b_id != cfg.obs_venue_b_id
                    } else {
                        cur.video_codec != cfg.video_codec
                            || cur.ndi_output_name != cfg.ndi_output_name
                            || cur.unmute_guard_ms != cfg.unmute_guard_ms
                    };
                state.reconnect_required.store(needs_reconnect, Ordering::Relaxed);

                if is_obs {
                    state.obs_online_a.store(
                        state.obs_frame_a.is_fresh(STALE_FRAME_TIMEOUT),
                        Ordering::Relaxed,
                    );
                    state.obs_online_b.store(
                        state.obs_frame_b.is_fresh(STALE_FRAME_TIMEOUT),
                        Ordering::Relaxed,
                    );
                } else {
                    embed_audio_flag.store(cur.embed_audio_in_ndi, Ordering::Relaxed);

                    // Hot-reload test-tone toggle and audio input device/channel, plus auto-recover on stream error
                    let want_tone = cur.video_source_kind == VideoSourceKind::TestPattern
                        && cur.test_pattern_tone;
                    use_tone_flag.store(want_tone, Ordering::Relaxed);

                    if want_tone || cur.no_audio_io {
                        if audio_in_handle.is_some() || audio_in_warn.is_some() {
                            audio_in_handle = None;
                            *in_cons_shared.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            audio_in_warn = None;
                            audio_in_retry.reset();
                            *write_lock(&state.audio_warning) =
                                combine_warnings(&audio_in_warn, &audio_out_warn);
                        }
                        active_use_tone = want_tone;
                    } else {
                        let in_cfg_changed = active_use_tone
                            || cur.audio_input_device != active_audio_in_dev
                            || cur.audio_input_channel != active_audio_in_ch;
                        let in_errored = audio_in_handle
                            .as_ref()
                            .is_some_and(|h| h.errored.load(Ordering::Relaxed));

                        if in_cfg_changed {
                            audio_in_retry.reset();
                        }
                        if in_cfg_changed || in_errored || audio_in_handle.is_none() {
                            if audio_in_retry.should_attempt() {
                                if in_errored {
                                    warn!("Audio input stream errored — reopening device...");
                                }
                                // Drop previous stream first so exclusive audio backends release the device
                                drop(audio_in_handle.take());
                                let (new_prod, new_cons) = create_audio_ring(AUDIO_RING_CAPACITY);
                                *in_cons_shared.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(new_cons);
                                let (new_handle, new_warn) = open_audio_input(
                                    &cur.audio_input_device,
                                    cur.audio_input_channel,
                                    new_prod,
                                    Arc::clone(&state.mic_meter),
                                    Arc::clone(&state.mic_auto_muted),
                                );
                                audio_in_handle = new_handle;
                                audio_in_warn = new_warn;
                                active_audio_in_dev = cur.audio_input_device.clone();
                                active_audio_in_ch = cur.audio_input_channel;
                                active_use_tone = false;
                                *write_lock(&state.audio_warning) =
                                    combine_warnings(&audio_in_warn, &audio_out_warn);
                            }
                        }
                    }

                    // Hot-reload audio output device + auto-recover on stream error (unless --no-audio-io)
                    if !cur.no_audio_io {
                        let out_cfg_changed = cur.audio_output_device != active_audio_out_dev;
                        let out_errored = audio_out_handle
                            .as_ref()
                            .is_some_and(|h| h.errored.load(Ordering::Relaxed));
                        if out_cfg_changed {
                            audio_out_retry.reset();
                        }
                        if out_cfg_changed || out_errored || audio_out_handle.is_none() {
                            if audio_out_retry.should_attempt() {
                                if out_errored {
                                    warn!("Audio output stream errored — reopening device...");
                                }
                                drop(audio_out_handle.take());
                                let (new_prod, new_cons) = create_audio_ring(AUDIO_RING_CAPACITY);
                                *cpal_out_prod.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(new_prod);
                                let (new_handle, new_warn) = open_audio_output(
                                    &cur.audio_output_device,
                                    new_cons,
                                    Arc::clone(&delay_ms_atomic),
                                    Arc::clone(&playback_flag),
                                );
                                audio_out_handle = new_handle;
                                audio_out_warn = new_warn;
                                active_audio_out_dev = cur.audio_output_device.clone();
                                *write_lock(&state.audio_warning) =
                                    combine_warnings(&audio_in_warn, &audio_out_warn);
                            }
                        }
                    }
                }
            }
            maybe_evt = events.recv() => {
                let Some(evt) = maybe_evt else { break };
                match evt {
                    RoomEvent::RoomMetadataChanged { metadata, .. } => {
                        if let Some(parsed) = RoutingState::from_metadata_json(&metadata) {
                            info!(
                                "Routing state updated: activeVenue={} autoMute={}",
                                parsed.active_venue, parsed.auto_mute_receiving_venue
                            );
                            let prev_active = read_lock(&state.routing).active_venue.clone();
                            *write_lock(&state.routing) = parsed.clone();
                            // Clear stale frame when switching to a different remote speaker in N-venue mode
                            if !is_obs && prev_active != parsed.active_venue && parsed.is_venue_receiving(&session_identity) {
                                state.venue_remote_frame.clear();
                            }
                        }
                    }
                    RoomEvent::TrackSubscribed { track, publication, participant } => {
                        if publication.kind() == TrackKind::Video {
                            // Always stay subscribed to HIGH layer for instant <50ms switching
                            publication.set_video_quality(VideoQuality::High);
                        }
                        register_remote_track_task(
                            &mut active_tracks,
                            publication.sid(),
                            participant.identity().to_string(),
                            track,
                            cfg,
                            &session_identity,
                            &state,
                            &stop,
                            &cpal_out_prod,
                            &venue_ndi_audio_prod,
                            &obs_ndi_audio_prod_a,
                            &obs_ndi_audio_prod_b,
                        );
                    }
                    RoomEvent::TrackUnsubscribed { publication, participant, .. } => {
                        let sid = publication.sid();
                        let pid = participant.identity().to_string();
                        if let Some(entry) = active_tracks.remove(&sid) {
                            entry.handle.abort();
                        }
                        clear_track_indicators(&state, cfg, is_obs, &session_identity, &pid, publication.kind());
                    }
                    RoomEvent::TrackMuted { participant, publication } => {
                        if publication.kind() == TrackKind::Audio {
                            let pid = participant.identity().to_string();
                            reset_audio_meter_for_participant(&state, cfg, is_obs, &session_identity, &pid);
                        }
                    }
                    RoomEvent::ParticipantDisconnected(participant) => {
                        let id = participant.identity().to_string();
                        info!("Remote participant disconnected: {id}");
                        let sids_to_remove: Vec<TrackSid> = active_tracks
                            .iter()
                            .filter(|(_, e)| e.participant_id == id)
                            .map(|(sid, _)| sid.clone())
                            .collect();
                        for sid in sids_to_remove {
                            if let Some(entry) = active_tracks.remove(&sid) {
                                entry.handle.abort();
                            }
                        }
                        clear_participant_state(&state, cfg, is_obs, &session_identity, &id);
                    }
                    RoomEvent::Reconnecting => {
                        warn!("LiveKit SDK reconnecting...");
                        *write_lock(&state.connection) = ConnectionStatus::Reconnecting { attempt: 1 };
                    }
                    RoomEvent::Reconnected => {
                        info!("LiveKit SDK reconnected — reconciling remote participants");
                        *write_lock(&state.connection) = ConnectionStatus::Connected;
                        if let Some(parsed) = RoutingState::from_metadata_json(&room.metadata()) {
                            *write_lock(&state.routing) = parsed;
                        }

                        // Collect currently present remote track SIDs and participant IDs
                        let mut live_sids: HashSet<TrackSid> = HashSet::new();
                        let mut live_participants: HashSet<String> = HashSet::new();
                        for participant in room.remote_participants().values() {
                            let pid = participant.identity().to_string();
                            live_participants.insert(pid.clone());
                            for pub_handle in participant.track_publications().values() {
                                if pub_handle.kind() == TrackKind::Video {
                                    pub_handle.set_video_quality(VideoQuality::High);
                                }
                                if let Some(track) = pub_handle.track() {
                                    live_sids.insert(pub_handle.sid());
                                    register_remote_track_task(
                                        &mut active_tracks,
                                        pub_handle.sid(),
                                        pid.clone(),
                                        track,
                                        cfg,
                                        &session_identity,
                                        &state,
                                        &stop,
                                        &cpal_out_prod,
                                        &venue_ndi_audio_prod,
                                        &obs_ndi_audio_prod_a,
                                        &obs_ndi_audio_prod_b,
                                    );
                                }
                            }
                        }

                        // Abort and clean up tracks/participants that vanished during outage
                        let stale_sids: Vec<TrackSid> = active_tracks
                            .keys()
                            .filter(|sid| !live_sids.contains(*sid))
                            .cloned()
                            .collect();
                        for sid in stale_sids {
                            if let Some(entry) = active_tracks.remove(&sid) {
                                entry.handle.abort();
                                clear_track_indicators(
                                    &state,
                                    cfg,
                                    is_obs,
                                    &session_identity,
                                    &entry.participant_id,
                                    entry.kind,
                                );
                            }
                        }

                        if is_obs {
                            if !live_participants.contains(&cfg.obs_venue_a_id) {
                                clear_participant_state(&state, cfg, true, &session_identity, &cfg.obs_venue_a_id);
                            }
                            if !live_participants.contains(&cfg.obs_venue_b_id) {
                                clear_participant_state(&state, cfg, true, &session_identity, &cfg.obs_venue_b_id);
                            }
                        }
                    }
                    RoomEvent::Disconnected { reason } => {
                        match reason {
                            livekit::DisconnectReason::DuplicateIdentity => {
                                warn!("LiveKit room disconnected: duplicate identity");
                                session_end = SessionEnd::Fatal(
                                    "Duplicate identity: another client connected with the same API key"
                                        .to_string(),
                                );
                            }
                            livekit::DisconnectReason::ParticipantRemoved => {
                                warn!("LiveKit room disconnected: participant removed by server");
                                session_end = SessionEnd::Fatal(
                                    "Removed from conference room by server".to_string(),
                                );
                            }
                            other => {
                                warn!("LiveKit room disconnected: {other:?}");
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    stop.store(true, Ordering::Relaxed);

    // Abort and await all spawned async tasks BEFORE returning so none can race
    // with post-session AppState cleanup.
    for (_, entry) in active_tracks.drain() {
        entry.handle.abort();
        let _ = entry.handle.await;
    }
    for task in session_tasks {
        task.abort();
        let _ = task.await;
    }

    let _ = room.close().await;
    drop(audio_in_handle);
    drop(audio_out_handle);
    for h in ndi_threads {
        let _ = h.join();
    }
    for h in local_threads {
        let _ = h.join();
    }

    session_end
}

async fn advance_10ms_tick(next_tick: &mut tokio::time::Instant) {
    let now = tokio::time::Instant::now();
    *next_tick += Duration::from_millis(10);
    if *next_tick > now {
        tokio::time::sleep_until(*next_tick).await;
    } else if now.duration_since(*next_tick) > Duration::from_millis(100) {
        *next_tick = now;
    }
}

fn reset_audio_meter_for_participant(
    state: &Arc<AppState>,
    cfg: &ClientConfig,
    is_obs: bool,
    session_identity: &str,
    participant_id: &str,
) {
    if is_obs {
        if participant_id == cfg.obs_venue_a_id {
            state.obs_meter_a.reset();
        } else if participant_id == cfg.obs_venue_b_id {
            state.obs_meter_b.reset();
        }
    } else {
        let routing = read_lock(&state.routing).clone();
        if is_selected_remote_venue(
            participant_id,
            session_identity,
            cfg.mode.other_venue_id(),
            &routing,
        ) {
            state.incoming_meter.reset();
        }
    }
}

fn clear_track_indicators(
    state: &Arc<AppState>,
    cfg: &ClientConfig,
    is_obs: bool,
    session_identity: &str,
    participant_id: &str,
    kind: TrackKind,
) {
    if is_obs {
        if participant_id == cfg.obs_venue_a_id {
            match kind {
                TrackKind::Video => {
                    state.obs_frame_a.clear();
                    state.obs_online_a.store(false, Ordering::Relaxed);
                    state.obs_fps_a_x10.store(0, Ordering::Relaxed);
                }
                TrackKind::Audio => {
                    state.obs_audio_connected_a.store(false, Ordering::Relaxed);
                    state.obs_meter_a.reset();
                }
            }
        } else if participant_id == cfg.obs_venue_b_id {
            match kind {
                TrackKind::Video => {
                    state.obs_frame_b.clear();
                    state.obs_online_b.store(false, Ordering::Relaxed);
                    state.obs_fps_b_x10.store(0, Ordering::Relaxed);
                }
                TrackKind::Audio => {
                    state.obs_audio_connected_b.store(false, Ordering::Relaxed);
                    state.obs_meter_b.reset();
                }
            }
        }
    } else {
        let routing = read_lock(&state.routing).clone();
        if is_selected_remote_venue(
            participant_id,
            session_identity,
            cfg.mode.other_venue_id(),
            &routing,
        ) {
            match kind {
                TrackKind::Video => state.venue_remote_frame.clear(),
                TrackKind::Audio => state.incoming_meter.reset(),
            }
        }
    }
}

fn clear_participant_state(
    state: &Arc<AppState>,
    cfg: &ClientConfig,
    is_obs: bool,
    session_identity: &str,
    participant_id: &str,
) {
    clear_track_indicators(
        state,
        cfg,
        is_obs,
        session_identity,
        participant_id,
        TrackKind::Video,
    );
    clear_track_indicators(
        state,
        cfg,
        is_obs,
        session_identity,
        participant_id,
        TrackKind::Audio,
    );
}

#[allow(clippy::too_many_arguments)]
fn register_remote_track_task(
    active_tracks: &mut HashMap<TrackSid, TrackTaskEntry>,
    track_sid: TrackSid,
    participant_id: String,
    track: RemoteTrack,
    cfg: &ClientConfig,
    session_identity: &str,
    state: &Arc<AppState>,
    stop: &Arc<AtomicBool>,
    cpal_out_prod: &Arc<std::sync::Mutex<Option<AudioProd>>>,
    venue_ndi_audio_prod: &Arc<std::sync::Mutex<Option<AudioProd>>>,
    obs_ndi_audio_prod_a: &Arc<std::sync::Mutex<Option<AudioProd>>>,
    obs_ndi_audio_prod_b: &Arc<std::sync::Mutex<Option<AudioProd>>>,
) {
    if active_tracks.contains_key(&track_sid) {
        return;
    }

    let kind = match &track {
        RemoteTrack::Video(_) => TrackKind::Video,
        RemoteTrack::Audio(_) => TrackKind::Audio,
    };

    if let Some(handle) = spawn_remote_track_task(
        participant_id.clone(),
        track,
        cfg.clone(),
        session_identity.to_string(),
        Arc::clone(state),
        Arc::clone(stop),
        Arc::clone(cpal_out_prod),
        Arc::clone(venue_ndi_audio_prod),
        Arc::clone(obs_ndi_audio_prod_a),
        Arc::clone(obs_ndi_audio_prod_b),
    ) {
        active_tracks.insert(
            track_sid,
            TrackTaskEntry {
                participant_id,
                kind,
                handle,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_remote_track_task(
    participant_id: String,
    track: RemoteTrack,
    cfg: ClientConfig,
    session_identity: String,
    state: Arc<AppState>,
    stop: Arc<AtomicBool>,
    cpal_out_prod: Arc<std::sync::Mutex<Option<AudioProd>>>,
    venue_ndi_audio_prod: Arc<std::sync::Mutex<Option<AudioProd>>>,
    obs_ndi_audio_prod_a: Arc<std::sync::Mutex<Option<AudioProd>>>,
    obs_ndi_audio_prod_b: Arc<std::sync::Mutex<Option<AudioProd>>>,
) -> Option<tokio::task::JoinHandle<()>> {
    let is_obs = cfg.mode == OperatingMode::ObsBridge;
    let default_other_venue = cfg.mode.other_venue_id();

    let target_slot: Option<(Arc<FrameSlot>, bool)> = if is_obs {
        if participant_id == cfg.obs_venue_a_id {
            Some((Arc::clone(&state.obs_frame_a), true))
        } else if participant_id == cfg.obs_venue_b_id {
            Some((Arc::clone(&state.obs_frame_b), false))
        } else {
            None
        }
    } else if participant_id != session_identity {
        Some((Arc::clone(&state.venue_remote_frame), true))
    } else {
        None
    };

    match track {
        RemoteTrack::Video(video_track) => {
            let (slot, is_a) = target_slot?;
            let handle = tokio::spawn(async move {
                let mut stream = NativeVideoStream::new(video_track.rtc_track());
                // Offload CPU-heavy I420 -> UYVY conversion off Tokio async worker threads.
                // Bounded capacity=1 drops stale frames rather than queueing latency.
                let (frame_tx, frame_rx) = mpsc::sync_channel::<BoxVideoFrame>(1);

                let worker_state = Arc::clone(&state);
                let worker_stop = Arc::clone(&stop);
                let worker_pid = participant_id.clone();
                let worker_my_id = session_identity.clone();
                let converter = tokio::task::spawn_blocking(move || {
                    let frame_bytes = FRAME_WIDTH * FRAME_HEIGHT * 2;
                    let mut uyvy = Vec::with_capacity(frame_bytes);
                    let mut fps_frames = 0u32;
                    let mut fps_timer = Instant::now();

                    while !worker_stop.load(Ordering::Relaxed) {
                        let Ok(frame) = frame_rx.recv() else {
                            break;
                        };

                        if !is_obs {
                            let routing = read_lock(&worker_state.routing).clone();
                            if !is_selected_remote_venue(
                                &worker_pid,
                                &worker_my_id,
                                default_other_venue,
                                &routing,
                            ) {
                                continue;
                            }
                        }

                        let i420 = frame.buffer.to_i420();
                        let w = i420.width() as usize;
                        let h = i420.height() as usize;
                        let (sy, su, sv) = i420.strides();
                        let (py, pu, pv) = i420.data();

                        i420_to_uyvy_letterbox(
                            py,
                            sy as usize,
                            pu,
                            su as usize,
                            pv,
                            sv as usize,
                            w,
                            h,
                            FRAME_WIDTH,
                            FRAME_HEIGHT,
                            &mut uyvy,
                        );

                        // Move UYVY buffer into Arc and recycle the previously stored buffer
                        // when no NDI reader is still holding it (zero steady-state clones).
                        let outgoing = Arc::new(std::mem::take(&mut uyvy));
                        if let Some(prev) = slot.store_arc(outgoing, FRAME_WIDTH, FRAME_HEIGHT) {
                            uyvy = Arc::try_unwrap(prev)
                                .unwrap_or_else(|_| Vec::with_capacity(frame_bytes));
                        } else {
                            uyvy = Vec::with_capacity(frame_bytes);
                        }

                        fps_frames += 1;
                        let elapsed = fps_timer.elapsed();
                        if elapsed >= Duration::from_secs(1) {
                            let fps_x10 =
                                ((fps_frames as f32 / elapsed.as_secs_f32()) * 10.0) as u32;
                            if is_obs {
                                if is_a {
                                    worker_state
                                        .obs_fps_a_x10
                                        .store(fps_x10, Ordering::Relaxed);
                                } else {
                                    worker_state
                                        .obs_fps_b_x10
                                        .store(fps_x10, Ordering::Relaxed);
                                }
                            }
                            fps_frames = 0;
                            fps_timer = Instant::now();
                        }
                    }
                });

                while !stop.load(Ordering::Relaxed) {
                    let Some(frame) = stream.next().await else {
                        break;
                    };
                    match frame_tx.try_send(frame) {
                        Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    }
                }

                drop(frame_tx);
                let _ = converter.await;
            });
            Some(handle)
        }
        RemoteTrack::Audio(audio_track) => {
            let relevant = if is_obs {
                participant_id == cfg.obs_venue_a_id || participant_id == cfg.obs_venue_b_id
            } else {
                participant_id != session_identity
            };
            if !relevant {
                return None;
            }
            let is_a = participant_id == cfg.obs_venue_a_id;
            if is_obs {
                if is_a {
                    state.obs_audio_connected_a.store(true, Ordering::Relaxed);
                } else {
                    state.obs_audio_connected_b.store(true, Ordering::Relaxed);
                }
            }

            let handle = tokio::spawn(async move {
                let mut stream =
                    NativeAudioStream::new(audio_track.rtc_track(), AUDIO_SAMPLE_RATE as i32, 1);
                let mut f32_buf = Vec::with_capacity(960);
                let inv = 1.0f32 / 32768.0f32;

                while !stop.load(Ordering::Relaxed) {
                    let Some(frame) = stream.next().await else {
                        break;
                    };
                    f32_buf.clear();
                    for &s in frame.data.iter() {
                        f32_buf.push(s as f32 * inv);
                    }

                    if is_obs {
                        if is_a {
                            state.obs_meter_a.update_from_f32(&f32_buf);
                            if let Ok(mut g) = obs_ndi_audio_prod_a.lock() {
                                if let Some(prod) = g.as_mut() {
                                    for &s in &f32_buf {
                                        let _ = prod.try_push(s);
                                    }
                                }
                            }
                        } else {
                            state.obs_meter_b.update_from_f32(&f32_buf);
                            if let Ok(mut g) = obs_ndi_audio_prod_b.lock() {
                                if let Some(prod) = g.as_mut() {
                                    for &s in &f32_buf {
                                        let _ = prod.try_push(s);
                                    }
                                }
                            }
                        }
                    } else {
                        let routing = read_lock(&state.routing).clone();
                        if !is_selected_remote_venue(
                            &participant_id,
                            &session_identity,
                            default_other_venue,
                            &routing,
                        ) {
                            continue;
                        }
                        state.incoming_meter.update_from_f32(&f32_buf);
                        if let Ok(mut g) = cpal_out_prod.lock() {
                            if let Some(prod) = g.as_mut() {
                                for &s in &f32_buf {
                                    let _ = prod.try_push(s);
                                }
                            }
                        }
                        if let Ok(mut g) = venue_ndi_audio_prod.lock() {
                            if let Some(prod) = g.as_mut() {
                                for &s in &f32_buf {
                                    let _ = prod.try_push(s);
                                }
                            }
                        }
                    }
                }

                if is_obs {
                    if is_a {
                        state.obs_audio_connected_a.store(false, Ordering::Relaxed);
                        state.obs_meter_a.reset();
                    } else {
                        state.obs_audio_connected_b.store(false, Ordering::Relaxed);
                        state.obs_meter_b.reset();
                    }
                }
            });
            Some(handle)
        }
    }
}

/// Dedicated 30 fps video capture thread handling NDI Input, OS Camera (nokhwa),
/// and synthetic Test Pattern with non-blocking NDI discovery and automatic 2s
/// reconnect on hardware/signal loss.
fn run_video_capture_loop(
    video_source: NativeVideoSource,
    initial_cfg: ClientConfig,
    pattern_label: String,
    state: Arc<AppState>,
    ndi: Option<Arc<grafton_ndi::Ndi>>,
    stop: Arc<AtomicBool>,
) {
    let mut frame_buf = I420Frame::new(FRAME_WIDTH, FRAME_HEIGHT);
    let mut test_gen = TestPatternGenerator::new(&pattern_label);
    let mut ndi_rx: Option<NdiInputSession> = None;
    let mut ndi_connecting: Option<(String, mpsc::Receiver<Option<NdiInputSession>>)> = None;
    let mut ndi_miss_frames: u32 = 0;
    let mut os_cam = None;
    let mut reconnect = ReconnectThrottle::new(Duration::from_secs(2));
    let mut active_kind = initial_cfg.video_source_kind;
    let mut active_name = match active_kind {
        VideoSourceKind::Ndi => initial_cfg.ndi_input_name.clone(),
        VideoSourceKind::OsCamera => initial_cfg.camera_device_name.clone(),
        VideoSourceKind::TestPattern => String::new(),
    };

    let mut next_tick = Instant::now();
    let mut fps_frames = 0u32;
    let mut fps_timer = Instant::now();
    let start_time = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        // React to live source changes from UI
        let cur_cfg = read_lock(&state.config).clone();
        let cur_name = match cur_cfg.video_source_kind {
            VideoSourceKind::Ndi => cur_cfg.ndi_input_name.clone(),
            VideoSourceKind::OsCamera => cur_cfg.camera_device_name.clone(),
            VideoSourceKind::TestPattern => String::new(),
        };
        if cur_cfg.video_source_kind != active_kind || cur_name != active_name {
            active_kind = cur_cfg.video_source_kind;
            active_name = cur_name;
            ndi_rx = None;
            ndi_connecting = None;
            ndi_miss_frames = 0;
            os_cam = None;
            reconnect.reset();
            *write_lock(&state.capture_warning) = None;
        }

        let got_frame = match active_kind {
            VideoSourceKind::TestPattern => {
                test_gen.next_frame(&mut frame_buf);
                *write_lock(&state.capture_warning) = None;
                true
            }
            VideoSourceKind::Ndi => {
                // Poll any in-flight background NDI discovery without stalling 30 fps pacing
                if let Some((target, rx_chan)) = ndi_connecting.take() {
                    match rx_chan.try_recv() {
                        Ok(Some(session)) => {
                            if target == active_name {
                                ndi_rx = Some(session);
                                ndi_miss_frames = 0;
                                *write_lock(&state.capture_warning) = None;
                            }
                        }
                        Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                            if target == active_name {
                                *write_lock(&state.capture_warning) = Some(format!(
                                    "NDI source '{}' unavailable — sending black, retrying every 2s",
                                    active_name
                                ));
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => {
                            ndi_connecting = Some((target, rx_chan));
                        }
                    }
                }

                if ndi_rx.is_none() && ndi_connecting.is_none() && reconnect.should_attempt() {
                    if let Some(ref ndi_rt) = ndi {
                        let target = active_name.clone();
                        if target.trim().is_empty() {
                            *write_lock(&state.capture_warning) = Some(
                                "No NDI input source configured — sending black".to_string(),
                            );
                        } else {
                            let ndi_bg = Arc::clone(ndi_rt);
                            let target_bg = target.clone();
                            let (tx, rx_chan) = mpsc::sync_channel(1);
                            if thread::Builder::new()
                                .name("ndi-connect".to_string())
                                .spawn(move || {
                                    let session = NdiInputSession::connect(
                                        &ndi_bg,
                                        &target_bg,
                                        Duration::from_millis(800),
                                    );
                                    let _ = tx.send(session);
                                })
                                .is_ok()
                            {
                                ndi_connecting = Some((target, rx_chan));
                            }
                        }
                    } else {
                        *write_lock(&state.capture_warning) =
                            Some("NDI runtime not installed — sending black".to_string());
                    }
                }

                if let Some(ref rx) = ndi_rx {
                    if rx.capture_video_into(&mut frame_buf) {
                        ndi_miss_frames = 0;
                        *write_lock(&state.capture_warning) = None;
                        true
                    } else {
                        ndi_miss_frames = ndi_miss_frames.saturating_add(1);
                        if ndi_miss_frames >= NDI_DEAD_SOURCE_MISS_LIMIT {
                            warn!(
                                "NDI source '{}' delivered no video for 2s — dropping receiver to reconnect",
                                rx.source_name
                            );
                            ndi_rx = None;
                            ndi_miss_frames = 0;
                            *write_lock(&state.capture_warning) = Some(format!(
                                "NDI source '{}' lost signal — sending black, reconnecting...",
                                active_name
                            ));
                        }
                        false
                    }
                } else {
                    false
                }
            }
            VideoSourceKind::OsCamera => {
                if os_cam.is_none() && reconnect.should_attempt() {
                    os_cam = open_os_camera(&active_name);
                    if os_cam.is_none() {
                        *write_lock(&state.capture_warning) = Some(format!(
                            "OS camera '{}' unavailable — sending black, retrying every 2s",
                            if active_name.is_empty() {
                                "System default"
                            } else {
                                &active_name
                            }
                        ));
                    }
                }
                if let Some(ref mut cam) = os_cam {
                    if capture_camera_frame(cam, &mut frame_buf) {
                        *write_lock(&state.capture_warning) = None;
                        true
                    } else {
                        os_cam = None;
                        *write_lock(&state.capture_warning) = Some(format!(
                            "OS camera '{}' disconnected — sending black, retrying every 2s",
                            if active_name.is_empty() {
                                "System default"
                            } else {
                                &active_name
                            }
                        ));
                        false
                    }
                } else {
                    false
                }
            }
        };

        if !got_frame {
            frame_buf.fill_black();
        }

        // Push into LiveKit libwebrtc I420Buffer (avoids track teardown churn)
        let mut i420_buf = I420Buffer::new(FRAME_WIDTH as u32, FRAME_HEIGHT as u32);
        let (sy, su, sv) = i420_buf.strides();
        let (dy, du, dv) = i420_buf.data_mut();
        for row in 0..FRAME_HEIGHT {
            let src_y = &frame_buf.y[row * FRAME_WIDTH..(row + 1) * FRAME_WIDTH];
            let dst_y = &mut dy[row * sy as usize..row * sy as usize + FRAME_WIDTH];
            dst_y.copy_from_slice(src_y);
        }
        let half_w = FRAME_WIDTH / 2;
        let half_h = FRAME_HEIGHT / 2;
        for row in 0..half_h {
            let src_u = &frame_buf.u[row * half_w..(row + 1) * half_w];
            let src_v = &frame_buf.v[row * half_w..(row + 1) * half_w];
            du[row * su as usize..row * su as usize + half_w].copy_from_slice(src_u);
            dv[row * sv as usize..row * sv as usize + half_w].copy_from_slice(src_v);
        }

        let vf = VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: start_time.elapsed().as_micros() as i64,
            frame_metadata: None,
            buffer: i420_buf,
        };
        video_source.capture_frame(&vf);

        fps_frames += 1;
        let elapsed = fps_timer.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let fps_x10 = ((fps_frames as f32 / elapsed.as_secs_f32()) * 10.0) as u32;
            state.outgoing_fps_x10.store(fps_x10, Ordering::Relaxed);
            fps_frames = 0;
            fps_timer = Instant::now();
        }

        next_tick += FRAME_INTERVAL;
        let now = Instant::now();
        if next_tick > now {
            thread::sleep(next_tick - now);
        } else if now.duration_since(next_tick) > Duration::from_millis(200) {
            next_tick = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_token_identity_enforces_mode_and_role() {
        let mut cfg = ClientConfig::default();
        cfg.mode = OperatingMode::VenueA;

        let ok_a = TokenResponse {
            token: "t".into(),
            livekit_url: "ws://localhost:7880".into(),
            room_name: "r".into(),
            identity: "venue-a".into(),
            role: "venue".into(),
            state: None,
        };
        assert!(validate_token_identity(&cfg, &ok_a).is_ok());

        let wrong_venue = TokenResponse {
            identity: "venue-b".into(),
            ..ok_a
        };
        assert!(validate_token_identity(&cfg, &wrong_venue).is_err());

        let custom_venue = TokenResponse {
            token: "t".into(),
            livekit_url: "ws://localhost:7880".into(),
            room_name: "r".into(),
            identity: "hall-3".into(),
            role: "venue".into(),
            state: None,
        };
        assert!(validate_token_identity(&cfg, &custom_venue).is_ok());

        let obs_key = TokenResponse {
            token: "t".into(),
            livekit_url: "ws://localhost:7880".into(),
            room_name: "r".into(),
            identity: "obs-bridge".into(),
            role: "obs-bridge".into(),
            state: None,
        };
        assert!(validate_token_identity(&cfg, &obs_key).is_err());

        cfg.mode = OperatingMode::ObsBridge;
        assert!(validate_token_identity(&cfg, &obs_key).is_ok());
        assert!(validate_token_identity(&cfg, &custom_venue).is_err());
    }

    #[test]
    fn selected_remote_venue_handles_two_and_multi_venue_routing() {
        let standby = RoutingState {
            active_venue: "none".into(),
            auto_mute_receiving_venue: true,
            updated_at: 1,
        };
        // Warm 2-venue standby picks venue-b for venue-a, not venue-c
        assert!(is_selected_remote_venue("venue-b", "venue-a", Some("venue-b"), &standby));
        assert!(!is_selected_remote_venue("venue-c", "venue-a", Some("venue-b"), &standby));
        assert!(!is_selected_remote_venue("venue-a", "venue-a", Some("venue-b"), &standby));

        // When venue-c is active, venue-a switches cleanly to venue-c only
        let c_live = RoutingState {
            active_venue: "venue-c".into(),
            auto_mute_receiving_venue: true,
            updated_at: 2,
        };
        assert!(is_selected_remote_venue("venue-c", "venue-a", Some("venue-b"), &c_live));
        assert!(!is_selected_remote_venue("venue-b", "venue-a", Some("venue-b"), &c_live));
    }
}
