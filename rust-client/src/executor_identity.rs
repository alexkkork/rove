//! The identification headers the Unified Naming Convention asks `request`
//! to send (api/misc.md, "Headers"): `Rove-User-Identifier`, unique to the
//! user and the same on every computer, and `Rove-Fingerprint`, the user's
//! hardware identifier. Both are SHA-256 digests, so nothing raw leaves.
//!
//! A host that knows who the user is sets ROVE_USER_IDENTIFIER and
//! ROVE_FINGERPRINT (rove-web does, from the visitor's profile key, because
//! every web visitor shares the runner's hardware). Otherwise both come from
//! this machine's ID.
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

pub(crate) const USER_IDENTIFIER_HEADER: &str = "Rove-User-Identifier";
pub(crate) const FINGERPRINT_HEADER: &str = "Rove-Fingerprint";

pub(crate) fn user_identifier() -> &'static str {
    static VALUE: OnceLock<String> = OnceLock::new();
    VALUE.get_or_init(|| from_env("ROVE_USER_IDENTIFIER").unwrap_or_else(|| digest("rove-user-identifier", &machine_id())))
}

pub(crate) fn fingerprint() -> &'static str {
    static VALUE: OnceLock<String> = OnceLock::new();
    VALUE.get_or_init(|| from_env("ROVE_FINGERPRINT").unwrap_or_else(|| digest("rove-fingerprint", &machine_id())))
}

/// Upper-case hex SHA-256 of `domain:value`.
pub fn digest(domain: &str, value: &str) -> String {
    Sha256::digest(format!("{domain}:{value}").as_bytes())
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

/// A host-provided value, accepted only as header-safe text.
fn from_env(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty() && value.len() <= 128 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        .then(|| value.to_owned())
}

fn machine_id() -> String {
    os_machine_id()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| {
            // No machine ID available: the host name is the best stable stand-in.
            std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_default()
        })
}

#[cfg(target_os = "linux")]
fn os_machine_id() -> Option<String> {
    std::fs::read_to_string("/etc/machine-id")
        .or_else(|_| std::fs::read_to_string("/var/lib/dbus/machine-id"))
        .ok()
}

#[cfg(target_os = "macos")]
fn os_machine_id() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.contains("\"IOPlatformUUID\""))?;
    line.rsplit('"').nth(1).map(str::to_owned)
}

#[cfg(windows)]
fn os_machine_id() -> Option<String> {
    let out = std::process::Command::new("reg")
        .args(["query", r"HKLM\SOFTWARE\Microsoft\Cryptography", "/v", "MachineGuid"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().find(|l| l.contains("MachineGuid"))?.split_whitespace().last().map(str::to_owned)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn os_machine_id() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn identifiers_are_stable_header_safe_digests() {
        let a = super::fingerprint();
        let b = super::user_identifier();
        assert_eq!(a, super::fingerprint());
        assert_ne!(a, b);
        for v in [a, b] {
            assert!(v.len() == 64 || std::env::var("ROVE_FINGERPRINT").is_ok() || std::env::var("ROVE_USER_IDENTIFIER").is_ok());
            assert!(v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
        }
        assert_eq!(super::digest("x", "y"), super::digest("x", "y"));
        assert_ne!(super::digest("x", "y"), super::digest("z", "y"));
    }
}
