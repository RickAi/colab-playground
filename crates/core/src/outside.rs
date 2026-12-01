//! What the app finds out about runtimes it did not start, and when it looks.
//!
//! A runtime a user started with the Colab CLI has a record in the CLI's default state file,
//! with the name `colab` commands know it by, and a `session_created` line in that session's
//! history. The account helper reads both (`cli-sessions`), so the tokens in the state file stay
//! in its process. A runtime opened in the browser has neither, and nothing else tells when Colab
//! assigned it ([COLAB_NOTES.md](../../../docs/COLAB_NOTES.md#the-runtimes-jupyter-server)).

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::accounts::AccountId;

/// How long after a runtime is first listed it is looked up again while its record or its
/// start is missing: the listing can show a runtime before the CLI that asked for it has written
/// them, which `colab new` does only once the runtime is ready (the record first, then the
/// history line), and an allocation can take about ten minutes before it gives up.
const LOOKUP_WINDOW: Duration = Duration::from_secs(15 * 60);

/// The least time between two lookups of one runtime.
const LOOKUP_RETRY: Duration = Duration::from_secs(60);

/// The longest name from the CLI the app shows: it becomes a card's title.
const MAX_NAME_CHARS: usize = 128;

/// A runtime's record in the Colab CLI's default state file, for one a user started with the
/// CLI rather than with this app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliSession {
    /// The name `colab` commands without `--config` know it by.
    pub name: String,
    /// When the CLI reported it ready, a little after Colab assigned it.
    #[serde(default, with = "crate::clock::serde_secs::option")]
    pub created_at: Option<SystemTime>,
}

/// The sessions in a `cli-sessions` answer by endpoint: only endpoints that were asked about,
/// names that can be shown on one line, and times after the epoch. `colab new -s` takes any
/// string as a name, so this app's own rule for session names does not apply.
pub(crate) fn parse_cli_sessions(
    v: &serde_json::Value,
    asked: &[String],
) -> BTreeMap<String, CliSession> {
    let mut found = BTreeMap::new();
    let items = v.get("sessions").and_then(|s| s.as_array());
    for item in items.into_iter().flatten() {
        let endpoint = item.get("endpoint").and_then(|e| e.as_str());
        let name = item.get("name").and_then(|n| n.as_str());
        let (Some(endpoint), Some(name)) = (endpoint, name) else {
            continue;
        };
        let shown = !name.trim().is_empty()
            && name.chars().count() <= MAX_NAME_CHARS
            && !name.chars().any(char::is_control);
        if !asked.iter().any(|a| a == endpoint) || !shown {
            continue;
        }
        let created_at = item
            .get("created_epoch")
            .and_then(|t| t.as_f64())
            .filter(|t| *t > 0.0)
            .and_then(|t| Duration::try_from_secs_f64(t).ok())
            .and_then(|t| SystemTime::UNIX_EPOCH.checked_add(t));
        found.insert(
            endpoint.to_owned(),
            CliSession {
                name: name.to_owned(),
                created_at,
            },
        );
    }
    found
}

/// The runtimes the app lists but did not start, when each was looked up in the Colab CLI's
/// records, and what was found.
#[derive(Debug, Default)]
pub struct Lookups {
    entries: BTreeMap<(AccountId, String), Lookup>,
}

#[derive(Debug)]
struct Lookup {
    /// When the app first listed the runtime.
    listed: SystemTime,
    /// When it was last looked up.
    tried: Option<SystemTime>,
    found: Option<CliSession>,
}

impl Lookups {
    /// Keeps `account`'s runtimes in `listed`, forgets its others, and returns the ones to look
    /// up now: found without a start or not at all, first listed within the lookup window, and
    /// not looked up in the last minute.
    pub fn due(&mut self, account: &AccountId, listed: &[String], now: SystemTime) -> Vec<String> {
        self.entries
            .retain(|(owner, endpoint), _| owner != account || listed.contains(endpoint));
        let mut due = Vec::new();
        for endpoint in listed {
            let entry = self
                .entries
                .entry((account.clone(), endpoint.clone()))
                .or_insert(Lookup {
                    listed: now,
                    tried: None,
                    found: None,
                });
            if entry
                .found
                .as_ref()
                .is_none_or(|found| found.created_at.is_none())
                && since(entry.listed, now) < LOOKUP_WINDOW
                && entry
                    .tried
                    .is_none_or(|tried| since(tried, now) >= LOOKUP_RETRY)
            {
                due.push(endpoint.clone());
            }
        }
        due
    }

    /// Records that `asked` was looked up at `now` and what was found (nothing when the
    /// lookup failed), keeping what an earlier lookup found. A time after `now` is left out: it
    /// cannot be when the runtime started.
    pub fn record(
        &mut self,
        account: &AccountId,
        asked: &[String],
        found: &BTreeMap<String, CliSession>,
        now: SystemTime,
    ) {
        for endpoint in asked {
            let Some(entry) = self.entries.get_mut(&(account.clone(), endpoint.clone())) else {
                continue;
            };
            entry.tried = Some(now);
            if let Some(session) = found.get(endpoint) {
                let earlier = entry.found.as_ref().and_then(|found| found.created_at);
                entry.found = Some(CliSession {
                    name: session.name.clone(),
                    created_at: session.created_at.filter(|at| *at <= now).or(earlier),
                });
            }
        }
    }

    /// The CLI's record of one listed runtime, once found.
    pub fn found(&self, account: &AccountId, endpoint: &str) -> Option<&CliSession> {
        self.entries
            .get(&(account.clone(), endpoint.to_owned()))?
            .found
            .as_ref()
    }
}

/// Time from `earlier` to `now`, zero if the clock went back.
fn since(earlier: SystemTime, now: SystemTime) -> Duration {
    now.duration_since(earlier).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + secs)
    }

    fn account() -> AccountId {
        AccountId::new("a1").unwrap()
    }

    fn eps(list: &[&str]) -> Vec<String> {
        list.iter().map(|e| (*e).to_owned()).collect()
    }

    fn session(name: &str, created_at: Option<SystemTime>) -> BTreeMap<String, CliSession> {
        BTreeMap::from([(
            "e1".to_owned(),
            CliSession {
                name: name.to_owned(),
                created_at,
            },
        )])
    }

    #[test]
    fn a_runtime_is_looked_up_when_first_listed_and_not_again_once_found() {
        let mut lookups = Lookups::default();
        let a = account();
        assert_eq!(lookups.due(&a, &eps(&["e1"]), t(0)), eps(&["e1"]));
        lookups.record(&a, &eps(&["e1"]), &session("train", Some(t(0))), t(0));
        assert_eq!(lookups.found(&a, "e1").unwrap().name, "train");
        assert!(lookups.due(&a, &eps(&["e1"]), t(600)).is_empty());
    }

    #[test]
    fn a_runtime_not_found_is_looked_up_again_each_minute_within_the_window() {
        let mut lookups = Lookups::default();
        let a = account();
        let listed = eps(&["e1"]);
        assert_eq!(lookups.due(&a, &listed, t(0)), listed);
        lookups.record(&a, &listed, &BTreeMap::new(), t(0));
        assert!(
            lookups.due(&a, &listed, t(59)).is_empty(),
            "within a minute"
        );
        assert_eq!(lookups.due(&a, &listed, t(60)), listed);
        lookups.record(&a, &listed, &BTreeMap::new(), t(60));
        let last = LOOKUP_WINDOW.as_secs() - 1;
        assert_eq!(lookups.due(&a, &listed, t(last)), listed);
        lookups.record(&a, &listed, &BTreeMap::new(), t(last));
        assert!(
            lookups
                .due(&a, &listed, t(LOOKUP_WINDOW.as_secs() + 120))
                .is_empty(),
            "given up after the window"
        );
        assert!(lookups.found(&a, "e1").is_none());
    }

    #[test]
    fn a_runtime_no_longer_listed_is_forgotten_and_starts_over_if_it_returns() {
        let mut lookups = Lookups::default();
        let a = account();
        let b = AccountId::new("b2").unwrap();
        lookups.due(&a, &eps(&["e1"]), t(0));
        lookups.record(&a, &eps(&["e1"]), &session("train", None), t(0));
        lookups.due(&b, &eps(&["e9"]), t(0));
        lookups.record(&b, &eps(&["e9"]), &BTreeMap::new(), t(0));
        lookups.due(&a, &[], t(30));
        assert!(lookups.found(&a, "e1").is_none());
        assert!(
            lookups.due(&b, &eps(&["e9"]), t(30)).is_empty(),
            "the other account's runtime is kept, tried a moment ago"
        );
        assert_eq!(lookups.due(&a, &eps(&["e1"]), t(31)), eps(&["e1"]));
    }

    #[test]
    fn a_start_not_found_yet_is_looked_up_again_and_kept_once_found() {
        let mut lookups = Lookups::default();
        let a = account();
        let listed = eps(&["e1"]);
        lookups.due(&a, &listed, t(0));
        // Written while the lookup ran, after the time it is recorded at.
        lookups.record(&a, &listed, &session("train", Some(t(5))), t(0));
        let found = lookups.found(&a, "e1").unwrap();
        assert_eq!((found.name.as_str(), found.created_at), ("train", None));
        assert_eq!(lookups.due(&a, &listed, t(60)), listed, "the start is not");
        lookups.record(&a, &listed, &session("train", Some(t(5))), t(60));
        assert_eq!(lookups.found(&a, "e1").unwrap().created_at, Some(t(5)));
        assert!(lookups.due(&a, &listed, t(120)).is_empty());
        lookups.record(&a, &listed, &session("train", None), t(180));
        assert_eq!(
            lookups.found(&a, "e1").unwrap().created_at,
            Some(t(5)),
            "a lookup that misses the start keeps the one found"
        );
    }

    #[test]
    fn an_answer_keeps_asked_endpoints_names_shown_on_one_line_and_real_times() {
        let long = "n".repeat(MAX_NAME_CHARS + 1);
        let v = json!({"sessions": [
            {"endpoint": "e1", "name": "training run", "created_epoch": 1_000_000.5},
            {"endpoint": "e2", "name": "bell\u{7}", "created_epoch": 1_000_000.0},
            {"endpoint": "e3", "name": "late", "created_epoch": -5.0},
            {"endpoint": "e4", "name": "huge", "created_epoch": 1e300},
            {"endpoint": "e6", "name": "   "},
            {"endpoint": "e7", "name": long},
            {"endpoint": "e9", "name": "not-asked"},
            {"endpoint": "e5"}
        ]});
        let found = parse_cli_sessions(&v, &eps(&["e1", "e2", "e3", "e4", "e5", "e6", "e7"]));
        assert_eq!(
            found.keys().map(String::as_str).collect::<Vec<_>>(),
            ["e1", "e3", "e4"]
        );
        assert_eq!(found["e1"].name, "training run");
        assert_eq!(
            found["e1"].created_at,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs_f64(1_000_000.5))
        );
        assert_eq!(found["e3"].created_at, None);
        assert_eq!(found["e4"].created_at, None);
    }
}
