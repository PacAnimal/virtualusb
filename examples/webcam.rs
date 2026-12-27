//! A web camera that films a test card. Pick "Test card camera" in any program that uses one.

mod common;

use std::time::Duration;

use virtualusb::class::camera::{Camera, Mode, Picture, Scene};
use virtualusb::{Device, Speed};

const MODE: Mode = Mode::new(1280, 720, 30);

const BARS: [[u8; 3]; 7] = [[191, 191, 191], [191, 191, 0], [0, 191, 191], [0, 191, 0], [191, 0, 191], [191, 0, 0], [0, 0, 191]];

struct TestCard;

impl Scene for TestCard {
    fn draw(&mut self, elapsed: Duration) -> Option<Picture> {
        let mut picture = Picture::new(MODE);
        let bar = picture.width.div_ceil(BARS.len());
        for (i, color) in BARS.into_iter().enumerate() {
            picture.fill(i * bar, 0, bar, picture.height, color);
        }
        // sweeps across every four seconds, to show that it is live
        let x = elapsed.as_millis() as usize % 4000 * picture.width / 4000;
        picture.fill(x, picture.height * 3 / 4, 40, picture.height / 4, [255; 3]);
        Some(picture)
    }
}

fn main() -> std::io::Result<()> {
    let device = Device::new(0x1209, 0x0001, ["virtualusb", "Test card camera", "CARD1"]).speed(Speed::High);
    common::serve(device.function(Camera::new(MODE, TestCard)))
}
