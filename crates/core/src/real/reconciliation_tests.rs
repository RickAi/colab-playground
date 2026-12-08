use super::*;
use crate::guard::{GuardPolicy, SpendMeter};
use crate::sessions::Accelerator;

#[test]
fn entries_started_after_the_listing_sample_are_not_marked_vanished() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = RealConfig::for_app(Defaults::default()).unwrap();
    config.local_dir = dir.path().to_owned();
    let backend = RealBackend::new(config).unwrap();
    let account = AccountId::new("alice").unwrap();
    let entry = |name: &str| TrackedSession {
        name: name.into(),
        account: account.clone(),
        endpoint: Some(format!("endpoint-{name}")),
        accelerator: Accelerator::T4,
        high_mem: false,
        gpu: None,
        vram_mib: None,
        policy: GuardPolicy::default(),
        spend: SpendMeter::new(SystemTime::UNIX_EPOCH),
        watchdog: None,
        stopped: None,
        measured_rate: None,
        drive_connected_at: None,
        run: None,
    };
    backend.inner.st().ledger.upsert(entry("old")).unwrap();
    let sample = backend.inner.reconciliation_sample();
    let listing = Vec::new();
    backend.inner.st().ledger.upsert(entry("new")).unwrap();
    let vanished = backend.inner.reconcile(&account, &listing, None, &sample);
    assert_eq!(vanished.len(), 1);
    assert_eq!(vanished[0].name.as_deref(), Some("old"));
    assert!(backend.inner.st().ledger.live(&account, "new").is_some());
}

#[test]
fn a_session_that_ended_is_reported_even_when_the_ledger_cannot_be_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = RealConfig::for_app(Defaults::default()).unwrap();
    config.local_dir = dir.path().to_owned();
    let backend = RealBackend::new(config).unwrap();
    let account = AccountId::new("alice").unwrap();
    for name in ["first", "second"] {
        backend
            .inner
            .st()
            .ledger
            .upsert(TrackedSession {
                name: name.into(),
                account: account.clone(),
                endpoint: Some(format!("endpoint-{name}")),
                accelerator: Accelerator::T4,
                high_mem: false,
                gpu: None,
                vram_mib: None,
                policy: GuardPolicy::default(),
                spend: SpendMeter::new(SystemTime::UNIX_EPOCH),
                watchdog: None,
                stopped: None,
                measured_rate: None,
                drive_connected_at: None,
                run: None,
            })
            .unwrap();
    }
    let sample = backend.inner.reconciliation_sample();
    // A directory where the file was makes every save fail.
    let ledger = dir.path().join("ledger.json");
    std::fs::remove_file(&ledger).unwrap();
    std::fs::create_dir(&ledger).unwrap();
    assert!(backend.inner.st().ledger.save().is_err());

    let vanished = backend.inner.reconcile(&account, &[], None, &sample);
    let names: Vec<_> = vanished.iter().filter_map(|r| r.name.as_deref()).collect();
    assert_eq!(names, ["first", "second"]);
    assert!(backend.inner.st().ledger.live(&account, "first").is_none());
    assert!(backend.inner.st().ledger.live(&account, "second").is_none());
}

#[test]
fn a_session_without_an_endpoint_takes_only_a_listed_one_and_outlasts_a_stale_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = RealConfig::for_app(Defaults::default()).unwrap();
    config.local_dir = dir.path().to_owned();
    let backend = RealBackend::new(config).unwrap();
    let account = AccountId::new("alice").unwrap();
    backend
        .inner
        .st()
        .ledger
        .upsert(TrackedSession {
            name: "reused".into(),
            account: account.clone(),
            endpoint: None,
            accelerator: Accelerator::T4,
            high_mem: false,
            gpu: None,
            vram_mib: None,
            policy: GuardPolicy::default(),
            spend: SpendMeter::new(SystemTime::UNIX_EPOCH),
            watchdog: None,
            stopped: None,
            measured_rate: None,
            drive_connected_at: None,
            run: None,
        })
        .unwrap();
    let listing = |endpoint: &str| {
        vec![RemoteAssignment {
            endpoint: endpoint.into(),
            accelerator: Some(Accelerator::T4),
            accelerator_label: "T4".into(),
            variant: "GPU".into(),
            high_mem: false,
            region: None,
        }]
    };
    let endpoint = |backend: &RealBackend| {
        let st = backend.inner.st();
        st.ledger.live(&account, "reused").unwrap().endpoint.clone()
    };

    // Only the record of an earlier session with this name: nothing to go by.
    let stale = BTreeMap::from([("a-earlier".into(), "reused".into())]);
    let sample = backend.inner.reconciliation_sample();
    let vanished = backend
        .inner
        .reconcile(&account, &listing("b-current"), Some(&stale), &sample);
    assert!(vanished.is_empty());
    assert_eq!(endpoint(&backend), None);

    // Both records: the listed one is the session's.
    let both = BTreeMap::from([
        ("a-earlier".into(), "reused".into()),
        ("b-current".into(), "reused".into()),
    ]);
    let vanished = backend
        .inner
        .reconcile(&account, &listing("b-current"), Some(&both), &sample);
    assert!(vanished.is_empty());
    assert_eq!(endpoint(&backend).as_deref(), Some("b-current"));
}

#[test]
fn a_session_without_an_endpoint_ends_when_no_listed_runtime_could_be_it() {
    let account = AccountId::new("alice").unwrap();
    let entry = |name: &str, endpoint: Option<&str>| TrackedSession {
        name: name.into(),
        account: account.clone(),
        endpoint: endpoint.map(Into::into),
        accelerator: Accelerator::T4,
        high_mem: false,
        gpu: None,
        vram_mib: None,
        policy: GuardPolicy::default(),
        spend: SpendMeter::new(SystemTime::UNIX_EPOCH),
        watchdog: None,
        stopped: None,
        measured_rate: None,
        drive_connected_at: None,
        run: None,
    };
    let listing = |endpoints: &[&str]| -> Vec<RemoteAssignment> {
        endpoints
            .iter()
            .map(|endpoint| RemoteAssignment {
                endpoint: (*endpoint).into(),
                accelerator: Some(Accelerator::T4),
                accelerator_label: "T4".into(),
                variant: "GPU".into(),
                high_mem: false,
                region: None,
            })
            .collect()
    };
    let sampled = |entries: &[TrackedSession]| {
        let dir = tempfile::tempdir().unwrap();
        let mut config = RealConfig::for_app(Defaults::default()).unwrap();
        config.local_dir = dir.path().to_owned();
        let backend = RealBackend::new(config).unwrap();
        for e in entries {
            backend.inner.st().ledger.upsert(e.clone()).unwrap();
        }
        let sample = backend.inner.reconciliation_sample();
        (dir, backend, sample)
    };
    let live = |backend: &RealBackend, name: &str| {
        backend.inner.st().ledger.live(&account, name).is_some()
    };

    let (_dir, backend, sample) = sampled(&[entry("lost", None)]);
    // Started after the sample, it still accounts for its runtime.
    let known = entry("known", Some("a-known"));
    backend.inner.st().ledger.upsert(known).unwrap();
    let vanished = backend
        .inner
        .reconcile(&account, &listing(&["a-known"]), None, &sample);
    let lost = RuntimeRef {
        account: account.clone(),
        endpoint: String::new(),
        name: Some("lost".into()),
    };
    assert_eq!(vanished, [lost]);
    assert!(!live(&backend, "lost"));
    assert!(live(&backend, "known"));

    let (_dir, backend, sample) = sampled(&[entry("first", None), entry("second", None)]);
    let vanished = backend
        .inner
        .reconcile(&account, &listing(&["b-unclaimed"]), None, &sample);
    assert!(vanished.is_empty());
    assert!(live(&backend, "first") && live(&backend, "second"));

    backend
        .inner
        .st()
        .ledger
        .upsert(entry("late", None))
        .unwrap();
    let vanished = backend.inner.reconcile(&account, &[], None, &sample);
    let names: Vec<_> = vanished.iter().filter_map(|r| r.name.as_deref()).collect();
    assert_eq!(names, ["first", "second"]);
    assert!(live(&backend, "late"));
}

#[test]
fn reused_session_names_do_not_reconcile_the_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = RealConfig::for_app(Defaults::default()).unwrap();
    config.local_dir = dir.path().to_owned();
    let backend = RealBackend::new(config).unwrap();
    let account = AccountId::new("alice").unwrap();
    let original = TrackedSession {
        name: "reused".into(),
        account: account.clone(),
        endpoint: Some("old-endpoint".into()),
        accelerator: Accelerator::T4,
        high_mem: false,
        gpu: None,
        vram_mib: None,
        policy: GuardPolicy::default(),
        spend: SpendMeter::new(SystemTime::UNIX_EPOCH),
        watchdog: None,
        stopped: None,
        measured_rate: None,
        drive_connected_at: None,
        run: None,
    };
    for endpoint in [
        None,
        Some("old-endpoint".into()),
        Some("new-endpoint".into()),
    ] {
        backend.inner.st().ledger.upsert(original.clone()).unwrap();
        let sample = backend.inner.reconciliation_sample();
        let mut replacement = original.clone();
        replacement.endpoint = endpoint;
        replacement.spend = SpendMeter::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        backend
            .inner
            .st()
            .ledger
            .upsert(replacement.clone())
            .unwrap();
        let names = BTreeMap::from([("listed-endpoint".into(), "reused".into())]);
        assert!(
            backend
                .inner
                .reconcile(&account, &[], Some(&names), &sample)
                .is_empty()
        );
        assert_eq!(
            backend.inner.st().ledger.live(&account, "reused"),
            Some(&replacement)
        );
    }
}
