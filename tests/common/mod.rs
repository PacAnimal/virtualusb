//! A device that reports everything that happens to it, for both protocols to try.

#![allow(dead_code, reason = "each test uses its own part")]

use std::net::SocketAddr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use virtualusb::{Control, Device, Function, Handle, Host, Layout, Received, Server};

pub const HID_REPORT: [u8; 3] = [0x06, 0x00, 0xff];

pub const IN: u8 = 0x81;
pub const OUT: u8 = 0x01;
pub const SOUND_IN: u8 = 0x82;
pub const SOUND_OUT: u8 = 0x02;

pub enum Event {
    Attached(Host),
    Detached,
    Configured(bool),
    Alternate(u8, u8),
    Cleared(u8),
    /// Request 4, to be answered by the test.
    Control(Control),
    Received(Received),
    Dropped,
}

pub struct Gadget {
    events: mpsc::Sender<Event>,
}

impl Gadget {
    fn tell(&self, event: Event) {
        // the test may be over
        let _ = self.events.send(event);
    }
}

impl Function for Gadget {
    fn describe(&mut self, usb: &mut Layout) {
        assert_eq!(usb.interface(3, 0, 0), 0);
        usb.on_request(0x22, &HID_REPORT);
        assert_eq!(usb.interrupt_in(64, Duration::from_millis(4)), IN);
        assert_eq!(usb.interrupt_out(64, Duration::from_millis(4)), OUT);
        assert_eq!(usb.interface(0xff, 0, 0), 1);
        assert_eq!(usb.alternate(), 1);
        assert_eq!(usb.isochronous_in(8), SOUND_IN);
        assert_eq!(usb.isochronous_out(8), SOUND_OUT);
    }

    fn attached(&mut self, host: Host) {
        self.tell(Event::Attached(host));
    }

    fn detached(&mut self) {
        self.tell(Event::Detached);
    }

    fn configured(&mut self, active: bool) {
        self.tell(Event::Configured(active));
    }

    fn alternate(&mut self, interface: u8, setting: u8) {
        self.tell(Event::Alternate(interface, setting));
    }

    fn halt_cleared(&mut self, endpoint: u8) {
        self.tell(Event::Cleared(endpoint));
    }

    fn control(&mut self, request: Control) {
        match request.setup().request {
            1 => request.reply([7, 8, 9]),
            2 if request.data() == [1, 2] => request.accept(),
            4 => self.tell(Event::Control(request)),
            5 => panic!("a broken device, as part of the test"),
            // dropped, and so refused
            _ => {}
        }
    }

    fn received(&mut self, transfer: Received) {
        self.tell(Event::Received(transfer));
    }
}

impl Drop for Gadget {
    fn drop(&mut self) {
        self.tell(Event::Dropped);
    }
}

pub fn gadget() -> (Device, mpsc::Receiver<Event>) {
    let (events, received) = mpsc::channel();
    (Device::new(0x1209, 0x0002, ["Maker", "Gadget", "SERIAL001"]).function(Gadget { events }), received)
}

pub fn start(server: Server) -> (SocketAddr, mpsc::Receiver<Event>, Handle) {
    let (device, events) = gadget();
    let server = server.plug(device).unwrap();
    let (at, handle) = (server.local_addr().unwrap(), server.handle());
    thread::spawn(|| server.run());
    (at, events, handle)
}

pub fn next(events: &mpsc::Receiver<Event>) -> Event {
    events.recv_timeout(Duration::from_secs(10)).unwrap()
}

pub fn host(events: &mpsc::Receiver<Event>) -> Host {
    match next(events) {
        Event::Attached(host) => host,
        _ => panic!("not attached"),
    }
}

/// The next data for the device, not accepted yet.
pub fn received(events: &mpsc::Receiver<Event>) -> Received {
    loop {
        if let Event::Received(transfer) = next(events) {
            return transfer;
        }
    }
}
