//! The last Vulkan queue operations, named (diagnostics builds): what each
//! submission carried, so that a wait that times out, fails or takes over
//! [`SLOW`] logs the work in flight instead of only "timeout"
//! (`docs/TODO/vk-intro-freeze.md`). Draws and dispatches gather in a lane
//! until their batch is submitted; one-shots and the present name
//! themselves. A successful wait marks what it covered as done, so the log
//! shows which submissions had not completed when the queue stopped.
//!
//! Outside diagnostics builds every call here is empty.

use std::time::Instant;

/// A wait longer than this is logged with the journal, even if it ends well.
#[cfg(feature = "diagnostics")]
const SLOW: std::time::Duration = std::time::Duration::from_secs(2);

/// Which batch a draw or dispatch is recorded into.
#[derive(Clone, Copy)]
pub(super) enum Lane {
    Graphics,
    Compute,
}

/// Notes a draw of `pipeline` into render target `target`, recorded into the
/// graphics batch.
pub(crate) fn draw(pipeline: &str, target: usize) {
    #[cfg(feature = "diagnostics")]
    imp::note(Lane::Graphics, || format!("{pipeline} -> rt {target:#x}"));
    #[cfg(not(feature = "diagnostics"))]
    let _ = (pipeline, target);
}

/// Notes a dispatch of compute `key` over `groups`, recorded into the
/// compute batch.
pub(super) fn dispatch(key: &[u8; 32], groups: [u32; 3], images: usize) {
    #[cfg(feature = "diagnostics")]
    imp::note(Lane::Compute, || {
        let k: String = key[..8].iter().map(|b| format!("{b:02x}")).collect();
        format!("compute {k} {groups:?} images {images}")
    });
    #[cfg(not(feature = "diagnostics"))]
    let _ = (key, groups, images);
}

/// Records a submission: a batch takes its lane's notes, anything else is
/// named by `what`. Returns its sequence number (0 outside diagnostics).
pub(super) fn submitted(lane: Option<Lane>, what: impl FnOnce() -> String) -> u64 {
    #[cfg(feature = "diagnostics")]
    return imp::submitted(lane, what);
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = (lane, what);
        0
    }
}

/// Records the end of a wait at `site` begun at `start`: on success within
/// [`SLOW`], every submission up to `through` (all, for `None`: a queue
/// drain) is done; otherwise the journal is logged.
pub(super) fn waited(site: &'static str, start: Instant, ok: bool, through: Option<u64>) {
    #[cfg(feature = "diagnostics")]
    imp::waited(site, start, ok, through);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (site, start, ok, through);
}

/// The sequence number of the last one-shot submit (the one
/// `oneshot_fence` stands for).
pub(super) fn set_last_oneshot(seq: u64) {
    #[cfg(feature = "diagnostics")]
    imp::LAST_ONESHOT.store(seq, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = seq;
}

/// See [`set_last_oneshot`].
pub(super) fn last_oneshot() -> u64 {
    #[cfg(feature = "diagnostics")]
    return imp::LAST_ONESHOT.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    0
}

#[cfg(feature = "diagnostics")]
mod imp {
    use std::collections::{BTreeMap, VecDeque};
    use std::fmt::Write as _;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
    use std::time::Instant;

    use super::{Lane, SLOW};

    /// Submissions kept.
    const KEEP: usize = 32;
    /// Distinct notes kept per batch; the rest are only counted.
    const NOTES: usize = 12;

    pub(super) static LAST_ONESHOT: AtomicU64 = AtomicU64::new(0);
    static SEQ: AtomicU64 = AtomicU64::new(0);
    static DUMPS: AtomicUsize = AtomicUsize::new(0);

    /// What a batch has recorded since its last submit.
    #[derive(Default)]
    struct Pending {
        items: u32,
        notes: BTreeMap<String, u32>,
    }

    struct Entry {
        seq: u64,
        at: Instant,
        what: String,
        done: bool,
    }

    static GRAPHICS: Mutex<Pending> = Mutex::new(Pending {
        items: 0,
        notes: BTreeMap::new(),
    });
    static COMPUTE: Mutex<Pending> = Mutex::new(Pending {
        items: 0,
        notes: BTreeMap::new(),
    });
    static RING: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

    fn lane(l: Lane) -> std::sync::MutexGuard<'static, Pending> {
        let m = match l {
            Lane::Graphics => &GRAPHICS,
            Lane::Compute => &COMPUTE,
        };
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ring() -> std::sync::MutexGuard<'static, VecDeque<Entry>> {
        RING.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn note(l: Lane, what: impl FnOnce() -> String) {
        let mut p = lane(l);
        p.items += 1;
        let what = what();
        if p.notes.len() < NOTES || p.notes.contains_key(&what) {
            *p.notes.entry(what).or_default() += 1;
        }
    }

    pub(super) fn submitted(l: Option<Lane>, what: impl FnOnce() -> String) -> u64 {
        let what = match l {
            None => what(),
            Some(l) => {
                let p = std::mem::take(&mut *lane(l));
                let kind = match l {
                    Lane::Graphics => "graphics batch",
                    Lane::Compute => "compute batch",
                };
                let mut s = format!("{kind}: {} items", p.items);
                for (n, (note, count)) in p.notes.iter().enumerate() {
                    let _ = write!(s, "{} {note} x{count}", if n == 0 { ":" } else { ";" });
                }
                let shown: u32 = p.notes.values().sum();
                if shown < p.items {
                    let _ = write!(s, "; {} more", p.items - shown);
                }
                s
            }
        };
        let seq = SEQ.fetch_add(1, Relaxed) + 1;
        let mut r = ring();
        if r.len() == KEEP {
            r.pop_front();
        }
        r.push_back(Entry {
            seq,
            at: Instant::now(),
            what,
            done: false,
        });
        seq
    }

    #[cfg(test)]
    pub(super) fn text(seq: u64) -> Option<String> {
        ring().iter().find(|e| e.seq == seq).map(|e| e.what.clone())
    }

    pub(super) fn waited(site: &'static str, start: Instant, ok: bool, through: Option<u64>) {
        let took = start.elapsed();
        if ok && took < SLOW {
            let last = through.unwrap_or(u64::MAX);
            for e in ring().iter_mut().filter(|e| e.seq <= last) {
                e.done = true;
            }
            return;
        }
        // The first 5, then one in 50: a wedged queue fails every wait.
        let n = DUMPS.fetch_add(1, Relaxed);
        if n >= 5 && !n.is_multiple_of(50) {
            return;
        }
        let now = Instant::now();
        let r = ring();
        let pending = r.iter().filter(|e| !e.done).count();
        let mut s = String::new();
        for e in r.iter() {
            let age = now.duration_since(e.at).as_millis();
            let state = if e.done { "done" } else { "PENDING" };
            let _ = write!(s, "\n  #{} {state} {age} ms ago: {}", e.seq, e.what);
        }
        drop(r);
        let mut queued = String::new();
        for (name, l) in [("graphics", Lane::Graphics), ("compute", Lane::Compute)] {
            let p = lane(l);
            if p.items > 0 {
                let _ = write!(queued, " {name} {} items not submitted;", p.items);
            }
        }
        tracing::warn!(
            site,
            ok,
            ms = took.as_millis() as u64,
            pending,
            through,
            dump = n + 1,
            "native Vulkan wait failed or slow; the last submissions, oldest first:{s}\n {queued}"
        );
    }
}

#[cfg(all(test, feature = "diagnostics"))]
mod tests {
    use super::*;

    #[test]
    fn a_batch_names_its_draws() {
        draw("[a]", 0x10);
        draw("[a]", 0x10);
        draw("[b]", 0x20);
        let seq = submitted(Some(Lane::Graphics), String::new);
        assert_eq!(
            imp::text(seq).as_deref(),
            Some("graphics batch: 3 items: [a] -> rt 0x10 x2; [b] -> rt 0x20 x1")
        );
    }
}
