use std::collections::VecDeque;
use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use crate::server::lock;

/// When this much waits to be written, nothing more is read from the computer until it has read some.
const FULL: usize = 32 << 20;

/// Messages on their way to a computer. Adding one never waits, so it is safe with anything locked.
#[derive(Default)]
pub(crate) struct Outbox {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    messages: VecDeque<Vec<u8>>,
    bytes: usize,
    closed: bool,
}

impl Outbox {
    pub fn send(&self, message: Vec<u8>) {
        let mut state = lock(&self.state);
        if !state.closed {
            state.bytes += message.len();
            state.messages.push_back(message);
            self.changed.notify_all();
        }
    }

    /// Waits until the computer has read enough of what it asked for.
    pub fn wait_for_room(&self) {
        let state = lock(&self.state);
        drop(self.changed.wait_while(state, |s| !s.closed && s.bytes > FULL).unwrap_or_else(PoisonError::into_inner));
    }

    /// Drops what is left, and ends [`Outbox::write_to`].
    pub fn close(&self) {
        *lock(&self.state) = State { closed: true, ..State::default() };
        self.changed.notify_all();
    }

    /// Writes until closed or the connection fails. After `every` without a message, `idle` gives one.
    pub fn write_to(&self, stream: &TcpStream, every: Duration, mut idle: impl FnMut() -> Option<Vec<u8>>) {
        while let Some(message) = self.next(every, &mut idle) {
            if write(stream, &message).is_err() {
                break;
            }
            let mut state = lock(&self.state);
            state.bytes = state.bytes.saturating_sub(message.len());
            self.changed.notify_all();
        }
        self.close();
        // unblocks the reader
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn next(&self, every: Duration, idle: &mut impl FnMut() -> Option<Vec<u8>>) -> Option<Vec<u8>> {
        let mut state = lock(&self.state);
        loop {
            let waited = self.changed.wait_timeout_while(state, every, |s| !s.closed && s.messages.is_empty());
            let (now, timeout) = waited.unwrap_or_else(PoisonError::into_inner);
            state = now;
            if state.closed {
                return None;
            }
            if let Some(message) = state.messages.pop_front() {
                return Some(message);
            }
            if timeout.timed_out()
                && let Some(message) = idle()
            {
                state.bytes += message.len();
                return Some(message);
            }
        }
    }
}

fn write(mut stream: &TcpStream, message: &[u8]) -> io::Result<()> {
    stream.write_all(message)
}

/// Closes an outbox when its connection is over, however that comes about.
pub(crate) struct CloseOnDrop<'a>(pub &'a Outbox);

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}
