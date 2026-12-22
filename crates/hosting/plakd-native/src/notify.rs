//! Minimal systemd `sd_notify` readiness/shutdown notification over a Unix
//! datagram socket on Linux; clean no-op on macOS and when `NOTIFY_SOCKET` is
//! unset.

use std::os::unix::net::UnixDatagram;
use std::path::Path;

/// Signals service readiness (`READY=1`) to systemd if `NOTIFY_SOCKET` is set.
pub fn notify_ready() -> bool {
    notify("READY=1")
}

/// Signals orderly shutdown (`STOPPING=1`) to systemd if `NOTIFY_SOCKET` is set.
pub fn notify_stopping() -> bool {
    notify("STOPPING=1")
}

/// Sends a raw `sd_notify` state payload to `NOTIFY_SOCKET` on Linux.
/// Returns `false` on non-Linux targets or when `NOTIFY_SOCKET` is unset/unusable.
#[cfg(target_os = "linux")]
pub fn notify(state: &str) -> bool {
    let Some(raw) = std::env::var_os("NOTIFY_SOCKET") else {
        return false;
    };
    let bytes = raw.as_encoded_bytes();
    if bytes.len() < 2 || state.is_empty() {
        return false;
    }
    if bytes[0] == b'@' {
        use std::os::linux::net::SocketAddrExt as _;
        let Ok(addr) = std::os::unix::net::SocketAddr::from_abstract_name(&bytes[1..]) else {
            return false;
        };
        let Ok(socket) = UnixDatagram::unbound() else {
            return false;
        };
        return socket.send_to_addr(state.as_bytes(), &addr).is_ok();
    }
    if bytes[0] != b'/' {
        return false;
    }
    notify_socket_path(Path::new(&raw), state)
}

/// No-op on non-Linux targets.
#[cfg(not(target_os = "linux"))]
pub fn notify(_state: &str) -> bool {
    false
}

/// Sends `state` directly to a filesystem Unix datagram socket path.
pub fn notify_socket_path(socket_path: &Path, state: &str) -> bool {
    if !socket_path.is_absolute() || state.is_empty() {
        return false;
    }
    let Ok(socket) = UnixDatagram::unbound() else {
        return false;
    };
    socket.send_to(state.as_bytes(), socket_path).is_ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixDatagram;

    use super::*;

    #[test]
    fn sends_datagram_to_bound_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("notify.sock");
        let receiver = UnixDatagram::bind(&sock_path).unwrap();

        assert!(notify_socket_path(&sock_path, "READY=1"));
        let mut buf = [0_u8; 64];
        let n = receiver.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");

        assert!(notify_socket_path(&sock_path, "STOPPING=1"));
        let n = receiver.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"STOPPING=1");
    }

    #[test]
    fn rejects_relative_path_and_empty_state() {
        assert!(!notify_socket_path(Path::new("relative.sock"), "READY=1"));
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("missing.sock");
        assert!(!notify_socket_path(&sock_path, ""));
        assert!(!notify_socket_path(&sock_path, "READY=1"));
    }
}
