//! Loopback port selection.

use std::io;
use std::net::TcpListener;

/// Ask the kernel for an unused loopback port and release it immediately.
///
/// There is an unavoidable race between release and WebUI bind. The desktop
/// startup path retries with a new port if Core cannot bind; we do not add a
/// Core-side bootstrap protocol just to close that window.
pub fn reserve_loopback_port() -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_ports_are_usable_values() {
        for _ in 0..8 {
            let port = reserve_loopback_port().unwrap();
            assert_ne!(port, 0);
        }
    }
}
