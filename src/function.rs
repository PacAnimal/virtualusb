use std::sync::Arc;

use crate::descriptors::Layout;
use crate::port::{Fault, Port};

/// What a device does: a serial port, a keyboard, or something of your own. A [`Device`](crate::Device) has one or more.
///
/// All calls to the functions of one device come one at a time, from a thread of its own. A slow call holds up that
/// device and no other. To wait for something without holding up the device either, keep the [`Control`] or
/// [`Received`] and finish it later, from any thread.
///
/// A function that panics is taken for broken, and its device is unplugged.
pub trait Function: Send + 'static {
    /// Lists the interfaces and endpoints. Keep the numbers and addresses it gives out. Called once, first of all.
    fn describe(&mut self, usb: &mut Layout) {
        let _ = usb;
    }

    /// The computer plugged the device in, or reset it. Keep `host` to send data, from any thread.
    fn attached(&mut self, host: Host) {
        let _ = host;
    }

    /// The computer let go of the device, or it was unplugged.
    fn detached(&mut self) {}

    /// The computer chose a configuration, and is ready to use the device, or chose none.
    fn configured(&mut self, active: bool) {
        let _ = active;
    }

    /// The computer chose a setting of one of the interfaces. All start at 0.
    fn alternate(&mut self, interface: u8, setting: u8) {
        let _ = (interface, setting);
    }

    /// The computer got over a failed transfer, or wants to start an endpoint afresh. Some drivers stop a stream this way.
    fn halt_cleared(&mut self, endpoint: u8) {
        let _ = endpoint;
    }

    /// A class or vendor request on endpoint 0. Refused unless something is done with it.
    fn control(&mut self, request: Control) {
        drop(request);
    }

    /// Data arrived on an OUT endpoint. One call for each transfer the computer makes, or for each packet when the
    /// endpoint is isochronous.
    fn received(&mut self, transfer: Received) {
        drop(transfer);
    }

    /// Whether to get a request that is not addressed to one of the function's interfaces or endpoints. Not asked in
    /// a device with a single function, which gets all requests.
    fn claims(&self, setup: &Setup) -> bool {
        let _ = setup;
        false
    }
}

/// The eight bytes that open every control request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    /// Whether the computer wants data back.
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }

    pub(crate) fn parse(b: [u8; 8]) -> Self {
        let word = |at| u16::from_le_bytes([b[at], b[at + 1]]);
        Self { request_type: b[0], request: b[1], value: word(2), index: word(4), length: word(6) }
    }
}

/// A transfer the computer is waiting for. Answered at most once, and not at all after a reset.
pub(crate) struct Token(Option<(Arc<Port>, u64)>);

impl Token {
    pub fn new(port: Arc<Port>, id: u64) -> Self {
        Self(Some((port, id)))
    }

    /// For data nobody waits for.
    pub fn none() -> Self {
        Self(None)
    }

    fn finish(&mut self, result: Result<Vec<u8>, Fault>) {
        if let Some((port, id)) = self.0.take() {
            port.finish(id, result);
        }
    }
}

/// A request on endpoint 0. The computer waits until it is answered. Dropping it refuses it.
#[must_use]
pub struct Control {
    pub(crate) token: Token,
    pub(crate) setup: Setup,
    pub(crate) data: Vec<u8>,
}

impl Control {
    pub fn setup(&self) -> Setup {
        self.setup
    }

    /// What the computer sent along.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Answers with data. Cut to the length the computer asked for.
    pub fn reply(mut self, data: impl Into<Vec<u8>>) {
        self.token.finish(Ok(data.into()));
    }

    /// Done, with no data to give.
    pub fn accept(self) {
        self.reply([]);
    }

    /// Refuses, as real devices do for anything they do not support.
    pub fn stall(self) {}
}

impl Drop for Control {
    fn drop(&mut self) {
        self.token.finish(Err(Fault::Stall));
    }
}

/// Data from the computer. More for the same endpoint waits until this is accepted. Dropping it accepts it, except in a
/// panic. Isochronous data does not wait for anything.
pub struct Received {
    pub(crate) token: Token,
    pub(crate) endpoint: u8,
    pub(crate) data: Vec<u8>,
}

impl Received {
    pub fn endpoint(&self) -> u8 {
        self.endpoint
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Moves the data out, without accepting yet.
    pub fn take_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }

    pub fn accept(self) {}

    /// Fails the transfer.
    pub fn stall(mut self) {
        self.token.finish(Err(Fault::Stall));
    }
}

impl Drop for Received {
    fn drop(&mut self) {
        let lost = std::thread::panicking();
        self.token.finish(if lost { Err(Fault::Stall) } else { Ok(Vec::new()) });
    }
}

/// The computer, as seen by an attached device.
#[derive(Clone)]
pub struct Host {
    pub(crate) port: Arc<Port>,
    pub(crate) session: u64,
}

impl Host {
    /// Queues one transfer on an IN endpoint until the computer reads it, or one packet when the endpoint is
    /// isochronous. Returns false when the device has no such endpoint, and once it is detached or reset, as this
    /// handle is then dead.
    pub fn send(&self, endpoint: u8, data: impl Into<Vec<u8>>) -> bool {
        self.port.queue(self.session, endpoint, Some(data.into()))
    }

    /// Fails one read of an IN endpoint, for when the computer expects data and there is none to come.
    pub fn stall(&self, endpoint: u8) -> bool {
        self.port.queue(self.session, endpoint, None)
    }

    /// How many transfers the computer has yet to finish reading. Live sources use this to skip ahead rather than
    /// fall behind.
    pub fn queued(&self, endpoint: u8) -> usize {
        self.port.queued(self.session, endpoint)
    }

    /// Drops everything the computer has not read yet.
    pub fn clear(&self, endpoint: u8) {
        self.port.clear(self.session, endpoint);
    }

    /// Pulls the device out for good, as if it broke, for a function that cannot go on. A panic does the same, but only in the
    /// calls to a function, and not in threads of its own.
    pub fn unplug(&self) {
        self.port.fail();
    }

    /// Whether the device is still attached, and has not been reset since this handle was made.
    pub fn is_attached(&self) -> bool {
        self.port.is_current(self.session)
    }
}
