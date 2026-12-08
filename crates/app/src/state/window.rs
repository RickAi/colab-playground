//! Closing the window into the tray. The app keeps running behind its tray icon: forwards stay
//! open, the guards keep watching, `ctl` keeps answering. The window comes back where it was,
//! from the icon's menu, a second launch or the Dock.
//!
//! The window closes for real rather than hiding: Wayland has no way to hide a window, and the
//! state lives here, not in the window.

use gpui::{Context, DisplayId, WindowBounds};

use super::{AppState, InputSlot, Overlay, PendingInput};
use crate::settings::OnByDefault;

/// The tray icon, as the tray last reported it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrayStatus {
    /// No icon: the setting is off, or nothing has reported yet.
    #[default]
    Absent,
    Shown,
    /// The setting is on, but no icon shows: a Linux desktop without a tray, or adding the icon
    /// failed.
    Unavailable,
}

/// Where the window was when it closed into the tray.
#[derive(Clone, Copy, Debug)]
pub struct WindowPlace {
    pub bounds: WindowBounds,
    pub display: Option<DisplayId>,
}

#[derive(Debug, Default)]
pub(super) struct WindowState {
    tray: TrayStatus,
    /// `Some` while the window is closed into the tray.
    hidden: Option<WindowPlace>,
    /// Something needs the user while the window is closed (the quit prompt).
    show_requested: bool,
}

impl AppState {
    /// Whether closing the window now leaves the app running in the tray. Never without an icon
    /// to bring the window back from, and never once quitting was decided.
    pub fn closes_to_tray(&self) -> bool {
        self.settings.close_to_tray.0
            && self.window.tray == TrayStatus::Shown
            && !self.quit_approved()
    }

    /// The setting, whether or not the desktop shows the icon.
    pub fn close_to_tray_setting(&self) -> bool {
        self.settings.close_to_tray.0
    }

    pub fn set_close_to_tray(&mut self, on: bool, cx: &mut Context<Self>) {
        log::info!("tray: close to the tray -> {on}");
        self.settings.close_to_tray = OnByDefault(on);
        self.persist_settings(cx);
        cx.notify();
    }

    pub fn tray_status(&self) -> TrayStatus {
        self.window.tray
    }

    pub fn set_tray_status(&mut self, status: TrayStatus, cx: &mut Context<Self>) {
        if self.window.tray != status {
            self.window.tray = status;
            cx.notify();
        }
    }

    /// The window is closing into the tray from `place`, its fields showing `texts`
    /// ([`crate::ui::Inputs::texts`]). The next window shows them again, then what the app has
    /// put into the fields since. Dialogs stay open, but the quit prompt is answered with
    /// Cancel: the user just chose to keep the app running. Not while "Stop all" runs, which
    /// quits once done.
    pub fn window_closed_to_tray(
        &mut self,
        place: WindowPlace,
        texts: Vec<(InputSlot, String)>,
        cx: &mut Context<Self>,
    ) {
        log::info!("app: the window closed into the tray");
        let queued = std::mem::take(&mut self.pending_inputs);
        self.pending_inputs = texts
            .into_iter()
            .map(|(slot, text)| PendingInput {
                slot,
                text,
                replaces: None,
            })
            .chain(queued)
            .collect();
        if matches!(self.overlay, Some(Overlay::Quit(_))) && !self.is_stopping_all() {
            self.close_overlay(cx);
        }
        self.window.hidden = Some(place);
        cx.notify();
    }

    /// The window failed to open again from `place`, so it stays closed into the tray.
    pub fn window_stayed_in_tray(&mut self, place: WindowPlace, cx: &mut Context<Self>) {
        self.window.hidden = Some(place);
        cx.notify();
    }

    /// Whether the window is closed into the tray.
    pub fn window_hidden(&self) -> bool {
        self.window.hidden.is_some()
    }

    /// The window is opening again: where it was, and it no longer counts as hidden.
    pub fn take_hidden_window(&mut self) -> Option<WindowPlace> {
        self.window.show_requested = false;
        self.window.hidden.take()
    }

    /// Whether something asked for the window while it is closed.
    pub fn has_show_request(&self) -> bool {
        self.window.show_requested
    }

    /// Whether something asked for the window while it is closed; asking once is enough.
    pub fn take_show_request(&mut self) -> bool {
        std::mem::take(&mut self.window.show_requested)
    }

    /// The quit prompt is open: a closed window opens again to show it.
    pub(super) fn show_quit_prompt(&mut self, cx: &mut Context<Self>) {
        if self.window.hidden.is_some() && matches!(self.overlay, Some(Overlay::Quit(_))) {
            self.window.show_requested = true;
            cx.notify();
        }
    }
}
