//! Closing before the app knows what runs: the quit prompt waits for the check, then quits if
//! nothing bills, or stays and shows what bills or that the app could not check.
//!
//! A close while a listing refreshes the list shown waits for that listing in the same way.
//! Once "Stop all" is under way, a click outside the prompt does not interrupt it.
//!
//! Start-up runs without a window ([`Launch`]), since opening one runs the executor and the
//! start-up loads would arrive first. The prompt's wording is checked in a window, closing
//! after a failed listing (the close lists again and waits for that).

use colab_playground::{
    state::{AppState, Overlay, QuitPrompt},
    ui::overlays::{QUIT_CHECKING, QUIT_LEAVE, QUIT_STOP_ALL, QUIT_UNCHECKED},
};
use colab_playground_core::{
    mock::{MockAccount, MockFailures, MockScenario},
    sessions::Accelerator,
};
use gpui::{Entity, TestAppContext};

use crate::support::{Launch, Options, TestApp};

fn quit_prompt(state: &AppState) -> Option<QuitPrompt> {
    match state.overlay() {
        Some(Overlay::Quit(prompt)) => Some(prompt.clone()),
        _ => None,
    }
}

fn listing_fails() -> MockFailures {
    MockFailures {
        runtimes_listing_fails: true,
        ..MockFailures::default()
    }
}

/// Closes the app right after launch, before anything it checks has arrived.
fn close_at_launch(cx: &mut TestAppContext, state: &Entity<AppState>) {
    state.update(cx, |state, cx| {
        assert!(state.billing().checking, "nothing has loaded yet");
        state.request_quit(cx);
        let prompt = quit_prompt(state).expect("the quit prompt opens while the app checks");
        assert!(prompt.waiting);
        assert!(!state.quit_approved());
    });
}

#[gpui::test]
fn closing_at_launch_quits_once_the_check_finds_nothing(cx: &mut TestAppContext) {
    let launch = Launch::new(cx, Options::scenario(MockScenario::single()));
    close_at_launch(cx, &launch.state);
    cx.run_until_parked();
    launch.state.read_with(cx, |state, _| {
        assert!(state.quit_approved(), "no second click needed");
        assert!(quit_prompt(state).is_none());
    });
}

#[gpui::test]
fn closing_at_launch_with_runtimes_billing_keeps_the_prompt(cx: &mut TestAppContext) {
    let launch = Launch::new(cx, Options::default());
    close_at_launch(cx, &launch.state);
    cx.run_until_parked();
    launch.state.read_with(cx, |state, _| {
        assert!(!state.quit_approved());
        let prompt = quit_prompt(state).expect("the prompt stays");
        assert!(!prompt.waiting, "the check is over");
        let billing = state.billing();
        assert!(!billing.checking);
        assert_eq!(billing.watched.len() + billing.unwatched.len(), 4);
    });
}

#[gpui::test]
fn closing_at_launch_when_the_listing_fails_keeps_the_prompt(cx: &mut TestAppContext) {
    let options = Options {
        failures: listing_fails(),
        ..Options::scenario(MockScenario::single())
    };
    let launch = Launch::new(cx, options);
    close_at_launch(cx, &launch.state);
    cx.run_until_parked();
    launch.state.read_with(cx, |state, _| {
        assert!(!state.quit_approved(), "it could not tell, so it asks");
        assert!(!quit_prompt(state).expect("the prompt stays").waiting);
        let billing = state.billing();
        assert!(billing.unknown && !billing.checking && !billing.known());
    });
}

#[gpui::test]
fn cancelling_at_launch_while_checking_keeps_the_app_open(cx: &mut TestAppContext) {
    let launch = Launch::new(cx, Options::scenario(MockScenario::single()));
    close_at_launch(cx, &launch.state);
    // Cancel before the check is done.
    launch.state.update(cx, |state, cx| state.close_overlay(cx));
    cx.run_until_parked();
    launch.state.read_with(cx, |state, _| {
        assert!(!state.quit_approved(), "the user changed their mind");
        assert!(quit_prompt(state).is_none());
    });
}

#[gpui::test]
fn closing_while_the_first_listing_runs_waits_for_that_one_only(cx: &mut TestAppContext) {
    let options = Options {
        failures: listing_fails(),
        ..Options::scenario(MockScenario::single())
    };
    let mut app = TestApp::with(cx, options);
    app.set_failures(MockFailures::default());
    let before = app.mock.runtime_listings();
    app.update(|state, cx| {
        // No list yet and a listing on its way, as at launch.
        state.load_runtimes(cx);
        state.request_quit(cx);
        assert!(quit_prompt(state).expect("the prompt waits").waiting);
    });
    assert!(app.read(|state, _| state.quit_approved()));
    assert_eq!(
        app.mock.runtime_listings(),
        before + 1,
        "the close changed nothing, so it asks for no other listing"
    );
}

/// The app with a failed listing, then `failures` for the listing the close starts.
fn close_after_a_failed_listing(
    cx: &mut TestAppContext,
    scenario: MockScenario,
    failures: MockFailures,
) -> TestApp<'_> {
    let options = Options {
        failures: listing_fails(),
        ..Options::scenario(scenario)
    };
    let mut app = TestApp::with(cx, options);
    assert!(app.read(|state, _| state.runtimes().error().is_some()));
    app.set_failures(failures);
    assert!(
        !app.cx.simulate_close(),
        "the close waits for a fresh listing"
    );
    assert!(app.read(|state, _| quit_prompt(state).expect("the prompt waits").waiting));
    app.settle();
    app
}

#[gpui::test]
fn closing_after_a_failed_listing_lists_again_and_quits(cx: &mut TestAppContext) {
    let mut app = close_after_a_failed_listing(cx, MockScenario::single(), MockFailures::default());
    assert!(
        app.read(|state, _| state.quit_approved()),
        "the fresh listing found nothing"
    );
}

#[gpui::test]
fn the_prompt_lists_what_the_check_found(cx: &mut TestAppContext) {
    let mut app = close_after_a_failed_listing(cx, MockScenario::demo(), MockFailures::default());
    assert!(!app.read(|state, _| state.quit_approved()));
    assert!(app.shown("quit-runtime a100-7f3a"));
    assert!(app.shown("quit-unmanaged L4"));
    assert!(!app.shown(QUIT_CHECKING), "no longer checking");
    assert!(!app.shown(QUIT_UNCHECKED), "every account was listed");
}

#[gpui::test]
fn the_prompt_says_when_it_could_not_check(cx: &mut TestAppContext) {
    let mut app = close_after_a_failed_listing(cx, MockScenario::single(), listing_fails());
    assert!(!app.read(|state, _| state.quit_approved()));
    assert!(app.shown(QUIT_UNCHECKED), "it says it could not check");
    assert!(!app.shown(QUIT_CHECKING));
    // The same choices: "Stop all" lists again first, and says so when that fails too.
    app.click(QUIT_STOP_ALL);
    assert!(!app.read(|state, _| state.quit_approved()));
    assert!(app.shown("quit-failure"));
    app.click(QUIT_LEAVE);
    assert!(app.read(|state, _| state.quit_approved()));
}

#[gpui::test]
fn the_prompt_says_when_an_account_could_not_be_listed(cx: &mut TestAppContext) {
    let scenario = MockScenario {
        accounts: vec![
            MockAccount {
                email: "ada@example.com".into(),
                balance_cu: 100.0,
            },
            MockAccount {
                email: "lin@example.com".into(),
                balance_cu: 50.0,
            },
        ],
        runtimes: vec![],
    };
    let failures = MockFailures {
        unlisted_accounts: vec!["lin@example.com".into()],
        ..MockFailures::default()
    };
    let mut app = close_after_a_failed_listing(cx, scenario, failures);
    assert!(
        !app.read(|state, _| state.quit_approved()),
        "lin@example.com may still have runtimes"
    );
    assert!(app.shown(QUIT_UNCHECKED));
}

#[gpui::test]
fn a_later_listing_that_finds_nothing_still_quits(cx: &mut TestAppContext) {
    let mut app = close_after_a_failed_listing(cx, MockScenario::single(), listing_fails());
    assert!(
        app.shown(QUIT_UNCHECKED),
        "the prompt says it could not check"
    );
    // Any later listing (a refresh, or the one after a failed "Stop all") settles it too.
    app.set_failures(MockFailures::default());
    app.update(|state, cx| state.load_runtimes(cx));
    app.settle();
    assert!(
        app.read(|state, _| state.quit_approved()),
        "the user asked to close and nothing bills"
    );
}

#[gpui::test]
fn after_a_failed_stop_all_a_listing_that_finds_nothing_quits(cx: &mut TestAppContext) {
    let mut app = close_after_a_failed_listing(cx, MockScenario::single(), listing_fails());
    app.click(QUIT_STOP_ALL);
    assert!(app.shown("quit-failure"), "Stop all could not list either");
    assert!(!app.read(|state, _| state.quit_approved()));
    app.set_failures(MockFailures::default());
    app.update(|state, cx| state.load_runtimes(cx));
    app.settle();
    assert!(app.read(|state, _| state.quit_approved()));
}

#[gpui::test]
fn while_checking_the_prompt_says_it_closes_by_itself(cx: &mut TestAppContext) {
    let options = Options {
        failures: listing_fails(),
        ..Options::scenario(MockScenario::single())
    };
    let mut app = TestApp::with(cx, options);
    app.set_failures(MockFailures::default());
    assert!(!app.cx.simulate_close());
    // Drawn before the fresh listing arrives.
    app.draw_now();
    assert!(app.shown(QUIT_CHECKING));
    assert!(!app.shown(QUIT_UNCHECKED));
    app.settle();
    assert!(app.read(|state, _| state.quit_approved()));
}

/// Closes the app while a listing refreshes a list that shows nothing billing, drawn before
/// that listing arrives.
fn close_during_a_refresh(app: &mut TestApp<'_>) {
    assert_eq!(app.read(|state, _| state.billing()), Default::default());
    app.update_and_draw(|state, cx| {
        state.load_runtimes(cx);
        state.request_quit(cx);
        assert!(
            !state.quit_approved(),
            "the list shown is older than the listing under way"
        );
        assert!(quit_prompt(state).expect("the prompt waits").waiting);
    });
    assert!(app.shown(QUIT_CHECKING), "it says it closes by itself");
}

#[gpui::test]
fn closing_during_a_refresh_quits_once_it_finds_nothing(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, Options::scenario(MockScenario::single()));
    close_during_a_refresh(&mut app);
    app.settle();
    assert!(
        app.read(|state, _| state.quit_approved()),
        "no second click needed"
    );
}

#[gpui::test]
fn closing_during_a_refresh_that_finds_a_runtime_keeps_the_prompt(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, Options::scenario(MockScenario::single()));
    let account = app
        .read(|state, _| {
            state
                .accounts()
                .ready()
                .and_then(|view| view.active.clone())
        })
        .expect("an active account");
    // Billing, and not in the list shown yet: like a runtime whose start has just finished.
    app.mock.add_unmanaged_runtime(&account, Accelerator::T4);
    close_during_a_refresh(&mut app);
    app.settle();
    assert!(!app.read(|state, _| state.quit_approved()));
    let prompt = app
        .read(|state, _| quit_prompt(state))
        .expect("the prompt stays");
    assert!(!prompt.waiting, "the check is over");
    assert_eq!(app.read(|state, _| state.billing().unwatched.len()), 1);
    assert!(app.shown("quit-unmanaged T4"));
    assert!(!app.shown(QUIT_CHECKING));
}

/// Two accounts with nothing running, and a list that could not read the second.
fn with_an_account_not_listed(cx: &mut TestAppContext) -> TestApp<'_> {
    let scenario = MockScenario {
        accounts: vec![
            MockAccount {
                email: "ada@example.com".into(),
                balance_cu: 100.0,
            },
            MockAccount {
                email: "lin@example.com".into(),
                balance_cu: 50.0,
            },
        ],
        runtimes: vec![],
    };
    let options = Options {
        failures: MockFailures {
            unlisted_accounts: vec!["lin@example.com".into()],
            ..MockFailures::default()
        },
        ..Options::scenario(scenario)
    };
    let mut app = TestApp::with(cx, options);
    let billing = app.read(|state, _| state.billing());
    assert!(billing.unknown && !billing.checking && !billing.known());
    app
}

/// Closes the app while a listing refreshes a list that lacks an account, drawn before that
/// listing arrives: the prompt says it is checking, not that it could not check.
fn close_during_a_refresh_of_an_incomplete_list(app: &mut TestApp<'_>) {
    app.update_and_draw(|state, cx| {
        state.load_runtimes(cx);
        state.request_quit(cx);
        assert!(!state.quit_approved());
        assert!(quit_prompt(state).expect("the prompt waits").waiting);
    });
    assert!(app.shown(QUIT_CHECKING), "it says it closes by itself");
    assert!(
        !app.shown(QUIT_UNCHECKED),
        "the account is being read again"
    );
}

#[gpui::test]
fn closing_during_a_refresh_of_an_incomplete_list_quits_once_it_is_complete(
    cx: &mut TestAppContext,
) {
    let mut app = with_an_account_not_listed(cx);
    app.set_failures(MockFailures::default());
    close_during_a_refresh_of_an_incomplete_list(&mut app);
    app.settle();
    assert!(app.read(|state, _| state.quit_approved()));
}

#[gpui::test]
fn closing_during_a_refresh_that_still_lacks_an_account_keeps_the_prompt(cx: &mut TestAppContext) {
    let mut app = with_an_account_not_listed(cx);
    close_during_a_refresh_of_an_incomplete_list(&mut app);
    app.settle();
    assert!(
        !app.read(|state, _| state.quit_approved()),
        "lin@example.com may still have runtimes"
    );
    assert!(app.shown(QUIT_UNCHECKED));
    assert!(!app.shown(QUIT_CHECKING));
}

#[gpui::test]
fn closing_during_a_refresh_lists_what_is_already_known(cx: &mut TestAppContext) {
    let mut app = TestApp::new(cx);
    app.update_and_draw(|state, cx| {
        state.load_runtimes(cx);
        state.request_quit(cx);
    });
    assert!(app.shown("quit-runtime a100-7f3a"));
    assert!(
        !app.shown(QUIT_CHECKING),
        "it has runtimes to ask about, so it does not say it is only checking"
    );
    app.settle();
    assert!(!app.read(|state, _| state.quit_approved()));
}

#[gpui::test]
fn a_click_outside_does_not_interrupt_stop_all(cx: &mut TestAppContext) {
    // The demo scenario has runtimes billing, so a quit asks first.
    let mut app = TestApp::new(cx);
    app.update(|state, cx| state.request_quit(cx));
    assert!(app.read(|state, _| quit_prompt(state).is_some()));
    app.click_outside_dialog();
    assert!(
        app.read(|state, _| quit_prompt(state).is_none() && !state.quit_approved()),
        "before Stop all, a click outside cancels the quit"
    );

    app.update(|state, cx| state.request_quit(cx));
    // Drawn while it stops: a headless backend call runs to its end only at the next settle,
    // which comes after the click has been handled.
    app.update_and_draw(|state, cx| state.quit_stopping_all(cx));
    assert!(app.read(|state, _| state.is_stopping_all()));
    app.click_outside_dialog();
    assert!(
        app.read(|state, _| state.quit_approved()),
        "everything was stopped, then the app quit"
    );
}
