//! A microphone that hears a tuning fork, and a speaker that shows how loud it is, as one device.

mod common;

use virtualusb::Device;
use virtualusb::class::audio::{Format, Microphone, Speaker};

const FORMAT: Format = Format::new(48_000, 2);

/// The A above middle C, at a tenth of full strength.
fn tuning_fork() -> impl FnMut(&mut [i16]) {
    let mut time = 0u32;
    move |samples| {
        for both in samples.chunks_mut(FORMAT.channels.into()) {
            let turns = f64::from(time) * 440.0 / f64::from(FORMAT.rate);
            both.fill(((turns * std::f64::consts::TAU).sin() * 3276.0) as i16);
            time = (time + 1) % FORMAT.rate;
        }
    }
}

/// A bar, ten times a second.
fn meter() -> impl FnMut(&[i16]) {
    let (mut loudest, mut heard) = (0, 0);
    move |samples| {
        loudest = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0).max(loudest);
        heard += samples.len();
        if heard >= FORMAT.rate as usize * usize::from(FORMAT.channels) / 10 {
            println!("{}", "#".repeat(usize::from(loudest) * 60 / 32768));
            (loudest, heard) = (0, 0);
        }
    }
}

fn main() -> std::io::Result<()> {
    let device = Device::new(0x1209, 0x0001, ["virtualusb", "Tuning fork", "FORK1"]);
    common::serve(device.function(Speaker::new(FORMAT, meter())).function(Microphone::new(FORMAT, tuning_fork())))
}
