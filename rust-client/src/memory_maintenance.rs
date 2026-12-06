//! Return wholly unused allocator pages between batches on their owner thread.
//! Live allocations and VM memory stay intact; this does not evict live pages.

use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::{Duration, Instant},
};

const THREAD_COLLECT_INTERVAL: Duration = Duration::from_millis(250);
const PROCESS_RELIEF_INTERVAL: Duration = Duration::from_secs(2);

fn try_claim_thread_interval(
    last: &Cell<Option<Instant>>,
    now: Instant,
    interval: Duration,
) -> bool {
    if last
        .get()
        .is_some_and(|before| now.saturating_duration_since(before) < interval)
    {
        false
    } else {
        last.set(Some(now));
        true
    }
}

struct ProcessIntervalGate {
    epoch: OnceLock<Instant>,
    next_due_ms: AtomicU64,
}

impl ProcessIntervalGate {
    const fn new() -> Self {
        Self {
            epoch: OnceLock::new(),
            next_due_ms: AtomicU64::new(0),
        }
    }

    fn try_claim(&self, now: Instant, interval: Duration) -> bool {
        let base = *self.epoch.get_or_init(|| now);
        let elapsed_ms =
            u64::try_from(now.saturating_duration_since(base).as_millis()).unwrap_or(u64::MAX);
        let interval_ms = u64::try_from(interval.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let mut due = self.next_due_ms.load(Ordering::Relaxed);
        loop {
            if elapsed_ms < due {
                return false;
            }
            let next = elapsed_ms.saturating_add(interval_ms);
            match self.next_due_ms.compare_exchange_weak(
                due,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(observed) => due = observed,
            }
        }
    }
}

pub(crate) fn between_batches() {
    configure_allocator_once();
    let now = Instant::now();
    thread_local! {
        static LAST_THREAD_COLLECT: Cell<Option<Instant>> = const { Cell::new(None) };
    }
    static PROCESS_RELIEF_GATE: ProcessIntervalGate = ProcessIntervalGate::new();

    if LAST_THREAD_COLLECT.with(|last| try_claim_thread_interval(last, now, THREAD_COLLECT_INTERVAL))
    {
        collect_thread_allocator();
    }
    if PROCESS_RELIEF_GATE.try_claim(now, PROCESS_RELIEF_INTERVAL) {
        relieve_os_allocator_zones();
    }
}

/// Return freed pages to the OS right away instead of after mimalloc's
/// default delay, and commit arena memory on demand. In live sessions the
/// delayed purge kept RSS climbing (about 2.6 MB/s in a busy game) with
/// memory that was already free; with immediate purging it stayed flat.
fn configure_allocator_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(configure_allocator);
}

#[cfg(all(feature = "allocator-mimalloc", not(feature = "system-allocator")))]
fn configure_allocator() {
    #[link(name = "mimalloc", kind = "static")]
    unsafe extern "C" {
        fn mi_option_set(option: i32, value: std::ffi::c_long);
    }
    // Option numbers from the pinned mimalloc v2 header (`mi_option_e`).
    const ARENA_EAGER_COMMIT: i32 = 4;
    const PURGE_DELAY: i32 = 15;
    // `ROVE_ALLOC_PURGE_DELAY_MS` overrides the purge delay (measurements).
    let purge_delay = std::env::var("ROVE_ALLOC_PURGE_DELAY_MS")
        .ok()
        .and_then(|v| v.trim().parse::<std::ffi::c_long>().ok())
        .filter(|ms| (0..=60_000).contains(ms))
        .unwrap_or(0);
    // SAFETY: plain integer options on the pinned allocator; safe at any time.
    unsafe {
        mi_option_set(PURGE_DELAY, purge_delay);
        mi_option_set(ARENA_EAGER_COMMIT, 0);
    }
}

#[cfg(any(not(feature = "allocator-mimalloc"), feature = "system-allocator"))]
fn configure_allocator() {}

#[cfg(all(feature = "allocator-mimalloc", not(feature = "system-allocator")))]
fn collect_thread_allocator() {
    #[link(name = "mimalloc", kind = "static")]
    unsafe extern "C" {
        fn mi_collect(force: bool);
    }
    // SAFETY: the pinned allocator exposes this no-argument heap operation.
    // It collects the calling thread's delayed frees and only unused pages.
    unsafe { mi_collect(false) };
}

#[cfg(any(not(feature = "allocator-mimalloc"), feature = "system-allocator"))]
fn collect_thread_allocator() {}

fn relieve_os_allocator_zones() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(
                zone: *mut libc::c_void,
                goal: libc::size_t,
            ) -> libc::size_t;
        }
        // SAFETY: Passing a null zone pointer with a goal of 0 advises all
        // registered macOS libmalloc zones to release wholly unused cached
        // pages back to the kernel without touching live allocations.
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim(0) advises glibc to return free top-of-heap pages
        // to the kernel while leaving all live allocations intact.
        unsafe {
            let _ = libc::malloc_trim(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_interval_gate_throttles_until_deadline() {
        let last = Cell::new(None);
        let start = Instant::now();
        assert!(try_claim_thread_interval(
            &last,
            start,
            THREAD_COLLECT_INTERVAL
        ));
        assert!(!try_claim_thread_interval(
            &last,
            start + Duration::from_millis(100),
            THREAD_COLLECT_INTERVAL
        ));
        assert!(try_claim_thread_interval(
            &last,
            start + THREAD_COLLECT_INTERVAL,
            THREAD_COLLECT_INTERVAL
        ));
    }

    #[test]
    fn process_interval_gate_allows_one_claim_per_two_second_window() {
        let gate = ProcessIntervalGate::new();
        let start = Instant::now();
        assert!(gate.try_claim(start, PROCESS_RELIEF_INTERVAL));
        assert!(!gate.try_claim(start, PROCESS_RELIEF_INTERVAL));
        assert!(!gate.try_claim(start + Duration::from_millis(1999), PROCESS_RELIEF_INTERVAL));
        assert!(gate.try_claim(start + PROCESS_RELIEF_INTERVAL, PROCESS_RELIEF_INTERVAL));
        assert!(!gate.try_claim(
            start + PROCESS_RELIEF_INTERVAL + Duration::from_millis(500),
            PROCESS_RELIEF_INTERVAL
        ));
    }

    #[test]
    fn between_batches_preserves_live_allocations_under_repeated_calls() {
        let mut live: Vec<Vec<u8>> = (0..16).map(|i| vec![i as u8 ^ 0x5a; 4096]).collect();
        let transient: Vec<Vec<u8>> = (0..32).map(|_| vec![0xa5u8; 16 * 1024]).collect();
        drop(transient);
        for _ in 0..8 {
            between_batches();
        }
        for (i, block) in live.iter_mut().enumerate() {
            assert!(block.iter().all(|&b| b == (i as u8 ^ 0x5a)));
            block[0] = i as u8;
        }
    }
}
