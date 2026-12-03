use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Mutex;

fn validate_spirv(words: &[u32]) -> Result<(), String> {
    let mut child = Command::new("spirv-val")
        .args(["--target-env", "vulkan1.3", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn spirv-val: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let _ = stdin.write_all(&bytes);
    }
    let out = child.wait_with_output().map_err(|e| format!("wait spirv-val: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr);
        Err(msg.trim().to_owned())
    }
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: check_spirv_dir <gfx10_dir|file.bin>");
    if dir.ends_with(".bin") {
        let path = std::path::Path::new(&dir);
        let name = path.file_name().unwrap().to_string_lossy();
        let bytes = std::fs::read(path).expect("read");
        let spv = if name.starts_with("compute_") {
            victory_shader::emit::translate_compute_spirv(&bytes)
        } else if name.starts_with("vertex_") {
            victory_shader::emit::translate_vertex_spirv(&bytes)
        } else if name.starts_with("mesh_") {
            victory_shader::emit::translate_mesh_spirv(&bytes)
        } else {
            victory_shader::emit::translate_pixel_spirv(&bytes)
        }
        .expect("translate");
        println!("val={:?}", validate_spirv(&spv.words));
        let mut child = Command::new("spirv-dis")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let raw: Vec<u8> = spv.words.iter().flat_map(|w| w.to_le_bytes()).collect();
        child.stdin.take().unwrap().write_all(&raw).unwrap();
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        for (i, line) in text.lines().enumerate() {
            println!("{:4}: {line}", i + 1);
        }
        return;
    }
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "bin"))
        .collect();
    entries.sort();

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
    let chunk_size = (entries.len() / threads).max(1);

    let total = Mutex::new(0usize);
    let translated = Mutex::new(0usize);
    let valid = Mutex::new(0usize);
    let unsupported: Mutex<BTreeMap<String, (usize, String)>> = Mutex::new(BTreeMap::new());
    let val_errors: Mutex<BTreeMap<String, (usize, String)>> = Mutex::new(BTreeMap::new());

    let (total_r, trans_r, valid_r, unsup_r, val_r) = (&total, &translated, &valid, &unsupported, &val_errors);
    std::thread::scope(|s| {
        for chunk in entries.chunks(chunk_size) {
            s.spawn(move || {
                let mut l_total = 0usize;
                let mut l_translated = 0usize;
                let mut l_valid = 0usize;
                let mut l_unsup: BTreeMap<String, (usize, String)> = BTreeMap::new();
                let mut l_val: BTreeMap<String, (usize, String)> = BTreeMap::new();
                for path in chunk {
                    let name = path.file_name().unwrap().to_string_lossy().to_string();
                    let bytes = std::fs::read(path).expect("read shader");
                    l_total += 1;
                    let res = if name.starts_with("compute_") {
                        victory_shader::emit::translate_compute_spirv(&bytes)
                    } else if name.starts_with("vertex_") {
                        victory_shader::emit::translate_vertex_spirv(&bytes)
                    } else if name.starts_with("mesh_") {
                        victory_shader::emit::translate_mesh_spirv(&bytes)
                    } else if name.starts_with("pixel_") {
                        victory_shader::emit::translate_pixel_spirv(&bytes)
                    } else {
                        continue;
                    };
                    match res {
                        Ok(spv) => {
                            l_translated += 1;
                            match validate_spirv(&spv.words) {
                                Ok(()) => l_valid += 1,
                                Err(e) => {
                                    let key = e.split(':').take(2).collect::<Vec<_>>().join(":");
                                    let entry = l_val.entry(key).or_insert((0, format!("{name}: {e}")));
                                    entry.0 += 1;
                                }
                            }
                        }
                        Err(e) => {
                            let st = e.to_string();
                            let key = st.split(": ").last().unwrap_or(&st).to_owned();
                            let entry = l_unsup.entry(key).or_insert((0, name));
                            entry.0 += 1;
                        }
                    }
                }
                *total_r.lock().unwrap() += l_total;
                *trans_r.lock().unwrap() += l_translated;
                *valid_r.lock().unwrap() += l_valid;
                {
                    let mut u = unsup_r.lock().unwrap();
                    for (k, (cnt, ex)) in l_unsup {
                        let e = u.entry(k).or_insert((0, ex));
                        e.0 += cnt;
                    }
                }
                {
                    let mut v = val_r.lock().unwrap();
                    for (k, (cnt, ex)) in l_val {
                        let e = v.entry(k).or_insert((0, ex));
                        e.0 += cnt;
                    }
                }
            });
        }
    });

    let total = *total.lock().unwrap();
    let translated = *translated.lock().unwrap();
    let valid = *valid.lock().unwrap();
    println!("total={total} translated={translated} spirv_val_ok={valid} spirv_val_fail={}", translated - valid);
    println!("\n=== Unsupported ({}) ===", unsupported.lock().unwrap().len());
    let mut uvec: Vec<_> = unsupported.into_inner().unwrap().into_iter().collect();
    uvec.sort_by(|a, b| b.1.0.cmp(&a.1.0));
    for (k, (cnt, ex)) in uvec.iter().take(25) {
        println!("  {cnt:4}x  {k}  (e.g. {ex})");
    }
    println!("\n=== spirv-val failures ({}) ===", val_errors.lock().unwrap().len());
    let mut vvec: Vec<_> = val_errors.into_inner().unwrap().into_iter().collect();
    vvec.sort_by(|a, b| b.1.0.cmp(&a.1.0));
    for (_, (cnt, ex)) in vvec.iter().take(25) {
        println!("  {cnt:4}x  {ex}");
    }
}
