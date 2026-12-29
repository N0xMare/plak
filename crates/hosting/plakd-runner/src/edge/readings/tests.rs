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
    let drive = monitor.drive(|watched| {
        taken
            .borrow_mut()
            .push((begun.elapsed().as_secs_f64().round(), watched));
        let (readings, detail) = reading(None);
        std::future::ready(Some(((readings, detail.filter(|_| watched)), None)))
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
            () = monitor.drive(|_| std::future::ready(Some((reading(Some("their-line")), None)))) => unreachable!(),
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
