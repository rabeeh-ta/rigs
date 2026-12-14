//! Is this Mac on the internet? Asked only after a connection fails or drops,
//! to tell "your network is down" apart from "the server is down".

use std::net::{SocketAddr, TcpStream};
use std::process::Command;
use std::time::Duration;

/// False when the Mac has no network route, or none of a few well-known
/// public resolvers answer a TCP connect within ~2 s. Blocks; call it off the
/// main thread.
pub fn online() -> bool {
    if !has_default_route() {
        return false;
    }
    let probes = ["1.1.1.1:443", "8.8.8.8:443", "9.9.9.9:443"];
    let (tx, rx) = std::sync::mpsc::channel();
    for p in probes {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let ok = p.parse::<SocketAddr>().is_ok_and(|a| TcpStream::connect_timeout(&a, Duration::from_millis(2000)).is_ok());
            let _ = tx.send(ok);
        });
    }
    drop(tx);
    // The first success answers; all three failing means offline.
    rx.iter().any(|ok| ok)
}

/// `route get default` fails with "not in table" when Wi-Fi and Ethernet are
/// both down.
fn has_default_route() -> bool {
    Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(true)
}
