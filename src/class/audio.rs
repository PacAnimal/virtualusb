//! Speakers and microphones (USB audio 1.0): 16-bit samples, over isochronous endpoints.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::{CS_INTERFACE, Helper};
use crate::{Control, Direction, Function, Host, Layout, Received, Transfer};

const CS_ENDPOINT: u8 = 0x25;
const PACKET: Duration = Duration::from_millis(1);
/// How far ahead a microphone keeps, in packets. Enough for a thread that wakes up late.
const AHEAD: usize = 20;

/// Isochronous endpoints that follow the computer's clock, and their own.
const ADAPTIVE: u8 = 2 << 2 | Transfer::Isochronous as u8;
const ASYNCHRONOUS: u8 = 1 << 2 | Transfer::Isochronous as u8;

const USB_STREAMING: u16 = 0x0101;
const MICROPHONE: u16 = 0x0201;
const SPEAKER: u16 = 0x0301;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Format {
    /// Samples a second, per channel, such as 48 000.
    pub rate: u32,
    /// One, or two for left and right.
    pub channels: u8,
}

impl Format {
    pub const fn new(rate: u32, channels: u8) -> Self {
        Self { rate, channels }
    }

    /// In bytes, with room for the odd extra sample of a rate like 44 100.
    fn packet(self) -> usize {
        self.rate.div_ceil(1000) as usize * usize::from(self.channels) * 2
    }

    /// Describes both interfaces. Returns the streaming one's number and its endpoint.
    fn describe(self, usb: &mut Layout, direction: Direction) -> (u8, u8) {
        let (from, to, attributes) = match direction {
            Direction::Out => (USB_STREAMING, SPEAKER, ADAPTIVE),
            Direction::In => (MICROPHONE, USB_STREAMING, ASYNCHRONOUS),
        };
        if !matches!(self.channels, 1 | 2) || !(1000..1 << 24).contains(&self.rate) {
            usb.fail("sound has one or two channels, and at least 1000 samples a second");
        }
        let [from, to] = [from, to].map(u16::to_le_bytes);
        let places = if self.channels == 2 { 3 } else { 0 };
        // sound comes in at terminal 1 and goes out at terminal 2
        let input = [CS_INTERFACE, 2, 1, from[0], from[1], 0, self.channels, places, 0, 0, 0];
        let output = [CS_INTERFACE, 3, 2, to[0], to[1], 0, 1, 0];
        let total = (9 + 1 + input.len() + 1 + output.len()) as u8;

        let control = usb.interface(1, 1, 0);
        usb.descriptor(&[CS_INTERFACE, 1, 0x00, 0x01, total, 0, 1, control.wrapping_add(1)]);
        usb.descriptor(&input);
        usb.descriptor(&output);

        // silent, and then with sound
        let streaming = usb.interface(1, 2, 0);
        usb.alternate();
        let terminal = if direction == Direction::Out { 1 } else { 2 };
        usb.descriptor(&[CS_INTERFACE, 1, terminal, 1, 0x01, 0x00]); // pcm
        let [a, b, c, _] = self.rate.to_le_bytes();
        usb.descriptor(&[CS_INTERFACE, 2, 1, self.channels, 2, 16, 1, a, b, c]);
        let size = u16::try_from(self.packet()).unwrap_or(u16::MAX);
        let endpoint = usb.endpoint(direction, attributes, size, usb.every_millisecond(), &[0, 0]);
        usb.descriptor(&[CS_ENDPOINT, 1, 0, 0, 0, 0]);
        (streaming, endpoint)
    }
}

/// Plays into a closure, which gets the samples as they come, about a millisecond's worth at a time. With two channels,
/// left and right take turns. When the closure falls more than a second behind, sound is lost.
pub struct Speaker<F> {
    format: Format,
    play: F,
}

impl<F: FnMut(&[i16]) + Send + 'static> Speaker<F> {
    pub fn new(format: Format, play: F) -> Self {
        Self { format, play }
    }
}

impl<F: FnMut(&[i16]) + Send + 'static> Function for Speaker<F> {
    fn describe(&mut self, usb: &mut Layout) {
        self.format.describe(usb, Direction::Out);
    }

    fn received(&mut self, transfer: Received) {
        let samples: Vec<i16> = transfer.data().as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        if !samples.is_empty() {
            (self.play)(&samples);
        }
    }
}

/// Records from a closure, which fills in the samples when the computer listens, about a millisecond's worth at a time.
/// With two channels, left and right take turns.
pub struct Microphone {
    format: Format,
    streaming: u8,
    endpoint: u8,
    host: Option<Host>,
    /// Starts and stops the thread that records.
    listening: Helper<Option<(Host, u8)>>,
}

impl Microphone {
    /// A server that stops waits for `record` to return, so it must not wait for something that may never come, such as sound
    /// from a speaker in the same device.
    pub fn new(format: Format, record: impl FnMut(&mut [i16]) + Send + 'static) -> Self {
        let listening = Helper::new(move |commands| listen(format, record, commands));
        Self { format, streaming: 0, endpoint: 0, host: None, listening }
    }
}

impl Function for Microphone {
    fn describe(&mut self, usb: &mut Layout) {
        (self.streaming, self.endpoint) = self.format.describe(usb, Direction::In);
    }

    fn attached(&mut self, host: Host) {
        self.host = Some(host);
        self.listening.tell(None);
    }

    fn detached(&mut self) {
        self.host = None;
        self.listening.tell(None);
    }

    fn alternate(&mut self, interface: u8, setting: u8) {
        if interface == self.streaming {
            let host = self.host.clone().filter(|_| setting == 1);
            self.listening.tell(host.map(|host| (host, self.endpoint)));
        }
    }

    fn control(&mut self, request: Control) {
        // the rate is fixed, and there is no volume
        request.stall();
    }
}

fn listen(format: Format, mut record: impl FnMut(&mut [i16]), commands: &mpsc::Receiver<Option<(Host, u8)>>) {
    let channels = usize::from(format.channels);
    let mut to: Option<(Host, u8)> = None;
    let mut next = Instant::now();
    // samples owed, in thousandths, for rates that do not divide by a thousand
    let mut owed = 0;
    loop {
        let command = match to {
            Some(_) => commands.recv_timeout(next.saturating_duration_since(Instant::now())),
            None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match command {
            Ok(command) => {
                (to, next, owed) = (command, Instant::now(), 0);
                continue;
            }
            Err(RecvTimeoutError::Timeout) => next = Instant::now() + PACKET * (AHEAD as u32 / 4),
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some((host, endpoint)) = &to else { continue };
        for _ in host.queued(*endpoint)..AHEAD {
            owed += format.rate as usize;
            let mut samples = vec![0; owed / 1000 * channels];
            owed %= 1000;
            // the device's own thread would do this by itself
            if catch_unwind(AssertUnwindSafe(|| record(&mut samples))).is_err() {
                return host.unplug();
            }
            if !host.send(*endpoint, samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>()) {
                to = None;
                break;
            }
        }
    }
}
