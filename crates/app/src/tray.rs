//! The icon in the system tray (the menu bar on macOS), whose menu opens the window or quits.
//! It shows while the setting to close into the tray is on, so a window closed into the tray
//! always has a way back.

use ely_gpui_component::desktop::{TrayIcon, TrayItem, TrayLook};
use gpui::{App, Entity, Global};

use crate::{
    app,
    i18n::{Language, keys, tr},
    platform,
    state::{AppState, Overlay, TrayStatus},
};

/// The menu bar's symbol on macOS: the bolt of the app's icon.
const SYMBOL: &str = "bolt.fill";

#[derive(Clone, Copy)]
enum Row {
    Open,
    Quit,
}

/// The menu, top to bottom; `None` is a separator. A left click on the icon (Windows, Linux)
/// picks the first row.
const MENU: [Option<Row>; 3] = [Some(Row::Open), None, Some(Row::Quit)];

#[derive(Default)]
struct Tray {
    icon: Option<TrayIcon>,
    /// The language of the icon's labels, or of the try that showed none. With the setting
    /// unchanged, a desktop that took no icon is asked again only for another language.
    made_for: Option<Language>,
}

impl Global for Tray {}

/// Shows the icon while the setting asks for it, and follows the setting and the language.
pub fn install(state: &Entity<AppState>, cx: &mut App) {
    cx.set_global(Tray::default());
    // Windows keeps showing an icon its program left behind until the pointer passes over it.
    cx.on_app_quit(|cx| {
        cx.remove_global::<Tray>();
        async {}
    })
    .detach();
    sync(state, cx);
    cx.observe(state, |state, cx| sync(&state, cx)).detach();
}

fn sync(state: &Entity<AppState>, cx: &mut App) {
    let wanted = {
        let state = state.read(cx);
        state.close_to_tray_setting().then_some(state.language())
    };
    match cx.try_global::<Tray>() {
        Some(tray) if tray.made_for != wanted => {}
        // Up to date, or quitting.
        _ => return,
    }
    // The old icon goes first: its labels are in the old language.
    cx.global_mut::<Tray>().icon = None;
    let icon = wanted.and_then(|_| match TrayIcon::new(look(cx), items(cx), pick, cx) {
        Err(error) => {
            log::warn!("tray: no icon, so closing the window quits: {error:#}");
            None
        }
        // Linux can take an icon that no tray shows, which is no way back to the window.
        Ok(_) if !platform::tray_shows_icons() => {
            log::warn!("tray: no tray shows the icon, so closing the window quits");
            None
        }
        Ok(icon) => Some(icon),
    });
    let status = match (&icon, wanted) {
        (Some(_), _) => TrayStatus::Shown,
        (None, Some(_)) => TrayStatus::Unavailable,
        (None, None) => TrayStatus::Absent,
    };
    let tray = cx.global_mut::<Tray>();
    tray.icon = icon;
    tray.made_for = wanted;
    state.update(cx, |state, cx| state.set_tray_status(status, cx));
}

fn look(cx: &App) -> TrayLook {
    TrayLook {
        symbol: SYMBOL,
        png: platform::TRAY_PNG,
        name: tr(cx, keys::APP_NAME),
    }
}

fn items(cx: &App) -> Vec<TrayItem> {
    MENU.iter()
        .map(|row| match row {
            Some(Row::Open) => TrayItem::Action(tr(cx, keys::TRAY_OPEN)),
            Some(Row::Quit) => TrayItem::Action(tr(cx, keys::MENU_QUIT)),
            None => TrayItem::Separator,
        })
        .collect()
}

fn pick(index: usize, cx: &mut App) {
    match MENU.get(index).copied().flatten() {
        Some(Row::Open) => app::show_main_window(cx),
        Some(Row::Quit) => {
            let Some(state) = AppState::try_global(cx) else {
                return;
            };
            state.update(cx, |state, cx| state.request_quit(cx));
            // The prompt asks in the window: bring it up, from behind other windows too.
            if matches!(state.read(cx).overlay(), Some(Overlay::Quit(_))) {
                app::show_main_window(cx);
            }
        }
        None => {}
    }
}
