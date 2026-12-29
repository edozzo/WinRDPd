//! Sends messages to another process without waiting for it.

use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::ipc::{self, Message};

/// The network process does everything on one thread, which must never wait for a pipe. Another
/// thread writes, and the pipe closes once this is dropped and everything is written.
pub struct Outbox {
    queue: mpsc::Sender<Vec<u8>>,
    /// Bytes that are not written yet.
    waiting: Arc<AtomicUsize>,
    limit: usize,
}

impl Outbox {
    /// Holds about as many bytes as the limit, and always at least one message.
    pub fn new(mut output: impl Write + Send + 'static, limit: usize) -> Self {
        let (queue, messages) = mpsc::channel::<Vec<u8>>();
        let waiting = Arc::new(AtomicUsize::new(0));
        thread::spawn({
            let waiting = Arc::clone(&waiting);
            move || {
                for message in messages {
                    let result = output.write_all(&message).and_then(|()| output.flush());
                    if result.is_err() {
                        return;
                    }
                    waiting.fetch_sub(message.len(), Ordering::Release);
                }
            }
        });
        Self {
            queue,
            waiting,
            limit,
        }
    }

    /// Fails at once if the message is too long, the other process ended, or too much waits.
    pub fn send(&self, message: &impl Message) -> io::Result<()> {
        let bytes = ipc::encoded(message)?;
        let length = bytes.len();
        let before = self.waiting.fetch_add(length, Ordering::Relaxed);
        if before > 0 && before + length > self.limit {
            self.waiting.fetch_sub(length, Ordering::Relaxed);
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.queue
            .send(bytes)
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    /// Waits until everything is written, but not longer than the limit.
    pub fn settle(&self, limit: Duration) {
        let start = Instant::now();
        while self.waiting.load(Ordering::Acquire) > 0 && start.elapsed() < limit {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::pipe;
    use std::os::windows::io::OwnedHandle;

    use super::*;
    use crate::ipc::FromNetwork;

    fn line(text: &str) -> FromNetwork {
        FromNetwork::Log(text.to_owned())
    }

    #[test]
    fn a_reader_that_stands_still_delays_nobody_and_loses_nothing_accepted() {
        const LIMIT: usize = 64 * 1024;
        let (reader, writer) = pipe().unwrap();
        let outbox = Outbox::new(writer, LIMIT);
        let start = Instant::now();
        let text = "a".repeat(1000);
        let mut accepted = 0;
        let error = loop {
            match outbox.send(&line(&text)) {
                Ok(()) => accepted += 1,
                Err(error) => break error,
            }
        };
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(accepted >= LIMIT / 1100, "{accepted}");
        outbox.settle(Duration::from_millis(20));
        drop(outbox);
        let mut reader = File::from(OwnedHandle::from(reader));
        for _ in 0..accepted {
            assert!(ipc::receive::<FromNetwork>(&mut reader).unwrap() == line(&text));
        }
        // Closed after the last message.
        assert!(ipc::receive::<FromNetwork>(&mut reader).is_err());
    }

    #[test]
    fn a_reader_that_ended_is_noticed() {
        let (reader, writer) = pipe().unwrap();
        let outbox = Outbox::new(writer, 1000);
        drop(reader);
        let start = Instant::now();
        while outbox.send(&line("a")).is_ok() {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(1));
        }
    }
}
