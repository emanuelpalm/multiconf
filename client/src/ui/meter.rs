use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::state::linear_to_db;

/// Lightweight horizontal dBFS audio level meter bar with green/amber/red zone
/// tinting and a peak-hold tick marker.
pub fn render_audio_meter(
    label: &str,
    rms_linear: f32,
    peak_linear: f32,
    muted: bool,
    badge: Option<&str>,
) -> impl IntoElement {
    let min_db = -60.0f32;
    let rms_db = if muted { -80.0 } else { linear_to_db(rms_linear) };
    let peak_db = if muted { -80.0 } else { linear_to_db(peak_linear) };

    let rms_pct = if rms_db <= min_db {
        0.0
    } else {
        ((rms_db - min_db) / -min_db).clamp(0.0, 1.0)
    };
    let peak_pct = if peak_db <= min_db {
        0.0
    } else {
        ((peak_db - min_db) / -min_db).clamp(0.0, 1.0)
    };

    let fill_color = if muted {
        rgb(0x52525b)
    } else if peak_db > -6.0 {
        rgb(0xf43f5e) // Red hot zone
    } else if peak_db > -18.0 {
        rgb(0xfbbf24) // Amber nominal peak
    } else {
        rgb(0x34d399) // Emerald healthy level
    };

    let db_text = if muted || peak_db <= -59.0 {
        "-∞ dB".to_string()
    } else {
        format!("{:.0} dB", peak_db)
    };

    div()
        .flex()
        .flex_col()
        .gap_1()
        .w_full()
        .child(
            div()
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
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0xd4d4d8))
                                .child(label.to_string()),
                        )
                        .when_some(badge, |el, b| {
                            el.child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x78350f))
                                    .text_color(rgb(0xfcd34d))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(b.to_string()),
                            )
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xa1a1aa))
                        .child(db_text),
                ),
        )
        .child(
            div()
                .relative()
                .h_3()
                .w_full()
                .rounded_sm()
                .overflow_hidden()
                .bg(rgb(0x18181b))
                .border_1()
                .border_color(rgb(0x27272a))
                .child(
                    div()
                        .h_full()
                        .w(relative(rms_pct))
                        .bg(fill_color),
                )
                .when(peak_pct > 0.01 && !muted, |el| {
                    el.child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(relative((peak_pct - 0.01).max(0.0)))
                            .w(px(2.0))
                            .bg(rgb(0xffffff)),
                    )
                }),
        )
}
