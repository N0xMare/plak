use std::cell::Cell;
use std::os::unix::fs::PermissionsExt as _;

use super::*;

/// The row `nvidia-smi` printed on an RTX 5060 Ti, and one from a GPU that
/// gives only its name and memory.
#[test]
fn nvidia_rows_keep_decimals_and_report_missing_readings_as_none() {
    let gpus = parse(
        "NVIDIA GeForce RTX 5060 Ti, 0, 114, 16311, 29.46\n\
         NVIDIA T4, Rev A, [N/A], 0, 15360, [Not Supported]\n",
    );
    let mib = |count: u64| Some(count * 1024 * 1024);
    assert_eq!(
        gpus.unwrap(),
        [
            Gpu {
                name: Some("NVIDIA GeForce RTX 5060 Ti".into()),
                percent: Some(0.0),
                memory_used: mib(114),
                memory_total: mib(16_311),
                temperature_c: Some(29.5),
                core_count: None,
                unified_memory: Some(false),
            },
            Gpu {
                name: Some("NVIDIA T4, Rev A".into()),
                percent: None,
                memory_used: mib(0),
                memory_total: mib(15_360),
                temperature_c: None,
                core_count: None,
                unified_memory: Some(false),
            },
        ]
    );
}

#[test]
fn a_message_is_not_a_gpu_and_leaves_none_read() {
    for text in [
        "",
        "No devices were found\n",
        "NVIDIA-SMI has failed because it couldn't communicate with the NVIDIA driver.\n",
        "Error: failed to init, code 1, retry, see logs, help\n",
        "NVIDIA T4, 5, 0, 15360, 40\nUnable to determine the device handle for GPU1\n",
    ] {
        assert_eq!(parse(text), None, "{text:?}");
    }
}

#[test]
fn only_a_machine_without_the_gpus_keeps_the_kernels_list() {
    let gpu = |name: &str| Gpu {
        name: Some(name.into()),
        ..Gpu::default()
    };
    let kernel = || Some(vec![gpu("AMD Radeon"), gpu("NVIDIA Corporation")]);
    assert_eq!(Nvidia::Absent.join(kernel()), kernel());
    assert_eq!(Nvidia::Absent.join(Some(vec![])), Some(vec![]));
    assert_eq!(Nvidia::Unread.join(Some(vec![])), None, "not \"no GPU\"");
    assert_eq!(
        Nvidia::Read(vec![gpu("RTX")]).join(kernel()),
        Some(vec![gpu("AMD Radeon"), gpu("RTX")])
    );

    let devices = tempfile::tempdir().unwrap();
    for (slot, vendor, class) in [("0", "0x1022", "0x030000"), ("1", "0x10de", "0x040300")] {
        let device = devices.path().join(slot);
        std::fs::create_dir(&device).unwrap();
        std::fs::write(device.join("vendor"), format!("{vendor}\n")).unwrap();
        std::fs::write(device.join("class"), format!("{class}\n")).unwrap();
    }
    assert!(!has_card(devices.path()), "NVIDIA's sound device is no GPU");
    std::fs::write(devices.path().join("1/class"), "0x030200\n").unwrap();
    assert!(has_card(devices.path()));
}

fn program(directory: &Path, body: &str) -> PathBuf {
    let path = directory.join("nvidia-smi");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A program that hangs costs a reading its GPUs and nothing else. It ends
/// after its time, with whatever it started.
#[tokio::test]
async fn a_hanging_program_holds_up_no_reading_and_leaves_no_process() {
    let directory = tempfile::tempdir().unwrap();
    let child = directory.path().join("child");
    let hangs = program(
        directory.path(),
        &format!(
            "sleep 60 &\necho $! > {}.new\nmv {0}.new {0}\nwait",
            child.display()
        ),
    );
    let reader = Reader::new();
    let reads = async {
        let begun = Instant::now();
        let hurry = || tokio::time::sleep(Duration::from_millis(100));
        assert_eq!(reader.read(hurry()).await, Nvidia::Unread);
        assert!(begun.elapsed() < Duration::from_secs(2));
        // The answer comes once the program's time is up.
        assert_eq!(reader.read(std::future::pending()).await, Nvidia::Unread);
        assert!(begun.elapsed() > Duration::from_secs(4));
        let child = std::fs::read_to_string(&child).unwrap();
        let child = rustix::process::Pid::from_raw(child.trim().parse().unwrap());
        for _ in 0..100 {
            // The machine's init may take a moment to reap it.
            if rustix::process::test_kill_process(child.unwrap()).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the program's child still runs");
    };
    tokio::select! {
        () = reader.run(|| Ok(hangs.clone())) => unreachable!(),
        () = reads => {}
    }
}

/// A slow answer reaches a later reading, a fast one its own.
#[tokio::test]
async fn an_answer_in_time_counts_at_once_and_a_late_one_later() {
    let directory = tempfile::tempdir().unwrap();
    let slow = program(
        directory.path(),
        "sleep 0.5; echo 'NVIDIA T4, 5, 0, 15360, 40'",
    );
    let reader = Reader::new();
    let reads = async {
        let hurry = || tokio::time::sleep(Duration::from_millis(50));
        assert_eq!(reader.read(hurry()).await, Nvidia::Unread);
        let Nvidia::Read(gpus) = reader.read(std::future::pending()).await else {
            panic!("no GPUs");
        };
        assert_eq!(gpus[0].percent, Some(5.0));
        assert_eq!(reader.read(hurry()).await, Nvidia::Read(gpus));
    };
    tokio::select! {
        () = reader.run(|| Ok(slow.clone())) => unreachable!(),
        () = reads => {}
    }
}

#[tokio::test]
async fn a_program_that_fails_or_says_too_much_leaves_the_gpus_unread() {
    let directory = tempfile::tempdir().unwrap();
    for body in [
        "echo 'NVIDIA T4, 5, 0, 15360, 40'; exit 9",
        "while echo 'NVIDIA T4, 5, 0, 15360, 40'; do i=$((i+1)); [ $i -le 9000 ] || break; done",
    ] {
        let program = program(directory.path(), body);
        assert_eq!(query(&program).await, Nvidia::Unread, "{body}");
    }
    assert_eq!(query(&directory.path().join("none")).await, Nvidia::Unread);
}

#[tokio::test(start_paused = true)]
async fn a_machine_without_the_program_is_searched_for_it_once_a_minute() {
    let searched = Cell::new(0);
    let reader = Reader::new();
    let reads = async {
        for _ in 0..60 {
            let read = reader.read(std::future::pending()).await;
            assert_eq!(read, Nvidia::Absent);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    };
    let find = || {
        searched.set(searched.get() + 1);
        Err(Nvidia::Absent)
    };
    tokio::select! {
        () = reader.run(find) => unreachable!(),
        () = reads => {}
    }
    assert_eq!(searched.get(), 2, "in two minutes of readings");
}
