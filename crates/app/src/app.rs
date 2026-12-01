use anyhow::Context as _;
use ely_gpui_component::Assets;
use gpui::{
    App, AppContext, Bounds, Entity, TitlebarOptions, WindowBounds, WindowHandle, WindowOptions,
};

use crate::{
    control,
    i18n::{keys, tr},
    platform,
    state::{AppState, StateOptions},
    ui::{
        metrics::{WINDOW_MIN_SIZE, WINDOW_SIZE},
        root::RootView,
    },
};

/// The window's app id. A Linux desktop finds the launcher entry for a window, and with it the
/// window's icon, by this name: the entry the Linux download carries is named after it.
const APP_ID: &str = "colab-playground";

/// Runs the app until its last window closes. `control` answers `colab-playground ctl` and a
/// second launch once the window is up.
pub fn run(options: StateOptions, control: Option<control::Service>) {
    gpui_platform::application()
        .with_assets(Assets)
        .run(move |cx: &mut App| {
            if let Err(error) = ely_gpui_component::init(cx) {
                log::error!("app: Ely failed to start: {error:#}");
                cx.quit();
                return;
            }
            let state = AppState::init(options, cx);
            if let Err(error) = open_main_window(state.clone(), cx) {
                log::error!("app: {error:#}");
                cx.quit();
                return;
            }
            #[cfg(target_os = "macos")]
            crate::status_bar::install();
            if let Some(service) = control {
                control::serve(service, state, cx);
            }
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            cx.activate(true);
        });
}

/// Options for the main window: centred, with a minimum size, and no OS title bar (the title
/// is still set for the taskbar and window switcher; the app draws its own strip, see
/// `ui::titlebar`). Decorations, background and traffic lights per OS come from `platform`.
pub fn window_options(cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, WINDOW_SIZE, cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(WINDOW_MIN_SIZE),
        titlebar: Some(TitlebarOptions {
            title: Some(tr(cx, keys::APP_NAME)),
            appears_transparent: true,
            traffic_light_position: platform::traffic_light_position(cx),
        }),
        window_decorations: platform::window_decorations(),
        window_background: platform::window_background(),
        app_id: Some(APP_ID.into()),
        ..Default::default()
    }
}

pub fn open_main_window(
    state: Entity<AppState>,
    cx: &mut App,
) -> anyhow::Result<WindowHandle<RootView>> {
    let options = window_options(cx);
    cx.open_window(options, |window, cx| {
        window.on_next_frame(|_, _| log::info!("app: first frame drawn"));
        cx.new(|cx| RootView::new(state, window, cx))
    })
    .context("the main window failed to open")
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::APP_ID;

    fn linux_launcher_entry() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../assets/linux/{APP_ID}.desktop"));
        fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} is unreadable: {error}", path.display()))
    }

    #[test]
    fn the_linux_launcher_entry_is_named_after_the_app_id() {
        let wm_class = format!("StartupWMClass={APP_ID}");
        assert!(
            linux_launcher_entry().lines().any(|line| line == wm_class),
            "{APP_ID}.desktop lacks {wm_class}"
        );
    }

    #[test]
    fn the_linux_launcher_entry_describes_the_app_as_cargo_toml_does() {
        let entry = linux_launcher_entry();
        let comments: Vec<&str> = entry
            .lines()
            .filter(|line| line.starts_with("Comment"))
            .collect();
        assert_eq!(
            comments,
            [format!("Comment={}", env!("CARGO_PKG_DESCRIPTION"))]
        );
    }
}
