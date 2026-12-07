#[cfg(all(unix, not(target_os = "macos")))]
use super::*;
#[cfg(all(unix, not(target_os = "macos")))]
use std::ffi::OsStr;

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn local_browser_launch_uses_one_literal_argument_without_a_shell() {
    let url = "https://example.test/authorize?state=a&next=b";
    let command = browser_command(url);
    assert_eq!(command.get_program(), OsStr::new("xdg-open"));
    assert_eq!(command.get_args().collect::<Vec<_>>(), [OsStr::new(url)]);
}
