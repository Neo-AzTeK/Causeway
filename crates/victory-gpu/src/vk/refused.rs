//! Work the native Vulkan backend could not serve. With the Vulkan backend a
//! draw or dispatch runs there or not at all: it is refused and counted here,
//! never handed to D3D12. A draw's reason is logged where it was found; a
//! dispatch's is counted here by reason, and its first 10 are logged.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static DRAWS: AtomicU64 = AtomicU64::new(0);
static DISPATCHES: AtomicU64 = AtomicU64::new(0);
static LOGGED_DISPATCHES: AtomicU64 = AtomicU64::new(0);
/// Dispatches refused since the last [`take`], by reason.
static DISPATCH_REASONS: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());

/// Counts a draw the backend refused.
pub(crate) fn draw() {
    DRAWS.fetch_add(1, Relaxed);
}

/// Counts a dispatch the backend refused for `why`, logging the first 10.
pub(crate) fn dispatch(pipeline: &str, why: &'static str) {
    DISPATCHES.fetch_add(1, Relaxed);
    *DISPATCH_REASONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(why)
        .or_default() += 1;
    if LOGGED_DISPATCHES.fetch_add(1, Relaxed) < 10 {
        tracing::warn!(pipeline, reason = why, "native Vulkan dispatch refused");
    }
}

/// Draws and dispatches refused since the last call, and the dispatches'
/// reasons as `reason=count` pairs, largest first.
pub(crate) fn take() -> (u64, u64, String) {
    let reasons = std::mem::take(&mut *DISPATCH_REASONS.lock().unwrap_or_else(|e| e.into_inner()));
    let mut reasons: Vec<_> = reasons.into_iter().collect();
    reasons.sort_by_key(|a| std::cmp::Reverse(a.1));
    let reasons = reasons
        .iter()
        .map(|(why, n)| format!("{why}={n}"))
        .collect::<Vec<_>>()
        .join(", ");
    (DRAWS.swap(0, Relaxed), DISPATCHES.swap(0, Relaxed), reasons)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_lists_dispatch_reasons_largest_first() {
        take();
        dispatch("a", "no SPIR-V");
        dispatch("b", "table not bound");
        dispatch("c", "table not bound");
        let (_, dispatches, reasons) = take();
        assert_eq!(dispatches, 3);
        assert_eq!(reasons, "table not bound=2, no SPIR-V=1");
        assert_eq!(take().2, "");
    }
}
