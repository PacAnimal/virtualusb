//! Serial ports (CDC ACM): `/dev/cu.usbmodem*` on a Mac, `/dev/ttyACM*` on Linux.

use std::time::Duration;

use super::CS_INTERFACE;
use crate::{Control, Function, Host, Layout, Received};

const SET_LINE_CODING: u8 = 0x20;
const GET_LINE_CODING: u8 = 0x21;
const SET_CONTROL_LINES: u8 = 0x22;
const SEND_BREAK: u8 = 0x23;

/// What is at the other end of the cable.
pub trait Port: Send + 'static {
    /// Plugged in. Keep `line` to write, from any thread.
    fn attached(&mut self, line: Line);

    /// The computer sent something. It waits with the rest until this returns.
    fn received(&mut self, data: &[u8]);

    /// A program chose the speed and format. Nothing depends on them, as there is no wire.
    fn settings(&mut self, settings: Settings) {
        let _ = settings;
    }

    /// The control lines changed. Most programs raise both when they open the port, and drop them when they close it.
    fn signals(&mut self, dtr: bool, rts: bool) {
        let _ = (dtr, rts);
    }

    fn detached(&mut self) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Settings {
    pub baud: u32,
    pub data_bits: u8,
    /// 0 is one, 1 is one and a half, 2 is two.
    pub stop_bits: u8,
    /// None, odd, even, mark, space, from 0.
    pub parity: u8,
}

impl Settings {
    fn parse(b: [u8; 7]) -> Self {
        Self { baud: u32::from_le_bytes([b[0], b[1], b[2], b[3]]), stop_bits: b[4], parity: b[5], data_bits: b[6] }
    }

    fn bytes(self) -> Vec<u8> {
        [&self.baud.to_le_bytes()[..], &[self.stop_bits, self.parity, self.data_bits]].concat()
    }
}

/// The way to the computer.
#[derive(Clone)]
pub struct Line {
    host: Host,
    endpoint: u8,
}

impl Line {
    /// Queues data until a program reads it. Returns false once the port is unplugged or reset.
    pub fn write(&self, data: &[u8]) -> bool {
        data.is_empty() || self.host.send(self.endpoint, data)
    }

    /// How many writes are still waiting to be read.
    pub fn queued(&self) -> usize {
        self.host.queued(self.endpoint)
    }
}

pub struct Serial<P> {
    port: P,
    settings: Settings,
    control: u8,
    data_in: u8,
}

impl<P: Port> Serial<P> {
    pub fn new(port: P) -> Self {
        Self { port, settings: Settings { baud: 115_200, data_bits: 8, stop_bits: 0, parity: 0 }, control: 0, data_in: 0 }
    }
}

impl<P: Port> Function for Serial<P> {
    fn describe(&mut self, usb: &mut Layout) {
        // abstract control model
        self.control = usb.interface(2, 2, 1);
        let data = self.control.wrapping_add(1);
        usb.descriptor(&[CS_INTERFACE, 0x00, 0x10, 0x01]); // cdc 1.10
        usb.descriptor(&[CS_INTERFACE, 0x01, 0x00, data]); // call management: none
        usb.descriptor(&[CS_INTERFACE, 0x02, 0x06]); // supports line coding and break
        usb.descriptor(&[CS_INTERFACE, 0x06, self.control, data]); // which interfaces belong together
        // for notifications, of which there are none
        usb.interrupt_in(8, Duration::from_millis(255));
        usb.interface(10, 0, 0);
        usb.bulk_out();
        self.data_in = usb.bulk_in();
    }

    fn attached(&mut self, host: Host) {
        self.port.attached(Line { host, endpoint: self.data_in });
    }

    fn detached(&mut self) {
        self.port.detached();
    }

    fn control(&mut self, request: Control) {
        let setup = request.setup();
        match (setup.request_type, setup.request) {
            (0x21, SET_LINE_CODING) => {
                let Ok(bytes) = request.data().try_into() else { return };
                self.settings = Settings::parse(bytes);
                self.port.settings(self.settings);
                request.accept();
            }
            (0xa1, GET_LINE_CODING) => request.reply(self.settings.bytes()),
            (0x21, SET_CONTROL_LINES) => {
                self.port.signals(setup.value & 1 != 0, setup.value & 2 != 0);
                request.accept();
            }
            (0x21, SEND_BREAK) => request.accept(),
            _ => request.stall(),
        }
    }

    fn received(&mut self, transfer: Received) {
        self.port.received(transfer.data());
    }
}
