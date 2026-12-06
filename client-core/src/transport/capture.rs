//! An optional observer of every application message this client sends and
//! receives on the game connection, after QUIC/TLS decryption: reliable
//! channel messages (one length-framed message each) and unreliable
//! datagrams. Used by the "save game" session to record the whole session.
//!
//! Off by default: one relaxed atomic load per message when nothing is
//! installed.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, RwLock,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Received,
    Sent,
}

/// One observed message.
#[derive(Clone, Copy, Debug)]
pub enum Message<'a> {
    /// A whole message on a reliable channel stream.
    Reliable {
        application: u8,
        channel: u32,
        payload: &'a [u8],
    },
    /// One application datagram (possibly a fragment), with the wire id the
    /// channel control frames map to an application/channel pair.
    Datagram {
        wire_id: u32,
        sequence: u64,
        total: u64,
        offset: u64,
        payload: &'a [u8],
    },
}

pub trait Sink: Send + Sync {
    fn record(&self, direction: Direction, message: Message<'_>);
}

static ON: AtomicBool = AtomicBool::new(false);
static SINK: RwLock<Option<Arc<dyn Sink>>> = RwLock::new(None);

/// Install (Some) or remove (None) the process-wide observer.
pub fn set_sink(sink: Option<Arc<dyn Sink>>) {
    let on = sink.is_some();
    if let Ok(mut slot) = SINK.write() {
        *slot = sink;
    }
    ON.store(on, Ordering::Release);
}

#[inline]
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

#[inline]
pub fn record(direction: Direction, message: Message<'_>) {
    if !enabled() {
        return;
    }
    let sink = SINK.read().ok().and_then(|slot| slot.clone());
    if let Some(sink) = sink {
        sink.record(direction, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Collect(Mutex<Vec<(Direction, u8, u32, Vec<u8>)>>);
    impl Sink for Collect {
        fn record(&self, direction: Direction, message: Message<'_>) {
            if let Message::Reliable { application, channel, payload } = message {
                self.0.lock().unwrap().push((direction, application, channel, payload.to_vec()));
            }
        }
    }

    #[test]
    fn records_only_while_a_sink_is_installed() {
        record(Direction::Sent, Message::Reliable { application: 4, channel: 1, payload: &[1] });
        let sink = Arc::new(Collect(Mutex::new(Vec::new())));
        set_sink(Some(sink.clone()));
        record(Direction::Received, Message::Reliable { application: 4, channel: 2, payload: &[131, 1] });
        set_sink(None);
        record(Direction::Sent, Message::Reliable { application: 4, channel: 1, payload: &[2] });
        assert_eq!(*sink.0.lock().unwrap(), vec![(Direction::Received, 4, 2, vec![131, 1])]);
    }
}
