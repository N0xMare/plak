use super::*;

#[test]
fn linux_load_and_memory_in_use_exclude_available_memory() {
    let meminfo =
        "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    6000000 kB\n";
    assert_eq!(
        linux("2.50 1.10 0.90 3/812 4021\n", meminfo),
        (Some(2.5), Some(10_000_000 * 1024), Some(16_000_000 * 1024))
    );
    assert_eq!(linux("", ""), (None, None, None));
}

#[test]
fn macos_memory_in_use_counts_active_wired_and_compressed_pages() {
    let vm_stat = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
        Pages free:                               10000.\n\
        Pages active:                            100000.\n\
        Pages inactive:                           50000.\n\
        Pages wired down:                         20000.\n\
        Pages occupied by compressor:              5000.\n";
    assert_eq!(
        macos("{ 1.85 1.73 1.67 }\n17179869184\n", vm_stat),
        (Some(1.85), Some(125_000 * 16_384), Some(17_179_869_184))
    );
    assert_eq!(macos("", ""), (None, None, None));
}
