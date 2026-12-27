//! One device that is a serial port, a keyboard, a mouse, a disk, a printer, a speaker and a microphone.
//!
//! Commands go to the serial port, one on a line: `type hello`, `move 10 -5`, `click`, `scroll 3`, `status` and `reset`.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use virtualusb::Device;
use virtualusb::class::audio::{Format, Microphone, Speaker};
use virtualusb::class::hid::{self, Keyboard, Mouse};
use virtualusb::class::printer::Printer;
use virtualusb::class::serial::{Line, Port, Serial};
use virtualusb::class::storage::{SECTOR, Storage};

const FORMAT: Format = Format::new(44_100, 2);

/// What has been printed and played.
#[derive(Default)]
struct Seen {
    printed: Mutex<Vec<u8>>,
    played: AtomicUsize,
}

struct Commands {
    line: Option<Line>,
    typed: Vec<u8>,
    keyboard: Keyboard,
    mouse: Mouse,
    seen: Arc<Seen>,
}

impl Commands {
    fn run(&self, command: &str) -> String {
        let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
        let mut numbers = rest.split(' ').map(|n| n.parse().unwrap_or(0));
        let mut number = || numbers.next().unwrap_or(0);
        let done = match name {
            "type" => self.keyboard.type_text(rest),
            "move" => self.mouse.move_by(number(), number()),
            "click" => self.mouse.click(Mouse::LEFT),
            "scroll" => self.mouse.scroll(number()),
            "status" => {
                let printed = self.seen.printed.lock().map_or(0, |printed| printed.len());
                return format!("{printed} bytes printed, {} samples played", self.seen.played.load(Ordering::Relaxed));
            }
            "reset" => {
                self.seen.played.store(0, Ordering::Relaxed);
                self.seen.printed.lock().map(|mut printed| printed.clear()).is_ok()
            }
            _ => false,
        };
        if done { "ok" } else { "no" }.into()
    }
}

impl Port for Commands {
    fn attached(&mut self, line: Line) {
        self.line = Some(line);
    }

    fn received(&mut self, data: &[u8]) {
        self.typed.extend(data);
        while let Some(end) = self.typed.iter().position(|b| matches!(b, b'\r' | b'\n')) {
            let command: Vec<u8> = self.typed.drain(..=end).collect();
            let command = String::from_utf8_lossy(&command[..end]);
            if let Some(line) = self.line.as_ref().filter(|_| !command.is_empty()) {
                line.write(format!("{}\r\n", self.run(&command)).as_bytes());
            }
        }
    }
}

fn main() -> std::io::Result<()> {
    let (keys, keyboard) = hid::keyboard();
    let (pointer, mouse) = hid::mouse();
    let seen = Arc::new(Seen::default());
    let commands = Commands { line: None, typed: Vec::new(), keyboard, mouse, seen: seen.clone() };
    let paper = seen.clone();
    let print = move |data: &[u8]| {
        if let Ok(mut printed) = paper.printed.lock() {
            printed.extend(data);
        }
    };
    let play = move |samples: &[i16]| {
        seen.played.fetch_add(samples.len(), Ordering::Relaxed);
    };
    // counts, so that a gap would show
    let mut count = 0i16;
    let record = move |samples: &mut [i16]| {
        for sample in samples {
            *sample = count;
            count = count.wrapping_add(1);
        }
    };
    let device = Device::new(0x1209, 0x0001, ["virtualusb", "Everything", "EVERY1"])
        .function(Serial::new(commands))
        .function(keys)
        .function(pointer)
        .function(Storage::new("virtual", "blank disk", vec![0; 32768 * SECTOR])?)
        .function(Printer::new("MFG:virtualusb;MDL:Everything;CMD:TEXT;CLS:PRINTER;", print))
        .function(Speaker::new(FORMAT, play))
        .function(Microphone::new(FORMAT, record));
    common::serve(device)
}
