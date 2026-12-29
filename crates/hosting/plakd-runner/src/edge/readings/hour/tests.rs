use plakd_wire_types::machines::{Pressure, System, Waiting};

use super::*;

fn cpu(at_minute: u64, percent: f32) -> Readings {
    Readings {
        sampled_at: at_minute * MINUTE_MS,
        cpu_percent: Some(percent),
        ..Readings::default()
    }
}

/// An hour that saw these minutes, and the state its last reading gives.
fn after(minutes: impl IntoIterator<Item = f32>) -> (StateKind, String) {
    let mut hour = Hour::default();
    let mut last = Readings::default();
    for (at, percent) in (1_000..).zip(minutes) {
        last = cpu(at, percent);
        assert!(hour.add(&last, MINUTE));
    }
    let state = hour.state(&last).unwrap();
    (state.kind, state.reason)
}

fn hour_of(quiet: f32, heavy_at: &[usize]) -> Vec<f32> {
    (0..60)
        .map(|at| if heavy_at.contains(&at) { 95.0 } else { quiet })
        .collect()
}

#[test]
fn a_quiet_hour_is_free_and_heavy_minutes_in_it_are_bursts() {
    assert_eq!(
        after(hour_of(4.0, &[])),
        (StateKind::Free, "Little CPU use in the last hour".into())
    );
    // Steady half use is not little, and not heavy either.
    assert_eq!(
        after(hour_of(52.0, &[])),
        (StateKind::Free, "At most 52% CPU in the last hour".into())
    );
    assert_eq!(
        after(hour_of(4.0, &[3, 4, 20, 50])),
        (StateKind::Bursts, "4 heavy minutes in the last hour".into())
    );
}

#[test]
fn five_heavy_minutes_until_now_are_busy_and_four_are_not() {
    assert_eq!(
        after([5.0, 90.0, 90.0, 90.0, 90.0]),
        (
            StateKind::Bursts,
            "4 heavy minutes in the last 5 minutes".into()
        )
    );
    assert_eq!(
        after([5.0, 88.0, 92.0, 90.0, 90.0, 90.0]),
        (StateKind::Busy, "90% CPU for 5 minutes".into())
    );
    assert_eq!(
        after([90.0; 12]),
        (StateKind::Busy, "90% CPU for 12 minutes".into())
    );
    // Just under heavy, then one quiet minute after a long build.
    assert_eq!(after([69.9; 12]).0, StateKind::Free);
    let mut finished = vec![90.0; 12];
    finished.push(3.0);
    assert_eq!(
        after(finished),
        (
            StateKind::Bursts,
            "12 heavy minutes in the last 13 minutes".into()
        )
    );
}

/// Minutes before the machine slept are neither the last five minutes nor,
/// an hour later, the last hour.
#[test]
fn time_asleep_is_not_counted_as_use() {
    let mut hour = Hour::default();
    for at in 1..=6 {
        hour.add(&cpu(at, 95.0), MINUTE);
    }
    let woke = cpu(30, 95.0);
    hour.add(&woke, MINUTE);
    assert_eq!(hour.state(&woke).unwrap().kind, StateKind::Bursts);
    let later = cpu(80, 2.0);
    hour.add(&later, MINUTE);
    assert_eq!(hour.minutes().len(), 2, "only minutes 30 and 80 remain");
}

#[test]
fn a_minute_is_the_average_of_its_readings_weighted_by_time() {
    let mut hour = Hour::default();
    let mut reading = cpu(1, 10.0);
    reading.gpus = Some(vec![
        Gpu {
            percent: Some(20.0),
            memory_used: Some(5),
            ..Gpu::default()
        },
        Gpu {
            percent: Some(60.0),
            memory_used: Some(7),
            ..Gpu::default()
        },
    ]);
    assert!(!hour.add(&reading, Duration::from_secs(40)));
    assert_eq!(hour.closes_in(), Duration::from_secs(20));
    reading.cpu_percent = Some(100.0);
    assert!(hour.add(&reading, Duration::from_secs(20)));
    let [minute] = &hour.minutes()[..] else {
        panic!("one minute");
    };
    assert_eq!(minute.cpu_percent, Some(40.0));
    assert_eq!(minute.gpu_percent, Some(60.0));
    assert_eq!(minute.gpu_memory_used, Some(12));
    assert_eq!(minute.memory_used, None, "not reported, so not zero");
    for at in 2..=70 {
        hour.add(&cpu(at, 1.0), MINUTE);
    }
    let minutes = hour.minutes();
    assert_eq!(minutes.len(), HISTORY_MINUTES);
    assert_eq!(minutes[0].at, 11 * MINUTE_MS);
    // Timers that fire a little early do not lengthen the list.
    let early = Duration::from_secs(59);
    for at in 100..200 {
        reading.sampled_at = at * 59_000 + 100 * MINUTE_MS;
        assert!(hour.add(&reading, early));
    }
    assert_eq!(hour.minutes().len(), HISTORY_MINUTES);
}

#[test]
fn a_machine_without_a_cpu_reading_has_no_state() {
    let mut hour = Hour::default();
    let nothing = Readings::default();
    hour.add(&nothing, MINUTE);
    assert_eq!(hour.state(&nothing), None);
}

fn waiting(one_minute: f32) -> Waiting {
    Waiting {
        // The state goes by the last minute, not the last seconds.
        ten_seconds: 99.0,
        one_minute,
        five_minutes: 0.0,
    }
}

#[test]
fn waiting_strains_a_machine_whatever_its_cpu_use() {
    let judge = |cpu, memory, disk| {
        let readings = Readings {
            cpu_percent: Some(3.0),
            pressure: Some(Pressure {
                cpu: Some(waiting(cpu)),
                memory: Some(waiting(memory)),
                disk: Some(waiting(disk)),
            }),
            // Pressure says more than load, so load does not count here.
            load: Some([400.0; 3]),
            system: System {
                threads: Some(8),
                ..System::default()
            },
            ..Readings::default()
        };
        let mut hour = Hour::default();
        hour.add(&readings, MINUTE);
        let state = hour.state(&readings).unwrap();
        (state.kind, state.reason)
    };
    let strained = |reason: &str| (StateKind::Strained, reason.to_owned());
    assert_eq!(
        judge(0.0, 15.0, 0.0),
        strained("Commands waited for memory 15% of the last minute")
    );
    assert_eq!(
        judge(85.0, 0.0, 30.0),
        strained("Commands waited for a disk 30% of the last minute")
    );
    assert_eq!(
        judge(80.0, 0.0, 0.0),
        strained("Commands waited for a CPU 80% of the last minute")
    );
    assert_eq!(judge(79.0, 9.9, 29.0).0, StateKind::Free);
}

#[test]
fn a_machine_without_pressure_readings_is_judged_by_memory_level_and_load() {
    let judge = |level, load| {
        let readings = Readings {
            cpu_percent: Some(3.0),
            memory_pressure: level,
            load: Some([load, 0.0, 0.0]),
            system: System {
                threads: Some(8),
                ..System::default()
            },
            ..Readings::default()
        };
        let mut hour = Hour::default();
        hour.add(&readings, MINUTE);
        let state = hour.state(&readings).unwrap();
        (state.kind, state.reason)
    };
    assert_eq!(
        judge(Some(MemoryPressure::Warning), 1.0),
        (StateKind::Strained, "Memory is running low".into())
    );
    assert_eq!(
        judge(Some(MemoryPressure::Critical), 1.0),
        (StateKind::Strained, "Memory is critically low".into())
    );
    assert_eq!(
        judge(Some(MemoryPressure::Normal), 20.0),
        (
            StateKind::Strained,
            "Load of 2.5 per CPU thread over the last minute".into()
        )
    );
    assert_eq!(judge(Some(MemoryPressure::Normal), 15.9).0, StateKind::Free);
    assert_eq!(judge(None, 1.0).0, StateKind::Free);
}

fn ats(hour: &Hour) -> Vec<u64> {
    hour.minutes()
        .iter()
        .map(|minute| minute.at / MINUTE_MS)
        .collect()
}

fn judge(hour: &Hour, last: &Readings) -> (StateKind, String) {
    let state = hour.state(last).unwrap();
    (state.kind, state.reason)
}

/// The clock went back two hours in the middle of a build. The build went
/// on, and the history keeps its order and its distance from now.
#[test]
fn minutes_move_with_a_clock_that_was_set_back() {
    let mut hour = Hour::default();
    for at in 200..204 {
        hour.add(&cpu(at, 95.0), MINUTE);
    }
    hour.add(&cpu(80, 95.0), MINUTE);
    assert_eq!(ats(&hour), [76, 77, 78, 79, 80]);
    let next = cpu(81, 95.0);
    hour.add(&next, MINUTE);
    assert_eq!(
        judge(&hour, &next),
        (StateKind::Busy, "95% CPU for 6 minutes".into())
    );
    for at in 82..150 {
        hour.add(&cpu(at, 1.0), MINUTE);
    }
    assert_eq!(ats(&hour), (90..150).collect::<Vec<_>>(), "the old ones go");
}

#[test]
fn minutes_before_a_sleep_are_not_until_now_and_count_by_the_clock() {
    let mut hour = Hour::default();
    for at in 1..=6 {
        hour.add(&cpu(at, 95.0), MINUTE);
    }
    // Two seconds after it woke, nothing says the build still runs.
    let woke = cpu(50, 2.0);
    hour.add(&woke, Duration::from_secs(2));
    assert_eq!(
        judge(&hour, &woke),
        (
            StateKind::Bursts,
            "6 heavy minutes in the last 50 minutes".into()
        )
    );

    // A minute cut by sleep does not go on after it.
    let mut hour = Hour::default();
    hour.add(&cpu(1, 95.0), Duration::from_secs(40));
    hour.add(&cpu(50, 5.0), Duration::from_secs(2));
    assert_eq!(hour.closes_in(), Duration::from_secs(58));
    let minute = cpu(51, 5.0);
    assert!(hour.add(&minute, Duration::from_secs(58)));
    assert_eq!(hour.minutes()[0].cpu_percent, Some(5.0));
}

#[test]
fn the_open_minute_counts_once_half_of_it_is_seen() {
    // A spike as the runner starts is not a minute.
    let mut hour = Hour::default();
    let mut last = cpu(100, 85.0);
    hour.add(&last, Duration::from_secs(1));
    assert_eq!(hour.state(&last), None);
    last = cpu(101, 3.0);
    hour.add(&last, Duration::from_secs(59));
    assert_eq!(
        judge(&hour, &last),
        (StateKind::Free, "Little CPU use in the last minute".into())
    );
    // A build that began after a quiet minute shows before the next closes.
    last.cpu_percent = Some(100.0);
    for (seconds, kind) in [(28, StateKind::Free), (2, StateKind::Bursts)] {
        last.sampled_at += seconds * 1_000;
        hour.add(&last, Duration::from_secs(seconds));
        assert_eq!(judge(&hour, &last).0, kind);
    }
    assert_eq!(
        judge(&hour, &last).1,
        "1 heavy minute in the last 2 minutes"
    );

    // One that ended is over once half a quiet minute is seen, and the open
    // minute is none of the five that make a machine busy.
    let mut hour = Hour::default();
    for at in 1..=4 {
        hour.add(&cpu(at, 90.0), MINUTE);
    }
    let mut last = cpu(4, 90.0);
    last.sampled_at += 40_000;
    hour.add(&last, Duration::from_secs(40));
    assert_eq!(judge(&hour, &last).0, StateKind::Bursts);
    last.sampled_at += 20_000;
    hour.add(&last, Duration::from_secs(20));
    assert_eq!(judge(&hour, &last).0, StateKind::Busy);
    last.cpu_percent = Some(2.0);
    last.sampled_at += 30_000;
    hour.add(&last, Duration::from_secs(30));
    assert_eq!(judge(&hour, &last).0, StateKind::Bursts);
}

/// No CPU reading is not a quiet CPU, neither now nor in between.
#[test]
fn a_minute_without_a_reading_is_neither_quiet_nor_heavy() {
    let nothing = |at: u64| Readings {
        sampled_at: at * MINUTE_MS,
        ..Readings::default()
    };
    let mut hour = Hour::default();
    let last = nothing(1);
    hour.add(&last, Duration::from_secs(40));
    assert_eq!(hour.state(&last), None);

    // It ends a run of heavy minutes, which five more start again.
    let mut hour = Hour::default();
    let mut kinds = Vec::new();
    for at in 1..=8 {
        let last = if at == 3 { nothing(at) } else { cpu(at, 90.0) };
        hour.add(&last, MINUTE);
        kinds.push(hour.state(&last).map(|state| state.kind));
    }
    let bursts = Some(StateKind::Bursts);
    assert_eq!(kinds[..2], [bursts; 2]);
    assert_eq!(kinds[2], None, "nothing says how it is now");
    assert_eq!(kinds[3..7], [bursts; 4]);
    assert_eq!(kinds[7], Some(StateKind::Busy));

    // A quiet machine is free only as far back as it is known to be.
    let mut hour = Hour::default();
    for at in 1..=5 {
        hour.add(&if at == 3 { nothing(at) } else { cpu(at, 2.0) }, MINUTE);
    }
    assert_eq!(
        judge(&hour, &cpu(5, 2.0)),
        (
            StateKind::Free,
            "Little CPU use in the last 2 minutes".into()
        )
    );
}

/// A sleep of 90 seconds ends the heavy minutes before it at once, and those
/// after it do not go on with them.
#[test]
fn a_gap_in_the_clock_ends_a_run_of_heavy_minutes() {
    let mut hour = Hour::default();
    let mut last = cpu(0, 90.0);
    let mut add = |hour: &mut Hour, asleep: u64, awake: u64, percent| {
        last.sampled_at += (asleep + awake) * 1_000;
        last.cpu_percent = Some(percent);
        hour.add(&last, Duration::from_secs(awake));
        hour.state(&last).unwrap().kind
    };
    for _ in 0..4 {
        add(&mut hour, 0, 60, 90.0);
    }
    assert_eq!(add(&mut hour, 0, 60, 90.0), StateKind::Busy);
    // A reading that came a little late is no gap.
    assert_eq!(add(&mut hour, 10, 60, 90.0), StateKind::Busy);
    assert_eq!(add(&mut hour, 90, 2, 2.0), StateKind::Bursts);
    assert_eq!(add(&mut hour, 0, 58, 90.0), StateKind::Bursts);
    for _ in 0..3 {
        assert_eq!(add(&mut hour, 0, 60, 90.0), StateKind::Bursts);
    }
    assert_eq!(add(&mut hour, 0, 60, 90.0), StateKind::Busy);
}

/// A quiet machine is free only since the last gap, from its first seconds on,
/// and nothing from before the gap says how it is now.
#[test]
fn a_free_machine_answers_only_for_the_time_since_a_gap() {
    let free = |reason: &str| (StateKind::Free, reason.to_owned());
    let mut hour = Hour::default();
    hour.add(&cpu(1, 60.0), MINUTE);
    let mut woke = cpu(54, 85.0);
    hour.add(&woke, Duration::from_secs(2));
    assert_eq!(hour.state(&woke), None, "a spike as it wakes");
    woke.cpu_percent = Some(2.0);
    woke.sampled_at += 20_000;
    hour.add(&woke, Duration::from_secs(20));
    assert_eq!(
        judge(&hour, &woke),
        free("Little CPU use in the last minute")
    );

    let mut hour = Hour::default();
    hour.add(&cpu(1, 60.0), MINUTE);
    for (at, percent, reason) in [
        (55, 2.0, "Little CPU use in the last minute"),
        (56, 30.0, "At most 30% CPU in the last 2 minutes"),
        (57, 2.0, "At most 30% CPU in the last 3 minutes"),
    ] {
        hour.add(&cpu(at, percent), MINUTE);
        assert_eq!(judge(&hour, &cpu(at, percent)), free(reason));
    }
}

/// A total without one GPU's memory would show less than is in use. A GPU
/// that shares the machine's memory has none of its own to add.
#[test]
fn gpu_memory_is_a_total_only_when_every_gpu_reports_its_own() {
    let gpu = |used, total| Gpu {
        memory_used: used,
        memory_total: total,
        ..Gpu::default()
    };
    let shared = gpu(None, None);
    for (gpus, total) in [
        (vec![gpu(Some(0), Some(9)), gpu(None, Some(9))], None),
        (vec![gpu(None, Some(9)), gpu(Some(4), Some(9))], None),
        (vec![gpu(Some(3), Some(9)), gpu(Some(4), Some(9))], Some(7)),
        (vec![gpu(Some(3), Some(9)), shared.clone()], Some(3)),
        (vec![shared], None),
        (vec![], None),
    ] {
        let mut hour = Hour::default();
        let mut reading = cpu(1, 1.0);
        reading.gpus = Some(gpus);
        hour.add(&reading, MINUTE);
        assert_eq!(hour.minutes()[0].gpu_memory_used, total, "{reading:?}");
    }
}
