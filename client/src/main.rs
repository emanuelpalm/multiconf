mod config;
mod livekit_bridge;
mod media;
mod ndi;
mod state;
#[cfg(feature = "gui")]
mod ui;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use clap::Parser;
use tokio::sync::mpsc;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::{ClientConfig, OperatingMode, VideoSourceKind};
use crate::livekit_bridge::run_livekit_supervisor;
use crate::media::audio::{list_audio_input_devices, list_audio_output_devices};
use crate::media::camera::list_camera_devices;
use crate::ndi::{discover_sources, init_ndi};
use crate::state::{read_lock, write_lock, AppState, UiCommand};

/// Raises Windows system timer resolution to 1 ms for smooth 30 fps NDI/capture
/// pacing and 10 ms audio ticks, automatically restoring it on drop.
struct HighResTimerGuard;

#[cfg(target_os = "windows")]
mod win_timer {
    #[link(name = "winmm")]
    unsafe extern "system" {
        pub fn timeBeginPeriod(u_period: u32) -> u32;
        pub fn timeEndPeriod(u_period: u32) -> u32;
    }
}

impl HighResTimerGuard {
    fn activate() -> Self {
        #[cfg(target_os = "windows")]
        unsafe {
            win_timer::timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        unsafe {
            win_timer::timeEndPeriod(1);
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "conf-client", about = "Dual-Venue Conference AV Bridge client")]
struct Cli {
    /// Operating mode override: venue-a, venue-b, or obs-bridge
    #[arg(long)]
    mode: Option<String>,

    /// Control server URL override (e.g. https://app.yourdomain.com)
    #[arg(long)]
    server_url: Option<String>,

    /// API key override
    #[arg(long)]
    api_key: Option<String>,

    /// NDI output stream name override (Venue mode)
    #[arg(long)]
    ndi_out: Option<String>,

    /// Video source override: ndi, os-camera, or test-pattern
    #[arg(long)]
    video_source: Option<String>,

    /// Auto-connect on launch
    #[arg(long)]
    auto_connect: bool,

    /// Force TURN/TCP relay transport (for firewall fallback testing)
    #[arg(long)]
    force_relay: bool,

    /// Run headless without opening a GPUI-kit window (for CI / Linux loopback testing)
    #[arg(long)]
    headless: bool,
}

fn refresh_devices(state: &Arc<AppState>, ndi: &Option<Arc<grafton_ndi::Ndi>>) {
    let audio_in = list_audio_input_devices();
    let audio_out = list_audio_output_devices();
    let cams = list_camera_devices();
    let ndi_sources = if let Some(rt) = ndi {
        discover_sources(rt, Duration::from_secs(2))
    } else {
        Vec::new()
    };

    *write_lock(&state.audio_inputs) = audio_in;
    *write_lock(&state.audio_outputs) = audio_out;
    *write_lock(&state.camera_devices) = cams;
    *write_lock(&state.ndi_sources) = ndi_sources;
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Received SIGINT — shutting down cleanly...");
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                info!("Received SIGTERM — shutting down cleanly...");
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        info!("Received Ctrl+C — shutting down cleanly...");
    }
}

fn main() -> anyhow::Result<()> {
    let _timer_guard = HighResTimerGuard::activate();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    let mut cfg = match ClientConfig::load_default() {
        Ok(c) => c,
        Err(err) => {
            warn!("Failed to load config.toml ({err}); using defaults");
            ClientConfig::default()
        }
    };

    // Apply CLI overrides
    if let Some(ref m) = cli.mode {
        if let Some(mode) = OperatingMode::parse(m) {
            cfg.mode = mode;
        } else {
            anyhow::bail!("Invalid --mode '{m}'. Expected: venue-a, venue-b, or obs-bridge");
        }
    }
    if let Some(url) = cli.server_url {
        cfg.server_url = url;
    }
    if let Some(key) = cli.api_key {
        cfg.api_key = key;
    }
    if let Some(ndi_out) = cli.ndi_out {
        cfg.ndi_output_name = ndi_out;
    }
    if let Some(ref src) = cli.video_source {
        cfg.video_source_kind = match src.to_ascii_lowercase().as_str() {
            "ndi" => VideoSourceKind::Ndi,
            "os-camera" | "camera" | "cam" => VideoSourceKind::OsCamera,
            "test-pattern" | "test" => VideoSourceKind::TestPattern,
            _ => anyhow::bail!(
                "Invalid --video-source '{src}'. Expected: ndi, os-camera, test-pattern"
            ),
        };
    }
    if cli.auto_connect {
        cfg.auto_connect = true;
    }
    if cli.force_relay {
        cfg.force_relay = true;
    }

    let run_headless = cli.headless || !cfg!(feature = "gui");
    let auto_start = cfg.auto_connect || run_headless;
    let app_state = AppState::new(cfg);

    let ndi = init_ndi();
    app_state
        .ndi_available
        .store(ndi.is_some(), Ordering::Relaxed);

    // Spawn background Tokio runtime so GPUI owns the main thread cleanly
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    let signal_tx = cmd_tx.clone();
    let bg_state = Arc::clone(&app_state);
    let bg_ndi = ndi.clone();

    let rt_handle = thread::Builder::new()
        .name("tokio-supervisor".to_string())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("Failed to initialize Tokio runtime");

            rt.block_on(async move {
                // Initial device enumeration off the UI thread
                let init_state = Arc::clone(&bg_state);
                let init_ndi = bg_ndi.clone();
                tokio::task::spawn_blocking(move || {
                    refresh_devices(&init_state, &init_ndi);
                });

                // In headless mode, wire OS SIGINT/SIGTERM directly to UiCommand::Shutdown
                if run_headless {
                    let tx = signal_tx.clone();
                    tokio::spawn(async move {
                        wait_for_shutdown_signal().await;
                        let _ = tx.send(UiCommand::Shutdown);
                    });
                }

                let mut active_stop: Option<Arc<AtomicBool>> = None;
                let mut active_task: Option<tokio::task::JoinHandle<()>> = None;

                if auto_start {
                    let stop = Arc::new(AtomicBool::new(false));
                    let task = tokio::spawn(run_livekit_supervisor(
                        Arc::clone(&bg_state),
                        bg_ndi.clone(),
                        Arc::clone(&stop),
                    ));
                    active_stop = Some(stop);
                    active_task = Some(task);
                }

                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        UiCommand::Connect => {
                            if let Some(s) = active_stop.take() {
                                s.store(true, Ordering::Relaxed);
                            }
                            if let Some(t) = active_task.take() {
                                let _ = t.await;
                            }
                            let stop = Arc::new(AtomicBool::new(false));
                            let task = tokio::spawn(run_livekit_supervisor(
                                Arc::clone(&bg_state),
                                bg_ndi.clone(),
                                Arc::clone(&stop),
                            ));
                            active_stop = Some(stop);
                            active_task = Some(task);
                        }
                        UiCommand::Disconnect => {
                            if let Some(s) = active_stop.take() {
                                s.store(true, Ordering::Relaxed);
                            }
                            if let Some(t) = active_task.take() {
                                let _ = t.await;
                            }
                        }
                        UiCommand::SetLocalBlackout(val) => {
                            bg_state.local_blackout.store(val, Ordering::Relaxed);
                            info!("Local blackout set to {val}");
                        }
                        UiCommand::UpdateConfig(new_cfg) => {
                            *write_lock(&bg_state.config) = new_cfg;
                        }
                        UiCommand::SetVideoSource { kind, name } => {
                            let mut c = write_lock(&bg_state.config);
                            c.video_source_kind = kind;
                            match kind {
                                VideoSourceKind::Ndi => c.ndi_input_name = name,
                                VideoSourceKind::OsCamera => c.camera_device_name = name,
                                VideoSourceKind::TestPattern => {}
                            }
                        }
                        UiCommand::RefreshDevices => {
                            let st = Arc::clone(&bg_state);
                            let n = bg_ndi.clone();
                            tokio::task::spawn_blocking(move || {
                                refresh_devices(&st, &n);
                            });
                        }
                        UiCommand::Shutdown => {
                            if let Some(s) = active_stop.take() {
                                s.store(true, Ordering::Relaxed);
                            }
                            if let Some(t) = active_task.take() {
                                let _ = t.await;
                            }
                            break;
                        }
                    }
                }
            });
        })?;

    if run_headless {
        info!(
            "Running conf-client in headless mode (mode={}); press Ctrl+C to stop",
            read_lock(&app_state.config).mode.as_str()
        );
        let _ = rt_handle.join();
        return Ok(());
    }

    #[cfg(feature = "gui")]
    {
        ui::run_gui(app_state, cmd_tx.clone());
        let _ = cmd_tx.send(UiCommand::Shutdown);
        let _ = rt_handle.join();
    }

    Ok(())
}
