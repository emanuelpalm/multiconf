pub mod main_view;
pub mod meter;

use std::sync::Arc;

use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::*;
use tokio::sync::mpsc::UnboundedSender;

use crate::state::{AppState, UiCommand};
use crate::ui::main_view::MainView;

/// Launches the lean ~520×680 GPUI-kit desktop window on the main thread.
pub fn run_gui(app_state: Arc<AppState>, cmd_tx: UnboundedSender<UiCommand>) {
    application()
        .with_assets(assets::Assets)
        .run(move |cx| {
            init(cx);
            Theme::change(ThemeMode::Dark, None, cx);

            let bounds = Bounds::centered(None, size(px(520.0), px(740.0)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(460.0), px(600.0))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Conf Bridge".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let state = Arc::clone(&app_state);
            let tx = cmd_tx.clone();
            open_window(options, cx, move |window, cx| {
                cx.new(|cx| MainView::new(state, tx, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
