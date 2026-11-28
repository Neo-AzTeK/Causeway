//! `victory textures`: makes the texture store's entries
//! (`victory_gpu::store`, `docs/memory-design.md` "Textures detiled once,
//! kept on disk") that runs listed as wanted, from the game's files, with
//! no title running. A texture is pieces of loads; each worker keeps the
//! loads it read last, decoded, for the textures next to it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use anyhow::Result;
use victory_gpu::store::{Recipe, Store};

/// Reasons a texture was not made, printed this many times each at most.
const SAID: usize = 4;
/// Recipes a worker takes at a time.
const RUN: usize = 16;
/// Decoded loads a worker keeps.
const KEPT: usize = 64;

pub fn run(jobs: Option<usize>) -> Result<()> {
    let store = Store::open(victory_core::Config::load()?.cache_subdir("textures")?)?;
    let wanted = store.wanted();
    let listed = wanted.len();
    // In the order of their first load, so neighbours share a worker.
    let mut recipes: Vec<Recipe> = wanted.into_iter().filter(|r| !store.has(r)).collect();
    recipes.sort_by(|a, b| a.parts.first().map(|p| (&p.source, p.at)).cmp(&b.parts.first().map(|p| (&p.source, p.at))));
    println!("texture store {}: {listed} textures wanted, {} without an entry", store.dir().display(), recipes.len());
    // Contiguous runs of recipes per worker turn.
    let runs: Vec<&[Recipe]> = recipes.chunks(RUN).collect();
    let jobs = jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get())).max(1);
    let started = Instant::now();
    let next = AtomicUsize::new(0);
    let (made, host_bytes, disk_bytes, gone, refused) =
        (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let said = Mutex::new(BTreeMap::<String, usize>::new());
    let say = |why: String| {
        let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
        let n = said.entry(why.clone()).or_default();
        *n += 1;
        if *n <= SAID {
            println!("  not made: {why}");
        }
    };
    std::thread::scope(|s| {
        for _ in 0..jobs.min(runs.len().max(1)) {
            s.spawn(|| {
                let mut kept: VecDeque<(Vec<u8>, Option<Vec<u8>>)> = VecDeque::new();
                while let Some(run) = runs.get(next.fetch_add(1, Relaxed)) {
                    for recipe in *run {
                        let mut unread = false;
                        let read = |key: &[u8], at: u64, out: &mut [u8]| {
                            let i = match kept.iter().position(|(k, _)| k == key) {
                                Some(i) => i,
                                None => {
                                    kept.push_front((key.to_vec(), victory_hle::modules::dstorage::read_again(key)));
                                    kept.truncate(KEPT);
                                    0
                                }
                            };
                            let bytes = kept[i].1.as_deref().and_then(|b| b.get(at as usize..at as usize + out.len()));
                            match bytes {
                                Some(b) => out.copy_from_slice(b),
                                None => unread = true,
                            }
                            bytes.is_some()
                        };
                        let built = Store::build(recipe, read);
                        if unread {
                            gone.fetch_add(1, Relaxed);
                            say("a load's file changed since, or does not read".into());
                            continue;
                        }
                        let put = built
                            .and_then(|bytes| store.put(recipe, &bytes, None).map(|n| (bytes.len(), n)).map_err(|e| e.to_string()));
                        match put {
                            Ok((host, disk)) => {
                                made.fetch_add(1, Relaxed);
                                host_bytes.fetch_add(host as u64, Relaxed);
                                disk_bytes.fetch_add(disk as u64, Relaxed);
                            }
                            Err(why) => {
                                refused.fetch_add(1, Relaxed);
                                say(why);
                            }
                        }
                    }
                }
            });
        }
    });
    let mb = |a: &AtomicU64| a.load(Relaxed) as f64 / 1e6;
    println!(
        "made {} entries ({:.0} MB of host bytes, {:.0} MB on disk) in {:.1} s with {jobs} threads; \
         {} not made (file changed or unreadable), {} refused",
        made.load(Relaxed),
        mb(&host_bytes),
        mb(&disk_bytes),
        started.elapsed().as_secs_f64(),
        gone.load(Relaxed),
        refused.load(Relaxed),
    );
    Ok(())
}
