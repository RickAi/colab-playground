//! Closing the window into the tray: while the tray icon shows, closing leaves the app running
//! with nothing asked, and the icon's menu, a second launch or the Dock opens the window again,
//! showing what it showed. Without the icon, or with the setting off, closing quits as before
//! (`quit`, `sessions`). The setting names the place each OS shows the icon in.
//!
//! No test makes a real tray icon: the harness reports one with `set_tray_status`, as the tray
//! does when the desktop takes its icon.

use colab_playground::{
    app::show_main_window,
    control::{self, Command},
    i18n::{Language, catalog},
    platform::TrayKind,
    route::Route,
    state::{AppState, Overlay, TrayStatus},
    ui::{
        pages::{
            sessions::forward_selector,
            settings::{TRAY_SELECTOR, tray_text},
        },
        root::RootView,
    },
};
use colab_playground_core::mock::{MockFailures, MockScenario};
use gpui::{App, TestAppContext, VisualTestContext};

use crate::support::{ConfigDir, Options, TestApp, settle};

fn quit_prompt_open(state: &AppState) -> bool {
    matches!(state.overlay(), Some(Overlay::Quit(_)))
}

/// The demo app, with runtimes billing, and its tray icon showing.
fn with_tray(cx: &mut TestAppContext) -> TestApp<'_> {
    let mut app = TestApp::new(cx);
    app.update(|state, cx| state.set_tray_status(TrayStatus::Shown, cx));
    app
}

fn window_count(app: &mut TestApp<'_>) -> usize {
    app.cx.update(|_, cx| cx.windows().len())
}

#[gpui::test]
fn closing_with_the_tray_icon_leaves_everything_running(cx: &mut TestAppContext) {
    let mut app = with_tray(cx);
    assert!(app.read(|state, _| state.billing().known()));
    assert!(app.cx.simulate_close(), "the window closes");
    app.settle();
    assert!(app.read(|state, _| state.window_hidden()));
    assert!(
        !app.read(|state, _| quit_prompt_open(state)),
        "nothing asks: the app keeps running, and so do its runtimes"
    );
    assert!(!app.read(|state, _| state.quit_approved()));
}

#[gpui::test]
fn closing_quits_as_before_with_the_setting_off(cx: &mut TestAppContext) {
    let mut app = with_tray(cx);
    app.update(|state, cx| state.set_close_to_tray(false, cx));
    assert!(!app.cx.simulate_close(), "the close is held");
    app.settle();
    assert!(
        app.read(|state, _| quit_prompt_open(state)),
        "runtimes bill"
    );
    assert!(!app.read(|state, _| state.window_hidden()));
}

#[gpui::test]
fn closing_quits_as_before_on_a_desktop_without_a_tray(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, Options::scenario(MockScenario::single()));
    app.update(|state, cx| state.set_tray_status(TrayStatus::Unavailable, cx));
    assert!(app.read(|state, _| state.close_to_tray_setting()));
    assert!(!app.cx.simulate_close(), "the app quits instead");
    app.settle();
    assert!(
        app.read(|state, _| state.quit_approved()),
        "nothing runs, so nothing to ask"
    );
    assert!(!app.read(|state, _| state.window_hidden()));
}

#[gpui::test]
fn quitting_from_the_tray_opens_the_closed_window_to_ask(cx: &mut TestAppContext) {
    let mut app = with_tray(cx);
    assert!(app.cx.simulate_close());
    app.settle();
    let windows = window_count(&mut app);
    app.update(|state, cx| state.request_quit(cx));
    assert!(
        app.read(|state, _| quit_prompt_open(state)),
        "runtimes bill"
    );
    assert!(
        app.update(|state, _| state.take_show_request()),
        "the prompt needs the window"
    );
    assert!(!app.update(|state, _| state.take_show_request()), "once");

    app.cx.update(|_, cx| show_main_window(cx));
    app.settle();
    assert_eq!(
        window_count(&mut app),
        windows + 1,
        "the window opens again"
    );
    assert!(!app.read(|state, _| state.window_hidden()));
    assert!(
        app.read(|state, _| quit_prompt_open(state)),
        "and shows the prompt"
    );
}

#[gpui::test]
fn closing_into_the_tray_answers_the_quit_prompt_with_cancel(cx: &mut TestAppContext) {
    let mut app = with_tray(cx);
    app.update(|state, cx| state.request_quit(cx));
    assert!(
        app.read(|state, _| quit_prompt_open(state)),
        "runtimes bill"
    );
    assert!(app.cx.simulate_close(), "the window closes into the tray");
    app.settle();
    assert!(
        !app.read(|state, _| quit_prompt_open(state)),
        "the app keeps running, so the question is gone when the window opens again"
    );
    assert!(!app.read(|state, _| state.quit_approved()));
    assert!(!app.update(|state, _| state.take_show_request()));
}

#[gpui::test]
fn a_stop_all_that_fails_after_the_window_closed_opens_it_again(cx: &mut TestAppContext) {
    let mut app = with_tray(cx);
    app.update(|state, cx| state.request_quit(cx));
    app.set_failures(MockFailures {
        runtimes_listing_fails: true,
        ..MockFailures::default()
    });
    let state = app.state.clone();
    app.cx
        .update(|_, cx| state.update(cx, |state, cx| state.quit_stopping_all(cx)));
    assert!(app.cx.simulate_close(), "the window closes into the tray");
    assert!(
        app.read(|state, _| quit_prompt_open(state)),
        "Stop all is under way, and quits once done"
    );
    app.settle();
    assert!(
        !app.read(|state, _| state.quit_approved()),
        "it could not list the runtimes"
    );
    assert!(
        app.update(|state, _| state.take_show_request()),
        "the window opens again to say so"
    );
}

#[gpui::test]
fn the_window_opens_again_showing_what_its_fields_showed(cx: &mut TestAppContext) {
    let mut app = with_tray(cx);
    app.click(Route::Sessions.nav_selector());
    app.click(&forward_selector("a100-7f3a"));
    app.fill(|inputs| inputs.forward_remote.clone(), "8080");
    let ports = |root: &RootView, cx: &App| {
        let inputs = root.inputs();
        [&inputs.forward_remote, &inputs.forward_local]
            .map(|input| input.read(cx).text().to_owned())
    };
    let before = app.read_root(ports);
    assert_eq!(before[0], "8080");
    assert!(!before[1].is_empty(), "the app filled in the local port");

    // As Ely's close does once the check lets it: the fields go with the window.
    let closed = app.cx.update(|window, _| window.window_handle());
    assert!(app.cx.simulate_close());
    app.cx.update(|window, _| window.remove_window());
    let app_cx = app.cx.cx.clone();
    app_cx.update(show_main_window);
    let reopened = app_cx
        .update(|cx| cx.windows())
        .into_iter()
        .find(|window| *window != closed)
        .expect("the window opened again");
    let mut window_cx = VisualTestContext::from_window(reopened, &app_cx);
    settle(&mut window_cx);
    let root = reopened.downcast::<RootView>().expect("the main window");
    let after = root
        .update(&mut window_cx, |root, _, cx| ports(root, cx))
        .expect("the window is open");
    assert_eq!(after, before);
    let state = app.state.clone();
    assert!(
        matches!(
            window_cx.update(|_, cx| state.read(cx).overlay().cloned()),
            Some(Overlay::Forward(_))
        ),
        "the dialog is still open"
    );
}

#[gpui::test]
fn quitting_with_nothing_billing_quits_from_the_tray(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, Options::scenario(MockScenario::single()));
    app.update(|state, cx| state.set_tray_status(TrayStatus::Shown, cx));
    assert!(app.cx.simulate_close());
    app.settle();
    app.update(|state, cx| state.request_quit(cx));
    assert!(app.read(|state, _| state.quit_approved()));
    assert!(
        !app.update(|state, _| state.take_show_request()),
        "nothing to show the window for"
    );
}

#[gpui::test]
fn a_second_launch_opens_the_closed_window(cx: &mut TestAppContext) {
    let mut app = with_tray(cx);
    assert!(app.cx.simulate_close());
    app.settle();
    let windows = window_count(&mut app);
    let state = app.state.clone();
    let answer = app
        .cx
        .update(|_, cx| control::answer(Command::Activate, &state, cx));
    assert!(answer.ok);
    app.settle();
    assert_eq!(window_count(&mut app), windows + 1);
    assert!(!app.read(|state, _| state.window_hidden()));

    let state = app.state.clone();
    app.cx
        .update(|_, cx| control::answer(Command::Activate, &state, cx));
    app.settle();
    assert_eq!(
        window_count(&mut app),
        windows + 1,
        "an open window is only brought forward"
    );
}

#[gpui::test]
fn the_setting_is_on_until_turned_off_in_settings(cx: &mut TestAppContext) {
    let mut app = TestApp::with(
        cx,
        Options {
            config: ConfigDir::TempWith(r#"{ "language": "en-US" }"#.into()),
            ..Options::default()
        },
    );
    assert!(
        app.read(|state, _| state.close_to_tray_setting()),
        "a settings file from before the setting existed"
    );
    app.click(Route::Settings.nav_selector());
    app.click(TRAY_SELECTOR);
    assert!(!app.read(|state, _| state.close_to_tray_setting()));
    assert_eq!(
        app.saved_settings()
            .map(|settings| settings.close_to_tray.0),
        Some(false)
    );
    app.click(TRAY_SELECTOR);
    assert!(app.read(|state, _| state.close_to_tray_setting()));
}

#[test]
fn each_os_names_the_place_its_icon_shows_in() {
    const KINDS: [TrayKind; 3] = [
        TrayKind::SystemTray,
        TrayKind::MenuBar,
        TrayKind::DesktopTray,
    ];
    const STATUSES: [TrayStatus; 3] = [
        TrayStatus::Absent,
        TrayStatus::Shown,
        TrayStatus::Unavailable,
    ];
    for language in Language::ALL {
        let i18n = catalog(language);
        for kind in KINDS {
            for status in STATUSES {
                let text = tray_text(kind, status);
                let words = format!(
                    "{} {}",
                    i18n.text(text.title, &[]),
                    i18n.text(text.description, &[])
                );
                let case = format!("{kind:?}, {status:?}, {}: {words}", language.tag());
                assert!(!words.contains("macOS"), "each OS has its own text: {case}");
                assert_eq!(
                    words.contains("GNOME"),
                    kind == TrayKind::DesktopTray && status == TrayStatus::Unavailable,
                    "only a Linux desktop without a tray hears about GNOME: {case}"
                );
            }
        }
        for status in STATUSES {
            let menu_bar = tray_text(TrayKind::MenuBar, status);
            let tray = tray_text(TrayKind::SystemTray, status);
            assert_ne!(
                i18n.text(menu_bar.title, &[]),
                i18n.text(tray.title, &[]),
                "the menu bar has its own title in {}",
                language.tag()
            );
            assert_ne!(
                i18n.text(menu_bar.description, &[]),
                i18n.text(tray.description, &[]),
                "and its own description in {}, {status:?}",
                language.tag()
            );
        }
    }
}
