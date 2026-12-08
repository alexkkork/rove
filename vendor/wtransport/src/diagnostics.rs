//! Rove diagnostics: why the HTTP/3 driver ended a connection.
//!
//! The driver closes the QUIC connection itself on HTTP/3 protocol errors and
//! on a CLOSE_WEBTRANSPORT_SESSION capsule, so the application only ever sees
//! `LocallyClosed`. These notes keep the actual reason (numeric codes and
//! where it happened; never payload text beyond the peer's close reason
//! length) for the session report.

use std::sync::Mutex;

static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());
const MAX_NOTES: usize = 32;

/// Record a driver event (bounded).
pub fn note(text: String) {
    if let Ok(mut notes) = NOTES.lock() {
        if notes.len() < MAX_NOTES {
            notes.push(text);
        }
    }
}

/// Every recorded driver event since the last [`take_notes`], oldest first.
pub fn take_notes() -> Vec<String> {
    NOTES.lock().map(|mut notes| std::mem::take(&mut *notes)).unwrap_or_default()
}
