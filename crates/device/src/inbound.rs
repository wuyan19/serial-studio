use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

const CAPACITY: usize = 1024 * 1024;

#[derive(Default)]
struct Inbound {
    buf: VecDeque<u8>,
    closed: Option<io::Error>,
}

pub(crate) struct SharedIo {
    inbound: Mutex<Inbound>,
    cv: Condvar,
    read_timeout: Duration,
    pub(crate) close_sent: AtomicBool,
}

impl SharedIo {
    pub(crate) fn new(read_timeout: Duration) -> Self {
        Self {
            inbound: Mutex::default(),
            cv: Condvar::new(),
            read_timeout,
            close_sent: AtomicBool::new(false),
        }
    }

    pub(crate) fn push(&self, data: &[u8]) {
        let mut inbound = self.inbound.lock().unwrap();
        if inbound.closed.is_some() || data.is_empty() {
            return;
        }
        let wake = inbound.buf.is_empty();
        let tail = &data[data.len().saturating_sub(CAPACITY)..];
        let discard = (inbound.buf.len() + tail.len()).saturating_sub(CAPACITY);
        let dropped = discard + data.len() - tail.len();
        inbound.buf.drain(..discard);
        inbound.buf.extend(tail);
        drop(inbound);
        if wake {
            self.cv.notify_one();
        }
        if dropped != 0 {
            tracing::warn!(dropped, "接收缓冲区溢出，已丢弃最旧字节");
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.inbound.lock().unwrap().closed.is_some()
    }

    pub(crate) fn close_with_error(&self, err: io::Error) {
        self.inbound.lock().unwrap().closed.get_or_insert(err);
        self.cv.notify_all();
    }

    pub(crate) fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut inbound = self.inbound.lock().unwrap();
        if inbound.buf.is_empty() && inbound.closed.is_none() {
            (inbound, _) = self
                .cv
                .wait_timeout_while(inbound, self.read_timeout, |state| {
                    state.buf.is_empty() && state.closed.is_none()
                })
                .unwrap();
        }
        if !inbound.buf.is_empty() {
            return inbound.buf.read(buf);
        }
        match &inbound.closed {
            Some(err) => Err(io::Error::new(err.kind(), err.to_string())),
            None => Err(io::ErrorKind::TimedOut.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_push_retains_bounded_tail_before_eof() {
        let io = SharedIo::new(Duration::ZERO);
        io.push(b"old");
        let mut input = vec![1; CAPACITY + 1];
        input[0] = 2;
        input[CAPACITY] = 3;
        io.push(&input);
        io.close_with_error(io::ErrorKind::ConnectionReset.into());
        io.push(b"late");
        let mut out = vec![0; CAPACITY + 1];
        assert_eq!(io.read(&mut out).unwrap(), CAPACITY);
        assert_eq!(&out[..CAPACITY], &input[1..]);
        assert_eq!(
            io.read(&mut out).unwrap_err().kind(),
            io::ErrorKind::ConnectionReset
        );
    }
}
