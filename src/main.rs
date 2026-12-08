#![cfg_attr(windows, windows_subsystem = "windows")]

use cli_batch_runner::{app::BatchRunner, config};
use gpui_kit::assets::AllAssets;
use gpui_kit::{AppContext, Bounds, WindowBounds, WindowOptions, point, px, size};

fn main() {
    gpui_kit::application().with_assets(AllAssets).run(|cx| {
        gpui_kit::init(cx);
        let (mut app_config, warning, save_allowed) = config::load();
        app_config.normalize();
        cli_batch_runner::theme::load_builtin_themes(cx)
            .expect("bundled GPUI Kit themes must parse successfully");
        app_config.theme = cli_batch_runner::theme::resolve_theme_name(&app_config.theme, cx);
        cli_batch_runner::theme::apply(&app_config.theme, cx);

        let min_size = size(px(650.), px(420.));
        let window_size = size(
            px(app_config
                .window_w
                .filter(|w| w.is_finite() && *w > 0.)
                .unwrap_or(700.))
            .max(min_size.width),
            px(app_config
                .window_h
                .filter(|h| h.is_finite() && *h > 0.)
                .unwrap_or(540.))
            .max(min_size.height),
        );
        let bounds = if let (Some(x), Some(y)) = (app_config.window_x, app_config.window_y) {
            Bounds {
                origin: point(px(x), px(y)),
                size: window_size,
            }
        } else {
            Bounds::centered(None, window_size, cx)
        };

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            is_resizable: true,
            window_min_size: Some(min_size),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            let app =
                cx.new(|cx| BatchRunner::new(app_config, warning, save_allowed, true, window, cx));
            let weak_app = app.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                if let Some(app) = weak_app.upgrade() {
                    app.update(cx, |app, _| app.persist_window_bounds(window, true));
                }
                true
            });
            app
        })
        .expect("could not open CLI Batch Runner window");
    });
}
