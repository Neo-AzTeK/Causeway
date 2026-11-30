# recording-cost

rank: 29  
status: open (step 3: tables and `serve_textures` first)

**Effect:** on the Linux laptop a world frame takes tens of seconds. Most
of it is CPU work of ours: recording draws on the title's threads, then
preparing each submission one at a time; the GPU's own part is small.
Rank is a placeholder for the owner.

**How sure:** only instrumented runs so far, whose frames were all captured
with target dumps, probes and DRED notes; those inflate both parts. The
recording timer (`list::with_state_as`) sums the calls of every title
thread, so it is not wall time.

## Plan (in order; measure before changing)

1. [x] **Split the recording timer** (diagnostics): of a draw or dispatch,
       the tables and their views (`State::tables`), making textures
       readable (`readable`), heap textures (`serve_textures`), the rest.
       Logged per frame beside the `recording per frame` line.
2. [~] **A clean timing run**: no capture, `VICTORY_D3D12_DRED=0`,
       `VICTORY_WS_FAULTS=1` (page faults by code: how much is swap). Kept
       as the baseline for `cargo xtask compare`. s-rec-1 (stopped by the
       owner a few minutes into the world): `bind` is nearly all of
       recording, most of it in indirect calls; within it the tables'
       views and `serve_textures` share most, either one leading by frame;
       making textures readable is smaller; pipeline lookups and probes
       are negligible. Page faults by code not read yet. Until 9ced05e
       `--quiet` checked nothing on Linux (stubs): earlier runs were never
       quiet-checked. Quiet pair on one build, s-base-on-2 against
       s-base-off-2 (`VICTORY_OFF=gpu_upload`): within noise on every speed
       metric. s-base-on-2, steady medians: preparing 8.2 s (refresh
       batches 3.3 s, last batch 1.3 s, GPU writes 1.0 s, heap texture
       uploads 0.9 s); recording tables 2.4 s, indirect 2.4 s, heap
       textures 0.3 s. Heap texture uploads swing with the scene (4.7 s in
       the short s-base-on-1).
3. [ ] Pick the largest part from 2 and change one thing at a time,
       each with before and after numbers (CONTRIBUTING). Candidates:
   - [ ] **Views created per frame**: keep host descriptors across frames
         by the title's descriptor words and copy them
         (`CopyDescriptorsSimple`) instead of creating them; fresh tables
         cached across lists, not only within one.
   - [ ] **Lock contention in `watch.rs`**: the guard lock is held long
         while title threads wait on it; shorter critical sections or one
         lock per address range.
   - [ ] **`serve_textures` on every heap-indexing draw**: once per heap
         per submission may do.
4. [ ] Outside recording, after it:
   - [ ] Submissions: each one prepared, waited and copied back alone;
         measure `VICTORY_MERGE=1` and `VICTORY_ASYNC=1` against the
         baseline.
   - [ ] Refresh volume: most refreshed copies are unchanged
         (`VICTORY_COUNT_CHANGED=1`; `memory-misses`).
   - [ ] Texture uploads: detiling on the GPU waits per batch; fewer
         waited submissions.
   - [ ] A refused shader translates again every run (`cached=false`):
         cache refusals.
   - [~] Memory footprint: our buffer copies and host textures push the
         title's memory to swap on a 15 GB machine. Buffer copies now go
         in GPU upload heaps where offered (`crate::upload`,
         `VICTORY_OFF=gpu_upload` to compare). Their CPU reads go through
         GPU readbacks: the copy-back grew (s-gpuup-1 against s-budget-1,
         not a like-for-like pair: other switches). `upload::read_many`
         now reads marked pages, compared runs and snapshot gaps several
         ranges per list (1acab44). s-batch-1 against s-gpuup-1, world
         frames with reads: waits per frame 1796 mean, 11377 max, down to
         408 and 898; read-back time 459 ms to 133 ms mean (s-batch-1 was
         not quiet and s-gpuup-1 had captures: counts are evidence, times
         are not). Left: one wait per declared range copied back
         (`host.rs` per-range loop) and per snapshot call (`writing`).
         Quiet pair (step 2): on and off within noise; 360 waits, 118 ms
         per frame left: not worth batching yet.
   - [ ] Heap texture uploads (GPU way) are nearly all filling the upload
         buffer from title memory, 10-20 MB/s (e9da9c7 split; buffers come
         from the pool). s-fill-1 (quiet, f7fad19, world 35 lines, ended
         by itself ~8 min in): the fill is all tracked memory
         (`Changed::Mapped`), read ahead 0 MB; 4-17 MB/s. Steady medians:
         heap texture uploads 3.6 s (0.9 s in s-base-on-2: scene), lazy
         reads up to 12.6 s per frame line, all callers. No hard faults or
         working-set faults: not swap. The lazy decode is cached
         (`lazy::Load::decoded`). Next: s-fill-2 (065f661) splits the fill
         by copy path (one copy, through `read_lazy`, in pieces) and
         `read_lazy`'s pages (from loads, filled first, memory alone) on a
         "tracked memory fills by copy" line.

## Notes

- Runs: the world needs the `world-white` branch (watchdog hold, single
  back edges) and vkd3d-proton master in the prefix; output outside the
  repository (`~/victory-data/runs`).
