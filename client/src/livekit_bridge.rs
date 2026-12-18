use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use futures::StreamExt;
use livekit::options::{AudioEncoding, FecProtection, TrackPublishOptions, VideoCodec, VideoEncoding};
use livekit::prelude::*;
use livekit::track::VideoQuality;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::peer_connection_factory::{IceTransportsType, RtcConfiguration};
use livekit::webrtc::prelude::{AudioFrame, AudioSourceOptions, I420Buffer, VideoBuffer, VideoFrame, VideoResolution, VideoRotation};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::RtcVideoSource;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use ringbuf::traits::{Consumer, Producer};
use serde::Deserialize;
use tracing::{error, info, warn};

use crate::config::{ClientConfig, OperatingMode, VideoCodecChoice, VideoSourceKind};
use crate::media::audio::{
    create_audio_ring, open_audio_input, open_audio_output, AudioProd, EchoGuard,
};
use crate::media::camera::{
    capture_camera_frame, open_os_camera, ReconnectThrottle, TestPatternGenerator, TestToneGenerator,
};
use crate::media::video_conv::{i420_to_uyvy_letterbox, I420Frame};
use crate::ndi::input::NdiInputSession;
use crate::ndi::output::{spawn_ndi_output_thread, NdiOutputWorkerConfig};
use crate::state::{
    AppState, ConnectionStatus, FrameSlot, RoutingState, AUDIO_SAMPLE_RATE, FRAME_HEIGHT,
    FRAME_INTERVAL, FRAME_WIDTH,
};

const BACKOFF_SECS: [u64; 5] = [1, 2, 4, 8, 15];
const AUDIO_RING_CAPACITY: usize = 48_000; // 1 second buffer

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

/// Fetches a fresh LiveKit JWT from `POST /api/token` using `x-api-key`.
async fn fetch_token(http: &reqwest::Client, cfg: &ClientConfig) -> anyhow::Result<TokenResponse> {
    let base = cfg.server_url.trim_end_matches('/');
    let url = format!("{base}/api/token");
    let resp = http
        .post(&url)
        .header("x-api-key", cfg.api_key.trim())
        .timeout(Duration::from_secs(10))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("Token endpoint returned HTTP {status}: {body}");
    }

    let parsed: TokenResponse = resp.json().await?;
    Ok(parsed)
}

/// Supervises the LiveKit connection lifecycle with exponential backoff reconnect
/// (1s -> 2s -> 4s -> 8s -> 15s cap). Runs until `stop` is set to `true`.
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
        let cfg = state.config.read().unwrap().clone();
        if cfg.api_key.trim().is_empty() {
            *state.connection.write().unwrap() =
                ConnectionStatus::Error("API key is required".to_string());
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        if attempt == 0 {
            *state.connection.write().unwrap() = ConnectionStatus::Connecting;
        } else {
            *state.connection.write().unwrap() = ConnectionStatus::Reconnecting { attempt };
        }

        info!(
            "Fetching token from {} (mode={}, attempt={})",
            cfg.server_url,
            cfg.mode.as_str(),
            attempt
        );

        let token_resp = match fetch_token(&http, &cfg).await {
            Ok(t) => t,
            Err(err) => {
                warn!("Token fetch failed: {err}");
                attempt = attempt.saturating_add(1);
                let delay = BACKOFF_SECS[(attempt as usize - 1).min(BACKOFF_SECS.len() - 1)];
                *state.connection.write().unwrap() = ConnectionStatus::Reconnecting { attempt };
                sleep_with_stop(Duration::from_secs(delay), &stop).await;
                continue;
            }
        };

        if let Some(initial_state) = token_resp.state {
            *state.routing.write().unwrap() = initial_state;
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

        let (room, events) = match Room::connect(&token_resp.livekit_url, &token_resp.token, room_opts).await {
            Ok(res) => res,
            Err(err) => {
                warn!("LiveKit connect failed: {err}");
                attempt = attempt.saturating_add(1);
                let delay = BACKOFF_SECS[(attempt as usize - 1).min(BACKOFF_SECS.len() - 1)];
                *state.connection.write().unwrap() = ConnectionStatus::Reconnecting { attempt };
                sleep_with_stop(Duration::from_secs(delay), &stop).await;
                continue;
            }
        };

        attempt = 0;
        *state.connection.write().unwrap() = ConnectionStatus::Connected;
        if let Some(parsed) = RoutingState::from_metadata_json(&room.metadata()) {
            *state.routing.write().unwrap() = parsed;
        }

        info!("Connected to room '{}'", room.name());

        let session_stop = Arc::new(AtomicBool::new(false));
        let combined_stop = Arc::clone(&session_stop);
        let outer_stop = Arc::clone(&stop);
        let stop_watcher = tokio::spawn(async move {
            while !combined_stop.load(Ordering::Relaxed) {
                if outer_stop.load(Ordering::Relaxed) {
                    combined_stop.store(true, Ordering::Relaxed);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        run_active_session(
            room,
            events,
            &cfg,
            Arc::clone(&state),
            ndi.clone(),
            Arc::clone(&session_stop),
        )
        .await;

        session_stop.store(true, Ordering::Relaxed);
        stop_watcher.abort();
        state.venue_remote_frame.clear();
        state.obs_frame_a.clear();
        state.obs_frame_b.clear();
        state.obs_online_a.store(false, Ordering::Relaxed);
        state.obs_online_b.store(false, Ordering::Relaxed);
        state.playback_enabled.store(false, Ordering::Relaxed);
        state.mic_auto_muted.store(false, Ordering::Relaxed);

        if stop.load(Ordering::Relaxed) {
            break;
        }

        attempt = attempt.saturating_add(1);
        let delay = BACKOFF_SECS[(attempt as usize - 1).min(BACKOFF_SECS.len() - 1)];
        *state.connection.write().unwrap() = ConnectionStatus::Reconnecting { attempt };
        warn!("LiveKit session ended; reconnecting in {delay}s...");
        sleep_with_stop(Duration::from_secs(delay), &stop).await;
    }

    *state.connection.write().unwrap() = ConnectionStatus::Disconnected;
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
    state: Arc<AppState>,
    ndi: Option<Arc<grafton_ndi::Ndi>>,
    stop: Arc<AtomicBool>,
) {
    let is_obs = cfg.mode == OperatingMode::ObsBridge;
    let embed_audio_flag = Arc::new(AtomicBool::new(if is_obs {
        true
    } else {
        cfg.embed_audio_in_ndi
    }));
    let delay_ms_atomic = Arc::new(AtomicU32::new(cfg.audio_delay_ms));

    // Audio fan-out producers for playback & NDI output
    let mut cpal_out_prod: Option<AudioProd> = None;
    let mut venue_ndi_audio_prod: Option<AudioProd> = None;
    let mut obs_ndi_audio_prod_a: Option<AudioProd> = None;
    let mut obs_ndi_audio_prod_b: Option<AudioProd> = None;
    let mut _audio_out_handle = None;
    let mut _audio_in_handle = None;
    let mut ndi_threads = Vec::new();
    let mut local_threads = Vec::new();

    // Shared audio ringbufs & NDI outputs
    if is_obs {
        let (pa, ca) = create_audio_ring(AUDIO_RING_CAPACITY);
        let (pb, cb) = create_audio_ring(AUDIO_RING_CAPACITY);
        obs_ndi_audio_prod_a = Some(pa);
        obs_ndi_audio_prod_b = Some(pb);

        if let Some(ndi_rt) = ndi.clone() {
            let slot_a = Arc::clone(&state.obs_frame_a);
            let slot_a_gate = Arc::clone(&slot_a);
            if let Some(h) = spawn_ndi_output_thread(
                Arc::clone(&ndi_rt),
                NdiOutputWorkerConfig {
                    stream_name: cfg.obs_ndi_name_a.clone(),
                    frame_slot: slot_a,
                    audio_cons: Some(ca),
                    live_gate: Arc::new(move || slot_a_gate.is_fresh(Duration::from_secs(2))),
                    embed_audio: Arc::new(AtomicBool::new(true)),
                    stop: Arc::clone(&stop),
                },
            ) {
                ndi_threads.push(h);
            }

            let slot_b = Arc::clone(&state.obs_frame_b);
            let slot_b_gate = Arc::clone(&slot_b);
            if let Some(h) = spawn_ndi_output_thread(
                ndi_rt,
                NdiOutputWorkerConfig {
                    stream_name: cfg.obs_ndi_name_b.clone(),
                    frame_slot: slot_b,
                    audio_cons: Some(cb),
                    live_gate: Arc::new(move || slot_b_gate.is_fresh(Duration::from_secs(2))),
                    embed_audio: Arc::new(AtomicBool::new(true)),
                    stop: Arc::clone(&stop),
                },
            ) {
                ndi_threads.push(h);
            }
        }
    } else {
        // Venue mode: local cpal output + single NDI output
        let (p_cpal, c_cpal) = create_audio_ring(AUDIO_RING_CAPACITY);
        cpal_out_prod = Some(p_cpal);

        let playback_flag = Arc::new(AtomicBool::new(false));
        _audio_out_handle = open_audio_output(
            &cfg.audio_output_device,
            c_cpal,
            Arc::clone(&delay_ms_atomic),
            Arc::clone(&playback_flag),
        );

        let (p_ndi, c_ndi) = create_audio_ring(AUDIO_RING_CAPACITY);
        venue_ndi_audio_prod = Some(p_ndi);

        if let Some(ndi_rt) = ndi.clone() {
            let state_gate = Arc::clone(&state);
            if let Some(h) = spawn_ndi_output_thread(
                ndi_rt,
                NdiOutputWorkerConfig {
                    stream_name: cfg.ndi_output_name.clone(),
                    frame_slot: Arc::clone(&state.venue_remote_frame),
                    audio_cons: Some(c_ndi),
                    live_gate: Arc::new(move || state_gate.should_output_live_venue_video()),
                    embed_audio: Arc::clone(&embed_audio_flag),
                    stop: Arc::clone(&stop),
                },
            ) {
                ndi_threads.push(h);
            }
        }

        // EchoGuard runs inside the main session loop and mirrors state to `playback_flag`
        let guard_state = Arc::clone(&state);
        let guard_stop = Arc::clone(&stop);
        let guard_playback = Arc::clone(&playback_flag);
        let my_venue_id = cfg.mode.venue_id().unwrap_or("venue-a").to_string();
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
            1000,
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

        // Start dedicated video capture thread (NDI / OS Camera / Test Pattern)
        let cap_state = Arc::clone(&state);
        let cap_stop = Arc::clone(&stop);
        let cap_ndi = ndi.clone();
        let cap_cfg = cfg.clone();
        if let Ok(vh) = thread::Builder::new()
            .name("video-capture".to_string())
            .spawn(move || {
                run_video_capture_loop(video_source, cap_cfg, cap_state, cap_ndi, cap_stop);
            })
        {
            local_threads.push(vh);
        }

        // Start cpal mic input capture (or synthetic tone in Test Pattern mode)
        let (in_prod, mut in_cons) = create_audio_ring(AUDIO_RING_CAPACITY);
        let use_tone = cfg.video_source_kind == VideoSourceKind::TestPattern && cfg.test_pattern_tone;
        if !use_tone {
            _audio_in_handle = open_audio_input(
                &cfg.audio_input_device,
                cfg.audio_input_channel,
                in_prod,
                Arc::clone(&state.mic_meter),
            );
        }

        let mic_state = Arc::clone(&state);
        let mic_stop = Arc::clone(&stop);
        let mic_mode_label = cfg.mode.as_str().to_string();
        let mic_audio_source = audio_source.clone();
        tokio::spawn(async move {
            let mut tone = TestToneGenerator::new(&mic_mode_label);
            let mut frame_i16 = vec![0i16; 480]; // 10ms @ 48kHz
            let silence_i16 = vec![0i16; 480];
            let mut ticker = tokio::time::interval(Duration::from_millis(10));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            while !mic_stop.load(Ordering::Relaxed) {
                ticker.tick().await;
                let auto_muted = mic_state.mic_auto_muted.load(Ordering::Relaxed);

                if auto_muted {
                    mic_state.mic_meter.reset();
                    let af = AudioFrame {
                        data: silence_i16.as_slice().into(),
                        sample_rate: AUDIO_SAMPLE_RATE,
                        num_channels: 1,
                        samples_per_channel: 480,
                    };
                    let _ = mic_audio_source.capture_frame(&af).await;
                    // Drain input ring so stale samples don't burst on unmute
                    while in_cons.try_pop().is_some() {}
                    continue;
                }

                if use_tone {
                    tone.fill_i16(&mut frame_i16, AUDIO_SAMPLE_RATE);
                    mic_state.mic_meter.update_from_i16(&frame_i16);
                } else {
                    for s in frame_i16.iter_mut() {
                        let f = in_cons.try_pop().unwrap_or(0.0);
                        *s = (f.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                    }
                }

                let af = AudioFrame {
                    data: frame_i16.as_slice().into(),
                    sample_rate: AUDIO_SAMPLE_RATE,
                    num_channels: 1,
                    samples_per_channel: 480,
                };
                let _ = mic_audio_source.capture_frame(&af).await;
            }
        });

        // Deterministic echo-prevention + unmute guard loop (10ms resolution)
        tokio::spawn(async move {
            let mut guard = EchoGuard::new(unmute_guard_ms);
            let mut last_muted = false;
            let mut ticker = tokio::time::interval(Duration::from_millis(10));
            while !guard_stop.load(Ordering::Relaxed) {
                ticker.tick().await;
                let routing = guard_state.routing.read().unwrap().clone();
                let local_blackout = guard_state.local_blackout.load(Ordering::Relaxed);
                let is_receiving = routing.is_venue_receiving(&my_venue_id);
                let (mic_muted, playback_on) = guard.update(
                    is_receiving,
                    routing.auto_mute_receiving_venue,
                    local_blackout,
                    Instant::now(),
                );
                guard_state.mic_auto_muted.store(mic_muted, Ordering::Relaxed);
                guard_state.playback_enabled.store(playback_on, Ordering::Relaxed);
                guard_playback.store(playback_on, Ordering::Relaxed);

                if mic_muted != last_muted {
                    if let Some(ref pub_handle) = audio_pub {
                        if mic_muted {
                            pub_handle.mute();
                            info!("Auto-muted local mic (receiving active remote venue)");
                        } else {
                            pub_handle.unmute();
                            info!("Unmuted local mic after {unmute_guard_ms}ms PA guard");
                        }
                    }
                    last_muted = mic_muted;
                }
            }
        });
    }

    // Wrap shared audio producers in Mutexes so track tasks can push safely
    let cpal_out_prod = Arc::new(std::sync::Mutex::new(cpal_out_prod));
    let venue_ndi_audio_prod = Arc::new(std::sync::Mutex::new(venue_ndi_audio_prod));
    let obs_ndi_audio_prod_a = Arc::new(std::sync::Mutex::new(obs_ndi_audio_prod_a));
    let obs_ndi_audio_prod_b = Arc::new(std::sync::Mutex::new(obs_ndi_audio_prod_b));

    // Subscribe to existing participants' tracks on join
    for participant in room.remote_participants().values() {
        for pub_handle in participant.track_publications().values() {
            if pub_handle.kind() == TrackKind::Video {
                pub_handle.set_video_quality(VideoQuality::High);
            }
            if let Some(track) = pub_handle.track() {
                spawn_remote_track_task(
                    participant.identity().to_string(),
                    track,
                    cfg.clone(),
                    Arc::clone(&state),
                    Arc::clone(&stop),
                    Arc::clone(&cpal_out_prod),
                    Arc::clone(&venue_ndi_audio_prod),
                    Arc::clone(&obs_ndi_audio_prod_a),
                    Arc::clone(&obs_ndi_audio_prod_b),
                );
            }
        }
    }

    // Main room event loop
    while !stop.load(Ordering::Relaxed) {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                // Keep live config flags synced
                let cur = state.config.read().unwrap().clone();
                delay_ms_atomic.store(cur.audio_delay_ms, Ordering::Relaxed);
                if !is_obs {
                    embed_audio_flag.store(cur.embed_audio_in_ndi, Ordering::Relaxed);
                }
                // Update OBS online flags based on frame freshness
                if is_obs {
                    state.obs_online_a.store(state.obs_frame_a.is_fresh(Duration::from_secs(2)), Ordering::Relaxed);
                    state.obs_online_b.store(state.obs_frame_b.is_fresh(Duration::from_secs(2)), Ordering::Relaxed);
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
                            *state.routing.write().unwrap() = parsed;
                        }
                    }
                    RoomEvent::TrackSubscribed { track, publication, participant } => {
                        if publication.kind() == TrackKind::Video {
                            // Always stay subscribed to HIGH layer for instant <50ms switching
                            publication.set_video_quality(VideoQuality::High);
                        }
                        spawn_remote_track_task(
                            participant.identity().to_string(),
                            track,
                            cfg.clone(),
                            Arc::clone(&state),
                            Arc::clone(&stop),
                            Arc::clone(&cpal_out_prod),
                            Arc::clone(&venue_ndi_audio_prod),
                            Arc::clone(&obs_ndi_audio_prod_a),
                            Arc::clone(&obs_ndi_audio_prod_b),
                        );
                    }
                    RoomEvent::ParticipantDisconnected(participant) => {
                        let id = participant.identity().to_string();
                        info!("Remote participant disconnected: {id}");
                        if is_obs {
                            if id == cfg.obs_venue_a_id {
                                state.obs_frame_a.clear();
                                state.obs_online_a.store(false, Ordering::Relaxed);
                                state.obs_meter_a.reset();
                            } else if id == cfg.obs_venue_b_id {
                                state.obs_frame_b.clear();
                                state.obs_online_b.store(false, Ordering::Relaxed);
                                state.obs_meter_b.reset();
                            }
                        } else if Some(id.as_str()) == cfg.mode.other_venue_id() {
                            state.venue_remote_frame.clear();
                            state.incoming_meter.reset();
                        }
                    }
                    RoomEvent::Reconnecting => {
                        warn!("LiveKit SDK reconnecting...");
                        *state.connection.write().unwrap() = ConnectionStatus::Reconnecting { attempt: 1 };
                    }
                    RoomEvent::Reconnected => {
                        info!("LiveKit SDK reconnected");
                        *state.connection.write().unwrap() = ConnectionStatus::Connected;
                        if let Some(parsed) = RoutingState::from_metadata_json(&room.metadata()) {
                            *state.routing.write().unwrap() = parsed;
                        }
                    }
                    RoomEvent::Disconnected { reason } => {
                        warn!("LiveKit room disconnected: {reason:?}");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = room.close().await;
    for h in ndi_threads {
        let _ = h.join();
    }
    for h in local_threads {
        let _ = h.join();
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_remote_track_task(
    participant_id: String,
    track: RemoteTrack,
    cfg: ClientConfig,
    state: Arc<AppState>,
    stop: Arc<AtomicBool>,
    cpal_out_prod: Arc<std::sync::Mutex<Option<AudioProd>>>,
    venue_ndi_audio_prod: Arc<std::sync::Mutex<Option<AudioProd>>>,
    obs_ndi_audio_prod_a: Arc<std::sync::Mutex<Option<AudioProd>>>,
    obs_ndi_audio_prod_b: Arc<std::sync::Mutex<Option<AudioProd>>>,
) {
    let is_obs = cfg.mode == OperatingMode::ObsBridge;
    let target_slot: Option<(Arc<FrameSlot>, bool)> = if is_obs {
        if participant_id == cfg.obs_venue_a_id {
            Some((Arc::clone(&state.obs_frame_a), true))
        } else if participant_id == cfg.obs_venue_b_id {
            Some((Arc::clone(&state.obs_frame_b), false))
        } else {
            None
        }
    } else if Some(participant_id.as_str()) == cfg.mode.other_venue_id() {
        Some((Arc::clone(&state.venue_remote_frame), true))
    } else {
        None
    };

    match track {
        RemoteTrack::Video(video_track) => {
            let Some((slot, is_a)) = target_slot else {
                return;
            };
            tokio::spawn(async move {
                let mut stream = NativeVideoStream::new(video_track.rtc_track());
                let mut uyvy = Vec::with_capacity(FRAME_WIDTH * FRAME_HEIGHT * 2);
                let mut fps_frames = 0u32;
                let mut fps_timer = Instant::now();

                while !stop.load(Ordering::Relaxed) {
                    let Some(frame) = stream.next().await else {
                        break;
                    };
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
                    slot.store(uyvy.clone(), FRAME_WIDTH, FRAME_HEIGHT);

                    fps_frames += 1;
                    let elapsed = fps_timer.elapsed();
                    if elapsed >= Duration::from_secs(1) {
                        let fps_x10 = ((fps_frames as f32 / elapsed.as_secs_f32()) * 10.0) as u32;
                        if is_obs {
                            if is_a {
                                state.obs_fps_a_x10.store(fps_x10, Ordering::Relaxed);
                            } else {
                                state.obs_fps_b_x10.store(fps_x10, Ordering::Relaxed);
                            }
                        }
                        fps_frames = 0;
                        fps_timer = Instant::now();
                    }
                }
            });
        }
        RemoteTrack::Audio(audio_track) => {
            let relevant = if is_obs {
                participant_id == cfg.obs_venue_a_id || participant_id == cfg.obs_venue_b_id
            } else {
                Some(participant_id.as_str()) == cfg.mode.other_venue_id()
            };
            if !relevant {
                return;
            }
            let is_a = participant_id == cfg.obs_venue_a_id;
            tokio::spawn(async move {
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
            });
        }
    }
}

/// Dedicated 30 fps video capture thread handling NDI Input, OS Camera (nokhwa),
/// and synthetic Test Pattern with automatic 2s reconnect on hardware loss.
fn run_video_capture_loop(
    video_source: NativeVideoSource,
    initial_cfg: ClientConfig,
    state: Arc<AppState>,
    ndi: Option<Arc<grafton_ndi::Ndi>>,
    stop: Arc<AtomicBool>,
) {
    let mut frame_buf = I420Frame::new(FRAME_WIDTH, FRAME_HEIGHT);
    let mut test_gen = TestPatternGenerator::new(initial_cfg.mode.as_str());
    let mut ndi_rx: Option<NdiInputSession> = None;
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
        let cur_cfg = state.config.read().unwrap().clone();
        let cur_name = match cur_cfg.video_source_kind {
            VideoSourceKind::Ndi => cur_cfg.ndi_input_name.clone(),
            VideoSourceKind::OsCamera => cur_cfg.camera_device_name.clone(),
            VideoSourceKind::TestPattern => String::new(),
        };
        if cur_cfg.video_source_kind != active_kind || cur_name != active_name {
            active_kind = cur_cfg.video_source_kind;
            active_name = cur_name;
            ndi_rx = None;
            os_cam = None;
            reconnect.reset();
            *state.capture_warning.write().unwrap() = None;
        }

        let got_frame = match active_kind {
            VideoSourceKind::TestPattern => {
                test_gen.next_frame(&mut frame_buf);
                *state.capture_warning.write().unwrap() = None;
                true
            }
            VideoSourceKind::Ndi => {
                if ndi_rx.is_none() && reconnect.should_attempt() {
                    if let Some(ref ndi_rt) = ndi {
                        ndi_rx = NdiInputSession::connect(
                            ndi_rt,
                            &active_name,
                            Duration::from_millis(800),
                        );
                        if ndi_rx.is_none() {
                            *state.capture_warning.write().unwrap() = Some(format!(
                                "NDI source '{}' unavailable — sending black, retrying every 2s",
                                active_name
                            ));
                        }
                    } else {
                        *state.capture_warning.write().unwrap() =
                            Some("NDI runtime not installed — sending black".to_string());
                    }
                }
                if let Some(ref rx) = ndi_rx {
                    if rx.capture_video_into(&mut frame_buf) {
                        *state.capture_warning.write().unwrap() = None;
                        true
                    } else {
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
                        *state.capture_warning.write().unwrap() = Some(format!(
                            "OS camera '{}' unavailable — sending black, retrying every 2s",
                            active_name
                        ));
                    }
                }
                if let Some(ref mut cam) = os_cam {
                    if capture_camera_frame(cam, &mut frame_buf) {
                        *state.capture_warning.write().unwrap() = None;
                        true
                    } else {
                        os_cam = None;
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
