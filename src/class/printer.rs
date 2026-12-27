//! Printers.

use crate::{Control, Function, Layout, Received, Setup};

const GET_DEVICE_ID: u8 = 0;
const GET_PORT_STATUS: u8 = 1;
const SOFT_RESET: u8 = 2;

/// Selected, no error, paper loaded.
const READY: u8 = 0x18;

/// A printer that hands over whatever the computer's driver sends it.
pub struct Printer<F> {
    id: String,
    paper: F,
    interface: u8,
}

impl<F: FnMut(&[u8]) + Send + 'static> Printer<F> {
    /// `id` is an IEEE 1284 device id, by which the computer picks a driver, such as `MFG:Maker;MDL:Model;CMD:TEXT;CLS:PRINTER;`.
    /// The computer waits with the rest until `paper` returns.
    pub fn new(id: &str, paper: F) -> Self {
        Self { id: id.into(), paper, interface: 0 }
    }
}

impl<F: FnMut(&[u8]) + Send + 'static> Function for Printer<F> {
    fn describe(&mut self, usb: &mut Layout) {
        // bidirectional
        self.interface = usb.interface(7, 1, 2);
        usb.bulk_in();
        usb.bulk_out();
    }

    /// This one request has the interface in the wrong half of its index.
    fn claims(&self, setup: &Setup) -> bool {
        (setup.request_type, setup.request, setup.index) == (0xa1, GET_DEVICE_ID, u16::from(self.interface) << 8)
    }

    fn control(&mut self, request: Control) {
        let setup = request.setup();
        match (setup.request_type, setup.request) {
            (0xa1, GET_DEVICE_ID) => {
                // starts with its own length
                let length = (self.id.len() as u16 + 2).to_be_bytes();
                request.reply([&length, self.id.as_bytes()].concat());
            }
            (0xa1, GET_PORT_STATUS) => request.reply([READY]),
            (0x21 | 0x23, SOFT_RESET) => request.accept(),
            _ => request.stall(),
        }
    }

    fn received(&mut self, transfer: Received) {
        (self.paper)(transfer.data());
    }
}
