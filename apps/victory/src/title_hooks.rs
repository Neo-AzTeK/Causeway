//! Installs the title's announcements (`victory_gpu::announce`): detours at
//! the sites `victory_game::hooks` lists for the build, all or none. Every
//! site's bytes in the image are checked against the expected prologue
//! before anything is written; if one differs, none is placed and detection
//! does the work. With another build, `VICTORY_OFF=title_hooks` or no
//! `VICTORY_TITLE_HOOKS=1` (hooks are opt-in until they measure better),
//! nothing is patched either.

use victory_game::hooks::{self, Site};
use victory_loader::detour;

mod heap;

/// Hooks the sites of `build` in the image mapped at `base`, before any
/// title code runs. Returns how many were hooked.
pub fn install(base: usize, build: Option<&victory_game::KnownBuild>) -> usize {
    let Some(build) = build else { return 0 };
    // Off unless asked for (docs/TODO/title-hooks.md).
    let asked = std::env::var_os("VICTORY_TITLE_HOOKS").is_some_and(|v| v != "0");
    if !asked || !victory_gpu::announce::enabled() {
        println!("title hooks    off");
        return 0;
    }
    let sites = hooks::sites(build);
    let Some(layout) = hooks::heap_layout(build).filter(|_| sites.len() == hooks::heap::COUNT)
    else {
        println!("title hooks    none for this build");
        return 0;
    };
    // All or none: every site is checked before one is written.
    for site in &sites {
        if let Err(why) = check(base, site) {
            println!("title hooks    none placed: {}: {why:?}", site.name);
            return 0;
        }
    }
    heap::set_image(*layout, base);
    let routines = heap::routines();
    let mut done = 0;
    for (index, site) in sites.iter().enumerate() {
        let entry = base + site.rva;
        // SAFETY: the image is mapped, its imports are bound and no title
        // code has run yet; the prologue was checked just above.
        match unsafe {
            detour::hook_replace(entry, site.prologue, site.rip_relative, routines[index])
        } {
            Ok(original) => {
                heap::set_original(index, original);
                done += 1;
            }
            Err(e) => {
                // The detours placed stay, passing every call on: they
                // announce nothing until all are in.
                println!(
                    "title hooks    {done} of {} placed, then {} failed: {e}",
                    sites.len(),
                    site.name
                );
                return done;
            }
        }
    }
    heap::all_in();
    println!("title hooks    {done} of {} hooked", sites.len());
    // The heap's reservations: detection stays on them, and a diagnostics
    // build checks what the announcements cover of what faults mark.
    victory_gpu::announce::claim(hooks::heap::GRAPHICS_HEAP_FLAGS, victory_gpu::announce::Claim::Coverage);
    done
}

fn check(base: usize, site: &Site) -> Result<(), hooks::Skip> {
    let read = |rva: usize, len: usize| {
        // SAFETY: the mapped image; the site's rva lies in its code.
        Some(unsafe { std::slice::from_raw_parts((base + rva) as *const u8, len) }.to_vec())
    };
    hooks::verify(site, read)
}
