//! Provisioning progress in words: attempt n of N, the wait for a free machine, what hardware
//! came back, why it was rejected, the wait before retrying, the watchdog, ready or failed.
//! Used by the New session dialog, the Sessions page while the dialog is hidden, and plugin
//! runs that provision.

use std::time::SystemTime;

use colab_playground_core::provision::ProvisionEvent;
use ely_gpui_component::{
    feedback::InlineMessage,
    primitives::{IconName, Severity},
    theme::{ActiveTheme, TextSize},
};
use gpui::{AnyElement, App, IntoElement, ParentElement, SharedString, Styled, div};

use crate::{
    errors, format,
    i18n::{keys, tr, tr_args},
    state::ProvisionProgress,
    ui::{
        parts::{step_icon, step_spinner},
        tagged,
    },
};

pub const PROGRESS_SELECTOR: &str = "provision-progress";

/// The headline: waiting for a free machine, attempt n of N, or "Starting…".
pub fn headline(progress: &ProvisionProgress, cx: &App) -> SharedString {
    if let Some(ProvisionEvent::WaitingForCapacity { accelerator, .. }) = progress.waiting() {
        return tr_args(
            cx,
            keys::PROV_WAITING_HEADLINE,
            &[(
                "accelerator",
                &tr(cx, format::accelerator_key(*accelerator)),
            )],
        );
    }
    match progress.attempt() {
        Some((attempt, 0)) => SharedString::from(format!("第 {attempt} 次尝试（持续重试直到成功）")),
        Some((attempt, of)) => tr_args(
            cx,
            keys::PROV_ATTEMPT,
            &[("n", &attempt.to_string()), ("of", &of.to_string())],
        ),
        None => tr(cx, keys::PROV_STARTING),
    }
}

/// One event as a sentence; `None` for events folded into others.
pub fn sentence(event: &ProvisionEvent, done: bool, cx: &App) -> Option<(SharedString, Tone)> {
    let hardware = |gpu: &Option<String>, vram: &Option<u32>| {
        format::hardware(cx, gpu.as_deref(), *vram).unwrap_or_else(|| tr(cx, keys::PROV_NO_GPU))
    };
    Some(match event {
        ProvisionEvent::Allocating {
            attempt,
            max_attempts: 0,
        } => (
            SharedString::from(if done {
                format!("已向 Colab 申请运行时（第 {attempt} 次）")
            } else {
                format!("正在向 Colab 申请运行时（第 {attempt} 次，持续重试直到成功）...")
            }),
            Tone::Busy,
        ),
        ProvisionEvent::Allocating {
            attempt,
            max_attempts,
        } => (
            tr_args(
                cx,
                if done {
                    keys::PROV_ALLOCATED
                } else {
                    keys::PROV_ALLOCATING
                },
                &[
                    ("n", &attempt.to_string()),
                    ("of", &max_attempts.to_string()),
                ],
            ),
            Tone::Busy,
        ),
        // "Asking Colab…" reads as done once the hardware is reported.
        ProvisionEvent::Allocated { .. } => return None,
        ProvisionEvent::AllocationFailed { error, .. } => (
            tr_args(
                cx,
                keys::PROV_ALLOCATION_FAILED,
                &[("why", &errors::explain(error, false, cx).message)],
            ),
            Tone::Warn,
        ),
        ProvisionEvent::WaitingForCapacity {
            accelerator,
            refused,
            waited,
            max_wait,
            ..
        } => (
            tr_args(
                cx,
                if done {
                    keys::PROV_WAITED
                } else {
                    keys::PROV_WAITING
                },
                &[
                    (
                        "accelerator",
                        &tr(cx, format::accelerator_key(*accelerator)),
                    ),
                    ("waited", &format::duration(cx, *waited)),
                    ("max", &format::duration(cx, *max_wait)),
                    ("count", &refused.to_string()),
                ],
            ),
            Tone::Busy,
        ),
        ProvisionEvent::Probed { gpu, vram_mib, .. } => (
            tr_args(
                cx,
                keys::PROV_PROBED,
                &[("hardware", &hardware(gpu, vram_mib))],
            ),
            Tone::Info,
        ),
        ProvisionEvent::Rejected {
            vram_mib,
            min_vram_mib,
            ..
        } => (
            tr_args(
                cx,
                keys::PROV_REJECTED,
                &[
                    (
                        "got",
                        &vram_mib
                            .map_or_else(|| tr(cx, keys::SUMMARY_UNKNOWN), |m| format::vram(cx, m)),
                    ),
                    ("min", &format::vram(cx, *min_vram_mib)),
                ],
            ),
            Tone::Warn,
        ),
        ProvisionEvent::Releasing { .. } => (
            tr(
                cx,
                if done {
                    keys::PROV_RELEASED
                } else {
                    keys::PROV_RELEASING
                },
            ),
            Tone::Busy,
        ),
        ProvisionEvent::Reconciling { .. } => (
            tr(
                cx,
                if done {
                    keys::PROV_RECONCILED
                } else {
                    keys::PROV_RECONCILING
                },
            ),
            Tone::Busy,
        ),
        ProvisionEvent::OrphanDetected { released: true, .. } => {
            (tr(cx, keys::PROV_ORPHAN_RELEASED), Tone::Info)
        }
        ProvisionEvent::OrphanDetected {
            released: false, ..
        } => (tr(cx, keys::PROV_ORPHAN_LEFT), Tone::Bad),
        ProvisionEvent::Retrying { delay_secs, .. } => (
            tr_args(
                cx,
                if done {
                    keys::PROV_RETRIED
                } else {
                    keys::PROV_RETRYING
                },
                &[("time", &format::short_wait(cx, *delay_secs))],
            ),
            Tone::Busy,
        ),
        ProvisionEvent::WatchdogStarted { deadline: Some(_) } => {
            (tr(cx, keys::PROV_WATCHDOG), Tone::Good)
        }
        ProvisionEvent::WatchdogStarted { deadline: None } => {
            (tr(cx, keys::PROV_WATCHDOG_NO_DEADLINE), Tone::Good)
        }
        ProvisionEvent::WatchdogFailed { .. } => (tr(cx, keys::PROV_WATCHDOG_FAILED), Tone::Bad),
        ProvisionEvent::Ready {
            gpu,
            vram_mib,
            below_spec,
            ..
        } => (
            tr_args(
                cx,
                if *below_spec {
                    keys::PROV_READY_BELOW
                } else {
                    keys::PROV_READY
                },
                &[("hardware", &hardware(gpu, vram_mib))],
            ),
            if *below_spec { Tone::Warn } else { Tone::Good },
        ),
        // The dialog or run view explains a failure in an alert with its next step.
        ProvisionEvent::Failed { .. } => return None,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    /// Under way (spinner while it is the last line).
    Busy,
    #[default]
    Info,
    Good,
    /// Needs attention but continues.
    Warn,
    Bad,
}

/// The progress list; `live` shows a spinner on the last line while provisioning runs.
pub fn render(progress: &ProvisionProgress, live: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let colors = &theme.colors;
    // A step is finished once something came after it, or once provisioning has ended: it then
    // reads as done ("Asked Colab…") with a check, never "…" with a bullet.
    let shown: Vec<&ProvisionEvent> = progress
        .shown()
        .into_iter()
        .filter(|event| sentence(event, true, cx).is_some())
        .collect();
    let count = shown.len();
    let rows = shown.into_iter().enumerate().map(|(index, event)| {
        let last = index + 1 == count;
        let current = last && live;
        let (text, tone) = sentence(event, !current, cx).unwrap_or_default();
        let marker = if current && tone == Tone::Busy {
            step_spinner(("provision-line", index))
        } else {
            let (icon, color) = match tone {
                Tone::Busy | Tone::Info if current => (IconName::Dot, colors.fg_muted),
                Tone::Busy | Tone::Info => (IconName::CircleCheck, colors.fg_muted),
                Tone::Good => (IconName::CircleCheck, colors.success),
                Tone::Warn => (IconName::TriangleAlert, colors.warning),
                Tone::Bad => (IconName::CircleX, colors.danger),
            };
            step_icon(icon, color)
        };
        div()
            .flex()
            .items_start()
            .gap_2()
            .text_size(theme.text_size(TextSize::Sm))
            .child(div().flex_none().pt_0p5().child(marker))
            .child(div().flex_1().min_w_0().child(text))
    });
    tagged(
        PROGRESS_SELECTOR,
        div().flex().flex_col().gap_1p5().children(rows),
    )
    .into_any_element()
}

pub const NO_ANSWER_SELECTOR: &str = "provision-no-answer";

pub fn no_answer_note(
    progress: &ProvisionProgress,
    now: Option<SystemTime>,
    cx: &App,
) -> Option<AnyElement> {
    let waited = progress.unanswered_for(now?)?;
    Some(
        tagged(
            NO_ANSWER_SELECTOR,
            InlineMessage::new(
                Severity::Info,
                tr_args(
                    cx,
                    keys::PROV_NO_ANSWER,
                    &[("time", &format::duration(cx, waited))],
                ),
            ),
        )
        .into_any_element(),
    )
}

pub fn has_lines(progress: &ProvisionProgress, cx: &App) -> bool {
    progress
        .shown()
        .into_iter()
        .any(|event| sentence(event, true, cx).is_some())
}
