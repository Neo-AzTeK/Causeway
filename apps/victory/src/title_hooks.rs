//! Installs the title's announcements (`victory_gpu::announce`): detours at
//! the sites `victory_game::hooks` lists for the build, each only if the
//! image's bytes there are the expected ones. With another build, an
//! unmatched site, `VICTORY_OFF=title_hooks` or no `VICTORY_TITLE_HOOKS=1`
//! (hooks are opt-in until one measures better), nothing is patched and
//! detection does the work.

use victory_game::hooks::{self, Site};
use victory_loader::detour::{self, Regs};

/// `flush_range(address, len)`: the title wrote those bytes.
unsafe extern "C" fn flush_range(regs: *mut Regs) {
    // SAFETY: the thunk's saved registers.
    let r = unsafe { &*regs };
    let (at, len) = (r.rcx as usize, r.rdx as usize);
    if let Some(end) = at.checked_add(len) {
        victory_gpu::announce::written(at..end);
    }
}

/// Hooks the sites of `build` in the image mapped at `base`, before any
/// title code runs. Returns how many were hooked.
pub fn install(base: usize, build: Option<&victory_game::KnownBuild>) -> usize {
    let Some(build) = build else { return 0 };
    // Off unless asked for: the heap flush hook measured worse than
    // detection (docs/TODO/title-hooks.md, step 4).
    let asked = std::env::var_os("VICTORY_TITLE_HOOKS").is_some_and(|v| v != "0");
    if !asked || !victory_gpu::announce::enabled() {
        println!("title hooks    off");
        return 0;
    }
    let routines: [(usize, detour::Before); 1] = [(hooks::heap::FLUSH_RANGE, flush_range)];
    let sites = hooks::sites(build);
    let mut done = 0;
    for (index, routine) in routines {
        let Some(site) = sites.get(index) else { continue };
        if hook(base, site, routine) {
            done += 1;
        }
    }
    println!("title hooks    {done} of {} hooked", routines.len());
    done
}

fn hook(base: usize, site: &Site, routine: detour::Before) -> bool {
    let read = |rva: usize, len: usize| {
        // SAFETY: the mapped image; the site's rva lies in its code.
        Some(unsafe { std::slice::from_raw_parts((base + rva) as *const u8, len) }.to_vec())
    };
    if let Err(why) = hooks::verify(site, read) {
        println!("title hooks    skipped {}: {why:?}", site.name);
        return false;
    }
    let entry = base + site.rva;
    // SAFETY: the image is mapped, its imports are bound and no title code
    // has run yet; the prologue was checked just above.
    match unsafe { detour::hook_entry(entry, site.prologue, routine) } {
        Ok(()) => true,
        Err(e) => {
            println!("title hooks    skipped {}: {e}", site.name);
            false
        }
    }
}
