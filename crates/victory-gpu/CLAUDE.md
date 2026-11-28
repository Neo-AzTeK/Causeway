# victory-gpu: D3D12.X objects and GPU memory to host D3D12

| Topic | File in `src/` |
|-------|------|
| object header, function tables | `object.rs` |
| device, adapter, console model | `device.rs`, `dxgi.rs`, `console.rs` |
| host device, submission, per-list host state | `host.rs` |
| queues, fences, frame pacing | `queue.rs`, `fence.rs`, `frame.rs`; copy queue: `copyqueue.rs` |
| command lists, draw state, indirect | `list.rs`, `draw.rs`, `indirect.rs`, `signature.rs` |
| pipelines (made by workers, kept on disk) | `pipeline.rs`, `pipeline/` |
| translated-shader cache | `shader_cache.rs` (store: `victory-pipeline`) |
| descriptors, samplers, root signatures | `descriptor.rs`, `descriptor/host.rs`, `sampler.rs`, `root.rs` |
| heaps, resources | `resource.rs` |
| host copies of buffers, textures | `shadow.rs`, `texture.rs`; title writes: `watch.rs` |
| primitive types the host lacks, queries | `primitive.rs`, `query.rs` |
| debug captures, copy statistics | `capture.rs`, `copystat.rs` |

- A resource's GPU address is its CPU address. Title threads write that memory
  while the GPU runs: `Shadow::copy_back` must write back only the bytes
  shaders changed.
- `host.rs` runs one submission at a time, completed before the next is
  prepared; it waits for each unless `VICTORY_ASYNC=1` leaves the title's
  running (`Host::execute_title`, completed on the completer thread). Keep
  the order: copy-back first, then bottom-of-pipe writes, then the title's
  queue fence signals; anything reusing what a submission names calls
  `Host::settle` first.
- Layouts the title's inlined code reads are fixed: never reorder their fields
  or table slots.
- Debug code sits behind `feature = "diagnostics"`: also run clippy with
  `--all-features`. Its variables are in `docs/debugging.md`.

## Writing tests here

- Memory handed to `shadow`/`watch` (buffer view, `for_view`, `find`,
  `register`) is never a `Vec` or stack array: `shadow::loose` write-protects
  the 4 MiB window around it, and over the host heap that hangs (about every
  second run). Use `watch::tests::pool` or `watch::tests::owned_window`.
- Shader output a test reads from a host copy must not be copied over: any
  submission with a list bound to the page table (`crate::memory`, another
  test's, at random) brings every copy up to date, a copy of untracked memory
  (the C heap, where committed resources live in tests) whole, and a tracked
  one where its pages changed. Put the output in `watch::tests::pool` memory
  that nothing writes, let the test's own submission take it before the
  dispatch, and assert `!Shadow::stale` over it before reading.
- A hanging test: run the binary directly, `timeout 60 <exe> --test-threads=1
  <filters>`; the last `test name ...` line names the stuck one.
- No wall-clock bounds near a few milliseconds and no "consecutive" assertions
  on scheduled events (loaded hosts wake threads 15-30 ms late). Assert order
  and "not the time-out"; check a timing test under load (24 busy loops, 80
  runs) before merging.
- A test that needs the host GPU returns when `host()` is `None` and prints
  `skipped: no host GPU`. Capability paths use fake caps (`caps::reference`),
  never the real adapter.
