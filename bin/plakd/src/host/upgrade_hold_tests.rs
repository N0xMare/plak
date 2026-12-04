use super::*;

fn home() -> (tempfile::TempDir, PlakPaths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = PlakPaths::from_home(dir.path().to_path_buf());
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    (dir, paths)
}

fn request(paths: &PlakPaths, id: &str, deadline_unix_ms: u64) -> Request {
    let request = Request {
        version: VERSION,
        id: id.to_owned(),
        deadline_unix_ms,
    };
    write(&request_path(paths), &request).unwrap();
    request
}

fn verdict(paths: &PlakPaths) -> Verdict {
    read::<Verdict>(&verdict_path(paths)).unwrap().unwrap()
}

fn later() -> u64 {
    now_ms() + 60_000
}

#[test]
fn a_request_holds_and_its_withdrawal_releases_the_recorded_sessions() {
    let (_dir, paths) = home();
    let hold = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), hold.clone());
    assert!(!hold.held());
    request(&paths, "a", later());
    assert_eq!(host.poll(), [] as [String; 0]);
    assert!(hold.held());
    assert_eq!(verdict(&paths).phase, Phase::Holding);
    hold.note("s1", vec!["i1".into(), "i2".into()]);
    remove(&request_path(&paths)).unwrap();
    assert_eq!(host.poll(), ["s1"]);
    assert!(!hold.held());
    assert_eq!(verdict(&paths).phase, Phase::Released);
    // A released request is not held again.
    assert_eq!(host.poll(), [] as [String; 0]);
    assert!(!hold.held());
}

#[test]
fn the_deadline_releases_and_reports_expiry() {
    let (_dir, paths) = home();
    let hold = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), hold.clone());
    request(&paths, "a", later());
    host.poll();
    assert!(hold.held());
    // The deadline acknowledged at the hold governs, not later file edits.
    host.current.as_mut().unwrap().deadline_unix_ms = now_ms() - 1;
    host.poll();
    assert!(!hold.held());
    assert_eq!(verdict(&paths).phase, Phase::Expired);
    // The stale request never holds again.
    host.poll();
    assert!(!hold.held());
}

#[test]
fn a_newer_request_takes_over_without_a_release() {
    let (_dir, paths) = home();
    let hold = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), hold.clone());
    request(&paths, "a", later());
    host.poll();
    let mut changes = hold.changes();
    changes.mark_unchanged();
    request(&paths, "b", later());
    assert_eq!(host.poll(), [] as [String; 0]);
    assert!(hold.held());
    assert!(!changes.has_changed().unwrap());
    assert_eq!(verdict(&paths).id, "b");
}

#[test]
fn a_planned_stop_carries_the_hold_and_its_items_to_the_next_host() {
    let (_dir, paths) = home();
    let source = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), source.clone());
    request(&paths, "a", later());
    host.poll();
    source.note("s1", vec!["i1".into(), "i2".into()]);
    host.hand_off();
    let handed = verdict(&paths);
    assert_eq!(handed.phase, Phase::HandedOff);
    assert_eq!(handed.sessions["s1"], ["i1", "i2"]);

    let candidate = AdmissionHold::default();
    let mut next = HostHold::start(paths.clone(), candidate.clone());
    assert!(candidate.held());
    assert_eq!(verdict(&paths).phase, Phase::Holding);
    assert_eq!(candidate.recorded()["s1"], ["i1", "i2"]);
    remove(&request_path(&paths)).unwrap();
    assert_eq!(next.poll(), ["s1"]);
    assert!(!candidate.held());
    assert_eq!(candidate.adopt("s1"), ["i1", "i2"]);
}

#[test]
fn a_host_that_stopped_without_a_handoff_releases_at_the_next_start() {
    let (_dir, paths) = home();
    let crashed = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), crashed.clone());
    request(&paths, "a", later());
    host.poll();
    crashed.note("s1", vec!["i1".into()]);
    drop(host);

    let next_hold = AdmissionHold::default();
    let mut next = HostHold::start(paths.clone(), next_hold.clone());
    assert!(!next_hold.held());
    assert_eq!(next_hold.recorded(), BTreeMap::new());
    assert_eq!(verdict(&paths).phase, Phase::Abandoned);
    // The leftover request does not hold this host either.
    next.poll();
    assert!(!next_hold.held());
}

#[test]
fn a_carried_hold_past_its_deadline_releases_at_start_and_starts_its_items() {
    let (_dir, paths) = home();
    let source = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), source.clone());
    request(&paths, "a", later());
    host.poll();
    source.note("s1", vec!["i1".into()]);
    host.hand_off();
    request(&paths, "a", now_ms() - 1);
    let next_hold = AdmissionHold::default();
    let mut next = HostHold::start(paths.clone(), next_hold.clone());
    assert!(!next_hold.held());
    assert_eq!(verdict(&paths).phase, Phase::Expired);
    assert_eq!(next_hold.recorded()["s1"], ["i1"]);
    assert_eq!(
        next.poll(),
        ["s1"],
        "the first poll reopens the carried session"
    );
    assert_eq!(next.poll(), [] as [String; 0]);
}

#[test]
fn a_hold_released_while_no_host_served_starts_its_items_at_the_next_start() {
    let (_dir, paths) = home();
    let source = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), source.clone());
    request(&paths, "a", later());
    host.poll();
    source.note("s1", vec!["i1".into(), "i2".into()]);
    host.hand_off();
    remove(&request_path(&paths)).unwrap();
    let next_hold = AdmissionHold::default();
    let mut next = HostHold::start(paths.clone(), next_hold.clone());
    assert!(!next_hold.held());
    assert_eq!(verdict(&paths).phase, Phase::Released);
    assert_eq!(next_hold.recorded()["s1"], ["i1", "i2"]);
    assert_eq!(next.poll(), ["s1"]);
    // A later start finds nothing left to carry.
    let later_hold = AdmissionHold::default();
    HostHold::start(paths.clone(), later_hold.clone());
    assert_eq!(later_hold.recorded(), BTreeMap::new());
}

#[test]
fn an_unreadable_request_still_times_out() {
    let (_dir, paths) = home();
    let hold = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), hold.clone());
    request(&paths, "a", later());
    host.poll();
    assert!(hold.held());
    std::fs::write(request_path(&paths), b"not json").unwrap();
    assert_eq!(host.poll(), [] as [String; 0]);
    assert!(
        hold.held(),
        "an unreadable request neither holds nor releases by itself"
    );
    host.current.as_mut().unwrap().deadline_unix_ms = now_ms() - 1;
    host.poll();
    assert!(!hold.held());
    assert_eq!(verdict(&paths).phase, Phase::Expired);
}

#[test]
fn a_request_of_another_version_is_unreadable() {
    let (_dir, paths) = home();
    let hold = AdmissionHold::default();
    let mut host = HostHold::start(paths.clone(), hold.clone());
    let foreign = Request {
        version: VERSION + 1,
        id: "a".into(),
        deadline_unix_ms: later(),
    };
    write(&request_path(&paths), &foreign).unwrap();
    assert!(read_request(&paths).is_err());
    host.poll();
    assert!(!hold.held());
    let verdict = Verdict {
        version: VERSION + 1,
        id: "a".into(),
        phase: Phase::HandedOff,
        deadline_unix_ms: later(),
        sessions: BTreeMap::from([("s1".to_owned(), vec!["i1".to_owned()])]),
    };
    write(&verdict_path(&paths), &verdict).unwrap();
    assert!(read_verdict(&paths).is_err());
    let next = AdmissionHold::default();
    HostHold::start(paths.clone(), next.clone());
    assert!(!next.held());
    assert_eq!(next.recorded(), BTreeMap::new());
}

#[test]
fn release_removes_a_request_it_cannot_read() {
    let (_dir, paths) = home();
    std::fs::write(request_path(&paths), b"{\"version\": 9}").unwrap();
    let services = crate::shell::services::Services::for_home(paths.clone());
    release(&services).unwrap();
    assert!(!request_path(&paths).exists());
}
