#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::observe_listeners;
#[cfg(target_os = "linux")]
pub use linux::parse_proc_net_tcp_line;
#[cfg(target_os = "macos")]
mod macos;

use crate::error::Result;

/// Local TCP port from `insi_lport`.
///
/// The kernel stores this `int` in network byte order in the low 16 bits.
/// `lsof` converts it with `ntohs` before printing the port.
pub fn tcp_listen_port_from_insi_lport(insi_lport: i32) -> Option<u16> {
    let port = u16::from_be(insi_lport as u16);
    if port == 0 {
        None
    } else {
        Some(port)
    }
}

/// Drop repeated `(port, pid)` rows (IPv4 and IPv6 listeners of one socket).
pub fn dedup_pairs(mut pairs: Vec<(u16, u32)>) -> Vec<(u16, u32)> {
    pairs.sort_unstable();
    pairs.dedup();
    pairs
}

/// `Ok(empty)` is not a usable native result. Callers must fall back to `lsof`
/// instead of treating "no listeners" as proven.
pub fn native_list_usable<T>(items: &[T]) -> bool {
    !items.is_empty()
}

/// A `proc_listpids` / `proc_pidinfo` byte count fits only when it is strictly
/// smaller than the buffer. A full buffer may be a truncated copy.
pub fn kernel_buffer_fits(returned_bytes: i32, buffer_bytes: i32) -> bool {
    returned_bytes > 0 && buffer_bytes > 0 && returned_bytes < buffer_bytes
}

/// Next buffer size when [`kernel_buffer_fits`] is false. `None` when doubling
/// would not grow the buffer or would pass 64 MiB.
pub fn next_kernel_buffer_bytes(returned_bytes: i32, buffer_bytes: i32) -> Option<i32> {
    if kernel_buffer_fits(returned_bytes, buffer_bytes) {
        return None;
    }
    let base = returned_bytes.max(buffer_bytes);
    let next = base.saturating_mul(2);
    const MAX_BUFFER: i32 = 64 * 1024 * 1024;
    if next <= buffer_bytes || next > MAX_BUFFER {
        None
    } else {
        Some(next)
    }
}

/// Native LISTEN port discovery. Returns `None` when unavailable on this platform.
pub fn try_listening_ports() -> Option<Result<Vec<(u16, u32)>>> {
    #[cfg(target_os = "linux")]
    {
        Some(linux::listening_ports())
    }
    #[cfg(target_os = "macos")]
    {
        Some(macos::listening_ports())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

pub fn try_pids_for_port(port: u16) -> Option<Result<Vec<u32>>> {
    #[cfg(target_os = "linux")]
    {
        Some(linux::pids_for_port(port))
    }
    #[cfg(target_os = "macos")]
    {
        Some(macos::pids_for_port(port))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = port;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_native_list_is_not_usable() {
        let empty: [(u16, u32); 0] = [];
        assert!(!native_list_usable(&empty));
        assert!(native_list_usable(&[(80_u16, 1_u32)]));
    }

    #[test]
    fn dedup_pairs_drops_duplicate_listeners() {
        let pairs = dedup_pairs(vec![(80, 1), (443, 2), (80, 1), (80, 3)]);
        assert_eq!(pairs, vec![(80, 1), (80, 3), (443, 2)]);
    }

    #[test]
    fn insi_lport_is_converted_from_network_order() {
        assert_eq!(tcp_listen_port_from_insi_lport(0x5000), Some(80));
        assert_eq!(tcp_listen_port_from_insi_lport(0x901F), Some(8080));
        assert_eq!(tcp_listen_port_from_insi_lport(0), None);
    }

    #[test]
    fn kernel_buffer_grows_until_the_result_fits() {
        let needed = 12_000;
        let mut buffer = 4096;
        let mut steps = 0;
        loop {
            let returned = needed.min(buffer);
            if kernel_buffer_fits(returned, buffer) {
                break;
            }
            buffer = next_kernel_buffer_bytes(returned, buffer).expect("buffer should grow");
            steps += 1;
            assert!(steps < 8, "buffer growth did not converge");
        }
        assert!(buffer > needed);
        assert!(kernel_buffer_fits(needed, buffer));
        assert_eq!(next_kernel_buffer_bytes(needed, buffer), None);
    }
}
