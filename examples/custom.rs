//! A device no driver knows: a board with eight relays, written from scratch. Programs use it through libusb.
//!
//! Vendor request 1 sets the relays, which takes them a moment, and request 2 reads them back. Every change is also
//! reported on the interrupt endpoint.

mod common;

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use virtualusb::{Control, Device, Function, Host, Layout};

const SET: u8 = 1;
const GET: u8 = 2;

const VENDOR_OUT: u8 = 0x41;
const VENDOR_IN: u8 = 0xc1;

#[derive(Default)]
struct Relays {
    state: Arc<Mutex<u8>>,
    changes: u8,
    host: Option<Host>,
}

impl Function for Relays {
    fn describe(&mut self, usb: &mut Layout) {
        usb.interface(0xff, 0, 0);
        self.changes = usb.interrupt_in(1, Duration::from_millis(10));
    }

    fn attached(&mut self, host: Host) {
        self.host = Some(host);
    }

    fn control(&mut self, request: Control) {
        let setup = request.setup();
        match (setup.request_type, setup.request) {
            (VENDOR_OUT, SET) => {
                let (state, host, changes) = (self.state.clone(), self.host.clone(), self.changes);
                // the computer waits for the answer, but the device does not
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(20));
                    let new = setup.value as u8;
                    if let Ok(mut state) = state.lock() {
                        *state = new;
                    }
                    println!("{new:08b}");
                    request.accept();
                    if let Some(host) = host {
                        host.send(changes, [new]);
                    }
                });
            }
            (VENDOR_IN, GET) => request.reply([self.state.lock().map_or(0, |state| *state)]),
            _ => request.stall(),
        }
    }
}

fn main() -> std::io::Result<()> {
    common::serve(Device::new(0x1209, 0x0001, ["virtualusb", "Relay board", "RELAY1"]).function(Relays::default()))
}
