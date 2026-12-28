//! Physical-port isolation before RxBuffer, event bus and all their subscribers.
use crate::{LineEnding, PortCommand};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use zeroize::{Zeroize, Zeroizing};

#[derive(Default, Clone)]
pub(crate) struct Gate {
    state: Arc<Mutex<State>>,
    supported: bool,
}
#[derive(Default)]
struct State {
    active: Option<Arc<Mutex<Phase>>>,
    tail: Vec<u8>,
    // Keep literal echo protection for this physical instance, even after handoff.
    patterns: Vec<Zeroizing<String>>,
    partial: Zeroizing<Vec<u8>>,
    private_prefix: usize,
    revision: u64,
}
enum Phase {
    Waiting,
    Queued(u64),
    Writing,
    Released,
    Quarantined,
}
pub struct Lease(
    Gate,
    Arc<Mutex<Phase>>,
    pub(crate) Option<Box<dyn Send + Sync>>,
);
pub struct Terminal {
    pub(crate) queue: mpsc::Sender<PortCommand>,
    pub(crate) lease: Lease,
    pub(crate) ending: LineEnding,
}

impl Gate {
    pub(crate) fn new(supported: bool) -> Self {
        Self {
            supported,
            ..Self::default()
        }
    }
    pub(crate) fn sensitive(&self) -> bool {
        !self.state.lock().unwrap().patterns.is_empty()
    }
    pub(crate) fn busy(&self) -> bool {
        self.state.lock().unwrap().busy()
    }
    pub(crate) fn reserve(&self) -> Option<Lease> {
        let mut s = self.state.lock().unwrap();
        if s.busy() || s.patterns.len() >= 32 {
            return None;
        }
        let phase = Arc::new(Mutex::new(Phase::Waiting));
        s.active = Some(phase.clone());
        Some(Lease(self.clone(), phase, None))
    }
    pub(crate) fn owns(&self, l: &Lease) -> bool {
        Arc::ptr_eq(&self.state, &l.0.state)
    }
    pub(crate) fn receive(&self, input: &[u8]) -> Vec<u8> {
        let mut s = self.state.lock().unwrap();
        s.revision = s.revision.wrapping_add(1);
        let output = s.filter(input);
        s.tail.extend_from_slice(&output);
        let n = s.tail.len().saturating_sub(1024);
        s.tail.drain(..n);
        // A fast response may arrive before write acknowledgement. Publish only
        // filtered bytes from the moment the transport starts the write.
        if s.active
            .as_ref()
            .is_some_and(|p| !matches!(*p.lock().unwrap(), Phase::Writing | Phase::Released))
        {
            s.private_prefix = s.partial.len();
            Vec::new()
        } else {
            output
        }
    }
}
impl State {
    fn busy(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|p| !matches!(*p.lock().unwrap(), Phase::Released))
    }
    fn filter(&mut self, input: &[u8]) -> Vec<u8> {
        if self.patterns.is_empty() {
            return input.to_vec();
        }
        let mut out = Vec::with_capacity(input.len());
        for &byte in input {
            self.partial.push(byte);
            while !self.partial.is_empty() {
                if self
                    .patterns
                    .iter()
                    .any(|p| p.as_bytes() == self.partial.as_slice())
                {
                    self.partial.zeroize();
                    self.private_prefix = 0;
                    out.extend_from_slice(b"[redacted]");
                    break;
                }
                if self
                    .patterns
                    .iter()
                    .any(|p| p.as_bytes().starts_with(&self.partial))
                {
                    break;
                }
                let b = self.partial.remove(0);
                if self.private_prefix > 0 {
                    self.private_prefix -= 1
                } else {
                    out.push(b)
                }
            }
        }
        out
    }
}
impl Lease {
    pub(crate) fn begin(&self) -> bool {
        let s = self.0.state.lock().unwrap();
        let mut phase = self.1.lock().unwrap();
        let Phase::Queued(expected) = *phase else {
            return false;
        };
        if s.revision != expected {
            *phase = Phase::Quarantined;
            return false;
        }
        *phase = Phase::Writing;
        true
    }
    pub(crate) fn written(&self, ok: bool) {
        let mut phase = self.1.lock().unwrap();
        if matches!(*phase, Phase::Writing) {
            *phase = if ok {
                Phase::Released
            } else {
                Phase::Quarantined
            }
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut phase = self.1.lock().unwrap();
        if matches!(*phase, Phase::Waiting) {
            *phase = Phase::Released
        }
    }
}
impl Terminal {
    pub fn supported(&self) -> bool {
        self.lease.0.supported
    }
    pub fn status(&self) -> &'static str {
        if self.queue.is_closed() {
            return "disconnected";
        }
        match *self.lease.1.lock().unwrap() {
            Phase::Waiting => "pending",
            Phase::Queued(_) | Phase::Writing => "applying",
            Phase::Quarantined => "outcome_unknown",
            Phase::Released => "applied",
        }
    }
    pub fn preview(&self) -> (u64, String) {
        let s = self.lease.0.state.lock().unwrap();
        (s.revision, String::from_utf8_lossy(&s.tail).into_owned())
    }
    pub fn submit(
        &self,
        expected: u64,
        input: ss_credentials::SensitiveInput,
        submit: bool,
    ) -> bool {
        if !self.supported() || self.queue.is_closed() {
            return false;
        }
        let mut secret = input.into_protected();
        if secret.is_empty() || secret.chars().any(char::is_control) {
            return false;
        }
        let mut s = self.lease.0.state.lock().unwrap();
        let mut phase = self.lease.1.lock().unwrap();
        if expected != s.revision || !matches!(*phase, Phase::Waiting) {
            return false;
        }
        s.tail.zeroize();
        if !s.patterns.contains(&secret) {
            s.patterns.push(secret.clone())
        }
        *phase = Phase::Queued(expected);
        drop(phase);
        drop(s);
        if submit {
            secret.push_str(match self.ending {
                LineEnding::LF => "\n",
                LineEnding::CR => "\r",
                LineEnding::CRLF => "\r\n",
            });
        }
        let lease = Lease(self.lease.0.clone(), self.lease.1.clone(), None);
        self.queue
            .try_send(PortCommand::Secret(lease, secret))
            .is_ok()
    }
    pub async fn wait(&self) -> &'static str {
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(12);
        loop {
            let status = self.status();
            if status != "applying" {
                return status;
            }
            if tokio::time::Instant::now() >= end {
                self.cancel();
                return "outcome_unknown";
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    pub fn cancel(&self) {
        let mut phase = self.lease.1.lock().unwrap();
        *phase = match *phase {
            Phase::Waiting | Phase::Queued(_) | Phase::Released => Phase::Released,
            _ => Phase::Quarantined,
        };
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        self.cancel()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (Gate, Terminal, mpsc::Receiver<PortCommand>) {
        let gate = Gate::new(true);
        let (queue, rx) = mpsc::channel(1);
        let terminal = Terminal {
            queue,
            lease: gate.reserve().unwrap(),
            ending: LineEnding::CRLF,
        };
        (gate, terminal, rx)
    }

    #[test]
    fn stale_handoff_and_split_echo_across_release() {
        let (gate, t, mut rx) = setup();
        assert!(t.submit(
            0,
            ss_credentials::SensitiveInput::new("sample".into()).unwrap(),
            true
        ));
        let PortCommand::Secret(lease, bytes) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(bytes.as_str() == "sample\r\n");
        assert!(lease.begin());
        assert!(gate.receive(b"sam").is_empty());
        lease.written(true);
        assert_eq!(t.status(), "applied");
        assert_eq!(gate.receive(b"ple\r\nnext"), b"[redacted]\r\nnext");
    }

    #[test]
    fn stale_queued_write_and_write_error_never_return_to_shared_mode() {
        for changed in [false, true] {
            let (gate, t, mut rx) = setup();
            assert!(t.submit(
                0,
                ss_credentials::SensitiveInput::new("sample".into()).unwrap(),
                true
            ));
            let PortCommand::Secret(lease, _) = rx.try_recv().unwrap() else {
                panic!()
            };
            if changed {
                gate.receive(b"new prompt");
                assert!(!lease.begin());
            } else {
                assert!(lease.begin());
                lease.written(false);
            }
            drop(t);
            assert!(gate.busy());
            assert!(gate.reserve().is_none());
            assert!(gate.receive(b"private").is_empty());
        }
    }

    #[test]
    fn cancelled_queue_does_not_write_to_a_new_reservation() {
        let (gate, t, mut rx) = setup();
        assert!(t.submit(
            0,
            ss_credentials::SensitiveInput::new("sample".into()).unwrap(),
            true
        ));
        t.cancel();
        let next = gate.reserve().unwrap();
        let PortCommand::Secret(lease, _) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(!lease.begin());
        assert!(gate.busy());
        drop(next);
        assert!(!gate.busy());
        drop(rx);
        assert_eq!(t.status(), "disconnected");
    }
}
