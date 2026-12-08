use anyhow::Context as _;
use ely_gpui_component::Assets;
use gpui::{
    App, AppContext, Bounds, Entity, QuitMode, TitlebarOptions, WindowBounds, WindowHandle,
    WindowOptions,
};

use crate::{
    control,
    i18n::{keys, tr},
    platform,
    state::{AppState, StateOptions, WindowPlace},
    tray,
    ui::{
        metrics::{WINDOW_MIN_SIZE, WINDOW_SIZE},
        root::RootView,
    },
};

/// The window's app id. A Linux desktop finds the launcher entry for a window, and with it the
/// window's icon, by this name: the entry the Linux download carries is named after it.
const APP_ID: &str = "colab-playground";

/// Runs the app until it quits: after the user decides to, or when its last window closes
/// other than into the tray. `control` answers `colab-playground ctl` and a second launch once
/// the window is up.
pub fn run(options: StateOptions, control: Option<control::Service>) {
    // The app decides when it quits: a window closed into the tray leaves it running.
    let application = gpui_platform::application()
        .with_assets(Assets)
        .with_quit_mode(QuitMode::Explicit);
    // macOS: a click on the Dock icon, or opening the app again from Finder.
    application.on_reopen(show_main_window);
    application.run(move |cx: &mut App| {
        if let Err(error) = ely_gpui_component::init(cx) {
            log::error!("app: Ely failed to start: {error:#}");
            cx.quit();
            return;
        }
        let state = AppState::init(options, cx);
        if let Err(error) = open_main_window(state.clone(), None, cx) {
            log::error!("app: {error:#}");
            cx.quit();
            return;
        }
        if let Some(service) = control {
            control::serve(service, state.clone(), cx);
        }
        tray::install(&state, cx);
        cx.on_window_closed(|cx, _| {
            let hidden =
                AppState::try_global(cx).is_some_and(|state| state.read(cx).window_hidden());
            if cx.windows().is_empty() && !hidden {
                cx.quit();
            }
        })
        .detach();
        cx.observe(&state, |state, cx| {
            if state.read(cx).has_show_request()
                && state.update(cx, |state, _| state.take_show_request())
            {
                show_main_window(cx);
            }
        })
        .detach();
        cx.activate(true);
    });
}

/// Options for the main window: centred at its default size, or where it was when it closed
/// into the tray (on Wayland the compositor chooses), with a minimum size, and no OS title bar
/// (the title is still set for the taskbar and window switcher; the app draws its own strip, see
/// `ui::titlebar`). Decorations, background and traffic lights per OS come from `platform`.
pub fn window_options(place: Option<WindowPlace>, cx: &App) -> WindowOptions {
    let (window_bounds, display_id) = match place {
        Some(place) => (place.bounds, place.display),
        None => (
            WindowBounds::Windowed(Bounds::centered(None, WINDOW_SIZE, cx)),
            None,
        ),
    };
    WindowOptions {
        window_bounds: Some(window_bounds),
        display_id,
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
    place: Option<WindowPlace>,
    cx: &mut App,
) -> anyhow::Result<WindowHandle<RootView>> {
    let options = window_options(place, cx);
    cx.open_window(options, |window, cx| {
        window.on_next_frame(|_, _| log::info!("app: first frame drawn"));
        cx.new(|cx| RootView::new(state, window, cx))
    })
    .context("the main window failed to open")
}

/// Brings the main window to the front, opening it again where it was if it closed into the
/// tray.
pub fn show_main_window(cx: &mut App) {
    let Some(state) = AppState::try_global(cx) else {
        return;
    };
    if let Some(place) = state.update(cx, |state, _| state.take_hidden_window()) {
        log::info!("app: opening the window again");
        if let Err(error) = open_main_window(state.clone(), Some(place), cx) {
            // The user asked to see the window, not to quit: the app keeps running behind its
            // icon, whose Open tries again.
            log::error!("app: {error:#}");
            state.update(cx, |state, cx| state.window_stayed_in_tray(place, cx));
            return;
        }
    }
    // Also a window that just opened: on Windows only activating the window itself brings a
    // program in the background to the front (`cx.activate` does nothing there).
    for window in cx.windows() {
        if let Err(error) = window.update(cx, |_, window, _| window.activate_window()) {
            log::warn!("app: could not bring a window forward: {error}");
        }
    }
    cx.activate(true);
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
