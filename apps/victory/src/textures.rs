//! `victory textures`: makes the texture store's entries
//! (`victory_gpu::store`, `docs/memory-design.md` "Textures detiled once,
//! kept on disk") that runs listed as wanted, from the game's files, with
//! no title running. Each load is read and decoded once for all the
//! textures in it; loads are shared out between worker threads.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use anyhow::Result;
use victory_gpu::store::{Recipe, Store};

/// Reasons a texture was not made, printed this many times each at most.
const SAID: usize = 4;

pub fn run(jobs: Option<usize>) -> Result<()> {
    let store = Store::open(victory_core::Config::load()?.cache_subdir("textures")?)?;
    let wanted = store.wanted();
    let listed = wanted.len();
    let mut loads: BTreeMap<Vec<u8>, Vec<Recipe>> = BTreeMap::new();
    for recipe in wanted.into_iter().filter(|r| !store.has(r)) {
        loads.entry(recipe.source.clone()).or_default().push(recipe);
    }
    let missing: usize = loads.values().map(Vec::len).sum();
    println!(
        "texture store {}: {listed} textures wanted, {missing} without an entry, in {} loads",
        store.dir().display(),
        loads.len()
    );
    let loads: Vec<(Vec<u8>, Vec<Recipe>)> = loads.into_iter().collect();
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
        for _ in 0..jobs.min(loads.len().max(1)) {
            s.spawn(|| {
                while let Some((key, recipes)) = loads.get(next.fetch_add(1, Relaxed)) {
                    let Some(load) = victory_hle::modules::dstorage::read_again(key) else {
                        gone.fetch_add(recipes.len() as u64, Relaxed);
                        say("its file changed since, or does not read".into());
                        continue;
                    };
                    for recipe in recipes {
                        let put = Store::build(recipe, &load)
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
