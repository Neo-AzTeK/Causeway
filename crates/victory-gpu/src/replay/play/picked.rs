//! Which heap slots each draw and dispatch took, measured: `--picked`.
//! Translated shaders mark every view they take from the heap at a computed
//! index (`victory_shader::emit`, "Read marks") in the host's bitmap
//! ([`crate::shadow::VIEW_MARKS_NAME`]). The frame is run with that bitmap's
//! read bits cleared before each command that binds it and copied out after:
//! what the command picked, not what a root constant may lead to.

use super::edit::PROBE;
use super::*;

/// The upload buffer of zeros the read bits are cleared from.
const ZEROS: u32 = u32::MAX - 4;

/// Of the bitmap: where its read bits start, in bytes.
const READS_AT: u64 = (victory_shader::emit::VIEW_WRITE_BITS / 8) as u64;

/// The most bytes the copies may take in all.
const MOST: u64 = 2 << 30;

/// Heap slots each command took: by list (place in the frame) and command.
pub type Picked = HashMap<(u32, usize), Vec<u32>>;

const COMMON: u32 = 0;
const UNORDERED_ACCESS: u32 = 0x8;
const COPY_DEST: u32 = 0x400;
const COPY_SOURCE: u32 = 0x800;

fn transition(res: u32, before: u32, after: u32) -> Barrier {
    Barrier::Transition {
        flags: 0,
        res,
        sub: ALL,
        before: before as i32,
        after: after as i32,
    }
}

/// Whether a command runs shaders.
fn work(c: &Cmd) -> bool {
    matches!(
        c,
        Cmd::Draw { .. } | Cmd::DrawIndexed { .. } | Cmd::Dispatch { .. } | Cmd::DispatchMesh { .. } | Cmd::Indirect { .. }
    )
}

/// The lists of `submits` with each command in `lists` that binds `bitmap`
/// as a root view cleared before (the read bits) and copied out after, into
/// [`PROBE`] at `len` bytes a command; the commands so looked at, in order.
/// A root signature in `marks` (root signature, its parameter of the
/// bitmap's view; [`Options::marks`]) binds the bitmap as it is set.
/// The bitmap starts each list in the common state (decayed, as the host
/// keeps it) and is promoted where the list's own work binds it: it goes
/// back to unordered access after each copy.
pub(super) fn instrument(
    submits: &[Vec<Vec<Cmd>>],
    bitmap: u32,
    marks: &HashMap<u32, u32>,
    lists: (u32, u32),
    len: u64,
) -> (Vec<Vec<Vec<Cmd>>>, Vec<(u32, usize)>) {
    let mut made = submits.to_vec();
    let mut asked = Vec::new();
    for (here, cmds) in made.iter_mut().flatten().enumerate() {
        let here = here as u32;
        // (Every list binds the bitmap where `marks` says: its shaders mark.)
        let looked = here >= lists.0 && here <= lists.1;
        // Root views by (graphics, parameter); the bitmap's state.
        let mut views: HashMap<(bool, u32), u32> = HashMap::new();
        let mut state = COMMON;
        let mut out = Vec::new();
        for (n, c) in std::mem::take(cmds).into_iter().enumerate() {
            match &c {
                Cmd::RootSignature { graphics, root } => {
                    views.retain(|k, _| k.0 != *graphics);
                    if let Some(&param) = marks.get(root) {
                        views.insert((*graphics, param), bitmap);
                    }
                }
                Cmd::RootView { graphics, param, va, .. } => {
                    match va.res() {
                        Some(res) => views.insert((*graphics, *param), res),
                        None => views.remove(&(*graphics, *param)),
                    };
                }
                _ => {}
            }
            if !(looked && work(&c) && views.values().any(|&r| r == bitmap)) {
                out.push(c);
                continue;
            }
            out.push(Cmd::Barriers { all: vec![transition(bitmap, state, COPY_DEST)] });
            out.push(Cmd::CopyBuffer { dst: bitmap, dst_at: READS_AT, src: ZEROS, src_at: 0, len });
            out.push(Cmd::Barriers { all: vec![transition(bitmap, COPY_DEST, UNORDERED_ACCESS)] });
            out.push(c);
            out.push(Cmd::Barriers { all: vec![transition(bitmap, UNORDERED_ACCESS, COPY_SOURCE)] });
            out.push(Cmd::CopyBuffer {
                dst: PROBE,
                dst_at: asked.len() as u64 * len,
                src: bitmap,
                src_at: READS_AT,
                len,
            });
            out.push(Cmd::Barriers { all: vec![transition(bitmap, COPY_SOURCE, UNORDERED_ACCESS)] });
            state = UNORDERED_ACCESS;
            asked.push((here, n));
        }
        *cmds = out;
    }
    (made, asked)
}

/// The set bits of `bytes`, as slots.
fn slots(bytes: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    for (w, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let mut x = u32::from_le_bytes(*word);
        while x != 0 {
            out.push(w as u32 * 32 + x.trailing_zeros());
            x &= x - 1;
        }
    }
    out
}

/// The file in a capture's folder that keeps what was measured, so that a
/// later question takes it without a device ([`saved`], [`save`]).
pub const SAVED: &str = "picked.txt";

/// The layout of [`SAVED`].
const FORMAT: u32 = 1;

/// The folder beside a capture that the marking shaders are translated
/// into, once (`done` in it when they are all there, naming the
/// translator's build that made them).
pub const SHADERS: &str = "picked-shaders";

/// The folder beside a capture that **this** build's marking shaders are:
/// [`SHADERS`] when its `done` names this build (a folder made before each
/// build had its own), else `SHADERS-<victory_shader::BUILD_HASH>`. A
/// folder of another build is left as it is, not translated over: a replay
/// that reads it may be running.
pub fn folder(capture: &Path) -> PathBuf {
    let beside = capture.with_file_name(SHADERS);
    if std::fs::read(beside.join("done")).is_ok_and(|b| b == victory_shader::BUILD_HASH.as_bytes()) {
        return beside;
    }
    capture.with_file_name(format!("{SHADERS}-{}", victory_shader::BUILD_HASH))
}

/// What a capture's measurement depends on, as one hash: the files of the
/// capture (each `.bin`'s name, length and time of change), the marking
/// shaders ([`folder`]: when they were made, and the translator's build
/// that made them, as `done` says) and the replay's source. A file kept
/// under another key is stale; with no marking shaders there is no key.
pub fn key(capture: &Path) -> Result<Option<String>> {
    let done = folder(capture).join("done");
    let Ok(made) = std::fs::metadata(&done).and_then(|m| m.modified()) else {
        return Ok(None);
    };
    let by = std::fs::read(&done)?;
    let mut h = blake3::Hasher::new();
    let mut field = |bytes: &[u8]| {
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    };
    field(&FORMAT.to_le_bytes());
    field(&by);
    field(&made.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()).to_le_bytes());
    field(env!("VICTORY_REPLAY_SOURCE_HASH").as_bytes());
    let mut files: Vec<(String, u64, u128)> = Vec::new();
    for entry in std::fs::read_dir(capture).with_context(|| capture.display().to_string())? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".bin") {
            continue;
        }
        let meta = entry.metadata()?;
        let changed = meta
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        files.push((name, meta.len(), changed));
    }
    files.sort();
    for (name, len, changed) in &files {
        field(name.as_bytes());
        field(&len.to_le_bytes());
        field(&changed.to_le_bytes());
    }
    Ok(Some(h.finalize().to_hex().to_string()))
}

/// A capture's kept measurement: the list ranges measured and what their
/// commands took.
#[derive(Debug, Default, PartialEq)]
pub struct Saved {
    /// How many lists the frame has (a range reaching past the last one
    /// covers the rest).
    pub frame_lists: u32,
    pub lists: Vec<(u32, u32)>,
    pub picked: Picked,
}

impl Saved {
    /// Whether every list of `lists` was measured.
    pub fn covers(&self, lists: (u32, u32)) -> bool {
        let lists = (lists.0, lists.1.min(self.frame_lists.saturating_sub(1)));
        let mut ranges = self.lists.clone();
        ranges.sort_unstable();
        let mut from = u64::from(lists.0);
        for (a, b) in ranges {
            if u64::from(a) > from {
                break;
            }
            from = from.max(u64::from(b) + 1);
        }
        from > u64::from(lists.1)
    }

    /// The commands of `lists` alone, as a measurement of those gives them.
    pub fn of(&self, lists: (u32, u32)) -> Picked {
        self.picked
            .iter()
            .filter(|((l, _), _)| (lists.0..=lists.1).contains(l))
            .map(|(k, v)| (*k, v.clone()))
            .collect()
    }

    /// `picked`, measured over `lists`, added (it replaces what those lists
    /// held).
    pub fn add(&mut self, lists: (u32, u32), picked: &Picked) {
        self.picked.retain(|(l, _), _| !(lists.0..=lists.1).contains(l));
        self.picked.extend(picked.iter().map(|(k, v)| (*k, v.clone())));
        self.lists.retain(|&(a, b)| a < lists.0 || b > lists.1);
        self.lists.push(lists);
    }

    /// As [`SAVED`] holds it: a head (format, key), a line per range
    /// measured, a line per command (`<list>:<command>` and its slots, runs
    /// as `<first>-<last>`).
    fn text(&self, key: &str) -> String {
        use std::fmt::Write as _;
        let mut out = format!("victory picked {FORMAT}\nkey {key}\nframe {} lists\n", self.frame_lists);
        for (a, b) in &self.lists {
            let _ = writeln!(out, "measured {a}..{b}");
        }
        let mut at: Vec<_> = self.picked.keys().copied().collect();
        at.sort_unstable();
        for k in at {
            let _ = write!(out, "{}:{}", k.0, k.1);
            let slots = &self.picked[&k];
            let mut i = 0;
            while i < slots.len() {
                let mut j = i;
                while j + 1 < slots.len() && slots[j + 1] == slots[j] + 1 {
                    j += 1;
                }
                let _ = if j > i { write!(out, " {}-{}", slots[i], slots[j]) } else { write!(out, " {}", slots[i]) };
                i = j + 1;
            }
            out.push('\n');
        }
        out
    }

    /// [`Saved::text`] read back, if its key is `key` (else `None`: stale).
    fn parse(text: &str, key: &str) -> Result<Option<Saved>> {
        let mut lines = text.lines();
        if lines.next() != Some(&format!("victory picked {FORMAT}")) {
            return Ok(None);
        }
        if lines.next() != Some(&format!("key {key}")) {
            return Ok(None);
        }
        let mut saved = Saved::default();
        for line in lines {
            let bad = || format!("{SAVED}: {line}");
            if let Some(n) = line.strip_prefix("frame ").and_then(|l| l.strip_suffix(" lists")) {
                saved.frame_lists = n.parse().with_context(bad)?;
                continue;
            }
            if let Some(range) = line.strip_prefix("measured ") {
                let (a, b) = range.split_once("..").with_context(bad)?;
                saved.lists.push((a.parse().with_context(bad)?, b.parse().with_context(bad)?));
                continue;
            }
            let mut words = line.split(' ');
            let (l, c) = words.next().and_then(|w| w.split_once(':')).with_context(bad)?;
            let mut slots = Vec::new();
            for w in words {
                match w.split_once('-') {
                    Some((a, b)) => slots.extend(a.parse::<u32>().with_context(bad)?..=b.parse().with_context(bad)?),
                    None => slots.push(w.parse().with_context(bad)?),
                }
            }
            saved.picked.insert((l.parse().with_context(bad)?, c.parse().with_context(bad)?), slots);
        }
        Ok(Some(saved))
    }
}

/// The capture's kept measurement, if there is one under its present key.
pub fn saved(capture: &Path) -> Result<Option<Saved>> {
    let text = match std::fs::read_to_string(capture.join(SAVED)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context(SAVED),
    };
    match key(capture)? {
        Some(key) => Saved::parse(&text, &key),
        None => Ok(None),
    }
}

/// Keeps `picked`, measured over `lists` of a frame of `frame_lists`, in
/// the capture's [`SAVED`], with what is kept there under the same key.
pub fn save(capture: &Path, frame_lists: u32, lists: (u32, u32), picked: &Picked) -> Result<()> {
    let key = key(capture)?.with_context(|| format!("no done in {}", folder(capture).display()))?;
    let mut all = saved(capture)?.unwrap_or_default();
    all.frame_lists = frame_lists;
    all.add(lists, picked);
    let path = capture.join(SAVED);
    let part = path.with_extension("part");
    std::fs::write(&part, all.text(&key))?;
    std::fs::rename(&part, &path)?;
    Ok(())
}

impl Player {
    /// How many lists the frame has.
    pub fn lists(&self) -> u32 {
        self.frame.lists.len() as u32
    }

    /// Runs the frame once and says which heap slots each draw and dispatch
    /// of `lists` took (module notes).
    pub fn picked(&mut self, o: &Options, lists: (u32, u32)) -> Result<Picked> {
        let bitmap = self
            .frame
            .resources
            .iter()
            .find(|r| r.name == crate::shadow::VIEW_MARKS_NAME)
            .map(|r| r.id)
            .context("no read-marks bitmap in this capture: its shaders mark no heap reads (VICTORY_READ_MARKS=0?)")?;
        // The bits of the largest view heap, whole words.
        let most_slots = self
            .frame
            .descriptor_heaps
            .iter()
            .filter(|h| h.kind != D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER.0)
            .map(|h| h.count)
            .max()
            .unwrap_or(0)
            .min(victory_shader::emit::VIEW_READ_BITS);
        let len = u64::from(most_slots.div_ceil(32).max(1)) * 4;
        let mut report = Report::default();
        let submits = self.edited(o, &mut report, &[])?;
        let (made, asked) = instrument(&submits, bitmap, &self.mark_params, lists, len);
        let total = asked.len() as u64 * len;
        if total > MOST {
            bail!(
                "--picked: {} commands bind the bitmap in lists {}..{}: {} MB of copies, over {} MB; give fewer lists",
                asked.len(),
                lists.0,
                lists.1,
                total >> 20,
                MOST >> 20
            );
        }
        let (zeros, _) = gpu::buffer(&self.device, D3D12_HEAP_TYPE_UPLOAD, len, D3D12_RESOURCE_FLAG_NONE)?;
        self.extra.insert(ZEROS, zeros);
        let bytes = self.probed(o, &made, total);
        self.extra.remove(&ZEROS);
        let bytes = bytes?;
        Ok(asked
            .iter()
            .enumerate()
            .map(|(i, at)| (*at, slots(&bytes[i * len as usize..][..len as usize])))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_that_binds_the_bitmap_is_cleared_before_and_copied_after() {
        let view = |res| Cmd::RootView { graphics: false, kind: 3, param: 5, va: Va::At { res, offset: 0 } };
        let dispatch = Cmd::Dispatch { groups: [1, 1, 1] };
        let list = vec![view(9), dispatch.clone(), view(7), dispatch.clone(), view(9), dispatch.clone()];
        let (made, asked) = instrument(&[vec![list]], 9, &HashMap::new(), (0, 0), 64);
        assert_eq!(asked, vec![(0, 1), (0, 5)], "the second dispatch binds another buffer");
        let cmds = &made[0][0];
        let barrier = |i: usize| match &cmds[i] {
            Cmd::Barriers { all } => match all[..] {
                [Barrier::Transition { before, after, .. }] => (before as u32, after as u32),
                _ => panic!(),
            },
            _ => panic!("{i}"),
        };
        assert_eq!(barrier(1), (COMMON, COPY_DEST), "decayed at the list's start");
        assert_eq!(cmds[4], dispatch);
        assert!(matches!(cmds[6], Cmd::CopyBuffer { dst: PROBE, dst_at: 0, src: 9, src_at: READS_AT, len: 64 }));
        let second = cmds.iter().rposition(|c| *c == dispatch).unwrap();
        assert_eq!(barrier(second - 3), (UNORDERED_ACCESS, COPY_DEST), "promoted by the first");
        assert!(matches!(cmds[second + 2], Cmd::CopyBuffer { dst_at: 64, .. }));
    }

    #[test]
    fn a_root_signature_given_the_view_binds_the_bitmap() {
        let root = Cmd::RootSignature { graphics: false, root: 4 };
        let dispatch = Cmd::Dispatch { groups: [1, 1, 1] };
        let marks: HashMap<u32, u32> = [(4, 6)].into();
        let (made, asked) = instrument(&[vec![vec![root.clone(), dispatch.clone()]]], 9, &marks, (0, 0), 64);
        assert_eq!(asked, vec![(0, 1)], "the dispatch keeps its number");
        assert_eq!(made[0][0][0], root, "no command added");
        assert!(matches!(made[0][0][4], Cmd::Dispatch { .. }), "cleared before");
    }

    #[test]
    fn a_saved_measurement_reads_back_under_its_key_alone() {
        let mut s = Saved { frame_lists: 5, ..Saved::default() };
        let picked: Picked = [((3, 7), vec![0, 1, 2, 5, 9, 10]), ((3, 9), vec![]), ((4, 0), vec![4])].into();
        s.add((3, 4), &picked);
        let text = s.text("k");
        assert!(text.contains("\n3:7 0-2 5 9-10\n3:9\n4:0 4\n"), "{text}");
        assert_eq!(Saved::parse(&text, "k").unwrap(), Some(s));
        assert_eq!(Saved::parse(&text, "other").unwrap(), None, "stale");
    }

    #[test]
    fn ranges_measured_cover_what_they_join() {
        let mut s = Saved { frame_lists: 30, ..Saved::default() };
        s.add((0, 9), &[((2, 1), vec![1]), ((8, 0), vec![2])].into());
        s.add((10, 20), &HashMap::new());
        assert!(s.covers((0, 20)) && s.covers((5, 12)));
        assert!(!s.covers((0, 21)) && !s.covers((0, u32::MAX)));
        s.add((21, 29), &HashMap::new());
        assert!(s.covers((0, u32::MAX)), "ranges that reach the frame's last list");
        assert_eq!(s.of((5, 9)), [((8, 0), vec![2])].into());
        s.add((0, u32::MAX), &[((2, 1), vec![3])].into());
        assert!(s.covers((0, u32::MAX)));
        assert_eq!(s.picked, [((2, 1), vec![3])].into(), "the later measurement replaces the lists it covers");
    }

    #[test]
    fn the_folder_follows_the_build_that_made_it() {
        let root = std::env::temp_dir().join(format!("victory-picked-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let capture = root.join("capture-1");
        std::fs::create_dir_all(&capture).unwrap();
        let (beside, own) = (
            capture.with_file_name(SHADERS),
            capture.with_file_name(format!("{SHADERS}-{}", victory_shader::BUILD_HASH)),
        );
        assert_eq!(folder(&capture), own, "no folder: this build's own");
        std::fs::create_dir_all(&beside).unwrap();
        assert_eq!(folder(&capture), own, "a folder without done is not used");
        std::fs::write(beside.join("done"), "an older build").unwrap();
        assert_eq!(folder(&capture), own, "another build's folder is left as it is");
        std::fs::write(beside.join("done"), victory_shader::BUILD_HASH).unwrap();
        assert_eq!(folder(&capture), beside, "this build's own first folder");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("done"), victory_shader::BUILD_HASH).unwrap();
        assert_eq!(folder(&capture), beside, "the first folder is kept when both are this build's");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn set_bits_are_slots() {
        assert_eq!(slots(&[0b101, 0, 0, 0, 0, 0, 0, 0x80]), vec![0, 2, 63]);
    }
}
