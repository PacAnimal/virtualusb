//! A keyboard that types a line every ten seconds, wherever the cursor is. Text to type can be given.

mod common;

use std::thread;
use std::time::Duration;

use virtualusb::Device;
use virtualusb::class::hid;

fn main() -> std::io::Result<()> {
    let text = common::argument().unwrap_or("Nobody is typing this.".into());
    let (keys, keyboard) = hid::keyboard();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(10));
            keyboard.type_text(&format!("{text}\n"));
        }
    });
    common::serve(Device::new(0x1209, 0x0001, ["virtualusb", "Ghost keyboard", "GHOST1"]).function(keys))
}
