//! Everything that differs per operating system lives here, behind `cfg`; no other module of
//! this crate's `src/` names a target OS.
//!
//! Ely bundles Latin fonts only (Inter, JetBrains Mono, IBM Plex Sans). Han characters, kana
//! and hangul render through the platform's font fallback; the app sets an explicit fallback list
//! on its root text style that leads with the shown language's own faces. Han characters are
//! shared, and the first listed face that has one decides its glyph shapes, so Simplified text
//! uses an SC face, Traditional text a TC face, Japanese a Japanese face and Korean a Korean face
//! (system fallback alone picks by OS locale and can draw one language with another's glyph
//! shapes). The other languages' faces follow, because the language select names every language
//! in its own script, so kana and hangul still find a face whatever language is shown. Only
//! families that are installed are listed: DirectWrite skips a missing family, and gpui's Linux
//! loader is meant to drop one too, but it propagates loader errors with `?`, so an unknown family
//! may break font loading there. Text drawn outside the root view (Ely tooltips set their own
//! font family) gets no list and relies on the platform's fallback alone.

use ely_gpui_component::theme::{ActiveTheme, Platform};
use gpui::{
    App, Decorations, FontFallbacks, Pixels, Point, WindowBackgroundAppearance, WindowDecorations,
};

use crate::i18n::Language;

/// Who draws which part of the window frame. The app never shows the OS title bar; this says
/// what replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Chrome {
    /// Windows: the app draws themed caption buttons; dragging, double-click to maximise, Aero
    /// Snap, the snap-layout flyout and edge resizing stay native through gpui's hit-test areas.
    Windows,
    /// macOS: the system draws its traffic lights over the transparent title bar, and the strip
    /// holds nothing else.
    Mac,
    /// Linux whose compositor wants client-side decorations: the app draws buttons and resize
    /// borders.
    LinuxClient,
    /// Linux whose compositor draws the frame (server-side decorations): left alone.
    LinuxServer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TitleBarLayout {
    /// Ely window controls drawn at the strip's end, in this platform's manner.
    pub controls: Option<Platform>,
    /// The app mark and name at the strip's start. Not on macOS: the traffic lights sit there
    /// and the menu bar names the app, as in other Mac apps.
    pub mark: bool,
    /// Whether the strip moves the window (and maximises on double-click).
    pub draggable: bool,
}

impl Chrome {
    /// Every variant, for tests that check each layout on any host.
    pub const ALL: [Chrome; 4] = [
        Chrome::Windows,
        Chrome::Mac,
        Chrome::LinuxClient,
        Chrome::LinuxServer,
    ];

    pub fn layout(self) -> TitleBarLayout {
        match self {
            Chrome::Windows => TitleBarLayout {
                controls: Some(Platform::Windows),
                mark: true,
                draggable: true,
            },
            Chrome::Mac => TitleBarLayout {
                controls: None,
                mark: false,
                draggable: true,
            },
            Chrome::LinuxClient => TitleBarLayout {
                controls: Some(Platform::Linux),
                mark: true,
                draggable: true,
            },
            Chrome::LinuxServer => TitleBarLayout {
                controls: None,
                mark: true,
                draggable: false,
            },
        }
    }
}

/// This OS's chrome, given the decorations the window ended up with
/// (`window.window_decorations()`; only Linux compositors choose).
pub fn chrome(decorations: Decorations) -> Chrome {
    if cfg!(target_os = "windows") {
        Chrome::Windows
    } else if cfg!(target_os = "macos") {
        Chrome::Mac
    } else {
        match decorations {
            Decorations::Client { .. } => Chrome::LinuxClient,
            Decorations::Server => Chrome::LinuxServer,
        }
    }
}

/// Decorations to ask for: client-side on Linux (the compositor may still insist on its own),
/// the platform's default elsewhere.
pub fn window_decorations() -> Option<WindowDecorations> {
    cfg!(any(target_os = "linux", target_os = "freebsd")).then_some(WindowDecorations::Client)
}

/// A see-through window on Linux, so the client-side resize margin and shadow show the
/// desktop; opaque elsewhere.
pub fn window_background() -> WindowBackgroundAppearance {
    if cfg!(any(target_os = "linux", target_os = "freebsd")) {
        WindowBackgroundAppearance::Transparent
    } else {
        WindowBackgroundAppearance::Opaque
    }
}

/// Where macOS draws the traffic lights: centred in Ely's title-bar height (ADR 0036). AppKit
/// answers on the main thread only, so tests get the system default.
pub fn traffic_light_position(cx: &App) -> Option<Point<Pixels>> {
    (cfg!(target_os = "macos") && !cx.is_test()).then(|| cx.theme().traffic_light_origin())
}

/// Preferred CJK families on this OS, best first.
struct CjkFonts {
    simplified: &'static [&'static str],
    traditional: &'static [&'static str],
    japanese: &'static [&'static str],
    korean: &'static [&'static str],
}

/// gpui lists a Windows family by its name in the user's locale where the font has one. The `UI`
/// faces have the same name in every locale; Malgun Gothic has no `UI` face, so it is listed
/// under both of its names (a Korean Windows reports 맑은 고딕).
#[cfg(target_os = "windows")]
const CJK_FONTS: CjkFonts = CjkFonts {
    simplified: &["Microsoft YaHei UI", "Microsoft YaHei"],
    traditional: &["Microsoft JhengHei UI", "Microsoft JhengHei"],
    japanese: &["Yu Gothic UI", "Yu Gothic", "Meiryo UI", "Meiryo"],
    korean: &["Malgun Gothic", "맑은 고딕"],
};

#[cfg(target_os = "macos")]
const CJK_FONTS: CjkFonts = CjkFonts {
    simplified: &["PingFang SC", "Hiragino Sans GB", "Heiti SC"],
    traditional: &["PingFang TC", "Heiti TC"],
    japanese: &["Hiragino Sans", "Hiragino Kaku Gothic ProN"],
    korean: &["Apple SD Gothic Neo"],
};

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
const CJK_FONTS: CjkFonts = CjkFonts {
    simplified: &[
        "Noto Sans CJK SC",
        "Source Han Sans SC",
        "Noto Sans SC",
        "WenQuanYi Micro Hei",
    ],
    traditional: &["Noto Sans CJK TC", "Source Han Sans TC", "Noto Sans TC"],
    japanese: &["Noto Sans CJK JP", "Source Han Sans JP", "Noto Sans JP"],
    korean: &["Noto Sans CJK KR", "Source Han Sans KR", "Noto Sans KR"],
};

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "linux",
    target_os = "freebsd"
)))]
const CJK_FONTS: CjkFonts = CjkFonts {
    simplified: &[],
    traditional: &[],
    japanese: &[],
    korean: &[],
};

/// What the first checklist step checks: WSL on Windows (the CLI runs inside it), the host's
/// shell tools elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvironmentKind {
    /// WSL with a Linux distribution.
    Wsl,
    /// `bash` and `ssh` on the host.
    ShellTools,
}

pub fn environment_kind() -> EnvironmentKind {
    if cfg!(windows) {
        EnvironmentKind::Wsl
    } else {
        EnvironmentKind::ShellTools
    }
}

/// Whether the CLI runs inside WSL here (Settings then offers the distribution).
pub fn uses_wsl() -> bool {
    environment_kind() == EnvironmentKind::Wsl
}

/// Where the tray icon shows, which decides what Settings calls that place and why it says
/// closing quits when the setting is on but no icon shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayKind {
    /// Windows' system tray, which is always there: the icon is missing only if adding it
    /// failed.
    SystemTray,
    /// The macOS menu bar, which is always there too.
    MenuBar,
    /// A Linux desktop's tray, which some desktops lack: GNOME shows tray icons only with an
    /// extension.
    DesktopTray,
}

pub fn tray_kind() -> TrayKind {
    if cfg!(windows) {
        TrayKind::SystemTray
    } else if cfg!(target_os = "macos") {
        TrayKind::MenuBar
    } else {
        TrayKind::DesktopTray
    }
}

/// The tray icon's picture where the system draws a PNG: the drawing nearest the size it shows
/// at. Windows shows tray icons at 16 to 32 pixels; Ely draws Linux's at 64. macOS shows an SF
/// Symbol instead.
#[cfg(windows)]
pub const TRAY_PNG: &[u8] = include_bytes!("../../../assets/icon/png/icon-32.png");
#[cfg(not(windows))]
pub const TRAY_PNG: &[u8] = include_bytes!("../../../assets/icon/png/icon-64.png");

/// How long the app waits for a Linux desktop to say whether a tray shows icons. It has just
/// taken one, so it answers at once unless it is stuck.
#[cfg(target_os = "linux")]
const TRAY_ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether a tray shows the icon the desktop took. On Linux the program that takes icons (the
/// StatusNotifierWatcher) can run with no tray to show them, as in a GNOME session where a KDE
/// program started one, so it is asked; a desktop that does not answer counts as no tray.
#[cfg(target_os = "linux")]
pub fn tray_shows_icons() -> bool {
    ask_tray_watcher().unwrap_or_else(|error| {
        log::warn!("tray: could not learn whether a tray shows icons: {error:#}");
        false
    })
}

/// Elsewhere the system shows every tray icon it takes.
#[cfg(not(target_os = "linux"))]
pub fn tray_shows_icons() -> bool {
    true
}

#[cfg(target_os = "linux")]
fn ask_tray_watcher() -> anyhow::Result<bool> {
    use anyhow::Context as _;
    let (done, answer) = std::sync::mpsc::channel();
    // Off this thread: a stuck bus must not hang the app.
    std::thread::Builder::new()
        .name("tray-watcher".into())
        .spawn(move || {
            done.send(futures::executor::block_on(tray_host_registered()))
                .ok();
        })?;
    let registered = answer
        .recv_timeout(TRAY_ANSWER_WAIT)
        .with_context(|| format!("no answer in {TRAY_ANSWER_WAIT:?}"))??;
    Ok(registered)
}

#[cfg(target_os = "linux")]
async fn tray_host_registered() -> zbus::Result<bool> {
    const WATCHER: &str = "org.kde.StatusNotifierWatcher";
    let connection = zbus::Connection::session().await?;
    let watcher = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(&connection)
        .destination(WATCHER)?
        .path("/StatusNotifierWatcher")?
        .interface(WATCHER)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    watcher.get_property("IsStatusNotifierHostRegistered").await
}

/// Microsoft's guide to installing WSL, offered when it is missing.
pub const WSL_INSTALL_URL: &str = "https://learn.microsoft.com/windows/wsl/install";

/// The OS's preferred locale, such as `zh-Hant-TW`, `zh-CN` or `en_US.UTF-8`.
pub fn os_locale() -> Option<String> {
    sys_locale::get_locale()
}

/// Whether the system that started the app added `arg`: old macOS launchers append a process
/// serial number (`-psn_…`), which is not ours to judge.
pub fn is_launcher_argument(arg: &str) -> bool {
    cfg!(target_os = "macos") && arg.starts_with("-psn_")
}

/// Gives `colab-playground ctl` the console it was typed into. A Windows release build is a
/// GUI-subsystem program, which starts with no console: what it prints to an interactive
/// console is lost, while a pipe or a file it was handed works as it is. Elsewhere there is
/// nothing to do.
pub fn attach_console() {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        if !std::io::stdout().as_raw_handle().is_null() {
            return;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(process: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        // SAFETY: AttachConsole takes a process id by value and touches no memory of ours. It
        // fails harmlessly when the parent has no console, and output then stays lost as before.
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// The operating system and processor this build is for, as Rust names them (`windows,
/// x86_64`), for a bug report.
pub fn system() -> String {
    format!("{}, {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// CJK families to try for `language`, best first: the language's own faces lead (Simplified
/// ones for English, whose UI still shows Chinese names and user data), and the rest follow in
/// the order Simplified, Traditional, Japanese, Korean. Every language gets every family.
pub fn cjk_font_candidates(language: Language) -> Vec<&'static str> {
    let CjkFonts {
        simplified,
        traditional,
        japanese,
        korean,
    } = CJK_FONTS;
    let order = match language {
        Language::EnUs | Language::ZhCn => [simplified, traditional, japanese, korean],
        Language::ZhTw => [traditional, simplified, japanese, korean],
        Language::JaJp => [japanese, simplified, traditional, korean],
        Language::KoKr => [korean, simplified, traditional, japanese],
    };
    order.into_iter().flatten().copied().collect()
}

/// The platform's CJK candidate families that appear in `installed`, each listed once.
pub fn installed_cjk_fonts(installed: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    for family in cjk_font_candidates(Language::EnUs) {
        if !found.iter().any(|name| name == family) && installed.iter().any(|name| name == family) {
            found.push(family.to_owned());
        }
    }
    found
}

/// Immediate CJK fallback list used before the background `all_font_names()` scan completes.
/// CoreText (macOS) and DirectWrite (Windows) skip uninstalled families in the fallback list, so
/// the first frame already gets the language's preferred CJK faces without blocking startup.
/// Linux leaves this `None` until installed families are known because gpui's Linux loader
/// propagates missing-family errors with `?`.
pub fn initial_font_fallbacks(language: Language) -> Option<FontFallbacks> {
    if !cfg!(any(target_os = "macos", target_os = "windows")) {
        return None;
    }
    let candidates: Vec<String> = cjk_font_candidates(language)
        .into_iter()
        .map(str::to_owned)
        .collect();
    (!candidates.is_empty()).then(|| FontFallbacks::from_fonts(candidates))
}

/// The fallback list for the root text style: the candidates for `language` that appear in
/// `installed` (the text system's `all_font_names()`), or `None` when none do, which leaves the
/// platform's own fallback in charge.
pub fn font_fallbacks(language: Language, installed: &[String]) -> Option<FontFallbacks> {
    let chosen: Vec<String> = cjk_font_candidates(language)
        .into_iter()
        .filter(|family| installed.iter().any(|name| name == family))
        .map(str::to_owned)
        .collect();
    if chosen.is_empty() {
        log::warn!(
            "fonts: none of {:?} is installed; CJK text relies on the platform's fallback",
            cjk_font_candidates(language)
        );
        return None;
    }
    log::info!("fonts: CJK fallbacks for {}: {chosen:?}", language.tag());
    Some(FontFallbacks::from_fonts(chosen))
}

/// Sends a system notification with sound (used when a GPU runtime or plugin becomes ready,
/// especially helpful while retrying in the background).
pub fn notify_ready(title: &str, body: &str) {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "display notification \"{}\" with title \"{}\" sound name \"Glass\"",
            esc(body),
            esc(title),
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(not(all(target_os = "macos", not(test))))]
    {
        let _ = (title, body);
    }
}

#[cfg(test)]
mod tests {
    use ely_gpui_component::theme::Platform;

    use super::{CJK_FONTS, Chrome, cjk_font_candidates, font_fallbacks};
    use crate::i18n::Language;

    #[test]
    fn each_chrome_draws_only_the_controls_the_system_does_not() {
        let windows = Chrome::Windows.layout();
        assert_eq!(windows.controls, Some(Platform::Windows));
        assert!(windows.draggable && windows.mark);

        let mac = Chrome::Mac.layout();
        assert_eq!(mac.controls, None, "macOS keeps the system traffic lights");
        assert!(mac.draggable);
        assert!(!mac.mark, "and nothing beside them");

        let client = Chrome::LinuxClient.layout();
        assert_eq!(client.controls, Some(Platform::Linux));
        assert!(client.draggable && client.mark);

        let server = Chrome::LinuxServer.layout();
        assert_eq!(
            server.controls, None,
            "the compositor draws its own buttons"
        );
        assert!(!server.draggable && server.mark);
    }

    #[test]
    fn each_language_leads_with_its_own_faces() {
        let leads = [
            (Language::EnUs, CJK_FONTS.simplified),
            (Language::ZhCn, CJK_FONTS.simplified),
            (Language::ZhTw, CJK_FONTS.traditional),
            (Language::JaJp, CJK_FONTS.japanese),
            (Language::KoKr, CJK_FONTS.korean),
        ];
        for (language, own) in leads {
            let candidates = cjk_font_candidates(language);
            assert_eq!(&candidates[..own.len()], own, "{}", language.tag());
        }
        let cn = cjk_font_candidates(Language::ZhCn);
        assert_eq!(cjk_font_candidates(Language::EnUs), cn);
        assert_eq!(
            cn[CJK_FONTS.simplified.len()..][..CJK_FONTS.traditional.len()],
            *CJK_FONTS.traditional,
            "Traditional faces come next for Simplified Chinese and English"
        );
    }

    #[test]
    fn every_language_lists_every_family_once() {
        let mut all: Vec<&str> = [
            CJK_FONTS.simplified,
            CJK_FONTS.traditional,
            CJK_FONTS.japanese,
            CJK_FONTS.korean,
        ]
        .concat();
        all.sort_unstable();
        let unique = all.len();
        all.dedup();
        assert_eq!(all.len(), unique, "a family is listed twice");
        for language in Language::ALL {
            let mut candidates = cjk_font_candidates(language);
            candidates.sort_unstable();
            assert_eq!(
                candidates,
                all,
                "{} misses a face, so some script could go without one",
                language.tag()
            );
        }
    }

    #[test]
    fn only_installed_families_are_listed() {
        assert!(font_fallbacks(Language::ZhCn, &[]).is_none());
        let candidates = cjk_font_candidates(Language::ZhTw);
        let Some(last) = candidates.last() else {
            return;
        };
        let installed = vec!["Inter".to_owned(), (*last).to_owned()];
        let fallbacks = font_fallbacks(Language::ZhTw, &installed).expect("one is installed");
        assert_eq!(fallbacks.fallback_list(), [(*last).to_owned()]);
    }
}

gpui::actions!(colab_playground, [Hide, HideOthers, UnhideAll, Quit]);

/// The app menu: Hide, Hide Others, Show All, and Quit. Built on every OS (so tests check it),
/// installed only on macOS by [`install_quit`].
pub fn app_menus(cx: &App) -> Vec<gpui::Menu> {
    vec![gpui::Menu {
        name: crate::i18n::tr(cx, crate::i18n::keys::APP_NAME),
        items: vec![
            gpui::MenuItem::action("Hide Colab Playground", Hide),
            gpui::MenuItem::action("Hide Others", HideOthers),
            gpui::MenuItem::action("Show All", UnhideAll),
            gpui::MenuItem::separator(),
            gpui::MenuItem::action(crate::i18n::tr(cx, crate::i18n::keys::MENU_QUIT), Quit),
        ],
        disabled: false,
    }]
}

/// Cmd+H / Cmd+Option+H / Cmd+Q bindings (installed on macOS only; built everywhere so tests check it).
pub fn quit_bindings() -> Vec<gpui::KeyBinding> {
    vec![
        gpui::KeyBinding::new("cmd-h", Hide, None),
        gpui::KeyBinding::new("cmd-alt-h", HideOthers, None),
        gpui::KeyBinding::new("cmd-q", Quit, None),
    ]
}

/// macOS has no Cmd+H / Cmd+Q without an app menu (gpui builds the menu bar only from `set_menus`),
/// so bind them and install the minimal menu there. Windows and Linux quit from the tray icon's
/// menu or by closing the window, which the close check already covers.
pub fn install_quit(cx: &mut App) {
    #[cfg(target_os = "macos")]
    {
        cx.on_action(|_: &Hide, cx| cx.hide());
        cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
        cx.on_action(|_: &UnhideAll, cx| cx.unhide_other_apps());
        cx.bind_keys(quit_bindings());
        let menus = app_menus(cx);
        cx.set_menus(menus);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = cx;
}
