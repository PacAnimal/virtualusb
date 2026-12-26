//! A USB video class (UVC 1.0) camera with one format, uncompressed YUY2, over a bulk endpoint.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use virtualusb::{Descriptors, Device, Host, Setup, Speed, Stall};

const VIDEO_IN: u8 = 0x81;
const PACKET: u16 = 512;

// request codes
const SET_CUR: u8 = 0x01;
const GET_CUR: u8 = 0x81;
const GET_MIN: u8 = 0x82;
const GET_MAX: u8 = 0x83;
const GET_LEN: u8 = 0x85;
const GET_INFO: u8 = 0x86;
const GET_DEF: u8 = 0x87;

const STREAMING_INTERFACE: u16 = 1;
const PROBE: u8 = 1;
const COMMIT: u8 = 2;

// every frame starts with a two-byte header, whose lowest bit flips from one frame to the next
const HEADER: usize = 2;
const END_OF_HEADER: u8 = 0x80;
const END_OF_FRAME: u8 = 0x02;

const YUY2: [u8; 16] = [b'Y', b'U', b'Y', b'2', 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];

#[derive(Clone, Copy)]
pub struct Mode {
    pub width: u16,
    pub height: u16,
    pub fps: u32,
}

impl Mode {
    fn frame_size(self) -> u32 {
        u32::from(self.width) * u32::from(self.height) * 2
    }

    /// In units of 100 ns.
    fn interval(self) -> u32 {
        10_000_000 / self.fps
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
/// has changed.
pub trait Scene: Send + 'static {
    fn draw(&mut self, elapsed: Duration) -> Option<Picture>;
}

/// Pixels as red, green, blue, row by row from the top.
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

pub struct Camera {
    descriptors: Descriptors,
    mode: Mode,
    host: Option<Host>,
    /// Some(host) starts the stream, None stops it.
    stream: mpsc::Sender<Option<Host>>,
}

impl Camera {
    pub fn new(names: [&str; 3], mode: Mode, scene: impl Scene) -> Self {
        let mut descriptors = Descriptors::new(0x1209, 0x0001, names, &interfaces(mode));
        descriptors.speed = Speed::High;
        // interfaces are grouped into functions
        descriptors.device[4..7].copy_from_slice(&[0xef, 2, 1]);
        let (stream, commands) = mpsc::channel();
        thread::spawn(move || film(mode, scene, &commands));
        Self { descriptors, mode, host: None, stream }
    }
}

impl Device for Camera {
    fn descriptors(&self) -> &Descriptors {
        &self.descriptors
    }

    fn attached(&mut self, host: Host) {
        self.host = Some(host);
        let _ = self.stream.send(None);
    }

    fn detached(&mut self) {
        self.host = None;
        let _ = self.stream.send(None);
    }

    fn control(&mut self, setup: Setup, _data: &[u8]) -> Result<Vec<u8>, Stall> {
        let selector = (setup.value >> 8) as u8;
        if setup.index != STREAMING_INTERFACE || !matches!(selector, PROBE | COMMIT) {
            return Err(Stall);
        }
        let negotiation = self.mode.negotiation();
        match (setup.request_type, setup.request) {
            (0x21, SET_CUR) => {
                if selector == COMMIT {
                    let _ = self.stream.send(self.host.clone());
                }
                Ok(Vec::new())
            }
            (0xa1, GET_CUR | GET_MIN | GET_MAX | GET_DEF) => Ok(negotiation),
            (0xa1, GET_LEN) => Ok((negotiation.len() as u16).to_le_bytes().to_vec()),
            // can be read and written
            (0xa1, GET_INFO) => Ok(vec![3]),
            _ => Err(Stall),
        }
    }
}

/// Draws and sends frames for as long as there is a stream.
fn film(mode: Mode, mut scene: impl Scene, commands: &mpsc::Receiver<Option<Host>>) {
    let every = Duration::from_secs(1) / mode.fps;
    let born = Instant::now();
    let mut payload = vec![0; HEADER + mode.frame_size() as usize];
    let mut host: Option<Host> = None;
    let mut next = Instant::now();
    loop {
        let command = match host {
            Some(_) => commands.recv_timeout(next.saturating_duration_since(Instant::now())),
            None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match command {
            Ok(command) => {
                host = command;
                next = Instant::now();
                if let Some(host) = &host {
                    host.clear(VIDEO_IN);
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => next += every,
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // nobody is watching, or they are falling behind
        let Some(host) = host.as_ref().filter(|host| host.queued(VIDEO_IN) < 2) else { continue };
        if let Some(picture) = scene.draw(born.elapsed()) {
            payload[HEADER..].copy_from_slice(&picture.yuy2());
        }
        payload[0] = HEADER as u8;
        payload[1] = END_OF_HEADER | END_OF_FRAME | (!payload[1] & 1);
        host.send(VIDEO_IN, &payload);
    }
}

fn interfaces(mode: Mode) -> Vec<u8> {
    let [width, height] = [mode.width, mode.height].map(u16::to_le_bytes);
    let size = mode.frame_size().to_le_bytes();
    let rate = (mode.frame_size() * 8 * mode.fps).to_le_bytes();
    let interval = mode.interval().to_le_bytes();
    let packet = PACKET.to_le_bytes();

    let camera = [&[18, 0x24, 2, 1, 0x01, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0][..]].concat();
    let output = [9, 0x24, 3, 2, 0x01, 0x01, 0, 1, 0];
    let control_size = (13 + camera.len() + output.len()) as u16;
    let control = [&[13, 0x24, 1, 0x00, 0x01][..], &control_size.to_le_bytes(), &48_000_000u32.to_le_bytes(), &[1, 1]].concat();

    let format = [&[27, 0x24, 4, 1, 1][..], &YUY2, &[16, 1, 0, 0, 0, 0]].concat();
    let frame = [&[30, 0x24, 5, 1, 0][..], &width, &height, &rate, &rate, &size, &interval, &[1], &interval].concat();
    let color = [6, 0x24, 0x0d, 1, 1, 4];
    let streaming_size = (14 + format.len() + frame.len() + color.len()) as u16;
    let streaming = [&[14, 0x24, 1, 1][..], &streaming_size.to_le_bytes(), &[VIDEO_IN, 0, 2, 0, 0, 0, 1, 0]].concat();

    [
        &[8, 0x0b, 0, 2, 0x0e, 3, 0, 2][..], // one function, video, made of two interfaces
        &[9, 4, 0, 0, 0, 0x0e, 1, 0, 2],     // video control
        &control,
        &camera,
        &output,
        &[9, 4, 1, 0, 1, 0x0e, 2, 0, 0], // video streaming
        &streaming,
        &format,
        &frame,
        &color,
        &[7, 5, VIDEO_IN, 2, packet[0], packet[1], 0],
    ]
    .concat()
}
