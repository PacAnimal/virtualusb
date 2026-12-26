use std::sync::Arc;

use crate::server::Port;

const DEVICE: u8 = 1;
const CONFIGURATION: u8 = 2;
const STRING: u8 = 3;
const ENGLISH: u16 = 0x0409;

/// A USB device. Calls arrive one at a time, in the order the computer made them, so none may block:
/// hand slow work to a thread and answer through [`Host::send`].
pub trait Device: Send {
    fn descriptors(&self) -> &Descriptors;

    /// The computer plugged the device in, or reset it. Keep `host` to send data from any thread.
    fn attached(&mut self, host: Host) {
        let _ = host;
    }

    /// The computer let go of the device.
    fn detached(&mut self) {}

    /// A request on endpoint 0 that the descriptors do not answer. `data` is what the computer sent along.
    /// Return the reply, empty when there is none.
    fn control(&mut self, setup: Setup, data: &[u8]) -> Result<Vec<u8>, Stall> {
        let _ = (setup, data);
        Err(Stall)
    }

    /// The computer wrote to an OUT endpoint.
    fn received(&mut self, endpoint: u8, data: &[u8]) {
        let _ = (endpoint, data);
    }
}

/// Refuses a control request, as real devices do for anything they do not support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stall;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Low = 0,
    Full = 1,
    High = 2,
}

/// The eight bytes that open every control request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }

    pub(crate) fn parse(b: &[u8; 8]) -> Self {
        let word = |at| u16::from_le_bytes([b[at], b[at + 1]]);
        Self { request_type: b[0], request: b[1], value: word(2), index: word(4), length: word(6) }
    }
}

/// Everything a device says about itself.
#[derive(Clone, Debug)]
pub struct Descriptors {
    pub speed: Speed,
    /// The device descriptor, 18 bytes.
    pub device: Vec<u8>,
    /// The configuration descriptor, followed by its interfaces and endpoints.
    pub configuration: Vec<u8>,
    /// Numbered from 1, as the other descriptors refer to them.
    pub strings: Vec<String>,
    /// Class descriptors such as HID reports: the request's `value` (type << 8 | index), its `index` (interface), the bytes.
    pub class: Vec<(u16, u16, Vec<u8>)>,
}

impl Descriptors {
    /// A full-speed device whose class is given per interface. `interfaces` holds the interface and endpoint
    /// descriptors, one after the other. Strings 1 to 3 are the manufacturer, product and serial number.
    pub fn new(vendor: u16, product: u16, names: [&str; 3], interfaces: &[u8]) -> Self {
        let [v, p] = [vendor.to_le_bytes(), product.to_le_bytes()];
        let total = (9 + interfaces.len() as u16).to_le_bytes();
        let count = descriptors(interfaces).filter(|d| d[1] == 4 && d.get(3) == Some(&0)).count() as u8;
        let mut configuration = vec![9, CONFIGURATION, total[0], total[1], count, 1, 0, 0x80, 50];
        configuration.extend_from_slice(interfaces);
        Self {
            speed: Speed::Full,
            device: vec![18, DEVICE, 0x00, 0x02, 0, 0, 0, 64, v[0], v[1], p[0], p[1], 0x00, 0x01, 1, 2, 3, 1],
            configuration,
            strings: names.map(String::from).to_vec(),
            class: Vec::new(),
        }
    }

    pub(crate) fn string(&self, index: u8) -> &str {
        index.checked_sub(1).and_then(|i| self.strings.get(i as usize)).map_or("", String::as_str)
    }

    /// Class, subclass and protocol of the first interface.
    pub(crate) fn interface_class(&self) -> [u8; 3] {
        descriptors(&self.configuration).find(|d| d[1] == 4 && d.len() >= 9).map_or([0; 3], |d| [d[5], d[6], d[7]])
    }

    pub(crate) fn find(&self, value: u16, index: u16) -> Option<Vec<u8>> {
        let [number, kind] = value.to_le_bytes();
        match kind {
            DEVICE => Some(self.device.clone()),
            CONFIGURATION if number == 0 => Some(self.configuration.clone()),
            STRING if number == 0 => Some([&[4, STRING], &ENGLISH.to_le_bytes()[..]].concat()),
            STRING if index == ENGLISH => {
                let text = self.strings.get(number as usize - 1)?.encode_utf16().take(126);
                let mut out = vec![0, STRING];
                text.for_each(|c| out.extend(c.to_le_bytes()));
                out[0] = out.len() as u8;
                Some(out)
            }
            _ => self.class.iter().find(|(v, i, _)| (*v, *i) == (value, index)).map(|(_, _, bytes)| bytes.clone()),
        }
    }
}

/// Walks a run of descriptors, each starting with its own length. Stops at a malformed one.
fn descriptors(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let length = *bytes.first()? as usize;
        if length < 2 || length > bytes.len() {
            return None;
        }
        let (one, rest) = bytes.split_at(length);
        bytes = rest;
        Some(one)
    })
}

/// The computer, as seen by an attached device.
#[derive(Clone)]
pub struct Host {
    pub(crate) port: Arc<Port>,
    pub(crate) session: u64,
}

impl Host {
    /// Queues one transfer on an IN endpoint, such as `0x81`, until the computer reads it.
    /// Returns false once the device is detached or reset, as this handle is then dead.
    pub fn send(&self, endpoint: u8, data: &[u8]) -> bool {
        self.port.queue(self.session, endpoint, Ok(data.to_vec()))
    }

    /// Fails the next read of an IN endpoint, for when the computer expects data and there is none to come.
    pub fn stall(&self, endpoint: u8) -> bool {
        self.port.queue(self.session, endpoint, Err(Stall))
    }

    /// How many transfers the computer has yet to finish reading. Live sources use this to skip ahead rather than fall behind.
    pub fn queued(&self, endpoint: u8) -> usize {
        self.port.queued(self.session, endpoint)
    }

    /// Drops everything the computer has not read yet.
    pub fn clear(&self, endpoint: u8) {
        self.port.clear(self.session, endpoint);
    }
}
