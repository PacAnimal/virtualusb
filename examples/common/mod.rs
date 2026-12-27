use std::io;

use virtualusb::{Device, Server};

#[allow(dead_code, reason = "one example plugs in its own")]
/// Plugs the device in and serves it until it is stopped: to VirtualHere's client, or with `--usbip`, to Linux.
pub fn serve(device: Device) -> io::Result<()> {
    server()?.plug(device)?.run()
}

pub fn server() -> io::Result<Server> {
    if std::env::args().any(|arg| arg == "--usbip") {
        Server::bind_usbip("127.0.0.1:3240")
    } else {
        Server::bind("virtualusb", "127.0.0.1:7575")
    }
}

/// The first argument that is not an option.
#[allow(dead_code, reason = "not every example has one")]
pub fn argument() -> Option<String> {
    std::env::args().skip(1).find(|arg| !arg.starts_with("--"))
}
