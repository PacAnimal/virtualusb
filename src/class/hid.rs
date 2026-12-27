//! Keyboards, mice, and anything else that speaks in HID reports.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::{Control, Function, Host, Layout, Received};

const HID: u8 = 0x21;
const REPORT: u8 = 0x22;

const GET_REPORT: u8 = 0x01;
const GET_IDLE: u8 = 0x02;
const GET_PROTOCOL: u8 = 0x03;
const SET_REPORT: u8 = 0x09;
const SET_IDLE: u8 = 0x0a;
const SET_PROTOCOL: u8 = 0x0b;

const EVERY: Duration = Duration::from_millis(1);

/// The kinds of report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Report {
    /// From the device: keys, movement.
    Input = 1,
    /// To the device: lights, rumble.
    Output = 2,
    /// Settings, read and written.
    Feature = 3,
}

/// Which driver a computer may use before its operating system runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Boot {
    #[default]
    None = 0,
    Keyboard = 1,
    Mouse = 2,
}

/// The device's side of the reports. All reports start with their number when the report descriptor has numbers, and
/// have none otherwise.
pub trait Handler: Send + 'static {
    /// Plugged in. Keep `input` to send reports, from any thread.
    fn attached(&mut self, input: Input);

    fn detached(&mut self) {}

    /// The computer sent an output or feature report.
    fn written(&mut self, kind: Report, data: &[u8]) {
        let _ = (kind, data);
    }

    /// The computer asks for a report as it is now. `number` is 0 when reports have none. None refuses.
    fn read(&mut self, kind: Report, number: u8) -> Option<Vec<u8>> {
        let _ = (kind, number);
        None
    }
}

/// Sends input reports.
#[derive(Clone)]
pub struct Input {
    host: Host,
    endpoint: u8,
}

impl Input {
    /// Queues a report until the computer asks, about once a millisecond. Returns false once the device is unplugged or reset.
    pub fn send(&self, report: impl Into<Vec<u8>>) -> bool {
        self.host.send(self.endpoint, report)
    }

    /// How many reports are still waiting.
    pub fn queued(&self) -> usize {
        self.host.queued(self.endpoint)
    }
}

pub struct Hid<H> {
    handler: H,
    descriptor: Vec<u8>,
    boot: Boot,
    size: u16,
    protocol: u8,
    idle: u8,
    input: u8,
}

impl<H: Handler> Hid<H> {
    /// `descriptor` is the report descriptor, which says what the reports mean. No report may be longer than `size` bytes,
    /// which itself is at most 64, or 8 at low speed.
    pub fn new(descriptor: &[u8], size: u16, handler: H) -> Self {
        Self { handler, descriptor: descriptor.to_vec(), boot: Boot::None, size, protocol: 1, idle: 0, input: 0 }
    }

    /// For keyboards and mice whose reports start like those of the boot protocol, or are the same.
    pub fn boot(mut self, boot: Boot) -> Self {
        self.boot = boot;
        self
    }
}

impl<H: Handler> Function for Hid<H> {
    fn describe(&mut self, usb: &mut Layout) {
        usb.interface(3, u8::from(self.boot != Boot::None), self.boot as u8);
        let length = (self.descriptor.len() as u16).to_le_bytes();
        // hid 1.11, one descriptor
        let hid = [HID, 0x11, 0x01, 0, 1, REPORT, length[0], length[1]];
        usb.descriptor(&hid);
        usb.on_request(HID, &[&[9], &hid[..]].concat());
        usb.on_request(REPORT, &self.descriptor);
        self.input = usb.interrupt_in(self.size, EVERY);
    }

    fn attached(&mut self, host: Host) {
        self.protocol = 1;
        self.handler.attached(Input { host, endpoint: self.input });
    }

    fn detached(&mut self) {
        self.handler.detached();
    }

    fn control(&mut self, request: Control) {
        let setup = request.setup();
        let [number, kind] = setup.value.to_le_bytes();
        let kind = match kind {
            1 => Some(Report::Input),
            2 => Some(Report::Output),
            3 => Some(Report::Feature),
            _ => None,
        };
        match (setup.request_type, setup.request, kind) {
            (0xa1, GET_REPORT, Some(kind)) => {
                if let Some(report) = self.handler.read(kind, number) {
                    request.reply(report);
                }
            }
            (0x21, SET_REPORT, Some(kind)) => {
                self.handler.written(kind, request.data());
                request.accept();
            }
            (0xa1, GET_IDLE, _) => request.reply([self.idle]),
            (0x21, SET_IDLE, _) => {
                self.idle = (setup.value >> 8) as u8;
                request.accept();
            }
            (0xa1, GET_PROTOCOL, _) => request.reply([self.protocol]),
            (0x21, SET_PROTOCOL, _) => {
                self.protocol = setup.value as u8;
                request.accept();
            }
            _ => request.stall(),
        }
    }

    fn received(&mut self, transfer: Received) {
        self.handler.written(Report::Output, transfer.data());
    }
}

/// Where the two below keep their way to the computer, shared with whoever presses the buttons.
type Shared<T> = Arc<Mutex<T>>;

fn with<T, R>(shared: &Shared<T>, change: impl FnOnce(&mut T) -> R) -> R {
    change(&mut shared.lock().unwrap_or_else(PoisonError::into_inner))
}

/// A keyboard with six keys at a time and modifiers, as every computer understands it.
pub fn keyboard() -> (Hid<impl Handler>, Keyboard) {
    let keyboard = Keyboard { state: Shared::default() };
    (Hid::new(KEYBOARD, 8, KeyboardHandler(keyboard.state.clone())).boot(Boot::Keyboard), keyboard)
}

#[rustfmt::skip]
const KEYBOARD: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, // generic desktop, keyboard
    0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, // modifiers
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01, // reserved
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x95, 0x05, 0x75, 0x01, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, // lights
    0x05, 0x07, 0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00, 0x26, 0xff, 0x00, 0x95, 0x06, 0x75, 0x08, 0x81, 0x00, // keys
    0xc0,
];

#[derive(Default)]
struct KeyboardState {
    input: Option<Input>,
    modifiers: u8,
    keys: Vec<u8>,
    lights: u8,
}

impl KeyboardState {
    fn report(&self) -> [u8; 8] {
        let mut report = [self.modifiers, 0, 0, 0, 0, 0, 0, 0];
        report[2..].iter_mut().zip(&self.keys).for_each(|(slot, key)| *slot = *key);
        report
    }

    fn send(&self) -> bool {
        self.input.as_ref().is_some_and(|input| input.send(self.report()))
    }
}

struct KeyboardHandler(Shared<KeyboardState>);

impl Handler for KeyboardHandler {
    fn attached(&mut self, input: Input) {
        with(&self.0, |s| *s = KeyboardState { input: Some(input), ..Default::default() });
    }

    fn detached(&mut self) {
        with(&self.0, |s| *s = KeyboardState::default());
    }

    fn written(&mut self, kind: Report, data: &[u8]) {
        if let (Report::Output, Some(lights)) = (kind, data.first()) {
            with(&self.0, |s| s.lights = *lights);
        }
    }

    fn read(&mut self, kind: Report, _number: u8) -> Option<Vec<u8>> {
        with(&self.0, |s| match kind {
            Report::Input => Some(s.report().to_vec()),
            Report::Output => Some(vec![s.lights]),
            Report::Feature => None,
        })
    }
}

/// Presses the keys of a [`keyboard`]. Keys go by their number in the HID usage tables, page 7: 4 is A.
#[derive(Clone)]
pub struct Keyboard {
    state: Shared<KeyboardState>,
}

impl Keyboard {
    pub const LEFT_CONTROL: u8 = 0xe0;
    pub const LEFT_SHIFT: u8 = 0xe1;
    pub const LEFT_ALT: u8 = 0xe2;
    /// Command on a Mac.
    pub const LEFT_META: u8 = 0xe3;
    pub const ENTER: u8 = 0x28;
    pub const ESCAPE: u8 = 0x29;
    pub const BACKSPACE: u8 = 0x2a;
    pub const TAB: u8 = 0x2b;

    /// Returns false when no computer has the keyboard, or when six other keys are down.
    pub fn press(&self, key: u8) -> bool {
        with(&self.state, |s| {
            if let 0xe0..=0xe7 = key {
                s.modifiers |= 1 << (key - 0xe0);
            } else if !s.keys.contains(&key) {
                if s.keys.len() == 6 {
                    return false;
                }
                s.keys.push(key);
            }
            s.send()
        })
    }

    pub fn release(&self, key: u8) -> bool {
        with(&self.state, |s| {
            if let 0xe0..=0xe7 = key {
                s.modifiers &= !(1 << (key - 0xe0));
            }
            s.keys.retain(|k| *k != key);
            s.send()
        })
    }

    /// Presses and releases what it takes to write `text` on a US keyboard. The computer's own layout decides what comes out.
    /// Stops at the first character such a keyboard does not have, and returns whether it got to the end.
    pub fn type_text(&self, text: &str) -> bool {
        text.chars().all(|c| {
            let Some((key, shift)) = us_key(c) else { return false };
            let shifted = !shift || self.press(Self::LEFT_SHIFT);
            let typed = shifted && self.press(key) && self.release(key);
            // in any case, or it would stay down
            let released = !shift || self.release(Self::LEFT_SHIFT);
            typed && released
        })
    }

    /// Lights the computer has on: 1 num lock, 2 caps lock, 4 scroll lock.
    pub fn lights(&self) -> u8 {
        with(&self.state, |s| s.lights)
    }
}

fn us_key(c: char) -> Option<(u8, bool)> {
    const PLAIN: &str = "-=[]\\\u{0};'`,./";
    const SHIFTED: &str = "_+{}|\u{0}:\"~<>?";
    let place = |keys: &str| keys.chars().position(|k| k == c && k != '\0').map(|at| 0x2d + at as u8);
    Some(match c {
        'a'..='z' => (c as u8 - b'a' + 4, false),
        'A'..='Z' => (c as u8 - b'A' + 4, true),
        '1'..='9' => (c as u8 - b'1' + 0x1e, false),
        '0' => (0x27, false),
        '\n' => (Keyboard::ENTER, false),
        '\t' => (Keyboard::TAB, false),
        ' ' => (0x2c, false),
        _ => match "!@#$%^&*()".find(c) {
            Some(at) => (0x1e + at as u8, true),
            None => place(PLAIN).map(|key| (key, false)).or_else(|| place(SHIFTED).map(|key| (key, true)))?,
        },
    })
}

/// A mouse with three buttons and a wheel.
pub fn mouse() -> (Hid<impl Handler>, Mouse) {
    let mouse = Mouse { state: Shared::default() };
    (Hid::new(MOUSE, 4, MouseHandler(mouse.state.clone())).boot(Boot::Mouse), mouse)
}

#[rustfmt::skip]
const MOUSE: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, // generic desktop, mouse, pointer
    0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, // buttons
    0x95, 0x01, 0x75, 0x05, 0x81, 0x01, // to a whole byte
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x03, 0x81, 0x06, // x, y, wheel
    0xc0, 0xc0,
];

#[derive(Default)]
struct MouseState {
    input: Option<Input>,
    buttons: u8,
}

struct MouseHandler(Shared<MouseState>);

impl Handler for MouseHandler {
    fn attached(&mut self, input: Input) {
        with(&self.0, |s| *s = MouseState { input: Some(input), buttons: 0 });
    }

    fn detached(&mut self) {
        with(&self.0, |s| *s = MouseState::default());
    }

    fn read(&mut self, kind: Report, _number: u8) -> Option<Vec<u8>> {
        (kind == Report::Input).then(|| with(&self.0, |s| vec![s.buttons, 0, 0, 0]))
    }
}

/// Moves a [`mouse`].
#[derive(Clone)]
pub struct Mouse {
    state: Shared<MouseState>,
}

impl Mouse {
    pub const LEFT: u8 = 1;
    pub const RIGHT: u8 = 2;
    pub const MIDDLE: u8 = 4;

    /// Right and down, in the mouse's own steps. Returns false when no computer has the mouse.
    pub fn move_by(&self, x: i32, y: i32) -> bool {
        self.send_all(x, y, 0)
    }

    /// Up, or down when negative.
    pub fn scroll(&self, steps: i32) -> bool {
        self.send_all(0, 0, steps)
    }

    /// Sets which buttons are down, added together.
    pub fn buttons(&self, down: u8) -> bool {
        with(&self.state, |s| s.buttons = down & 7);
        self.send_all(0, 0, 0)
    }

    pub fn click(&self, button: u8) -> bool {
        self.buttons(button) && self.buttons(0)
    }

    /// In as many reports as it takes, since each holds up to 127 steps.
    fn send_all(&self, mut x: i32, mut y: i32, mut wheel: i32) -> bool {
        with(&self.state, |s| {
            let Some(input) = &s.input else { return false };
            loop {
                let part = |n: &mut i32| {
                    let step = (*n).clamp(-127, 127);
                    *n -= step;
                    step as i8 as u8
                };
                if !input.send([s.buttons, part(&mut x), part(&mut y), part(&mut wheel)]) {
                    return false;
                }
                if (x, y, wheel) == (0, 0, 0) {
                    return true;
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_printable_character_has_a_key() {
        for c in ' '..='~' {
            assert!(us_key(c).is_some(), "{c}");
        }
        assert_eq!(us_key('?'), Some((0x38, true)));
        assert_eq!(us_key('\\'), Some((0x31, false)));
        assert_eq!(us_key('`'), Some((0x35, false)));
        assert_eq!(us_key(')'), Some((0x27, true)));
        assert_eq!((us_key('\0'), us_key('é')), (None, None));
    }
}
