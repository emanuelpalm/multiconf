use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::{
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
    label::Label,
    Sizable,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{ClientConfig, OperatingMode, VideoSourceKind};
use crate::state::{read_lock, write_lock, AppState, ConnectionStatus, StatusSnapshot, UiCommand};
use crate::ui::meter::render_audio_meter;

const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

pub struct MainView {
    app_state: Arc<AppState>,
    cmd_tx: UnboundedSender<UiCommand>,
    snapshot: StatusSnapshot,
    settings_expanded: bool,
    pending_config_save: Option<Instant>,

    server_url_input: Entity<InputState>,
    api_key_input: Entity<InputState>,
    ndi_out_input: Entity<InputState>,
    obs_name_a_input: Entity<InputState>,
    obs_name_b_input: Entity<InputState>,
    ndi_in_input: Entity<InputState>,

    _subscriptions: Vec<Subscription>,
    _poll_task: Task<()>,
}

impl Drop for MainView {
    fn drop(&mut self) {
        if self.pending_config_save.take().is_some() {
            let cfg = read_lock(&self.app_state.config).clone();
            let _ = cfg.save_default();
        }
    }
}

impl MainView {
    pub fn new(
        app_state: Arc<AppState>,
        cmd_tx: UnboundedSender<UiCommand>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_cfg = read_lock(&app_state.config).clone();
        let snapshot = app_state.snapshot();
        let settings_expanded = initial_cfg.api_key.trim().is_empty();

        let server_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://app.yourdomain.com")
                .default_value(initial_cfg.server_url.clone())
        });
        let api_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Venue or OBS API key")
                .default_value(initial_cfg.api_key.clone())
                .masked(true)
        });
        let ndi_out_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Conference-Projector")
                .default_value(initial_cfg.ndi_output_name.clone())
        });
        let obs_name_a_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Conf-Venue-A")
                .default_value(initial_cfg.obs_ndi_name_a.clone())
        });
        let obs_name_b_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Conf-Venue-B")
                .default_value(initial_cfg.obs_ndi_name_b.clone())
        });
        let ndi_in_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("PTZ camera NDI source name")
                .default_value(initial_cfg.ndi_input_name.clone())
        });

        let mut subs = Vec::new();
        for (entity, field) in [
            (server_url_input.clone(), "server_url"),
            (api_key_input.clone(), "api_key"),
            (ndi_out_input.clone(), "ndi_out"),
            (obs_name_a_input.clone(), "obs_a"),
            (obs_name_b_input.clone(), "obs_b"),
            (ndi_in_input.clone(), "ndi_in"),
        ] {
            let sub = cx.subscribe_in(&entity, window, move |this, state, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let val = state.read(cx).value().to_string();
                    this.mutate_config(|cfg| match field {
                        "server_url" => cfg.server_url = val,
                        "api_key" => cfg.api_key = val,
                        "ndi_out" => cfg.ndi_output_name = val,
                        "obs_a" => cfg.obs_ndi_name_a = val,
                        "obs_b" => cfg.obs_ndi_name_b = val,
                        "ndi_in" => cfg.ndi_input_name = val,
                        _ => {}
                    });
                    cx.notify();
                }
            });
            subs.push(sub);
        }

        // 20 Hz polling timer reading lock-free atomics & snapshots from background threads
        // and flushing debounced config saves off the UI thread.
        let poll_state = Arc::clone(&app_state);
        let poll_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let snap = poll_state.snapshot();
                let mut cfg_to_save: Option<ClientConfig> = None;
                let updated = this.update(cx, |view, cx| {
                    view.snapshot = snap;
                    if let Some(dirty_at) = view.pending_config_save {
                        if dirty_at.elapsed() >= CONFIG_SAVE_DEBOUNCE {
                            view.pending_config_save = None;
                            cfg_to_save = Some(read_lock(&view.app_state.config).clone());
                        }
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
                if let Some(cfg) = cfg_to_save {
                    cx.background_executor()
                        .spawn(async move {
                            let _ = cfg.save_default();
                        })
                        .detach();
                }
            }
        });

        Self {
            app_state,
            cmd_tx,
            snapshot,
            settings_expanded,
            pending_config_save: None,
            server_url_input,
            api_key_input,
            ndi_out_input,
            obs_name_a_input,
            obs_name_b_input,
            ndi_in_input,
            _subscriptions: subs,
            _poll_task: poll_task,
        }
    }

    fn mutate_config(&mut self, f: impl FnOnce(&mut ClientConfig)) {
        let updated = {
            let mut guard = write_lock(&self.app_state.config);
            f(&mut guard);
            guard.clone()
        };
        self.pending_config_save = Some(Instant::now());
        let _ = self.cmd_tx.send(UiCommand::UpdateConfig(updated));
    }

    fn flush_config_save(&mut self, cx: &mut Context<Self>) {
        if self.pending_config_save.take().is_some() {
            let cfg = read_lock(&self.app_state.config).clone();
            cx.background_executor()
                .spawn(async move {
                    let _ = cfg.save_default();
                })
                .detach();
        }
    }

    fn is_connected_or_connecting(&self) -> bool {
        matches!(
            self.snapshot.connection,
            ConnectionStatus::Connected
                | ConnectionStatus::Connecting
                | ConnectionStatus::Reconnecting { .. }
        )
    }

    fn render_status_banner(&self) -> impl IntoElement {
        let (bg, border, text_color, headline, subline) = match self.snapshot.mode {
            OperatingMode::ObsBridge => (
                rgb(0x172554),
                rgb(0x1d4ed8),
                rgb(0xbfdbfe),
                "OBS BRIDGE — DUAL LIVE NDI FEED".to_string(),
                format!(
                    "Active route: {} (ignored by OBS bridge)",
                    self.snapshot.routing.active_venue
                ),
            ),
            mode => {
                let my_id = self
                    .snapshot
                    .active_venue_id
                    .as_deref()
                    .or_else(|| mode.venue_id())
                    .unwrap_or("venue-a");
                let other_id = mode.other_venue_id().unwrap_or("other venues");
                if self.snapshot.local_blackout {
                    (
                        rgb(0x27272a),
                        rgb(0x52525b),
                        rgb(0xf4f4f5),
                        "LOCAL BLACKOUT OVERRIDE ACTIVE".to_string(),
                        "NDI output forced to BT.709 black & local audio muted".to_string(),
                    )
                } else if self.snapshot.routing.is_venue_broadcasting(my_id) {
                    (
                        rgb(0x4c0519),
                        rgb(0xe11d48),
                        rgb(0xfecdd3),
                        "ON AIR — BROADCASTING".to_string(),
                        format!("Sending {} to {} & OBS", my_id, other_id),
                    )
                } else if self.snapshot.routing.is_venue_receiving(my_id) {
                    (
                        rgb(0x0c4a6e),
                        rgb(0x0284c7),
                        rgb(0xbae6fd),
                        format!(
                            "RECEIVING {} → PROJECTOR",
                            self.snapshot.routing.active_venue.to_uppercase()
                        ),
                        if self.snapshot.mic_auto_muted {
                            "Local mic auto-muted for echo prevention".to_string()
                        } else {
                            "Auto-mute disabled".to_string()
                        },
                    )
                } else {
                    (
                        rgb(0x27272a),
                        rgb(0x3f3f46),
                        rgb(0xe4e4e7),
                        "STANDBY — BLACKOUT".to_string(),
                        "Outputting continuous BT.709 black lock frame".to_string(),
                    )
                }
            }
        };

        div()
            .flex()
            .flex_col()
            .gap_0p5()
            .w_full()
            .px_4()
            .py_3()
            .rounded_lg()
            .bg(bg)
            .border_1()
            .border_color(border)
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::BOLD)
                    .text_color(text_color)
                    .child(headline),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xd4d4d8))
                    .child(subline),
            )
    }

    fn render_cycle_picker(
        &self,
        id: &'static str,
        current: &str,
        empty_label: &'static str,
        allow_reset_to_empty: bool,
        options: Vec<String>,
        cx: &mut Context<Self>,
        on_pick: impl Fn(&mut Self, String, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        let display = if current.trim().is_empty() {
            empty_label.to_string()
        } else {
            current.to_string()
        };

        let opts_clone = options.clone();
        let current_owned = current.to_string();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .w_full()
            .px_2p5()
            .py_1p5()
            .rounded_md()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x3f3f46))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xe4e4e7))
                    .truncate()
                    .child(display),
            )
            .child(
                Button::new(id)
                    .xsmall()
                    .outline()
                    .label("Cycle")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if opts_clone.is_empty() {
                            return;
                        }
                        let next = match opts_clone.iter().position(|s| s == &current_owned) {
                            Some(i) if i + 1 < opts_clone.len() => opts_clone[i + 1].clone(),
                            Some(_) if allow_reset_to_empty => String::new(),
                            Some(_) => opts_clone[0].clone(),
                            None => opts_clone[0].clone(),
                        };
                        on_pick(this, next, window, cx);
                        cx.notify();
                    })),
            )
    }

    fn render_connection_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cfg = read_lock(&self.app_state.config).clone();
        let expanded = self.settings_expanded;
        let is_active = self.is_connected_or_connecting();

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xa1a1aa))
                            .child("CONNECTION SETTINGS"),
                    )
                    .child(
                        Button::new("toggle-settings")
                            .xsmall()
                            .outline()
                            .label(if expanded { "Hide" } else { "Edit" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_expanded = !this.settings_expanded;
                                cx.notify();
                            })),
                    ),
            )
            .when(self.snapshot.reconnect_required && is_active, |el| {
                el.child(
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .bg(rgb(0x451a03))
                        .border_1()
                        .border_color(rgb(0xd97706))
                        .text_xs()
                        .text_color(rgb(0xfde68a))
                        .child("Connection settings changed — click Disconnect then Connect to apply."),
                )
            })
            .when(expanded, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .pt_1()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(Label::new("Mode").text_xs())
                                .child(
                                    div()
                                        .flex()
                                        .gap_1p5()
                                        .children(
                                            [
                                                OperatingMode::VenueA,
                                                OperatingMode::VenueB,
                                                OperatingMode::ObsBridge,
                                            ]
                                            .into_iter()
                                            .map(|mode| {
                                                let selected = cfg.mode == mode;
                                                let btn = Button::new(mode.as_str())
                                                    .small()
                                                    .label(mode.display_name());
                                                let btn = if selected {
                                                    btn.primary()
                                                } else {
                                                    btn.outline()
                                                };
                                                btn.on_click(cx.listener(move |this, _, _, cx| {
                                                    this.mutate_config(|c| c.mode = mode);
                                                    cx.notify();
                                                }))
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(Label::new("Server URL").text_xs())
                                .child(Input::new(&self.server_url_input)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(Label::new("API Key").text_xs())
                                .child(Input::new(&self.api_key_input).mask_toggle()),
                        )
                        .child(
                            Checkbox::new("auto-connect")
                                .label("Auto-connect on startup")
                                .checked(cfg.auto_connect)
                                .on_change(cx.listener(|this, val, _, cx| {
                                    this.mutate_config(|c| c.auto_connect = *val);
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_1()
                    .child(if is_active {
                        Button::new("disconnect-btn")
                            .danger()
                            .small()
                            .label("Disconnect")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.flush_config_save(cx);
                                let _ = this.cmd_tx.send(UiCommand::Disconnect);
                                cx.notify();
                            }))
                    } else {
                        Button::new("connect-btn")
                            .primary()
                            .small()
                            .label("Connect")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_expanded = false;
                                this.flush_config_save(cx);
                                let _ = this.cmd_tx.send(UiCommand::Connect);
                                cx.notify();
                            }))
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(if self.snapshot.ndi_available {
                                rgb(0x34d399)
                            } else {
                                rgb(0xfbbf24)
                            })
                            .child(if self.snapshot.ndi_available {
                                "NDI 6 Runtime: Ready"
                            } else {
                                "NDI 6 Runtime: Missing"
                            }),
                    ),
            )
    }

    fn render_venue_inputs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cfg = read_lock(&self.app_state.config).clone();
        let mic_badge = if self.snapshot.mic_auto_muted {
            Some("AUTO-MUTED")
        } else {
            None
        };

        div()
            .flex()
            .flex_col()
            .gap_2p5()
            .p_3()
            .rounded_lg()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xa1a1aa))
                            .child("INPUTS (VENUE PUBLISH)"),
                    )
                    .child(
                        Button::new("refresh-devices")
                            .xsmall()
                            .outline()
                            .label("Refresh Sources")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let _ = this.cmd_tx.send(UiCommand::RefreshDevices);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1p5()
                    .children(
                        [
                            VideoSourceKind::Ndi,
                            VideoSourceKind::OsCamera,
                            VideoSourceKind::TestPattern,
                        ]
                        .into_iter()
                        .map(|kind| {
                            let active = cfg.video_source_kind == kind;
                            let btn = Button::new(format!("src-{}", kind.display_name()))
                                .xsmall()
                                .label(kind.display_name());
                            let btn = if active { btn.primary() } else { btn.outline() };
                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                this.mutate_config(|c| c.video_source_kind = kind);
                                let name = {
                                    let c = read_lock(&this.app_state.config);
                                    match kind {
                                        VideoSourceKind::Ndi => c.ndi_input_name.clone(),
                                        VideoSourceKind::OsCamera => c.camera_device_name.clone(),
                                        VideoSourceKind::TestPattern => String::new(),
                                    }
                                };
                                let _ = this
                                    .cmd_tx
                                    .send(UiCommand::SetVideoSource { kind, name });
                                cx.notify();
                            }))
                        }),
                    ),
            )
            .when(cfg.video_source_kind == VideoSourceKind::Ndi, |el| {
                el.child(Input::new(&self.ndi_in_input))
                    .when(!self.snapshot.ndi_sources.is_empty(), |inner| {
                        inner.child(self.render_cycle_picker(
                            "cycle-ndi-in",
                            &cfg.ndi_input_name,
                            "Select NDI source...",
                            false,
                            self.snapshot.ndi_sources.clone(),
                            cx,
                            |this, picked, window, cx| {
                                this.mutate_config(|c| c.ndi_input_name = picked.clone());
                                this.ndi_in_input.update(cx, |input, cx| {
                                    input.set_value(picked.clone(), window, cx);
                                });
                                let _ = this.cmd_tx.send(UiCommand::SetVideoSource {
                                    kind: VideoSourceKind::Ndi,
                                    name: picked,
                                });
                            },
                        ))
                    })
            })
            .when(cfg.video_source_kind == VideoSourceKind::OsCamera, |el| {
                el.child(self.render_cycle_picker(
                    "cycle-cam",
                    &cfg.camera_device_name,
                    "System default camera",
                    true,
                    self.snapshot.camera_devices.clone(),
                    cx,
                    |this, picked, _, _| {
                        this.mutate_config(|c| c.camera_device_name = picked.clone());
                        let _ = this.cmd_tx.send(UiCommand::SetVideoSource {
                            kind: VideoSourceKind::OsCamera,
                            name: picked,
                        });
                    },
                ))
            })
            .when(cfg.video_source_kind == VideoSourceKind::TestPattern, |el| {
                el.child(
                    Checkbox::new("test-tone")
                        .label("Include synthetic 440/554 Hz test tone")
                        .checked(cfg.test_pattern_tone)
                        .on_change(cx.listener(|this, val, _, cx| {
                            this.mutate_config(|c| c.test_pattern_tone = *val);
                            cx.notify();
                        })),
                )
            })
            .when_some(self.snapshot.capture_warning.clone(), |el, warn_msg| {
                el.child(
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .bg(rgb(0x451a03))
                        .border_1()
                        .border_color(rgb(0xd97706))
                        .text_xs()
                        .text_color(rgb(0xfde68a))
                        .child(warn_msg),
                )
            })
            .when_some(self.snapshot.audio_warning.clone(), |el, warn_msg| {
                el.child(
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .bg(rgb(0x451a03))
                        .border_1()
                        .border_color(rgb(0xd97706))
                        .text_xs()
                        .text_color(rgb(0xfde68a))
                        .child(warn_msg),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(Label::new("Audio Input Device (Tesira / Mic)").text_xs())
                    .child(self.render_cycle_picker(
                        "cycle-audio-in",
                        &cfg.audio_input_device,
                        "System default",
                        true,
                        self.snapshot.audio_inputs.clone(),
                        cx,
                        |this, picked, _, _| {
                            this.mutate_config(|c| c.audio_input_device = picked);
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xd4d4d8))
                            .child(format!("Input Channel: {}", cfg.audio_input_channel)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                Button::new("ch-dec")
                                    .xsmall()
                                    .outline()
                                    .label("-")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mutate_config(|c| {
                                            c.audio_input_channel =
                                                c.audio_input_channel.saturating_sub(1);
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("ch-inc")
                                    .xsmall()
                                    .outline()
                                    .label("+")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mutate_config(|c| {
                                            c.audio_input_channel =
                                                (c.audio_input_channel + 1).min(31);
                                        });
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(render_audio_meter(
                "Mic Input",
                self.snapshot.mic_rms,
                self.snapshot.mic_peak,
                self.snapshot.mic_auto_muted,
                mic_badge,
            ))
    }

    fn render_venue_outputs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cfg = read_lock(&self.app_state.config).clone();
        let blackout = self.snapshot.local_blackout;

        div()
            .flex()
            .flex_col()
            .gap_2p5()
            .p_3()
            .rounded_lg()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xa1a1aa))
                    .child("OUTPUTS (MAGEWELL & TESIRA)"),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(Label::new("NDI Output Stream Name").text_xs())
                    .child(Input::new(&self.ndi_out_input)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(Label::new("Local Audio Output Device (Tesira)").text_xs())
                    .child(self.render_cycle_picker(
                        "cycle-audio-out",
                        &cfg.audio_output_device,
                        "System default",
                        true,
                        self.snapshot.audio_outputs.clone(),
                        cx,
                        |this, picked, _, _| {
                            this.mutate_config(|c| c.audio_output_device = picked);
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xd4d4d8))
                            .child(format!("Local Audio Delay: {} ms", cfg.audio_delay_ms)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                Button::new("delay-dec")
                                    .xsmall()
                                    .outline()
                                    .label("-10ms")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mutate_config(|c| {
                                            c.audio_delay_ms = c.audio_delay_ms.saturating_sub(10);
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("delay-inc")
                                    .xsmall()
                                    .outline()
                                    .label("+10ms")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mutate_config(|c| {
                                            c.audio_delay_ms = (c.audio_delay_ms + 10).min(500);
                                        });
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                Checkbox::new("embed-ndi-audio")
                    .label("Embed Audio in NDI")
                    .checked(cfg.embed_audio_in_ndi)
                    .on_change(cx.listener(|this, val, _, cx| {
                        this.mutate_config(|c| c.embed_audio_in_ndi = *val);
                        cx.notify();
                    })),
            )
            .child(render_audio_meter(
                "Incoming Audio",
                self.snapshot.incoming_rms,
                self.snapshot.incoming_peak,
                !self.snapshot.playback_enabled,
                if blackout { Some("BLACKOUT") } else { None },
            ))
            .child(
                Button::new("local-blackout-btn")
                    .label(if blackout {
                        "Local Blackout: ON (Click to Restore)"
                    } else {
                        "Local Blackout (Emergency)"
                    })
                    .with_variant(if blackout {
                        gpui_kit::component::button::ButtonVariant::Danger
                    } else {
                        gpui_kit::component::button::ButtonVariant::Secondary
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next = !this.app_state.local_blackout.load(Ordering::Relaxed);
                        this.app_state.local_blackout.store(next, Ordering::Relaxed);
                        let _ = this.cmd_tx.send(UiCommand::SetLocalBlackout(next));
                        cx.notify();
                    })),
            )
    }

    fn render_obs_outputs(&self) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded_lg()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xa1a1aa))
                    .child("OBS BRIDGE NDI OUTPUTS"),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(Label::new("Venue A NDI Stream Name").text_xs())
                    .child(Input::new(&self.obs_name_a_input))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_xs()
                            .text_color(if self.snapshot.obs_online_a {
                                rgb(0x34d399)
                            } else {
                                rgb(0x71717a)
                            })
                            .child(if self.snapshot.obs_online_a {
                                "Venue A: Online"
                            } else {
                                "Venue A: Offline (sending black)"
                            })
                            .child(format!("{:.1} fps", self.snapshot.obs_fps_a)),
                    )
                    .child(render_audio_meter(
                        "Venue A Audio",
                        self.snapshot.obs_rms_a,
                        self.snapshot.obs_peak_a,
                        !self.snapshot.obs_online_a,
                        None,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .pt_2()
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .child(Label::new("Venue B NDI Stream Name").text_xs())
                    .child(Input::new(&self.obs_name_b_input))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_xs()
                            .text_color(if self.snapshot.obs_online_b {
                                rgb(0x34d399)
                            } else {
                                rgb(0x71717a)
                            })
                            .child(if self.snapshot.obs_online_b {
                                "Venue B: Online"
                            } else {
                                "Venue B: Offline (sending black)"
                            })
                            .child(format!("{:.1} fps", self.snapshot.obs_fps_b)),
                    )
                    .child(render_audio_meter(
                        "Venue B Audio",
                        self.snapshot.obs_rms_b,
                        self.snapshot.obs_peak_b,
                        !self.snapshot.obs_online_b,
                        None,
                    )),
            )
    }
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let conn_label = self.snapshot.connection.label();
        let conn_color = match self.snapshot.connection {
            ConnectionStatus::Connected => rgb(0x34d399),
            ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. } => rgb(0xfbbf24),
            ConnectionStatus::Disconnected => rgb(0x71717a),
            ConnectionStatus::Error(_) => rgb(0xf43f5e),
        };
        let dashboard_url = read_lock(&self.app_state.config)
            .server_url
            .trim()
            .trim_end_matches('/')
            .to_string();

        let footer_diag = if self.snapshot.mode == OperatingMode::ObsBridge {
            format!(
                "A: {:.1} fps | B: {:.1} fps",
                self.snapshot.obs_fps_a, self.snapshot.obs_fps_b
            )
        } else {
            format!(
                "TX: {:.1} fps | 720p30 {}/Simulcast",
                self.snapshot.outgoing_fps,
                self.snapshot.video_codec.display_name()
            )
        };

        let mode_badge = self
            .snapshot
            .active_venue_id
            .clone()
            .filter(|id| Some(id.as_str()) != self.snapshot.mode.venue_id())
            .unwrap_or_else(|| self.snapshot.mode.display_name().to_string());

        div()
            .flex()
            .flex_col()
            .size_full()
            .p_4()
            .gap_3()
            .bg(rgb(0x09090b))
            .text_color(rgb(0xf4f4f5))
            // Header (pinned)
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::BOLD)
                                    .child("Conf Bridge"),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(rgb(0x27272a))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xe4e4e7))
                                    .child(mode_badge),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .px_2p5()
                            .py_1()
                            .rounded_full()
                            .bg(rgb(0x18181b))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .child(div().size_2().rounded_full().bg(conn_color))
                            .child(div().text_xs().text_color(rgb(0xd4d4d8)).child(conn_label)),
                    ),
            )
            // Scrollable body so expanding settings never clips Local Blackout or meters
            .child(
                div()
                    .id("main-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(self.render_status_banner())
                    .child(self.render_connection_section(cx))
                    .when(self.snapshot.mode != OperatingMode::ObsBridge, |el| {
                        el.child(self.render_venue_inputs(cx))
                            .child(self.render_venue_outputs(cx))
                    })
                    .when(self.snapshot.mode == OperatingMode::ObsBridge, |el| {
                        el.child(self.render_obs_outputs())
                    }),
            )
            // Footer (pinned)
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pt_2()
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xa1a1aa))
                            .child(footer_diag),
                    )
                    .child(
                        Button::new("open-dashboard")
                            .xsmall()
                            .outline()
                            .label("Open Web Control")
                            .on_click(move |_, _, _| {
                                if dashboard_url.starts_with("http://")
                                    || dashboard_url.starts_with("https://")
                                {
                                    let _ = open::that(&dashboard_url);
                                }
                            }),
                    ),
            )
    }
}
