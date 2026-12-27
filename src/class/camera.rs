//! Web cameras (USB video 1.0) with one format, uncompressed YUY2, over a bulk endpoint.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::{CS_INTERFACE, Helper};
use crate::{Control, Direction, Function, Host, Layout};

// request codes
const SET_CUR: u8 = 0x01;
const GET_CUR: u8 = 0x81;
const GET_MIN: u8 = 0x82;
const GET_MAX: u8 = 0x83;
const GET_LEN: u8 = 0x85;
const GET_INFO: u8 = 0x86;
const GET_DEF: u8 = 0x87;

const PROBE: u8 = 1;
const COMMIT: u8 = 2;

// every frame starts with a two-byte header, whose lowest bit flips from one frame to the next
const HEADER: usize = 2;
const END_OF_HEADER: u8 = 0x80;
const END_OF_FRAME: u8 = 0x02;

const YUY2: [u8; 16] = [b'Y', b'U', b'Y', b'2', 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Mode {
    pub width: u16,
    pub height: u16,
    pub fps: u32,
}

impl Mode {
    /// The width must be even. A camera takes up to 8192 each way.
    pub const fn new(width: u16, height: u16, fps: u32) -> Self {
        Self { width, height, fps }
    }

    /// In bytes. Too large a mode is refused, but only after this.
    fn frame_size(self) -> u32 {
        (u32::from(self.width) * u32::from(self.height)).saturating_mul(2)
    }

    /// In units of 100 ns.
    fn interval(self) -> u32 {
        10_000_000 / self.fps.max(1)
    }

    /// The stream parameters the computer and the camera agree on. There is only one choice.
    fn negotiation(self) -> Vec<u8> {
        let mut out = vec![0, 0, 1, 1];
        out.extend(self.interval().to_le_bytes());
        out.extend([0; 10]);
        out.extend(self.frame_size().to_le_bytes());
        out.extend((self.frame_size() + HEADER as u32).to_le_bytes());
        out
    }
}

/// Draws the picture, only while somebody watches. Gets the time since the camera was made, and returns None when nothing
/// has changed. The picture must have the size of the mode. A server that stops waits for this to return,
/// so it must not wait for something that may never come.
pub trait Scene: Send + 'static {
    fn draw(&mut self, elapsed: Duration) -> Option<Picture>;
}

/// Pixels as red, green, blue, row by row from the top.
#[non_exhaustive]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<[u8; 3]>,
}

impl Picture {
    pub fn new(mode: Mode) -> Self {
        let (width, height) = (mode.width as usize, mode.height as usize);
        Self { width, height, pixels: vec![[0; 3]; width * height] }
    }

    /// Fills a rectangle, cut off at the edges.
    pub fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, color: [u8; 3]) {
        for row in y..(y + height).min(self.height) {
            self.pixels[row * self.width..][x.min(self.width)..(x + width).min(self.width)].fill(color);
        }
    }

    /// Two pixels share their color, but not their brightness. BT.601, video range.
    fn yuy2(&self) -> Vec<u8> {
        let mix = |c: [i32; 3], [r, g, b]: [i32; 3], base: i32| (base + ((r * c[0] + g * c[1] + b * c[2] + 128) >> 8)) as u8;
        let mut out = Vec::with_capacity(self.pixels.len() * 2);
        for pair in self.pixels.as_chunks::<2>().0 {
            let [a, b] = pair.map(|p| p.map(i32::from));
            let both = [0, 1, 2].map(|i| (a[i] + b[i]) / 2);
            let luma = |p| mix([66, 129, 25], p, 16);
            out.extend([luma(a), mix([-38, -74, 112], both, 128), luma(b), mix([112, -94, -18], both, 128)]);
        }
        out
    }
}

/// Works at full speed too, but only high speed has room for a moving picture.
pub struct Camera {
    mode: Mode,
    streaming: u8,
    video: u8,
    host: Option<Host>,
    /// Some starts the stream to that endpoint, None stops it.
    stream: Helper<Option<(Host, u8)>>,
}

impl Camera {
    pub fn new(mode: Mode, scene: impl Scene) -> Self {
        let stream = Helper::new(move |commands| film(mode, scene, commands));
        Self { mode, streaming: 0, video: 0, host: None, stream }
    }
}

impl Function for Camera {
    fn describe(&mut self, usb: &mut Layout) {
        let mode = self.mode;
        let sizes = 1..=8192;
        if !mode.width.is_multiple_of(2) || ![mode.width, mode.height].iter().all(|n| sizes.contains(n)) || !(1..=1000).contains(&mode.fps)
        {
            usb.fail("a camera needs an even width, a height, both up to 8192, and 1 to 1000 pictures a second");
        }
        let [width, height] = [mode.width, mode.height].map(u16::to_le_bytes);
        let size = mode.frame_size().to_le_bytes();
        let rate = mode.frame_size().saturating_mul(8).saturating_mul(mode.fps).to_le_bytes();
        let interval = mode.interval().to_le_bytes();

        usb.association(0x0e, 3, 0);
        let control = usb.interface(0x0e, 1, 0);
        let camera = [CS_INTERFACE, 2, 1, 0x01, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0];
        let output = [CS_INTERFACE, 3, 2, 0x01, 0x01, 0, 1, 0];
        // each is a byte longer than it looks
        let total = (13 + 1 + camera.len() + 1 + output.len()) as u8;
        let clock = 48_000_000u32.to_le_bytes();
        usb.descriptor(&[&[CS_INTERFACE, 1, 0x00, 0x01, total, 0], &clock[..], &[1, control.wrapping_add(1)]].concat());
        usb.descriptor(&camera);
        usb.descriptor(&output);

        self.streaming = usb.interface(0x0e, 2, 0);
        let format = [&[CS_INTERFACE, 4, 1, 1][..], &YUY2, &[16, 1, 0, 0, 0, 0]].concat();
        let frame = [&[CS_INTERFACE, 5, 1, 0][..], &width, &height, &rate, &rate, &size, &interval, &[1], &interval].concat();
        let color = [CS_INTERFACE, 0x0d, 1, 1, 4];
        let total = (14 + 1 + format.len() + 1 + frame.len() + 1 + color.len()) as u8;
        // names the endpoint, which comes after it
        let video = usb.next_endpoint(Direction::In);
        usb.descriptor(&[CS_INTERFACE, 1, 1, total, 0, video, 0, 2, 0, 0, 0, 1, 0]);
        usb.descriptor(&format);
        usb.descriptor(&frame);
        usb.descriptor(&color);
        self.video = usb.bulk_in();
    }

    fn attached(&mut self, host: Host) {
        self.host = Some(host);
        self.stream.tell(None);
    }

    fn detached(&mut self) {
        self.host = None;
        self.stream.tell(None);
    }

    fn control(&mut self, request: Control) {
        let setup = request.setup();
        let selector = (setup.value >> 8) as u8;
        if setup.index != self.streaming.into() || !matches!(selector, PROBE | COMMIT) {
            return request.stall();
        }
        let negotiation = self.mode.negotiation();
        match (setup.request_type, setup.request) {
            (0x21, SET_CUR) => {
                if selector == COMMIT {
                    self.stream.tell(self.host.clone().map(|host| (host, self.video)));
                }
                request.accept();
            }
            (0xa1, GET_CUR | GET_MIN | GET_MAX | GET_DEF) => request.reply(negotiation),
            (0xa1, GET_LEN) => request.reply((negotiation.len() as u16).to_le_bytes()),
            // can be read and written
            (0xa1, GET_INFO) => request.reply([3]),
            _ => request.stall(),
        }
    }
}

/// Draws and sends frames for as long as there is a stream.
fn film(mode: Mode, mut scene: impl Scene, commands: &mpsc::Receiver<Option<(Host, u8)>>) {
    let every = Duration::from_secs(1) / mode.fps.max(1);
    let born = Instant::now();
    // made for the first stream
    let mut payload = Vec::new();
    let mut to: Option<(Host, u8)> = None;
    let mut next = Instant::now();
    loop {
        let command = match to {
            Some(_) => commands.recv_timeout(next.saturating_duration_since(Instant::now())),
            None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match command {
            Ok(command) => {
                to = command;
                next = Instant::now();
                if let Some((host, video)) = &to {
                    payload.resize(HEADER + mode.frame_size() as usize, 0);
                    host.clear(*video);
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => next += every,
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // nobody is watching, or they are falling behind
        let Some((host, video)) = to.as_ref().filter(|(host, video)| host.queued(*video) < 2) else { continue };
        let draw = AssertUnwindSafe(|| {
            if let Some(picture) = scene.draw(born.elapsed()) {
                payload[HEADER..].copy_from_slice(&picture.yuy2());
            }
        });
        // the device's own thread would do this by itself
        if catch_unwind(draw).is_err() {
            return host.unplug();
        }
        payload[0] = HEADER as u8;
        payload[1] = END_OF_HEADER | END_OF_FRAME | (!payload[1] & 1);
        host.send(*video, payload.as_slice());
    }
}
