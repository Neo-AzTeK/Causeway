//! Work the native Vulkan backend could not serve. With the Vulkan backend a
//! draw or dispatch runs there or not at all: it is refused and counted here,
//! never handed to D3D12. The reason is logged where it was found.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static DRAWS: AtomicU64 = AtomicU64::new(0);
static DISPATCHES: AtomicU64 = AtomicU64::new(0);

/// Counts a draw the backend refused.
pub(crate) fn draw() {
    DRAWS.fetch_add(1, Relaxed);
}

/// Counts a dispatch the backend refused.
pub(crate) fn dispatch() {
    DISPATCHES.fetch_add(1, Relaxed);
}

/// Draws and dispatches refused since the last call.
pub(crate) fn take() -> (u64, u64) {
    (DRAWS.swap(0, Relaxed), DISPATCHES.swap(0, Relaxed))
}
