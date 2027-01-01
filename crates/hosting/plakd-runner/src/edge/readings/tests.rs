use plakd_wire_types::machines::{Detail, Gpu, PlakProcess, Process};
use plakous::runner::protocol::VersionTriple;

use super::*;

const PEER: &str = "home";

fn reading(process: Option<&str>) -> Taken {
    let process = process.map(|line| PlakProcess {
        line: line.into(),
        command: format!("{line} command"),
        ..PlakProcess::default()
    });
    (
        Readings {
            sampled_at: now_ms(),
            cpu_percent: Some(5.0),
            ..Readings::default()
        },
        Some((
            Detail {
                processes: Some(vec![Process {
                    pid: 7,
                    name: "cargo".into(),
                    plak: process,
                    ..Process::default()
                }]),
                ..Detail::default()
            },
            [(7, "another-home".to_owned())].into(),
        )),
    )
}

/// The cadence on a paused clock: one reading a minute, then one every two
/// seconds from the moment a host watches until it leaves.
#[tokio::test(start_paused = true)]
async fn readings_are_taken_every_two_seconds_only_while_a_host_watches() {
    let monitor = Monitor::new();
    let begun = Instant::now();
    let taken = std::cell::RefCell::new(Vec::new());
    let drive = monitor.drive(|watched, want_detail, _need_jobs| {
        taken
            .borrow_mut()
            .push((begun.elapsed().as_secs_f64().round(), watched));
        let (readings, detail) = reading(None);
        std::future::ready(Some(((readings, detail.filter(|_| want_detail)), None)))
    });
    let mut load = monitor.load();
    let mut loads = 0;
    let watch = async {
        tokio::time::sleep_until(begun + Duration::from_secs(200)).await;
        let (client, server) = tokio::io::duplex(1 << 20);
        let watching = async {
            let mut client = client;
            let mut received = 0;
            let mut first = None;
            while begun.elapsed() < Duration::from_secs(207) {
                let frame = crate::edge::read_first(&mut client).await.unwrap();
                let report: Report = frame::decode(&frame[4..]).unwrap();
                assert!(report.detail.processes.is_some());
                first.get_or_insert_with(|| begun.elapsed().as_secs());
                received += 1;
            }
            (first, received)
        };
        let (ended, received) = tokio::join!(monitor.serve(server, PEER), watching);
        ended.unwrap();
        assert_eq!(received, (Some(200), 5), "at once, then every two seconds");
        tokio::time::sleep_until(begun + Duration::from_secs(400)).await;
    };
    let count = async {
        loop {
            load.changed().await.unwrap();
            loads += usize::from(load.borrow_and_update().is_some());
        }
    };
    tokio::select! {
        () = drive => unreachable!(),
        () = count => unreachable!(),
        () = watch => {}
    }
    let live: Vec<f64> = [200.0, 202.0, 204.0, 206.0, 208.0].into();
    let slow = |at: &(f64, bool)| !at.1;
    let taken = taken.into_inner();
    assert_eq!(
        taken
            .iter()
            .filter(|at| !slow(at))
            .map(|at| at.0)
            .collect::<Vec<_>>(),
        live
    );
    assert_eq!(
        taken
            .iter()
            .filter(|at| slow(at))
            .map(|at| at.0)
            .collect::<Vec<_>>(),
        [1.0, 60.0, 120.0, 180.0, 210.0, 240.0, 300.0, 360.0]
    );
    // The relay hears once a minute whatever the hosts do.
    assert_eq!(loads, 7);
}

/// One uplink serves one home, but its daemon runs commands for others.
#[tokio::test(start_paused = true)]
async fn another_homes_command_is_reported_by_program_name_only() {
    let monitor = Monitor::new();
    for (home, sees) in [("another-home", true), (PEER, false)] {
        let (mut client, server) = tokio::io::duplex(1 << 20);
        let frame = async {
            let frame = crate::edge::read_first(&mut client).await.unwrap();
            drop(client);
            frame
        };
        let reported = async { tokio::join!(monitor.serve(server, home), frame).1 };
        let frame = tokio::select! {
            () = monitor.drive(|_, _, _| std::future::ready(Some((reading(Some("their-line")), None)))) => unreachable!(),
            frame = reported => frame,
        };
        let report: Report = frame::decode(&frame[4..]).unwrap();
        let process = &report.detail.processes.unwrap()[0];
        assert_eq!(process.name, "cargo");
        assert_eq!(process.plak.is_some(), sees, "{home}");
        assert_eq!(String::from_utf8_lossy(&frame).contains("their-line"), sees);
    }
}

/// A relay that only knows the load keeps its 512 byte limit, and one that
/// asks for readings gets them unless they outgrow the message.
#[test]
fn a_relay_gets_the_readings_only_in_the_message_that_carries_them() {
    let mut readings = reading(None).0;
    readings.load = Some([1.5, 1.0, 0.5]);
    readings.jobs = Some(3);
    let load = Load::new(&readings, Some(1));
    let brief: serde_json::Value = serde_json::from_str(&load.brief).unwrap();
    assert_eq!(
        brief,
        json!({"jobs": 1, "load1": 1.5, "mem_used": null, "mem_total": null})
    );
    let full: serde_json::Value = serde_json::from_str(&load.full).unwrap();
    assert_eq!(full["load1"], 1.5);
    assert_eq!(
        serde_json::from_value::<Readings>(full["readings"].clone()).unwrap(),
        readings
    );
    readings.gpus = Some(vec![
        Gpu {
            name: Some("x".repeat(100)),
            ..Gpu::default()
        };
        40
    ]);
    let load = Load::new(&readings, None);
    assert_eq!(load.full, load.brief);
}

/// A daemon that cannot say what it runs is not one that runs nothing.
#[tokio::test]
async fn a_failed_look_up_leaves_the_owners_of_processes_unknown() {
    // A socket's path has to be short, which macOS's own folder is not.
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let machine = Machine {
        home: home.path().to_owned(),
        version: VersionTriple::current("test", "test"),
        host_instance: "test".into(),
    };
    let reported = async || {
        let monitor = Monitor::new();
        let (mut client, server) = tokio::io::duplex(1 << 20);
        let read = async {
            let frame = crate::edge::read_first(&mut client).await.unwrap();
            frame::decode::<serde_json::Value>(&frame[4..]).unwrap()
        };
        tokio::select! {
            () = monitor.run(&machine) => unreachable!(),
            _ = monitor.serve(server, PEER) => unreachable!(),
            report = read => report,
        }
    };
    assert_eq!(
        reported().await["readings"]["jobs"],
        0,
        "no daemon runs none"
    );

    let run = machine.runner_home().run_directory();
    std::fs::create_dir_all(&run).unwrap();
    let daemon = tokio::net::UnixListener::bind(run.join("s.sock")).unwrap();
    let hang_up = async {
        loop {
            drop(daemon.accept().await.unwrap());
        }
    };
    let report = tokio::select! {
        () = hang_up => unreachable!(),
        report = reported() => report,
    };
    assert_eq!(report["readings"]["jobs"], json!(null));
    let processes = report["detail"]["processes"].as_array().unwrap();
    assert_ne!(processes.len(), 0);
    assert!(processes.iter().all(|process| process["plak"].is_null()));
}

#[test]
fn short_history_enforces_ten_minute_window_clock_reset_and_unknown_rates() {
    use plakd_wire_types::machines::Network;

    let mut short = ShortHistory::default();
    let sample = |at: u64, rx: Option<u64>, tx: Option<u64>| {
        (
            Readings {
                sampled_at: at,
                cpu_percent: Some(12.0),
                ..Readings::default()
            },
            Detail {
                networks: Some(vec![Network {
                    name: "eth0".into(),
                    receive_rate: rx,
                    send_rate: tx,
                }]),
                ..Detail::default()
            },
        )
    };

    // Unknown rates remain None rather than turning into measured zero.
    let (r0, d0) = sample(10_000, None, None);
    short.add(&r0, Some(&d0));
    assert_eq!(short.points().len(), 1);
    assert_eq!(short.points()[0].net_receive_rate, None);
    assert_eq!(short.points()[0].net_send_rate, None);

    // Points older than 10 minutes are evicted even when fewer than 60 samples arrived.
    let (r1, d1) = sample(700_000, Some(500), Some(250));
    short.add(&r1, Some(&d1));
    assert_eq!(short.points().len(), 1);
    assert_eq!(short.points()[0].at, 700_000);
    assert_eq!(short.points()[0].net_receive_rate, Some(500));
    assert_eq!(short.points()[0].net_send_rate, Some(250));

    // Backward clock jump resets history rather than wedging updates.
    let (r2, d2) = sample(50_000, Some(10), None);
    short.add(&r2, Some(&d2));
    assert_eq!(short.points().len(), 1);
    assert_eq!(short.points()[0].at, 50_000);
    assert_eq!(short.points()[0].net_receive_rate, Some(10));
    assert_eq!(short.points()[0].net_send_rate, None);
}

#[test]
fn direct_detail_strips_synthetic_plak_outlines_resorts_and_omits_processes_when_disabled() {
    let sample = Sample {
        report: Report {
            readings: Readings {
                sampled_at: 100_000,
                cpu_percent: Some(50.0),
                ..Readings::default()
            },
            detail: Detail {
                processes: Some(vec![
                    // Plak-owned idle process listed FIRST in host sample.
                    Process {
                        pid: 10,
                        name: "sh".into(),
                        cpu_percent: Some(0.1),
                        memory: Some(1024),
                        plak: Some(PlakProcess {
                            line: "secret-line-id".into(),
                            command: "secret-command-outline".into(),
                            ..PlakProcess::default()
                        }),
                        ..Process::default()
                    },
                    // Non-Plak busier process listed second in host sample.
                    Process {
                        pid: 20,
                        name: "rustc".into(),
                        cpu_percent: Some(85.0),
                        memory: Some(900_000),
                        plak: None,
                        ..Process::default()
                    },
                ]),
                ..Detail::default()
            },
        },
        hosts: [(10, "home-a".to_owned())].into(),
    };

    let with_procs = sample.for_direct("r-test", true);
    let raw = serde_json::to_string(&with_procs).unwrap();
    assert!(
        !raw.contains("secret-line-id"),
        "raw JSON leaked line: {raw}"
    );
    assert!(
        !raw.contains("secret-command-outline"),
        "raw JSON leaked command: {raw}"
    );
    let procs = with_procs.detail.unwrap().processes.unwrap();
    assert_eq!(procs.len(), 2);
    // Re-sorted purely by CPU/memory so Plak affiliation is not revealed by ordering.
    assert_eq!(procs[0].pid, 20);
    assert_eq!(procs[1].pid, 10);
    assert!(procs.iter().all(|p| p.plak.is_none()));

    let without_procs = sample.for_direct("r-test", false);
    let raw_without = serde_json::to_string(&without_procs).unwrap();
    assert!(
        !raw_without.contains("\"processes\""),
        "raw JSON must omit processes field when disabled: {raw_without}"
    );
}

#[tokio::test(start_paused = true)]
async fn direct_summary_watcher_preserves_host_minute_report_job_counts() {
    let monitor = Monitor::new();
    let mut load = monitor.load();
    let drive = monitor.drive(|_watched, want_detail, need_jobs| {
        assert!(!want_detail, "summary watcher must not request detail");
        let (mut readings, _) = reading(None);
        let jobs = need_jobs.then_some(2);
        readings.jobs = jobs;
        std::future::ready(Some(((readings, None), jobs)))
    });
    let (_stop_tx, stop_rx) = watch::channel(false);
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let watch_summary = async {
        client.write_all(&[DIRECT_MODE_SUMMARY]).await.unwrap();
        // Wait past the first minute boundary while subscribed only in summary mode.
        tokio::time::sleep(Duration::from_secs(70)).await;
    };
    let mut observed_jobs = Vec::new();
    let collect_loads = async {
        while observed_jobs.len() < 2 {
            load.changed().await.unwrap();
            if let Some(l) = load.borrow_and_update().clone() {
                let v: serde_json::Value = serde_json::from_str(&l.brief).unwrap();
                observed_jobs.push(v["jobs"].as_u64());
            }
        }
    };
    tokio::select! {
        () = drive => unreachable!(),
        _ = monitor.serve_direct(server, "r-1", true, stop_rx) => unreachable!(),
        () = watch_summary => {}
        () = collect_loads => {}
    }
    assert!(
        observed_jobs.len() >= 2 && observed_jobs.iter().all(|j| *j == Some(2)),
        "expected preserved job count 2 on minute reports, got {observed_jobs:?}"
    );
}
