use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::descriptors::Device;
use crate::port::Port;
use crate::usbip::UsbIp;
use crate::virtualhere::VirtualHere;

const FIRST_ADDRESS: u32 = 11;

/// Computers that may be connected at a time. Some systems allow a process no more than 256 of anything.
const MAX_CONNECTIONS: usize = 64;

/// Offers devices to computers. Whoever can connect can use the devices, so listen on localhost unless that is what
/// you want.
pub struct Server {
    listener: TcpListener,
    hub: Arc<Hub>,
}

impl Server {
    /// For the VirtualHere client. `name` is how the client lists the server. The client only uses devices from port 7575.
    pub fn bind(name: &str, at: impl ToSocketAddrs) -> io::Result<Self> {
        Self::new(at, Box::new(VirtualHere::new(name)))
    }

    /// For USB/IP, which Linux has built in. Its port is 3240.
    pub fn bind_usbip(at: impl ToSocketAddrs) -> io::Result<Self> {
        Self::new(at, Box::new(UsbIp))
    }

    fn new(at: impl ToSocketAddrs, protocol: Box<dyn Protocol>) -> io::Result<Self> {
        let listener = TcpListener::bind(at)?;
        let hub = Hub {
            protocol,
            ports: Mutex::default(),
            next_address: AtomicU32::new(FIRST_ADDRESS),
            connections: Mutex::default(),
            threads: Mutex::default(),
            stopped: AtomicBool::new(false),
            address: listener.local_addr()?,
        };
        Ok(Self { listener, hub: Arc::new(hub) })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Adds a device. Fails when its descriptors make no sense or have no room for everything.
    pub fn plug(self, device: Device) -> io::Result<Self> {
        self.handle().plug(device)?;
        Ok(self)
    }

    /// For changing things while the server runs.
    pub fn handle(&self) -> Handle {
        Handle { hub: self.hub.clone() }
    }

    /// Serves until [`Handle::stop`] is called. Fails only when the system says that this is no listener: other trouble, such as
    /// too many open files, is waited out. By the end all devices have been unplugged, and their
    /// functions told and dropped. One that never returns from a call keeps this from returning too.
    pub fn run(self) -> io::Result<()> {
        let mut next = 1;
        let result = thread::scope(|scope| {
            let result = loop {
                let accepted = self.listener.accept();
                if self.hub.stopped.load(Ordering::Acquire) {
                    break Ok(());
                }
                match accepted {
                    Ok((stream, _)) => {
                        let (hub, id) = (&self.hub, next);
                        next += 1;
                        // without a thread to spare, the connection is dropped
                        let _ = thread::Builder::new().spawn_scoped(scope, move || {
                            // whatever goes wrong with one connection stays there
                            let _ = catch_unwind(AssertUnwindSafe(|| hub.serve(id, stream)));
                        });
                    }
                    // not listening
                    Err(e) if e.kind() == io::ErrorKind::InvalidInput => break Err(e),
                    // the caller hung up, or there are too many files open. The latter takes a while to get better
                    Err(_) => thread::sleep(Duration::from_millis(100)),
                }
            };
            self.hub.stop();
            result
        });
        self.hub.wait();
        result
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.hub.stop();
    }
}

/// Plugs devices into a [`Server`] and out again while it runs, from any thread.
#[derive(Clone)]
pub struct Handle {
    hub: Arc<Hub>,
}

impl Handle {
    /// Adds a device. Fails when its descriptors make no sense or have no room for everything, and once the server
    /// has stopped.
    pub fn plug(&self, device: Device) -> io::Result<Plug> {
        let port = self.hub.plug(device)?;
        Ok(Plug { address: port.address, hub: Arc::downgrade(&self.hub) })
    }

    /// Unplugs everything and ends [`Server::run`].
    pub fn stop(&self) {
        self.hub.stop();
        // wakes the listener
        let mut at = self.hub.address;
        match at {
            SocketAddr::V4(a) if a.ip().is_unspecified() => at.set_ip(Ipv4Addr::LOCALHOST.into()),
            SocketAddr::V6(a) if a.ip().is_unspecified() => at.set_ip(Ipv6Addr::LOCALHOST.into()),
            _ => {}
        }
        let _ = TcpStream::connect_timeout(&at, Duration::from_secs(1));
    }
}

/// A device that was plugged in. It stays plugged in when this is dropped.
#[derive(Clone)]
pub struct Plug {
    address: u32,
    hub: Weak<Hub>,
}

impl Plug {
    /// What the server calls the device: `11` is `name.11` to VirtualHere and `1-11` to USB/IP. Never used again for another.
    pub fn address(&self) -> u32 {
        self.address
    }

    /// Pulls the device out, whether or not it is in use. Returns false when it was out already. The functions are dropped
    /// when they return from what they are doing.
    pub fn unplug(&self) -> bool {
        self.hub.upgrade().is_some_and(|hub| hub.unplug(self.address))
    }

    /// Whether a computer is using the device.
    pub fn is_in_use(&self) -> bool {
        self.hub.upgrade().and_then(|hub| hub.port(self.address)).is_some_and(|port| port.owner().is_some())
    }
}

/// How to talk to a connection.
pub(crate) trait Protocol: Send + Sync {
    /// Talks until the connection ends. The hub cleans up after it.
    fn serve(&self, hub: &Hub, id: u64, stream: &TcpStream);

    /// A device was added, taken into use or let go of.
    fn changed(&self, port: &Port) {
        let _ = port;
    }

    /// A device is gone. `owner` was using it.
    fn removed(&self, hub: &Hub, port: &Port, owner: Option<u64>);
}

pub(crate) struct Hub {
    protocol: Box<dyn Protocol>,
    ports: Mutex<Vec<Arc<Port>>>,
    next_address: AtomicU32,
    connections: Mutex<Vec<(u64, Arc<TcpStream>)>>,
    /// Of devices, also those that were unplugged and may not be done yet.
    threads: Mutex<Vec<JoinHandle<()>>>,
    stopped: AtomicBool,
    address: SocketAddr,
}

impl Hub {
    pub fn ports(&self) -> Vec<Arc<Port>> {
        lock(&self.ports).clone()
    }

    pub fn port(&self, address: u32) -> Option<Arc<Port>> {
        lock(&self.ports).iter().find(|port| port.address == address).cloned()
    }

    fn plug(self: &Arc<Self>, device: Device) -> io::Result<Arc<Port>> {
        let (descriptors, slots) = device.build()?;
        let address = self.next_address.fetch_add(1, Ordering::Relaxed);
        let mut ports = lock(&self.ports);
        if self.stopped.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "the server has stopped"));
        }
        let hub = Arc::downgrade(self);
        let (port, started) = Port::start(address, descriptors, slots, move || {
            if let Some(hub) = hub.upgrade() {
                hub.unplug(address);
            }
        })?;
        let mut threads = lock(&self.threads);
        threads.retain(|thread| !thread.is_finished());
        threads.extend(started);
        drop(threads);
        ports.push(port.clone());
        drop(ports);
        self.protocol.changed(&port);
        Ok(port)
    }

    fn unplug(&self, address: u32) -> bool {
        let port = {
            let mut ports = lock(&self.ports);
            let Some(at) = ports.iter().position(|port| port.address == address) else { return false };
            ports.remove(at)
        };
        let owner = port.unplug();
        self.protocol.removed(self, &port, owner);
        true
    }

    fn stop(&self) {
        // in the order that plug and serve look at them, so that nothing slips through
        let ports = {
            let mut ports = lock(&self.ports);
            self.stopped.store(true, Ordering::Release);
            std::mem::take(&mut *ports)
        };
        for port in ports {
            port.unplug();
        }
        for (_, stream) in lock(&self.connections).drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Waits for the devices to be done, after [`Hub::stop`].
    fn wait(&self) {
        let threads = std::mem::take(&mut *lock(&self.threads));
        for thread in threads {
            let _ = thread.join();
        }
    }

    fn serve(&self, id: u64, stream: TcpStream) {
        let stream = Arc::new(stream);
        {
            let mut connections = lock(&self.connections);
            if self.stopped.load(Ordering::Acquire) || connections.len() >= MAX_CONNECTIONS {
                return;
            }
            connections.push((id, stream.clone()));
        }
        let _connected = Connected { hub: self, id, stream: &stream };
        self.protocol.serve(self, id, &stream);
    }

    pub fn disconnect(&self, id: u64) {
        if let Some((_, stream)) = lock(&self.connections).iter().find(|(other, _)| *other == id) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// Cleans up after a connection, however it ends.
struct Connected<'a> {
    hub: &'a Hub,
    id: u64,
    stream: &'a TcpStream,
}

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        lock(&self.hub.connections).retain(|(other, _)| *other != self.id);
        for port in self.hub.ports() {
            if port.detach(self.id) {
                self.hub.protocol.changed(&port);
            }
        }
    }
}

/// Nothing that runs with a lock held is left half done by a panic.
pub(crate) fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;
    use crate::{Function, Layout};

    /// Attaches the only device, and breaks.
    struct Broken;

    impl Protocol for Broken {
        fn serve(&self, hub: &Hub, id: u64, _stream: &TcpStream) {
            assert!(hub.ports()[0].attach(id), "in use");
            panic!("a broken connection, as part of the test");
        }

        fn removed(&self, _hub: &Hub, _port: &Port, _owner: Option<u64>) {}
    }

    struct Nothing;

    impl Function for Nothing {
        fn describe(&mut self, usb: &mut Layout) {
            usb.interface(0xff, 0, 0);
        }
    }

    #[test]
    fn a_connection_that_breaks_lets_go_of_its_device() {
        let server = Server::new("127.0.0.1:0", Box::new(Broken)).unwrap();
        let (at, handle) = (server.local_addr().unwrap(), server.handle());
        let plug = handle.plug(Device::new(0, 0, [""; 3]).function(Nothing)).unwrap();
        let running = thread::spawn(|| server.run());
        for _ in 0..2 {
            let mut stream = TcpStream::connect(at).unwrap();
            assert!(!matches!(stream.read(&mut [0]), Ok(1..)));
            while plug.is_in_use() {
                thread::sleep(Duration::from_millis(1));
            }
        }
        handle.stop();
        running.join().unwrap().unwrap();
    }
}
