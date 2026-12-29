use std::process::{Command, Stdio};

use super::*;

#[test]
fn only_a_working_cpu_sensor_is_the_machine_temperature() {
    for label in [
        "coretemp Package id 0",
        "k10temp Tctl",
        "PMU tdie3",
        "pACC MTR Temp Sensor1",
        "cpu_thermal temp1",
    ] {
        assert!(is_cpu_sensor(label), "{label}");
    }
    for label in ["nvme Composite", "amdgpu edge", "gas gauge battery"] {
        assert!(!is_cpu_sensor(label), "{label}");
    }
    assert_eq!(celsius(0.0), None);
    assert_eq!(celsius(-60.0), None);
    assert_eq!(celsius(f32::NAN), None);
    assert_eq!(celsius(61.27), Some(61.3));
}

#[test]
fn a_disk_without_counters_has_no_rate_and_an_idle_one_has_zero() {
    let mut usage = sysinfo::DiskUsage::default();
    assert_eq!(moved(&usage), None);
    usage.total_read_bytes = 4096;
    assert_eq!(moved(&usage), Some((0, 0)));
    usage.written_bytes = 7;
    assert_eq!(moved(&usage), Some((0, 7)));
}

/// This machine's own counters: what needs an earlier reading is missing
/// from the first one, and present in the next.
#[test]
fn a_reading_that_needs_a_comparison_is_missing_at_first() {
    let mut sensors = Sensors::new();
    let first = sensors.readings();
    let (detail, _) = sensors.detail(&[]);
    assert_eq!(first.cpu_percent, None);
    assert_eq!(detail.cpu_threads, None);
    let disks = detail.disks.unwrap();
    assert!(disks.iter().all(|disk| disk.read_rate.is_none()));
    let networks = detail.networks.unwrap();
    assert!(networks.iter().all(|network| network.send_rate.is_none()));
    let processes = detail.processes.unwrap();
    assert!(!processes.is_empty() && processes.len() <= PROCESS_LIMIT);
    assert!(
        processes
            .iter()
            .all(|process| process.cpu_percent.is_none())
    );

    std::thread::sleep(LEAST_GAP * 2);
    let second = sensors.readings();
    let (detail, _) = sensors.detail(&[]);
    let threads = second.system.threads.unwrap();
    assert!(second.cpu_percent.is_some());
    let macos = second.system.os.as_deref() == Some("macOS");
    assert_eq!(macos, cfg!(target_os = "macos"));
    assert_eq!(
        detail.cpu_threads.unwrap().len(),
        usize::try_from(threads).unwrap()
    );
    assert!(second.memory_used.unwrap() < second.memory_total.unwrap());
    assert!(second.load.is_some());
    assert_eq!(
        second.pressure.is_some(),
        Path::new("/proc/pressure/memory").exists(),
        "a kernel without pressure readings has none, not zero"
    );
    let networks = detail.networks.unwrap();
    assert!(networks.iter().all(|network| network.send_rate.is_some()));
    let processes = detail.processes.unwrap();
    assert!(
        processes
            .iter()
            .any(|process| process.cpu_percent.is_some())
    );
}

/// A shell that becomes another program is named by that one, also when it
/// was seen before.
#[test]
fn a_process_is_named_by_the_program_it_runs_now() {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "read go; exec sleep 60"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let held = [HeldProcess {
        host_id: "home".into(),
        line: "line".into(),
        pid: child.id(),
        command: "wait".into(),
        job: true,
    }];
    let mut sensors = Sensors::new();
    let mut name = || {
        let processes = sensors.detail(&held).0.processes.unwrap();
        let row = processes.into_iter().find(|row| row.plak.is_some());
        row.map(|row| row.name)
    };
    let before = name();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"go\n").unwrap();
    let mut after = None;
    for _ in 0..200 {
        after = name();
        if after.as_deref() == Some("sleep") {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(before.is_some_and(|name| name != "sleep"));
    assert_eq!(after.as_deref(), Some("sleep"));
}

/// Every program a command starts belongs to it, in its process group or
/// out of it; any other process is known by its name alone.
#[test]
fn a_process_belongs_to_the_command_that_started_it_and_others_show_only_a_name() {
    use std::os::unix::process::CommandExt as _;
    let secret = "--token=hunter2-9f3c";
    let start = |script: &str| {
        Command::new("/bin/sh")
            .args(["-c", script, "sh", secret])
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap()
    };
    // The second program's own parent ends, so only its group is left.
    let mut plak = start("sleep 60 & (sleep 61 &); wait");
    let mut other = start("sleep 62 & wait");
    let held = [HeldProcess {
        host_id: "home".into(),
        line: "line".into(),
        pid: plak.id(),
        command: "é".repeat(500),
        job: true,
    }];
    let mut sensors = Sensors::new();
    let mut found = None;
    for _ in 0..100 {
        let (detail, hosts) = sensors.detail(&held);
        let ours: Vec<Process> = detail
            .processes
            .clone()
            .unwrap()
            .into_iter()
            .filter(|process| process.plak.is_some())
            .collect();
        let started = ours.iter().filter(|process| process.name == "sleep");
        if started.count() == 2 && ours.len() == 3 {
            found = Some((detail, hosts, ours));
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The other program left this process's group and is still its child.
    let own = HeldProcess {
        pid: std::process::id(),
        ..held[0].clone()
    };
    let (_, children) = sensors.detail(&[own]);
    for child in [&mut plak, &mut other] {
        let group = rustix::process::Pid::from_child(child);
        rustix::process::kill_process_group(group, rustix::process::Signal::KILL).unwrap();
        child.wait().unwrap();
    }
    let (detail, hosts, ours) = found.expect("the shell and both programs it started");
    assert!(children.contains_key(&other.id()));
    assert_eq!(hosts.len(), 3);
    assert!(hosts.values().all(|host| host == "home"));
    let mut names: Vec<&str> = ours.iter().map(|process| process.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names[1..], ["sleep", "sleep"]);
    let command = &ours[0].plak.as_ref().unwrap().command;
    assert_eq!(command.chars().count(), COMMAND_CHARS);
    let text = serde_json::to_string(&detail).unwrap();
    assert!(!text.contains("hunter2"), "a process argument was reported");
}
