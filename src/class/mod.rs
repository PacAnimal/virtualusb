//! Ready-made functions, for the drivers that computers come with. Each takes a small piece of your code.
//!
//! They combine: a [`Device`](crate::Device) may have several, of the same class or not.

use std::sync::mpsc;
use std::thread::{self, JoinHandle};

pub mod audio;
pub mod camera;
pub mod hid;
pub mod printer;
pub mod serial;
pub mod storage;

/// A class descriptor for an interface.
const CS_INTERFACE: u8 = 0x24;

/// A thread that works for a function, on commands. Dropping this ends it and waits for that, so that whatever the user
/// put into it is gone when the function is.
struct Helper<T> {
    commands: Option<mpsc::Sender<T>>,
    thread: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> Helper<T> {
    /// `work` returns when there can be no more commands.
    fn new(work: impl FnOnce(&mpsc::Receiver<T>) + Send + 'static) -> Self {
        let (commands, received) = mpsc::channel();
        Self { commands: Some(commands), thread: Some(thread::spawn(move || work(&received))) }
    }

    fn tell(&self, command: T) {
        if let Some(commands) = &self.commands {
            // it may have broken, and unplugged the device
            let _ = commands.send(command);
        }
    }
}

impl<T> Drop for Helper<T> {
    fn drop(&mut self) {
        self.commands = None;
        // it cannot wait for itself, should the device be dropped in there
        if let Some(thread) = self.thread.take().filter(|t| t.thread().id() != thread::current().id()) {
            let _ = thread.join();
        }
    }
}
