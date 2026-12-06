//! What the card wrote to memory the CPU sees, kept apart by the recorder
//! (`card.bin`): the replay's own writes compared with the recorded run's,
//! submission by submission. The first submission whose writes differ is the
//! earliest step of the frame that went another way.

use super::*;

/// Bytes read back at a time.
const BATCH: u64 = 256 << 20;

/// Slots after a root constant that count as reachable by it (as
/// `--writers`' default).
const REACH: u32 = 16;

/// Differing words of a buffer in a submission.
#[derive(Default)]
struct Diff {
    count: u64,
    first: u64,
    /// The replay's card left them as they were before the submission.
    kept: u64,
    /// No command of the submission may write them, not even through a view
    /// a root constant may lead to: the CPU's.
    unwritable: u64,
    /// The first few: offset, the recorded run's word, the replay's, and the
    /// word before the submission.
    samples: Vec<(u64, u32, u32, u32)>,
    /// Of the differing words, the recorded run's values less the replay's,
    /// by value: what is left over was not written elsewhere in the buffer.
    values: HashMap<u32, i64>,
}

impl Diff {
    /// Differing words whose recorded value the replay wrote elsewhere in
    /// the buffer: the same values in another order (an append through an
    /// atomic counter puts them where the threads' order says).
    fn moved(&self) -> u64 {
        let left: i64 = self.values.values().filter(|&&n| n > 0).sum();
        self.count - left as u64
    }
}

/// Differing words shown for a buffer.
const SAMPLES: usize = 6;

type Differ = BTreeMap<u32, Diff>;

/// Memory: a heap's (placed resources share it) or a resource's own.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Mem {
    Heap(u32),
    Own(u32),
}

/// Where a resource's bytes lie: its memory and its first byte there, and
/// about how many bytes it takes.
pub(super) fn memory_of(r: &wire::Resource) -> (Mem, u64, u64) {
    let size = if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
        r.desc.width
    } else {
        missing::texture_bytes(&r.desc)
    };
    match r.place {
        wire::Place::Placed { heap, offset } => (Mem::Heap(heap), offset, size),
        _ => (Mem::Own(r.id), 0, size),
    }
}

/// What each submission's commands may write, by memory (a write through
/// one placed resource changes the others over the same bytes): ranges by
/// (submission, memory); and the submissions whose work writes where no
/// argument says (it binds [`crate::memory::MARKS_NAME`], title memory by
/// address, or [`crate::shadow::VIEW_MARKS_NAME`], views its data picks),
/// which may write anything.
#[derive(Default)]
pub(super) struct Writable {
    ranges: HashMap<(usize, Mem), Vec<(u64, u64)>>,
    by_address: HashSet<usize>,
}

pub(super) fn writable(frame: &Frame) -> Result<Writable> {
    let all: HashSet<u32> = frame.resources.iter().map(|r| r.id).collect();
    let resources: HashMap<u32, &wire::Resource> = frame.resources.iter().map(|r| (r.id, r)).collect();
    let marks: HashSet<u32> = frame
        .resources
        .iter()
        .filter(|r| [crate::memory::MARKS_NAME, crate::shadow::VIEW_MARKS_NAME].contains(&r.name.as_str()))
        .map(|r| r.id)
        .collect();
    let (accesses, _) = query::analyse(frame, &all, REACH)?;
    let mut out = Writable::default();
    for a in accesses.iter().filter(|a| a.write && matches!(a.at, query::At::Command(..))) {
        if marks.contains(&a.res) {
            out.by_address.insert(a.submit);
        }
        let Some(r) = resources.get(&a.res) else { continue };
        let (mem, base, size) = memory_of(r);
        let (from, to) = a.range.unwrap_or((0, size));
        out.ranges.entry((a.submit, mem)).or_default().push((base + from, base + to));
    }
    Ok(out)
}

/// Whether a command of submission `i` may write byte `at` of `r`.
pub(super) fn may_write(w: &Writable, i: usize, r: &wire::Resource, at: u64) -> bool {
    may_write_in(w, i, memory_of(r), at, at + 1)
}

/// Whether a command of submission `i` may write a byte of `[from, to)` of
/// the resource at `(memory, base)`.
pub(super) fn may_write_in(w: &Writable, i: usize, (mem, base, _): (Mem, u64, u64), from: u64, to: u64) -> bool {
    w.by_address.contains(&i)
        || w.ranges
            .get(&(i, mem))
            .is_some_and(|ranges| ranges.iter().any(|&(a, b)| a < base + to && base + from < b))
}

impl Player {
    /// Whether copies of what the CPU wrote are merged: only in a capture
    /// whose deltas hold the card's results too (no `card.bin`).
    pub(super) fn merges(&self, o: &Options) -> bool {
        o.merge && self.card.is_none()
    }

    /// Runs the frame once, submission by submission, and compares what the
    /// card wrote to memory the CPU sees with what it wrote in the recorded
    /// run.
    pub fn check_card(&mut self, o: &Options, say: &mut dyn FnMut(String)) -> Result<()> {
        let Some(card) = self.card.clone() else {
            bail!(
                "the capture has no card.bin: it was made before the recorder kept what the card wrote apart"
            );
        };
        let may = writable(&self.frame)?;
        let resources: HashMap<u32, wire::Resource> =
            self.frame.resources.iter().map(|r| (r.id, r.clone())).collect();
        let mut report = Report::default();
        self.set_merging(false)?;
        let submits = self.edited(o, &mut report, &[])?;
        let built = self.build(&submits, o)?;
        self.restore(true)?;
        self.fresh = false;
        let file = File::open(self.folder.join("deltas.bin"))?;
        let (mut words, mut all, mut all_moved, mut first) = (0u64, Diff::default(), 0u64, None);
        for (i, (delta, lists)) in built.steps.iter().enumerate() {
            self.views_for(i)?;
            if let Some(d) = delta {
                // SAFETY: a closed list, waited for.
                unsafe {
                    self.worker
                        .queue
                        .ExecuteCommandLists(&[Some(d.list.cast()?)])
                };
                self.worker.idle()?;
            }
            let parts: Vec<&Delta> = card
                .submits
                .get(i)
                .into_iter()
                .flatten()
                .filter(|d| self.objects.contains_key(&d.res))
                .collect();
            let before = self.card_parts(&parts)?;
            let lists: Vec<Option<ID3D12CommandList>> = lists
                .iter()
                .map(|l| l.list.cast::<ID3D12CommandList>().map(Some))
                .collect::<std::result::Result<_, _>>()?;
            if !lists.is_empty() {
                // SAFETY: closed lists, waited for.
                unsafe { self.worker.queue.ExecuteCommandLists(&lists) };
                self.worker.idle().context("the card was lost")?;
            }
            let (n, differ) = self.card_differs(&parts, &before, &file, |res, at| {
                resources.get(&res).is_some_and(|r| may_write(&may, i, r, at))
            })?;
            words += n;
            let (mut here, mut moved) = (Diff::default(), 0);
            for d in differ.values() {
                here.count += d.count;
                here.kept += d.kept;
                here.unwritable += d.unwritable;
                moved += d.moved();
            }
            all.count += here.count;
            all.kept += here.kept;
            all.unwritable += here.unwritable;
            all_moved += moved;
            if here.count == 0 {
                continue;
            }
            first.get_or_insert(i);
            let mut worst: Vec<_> = differ.into_iter().collect();
            worst.sort_by_key(|w| std::cmp::Reverse(w.1.count));
            say(format!(
                "submission {i}: {} of {n} words the card wrote differ from the recorded run's ({} moved, {} left as before by the replay's card, {} no command of it may write), in {} buffers",
                here.count,
                moved,
                here.kept,
                here.unwritable,
                worst.len()
            ));
            for (id, d) in worst.into_iter().take(4) {
                say(format!(
                    "    {} words ({} moved, {} left as before, {} no command may write), the first at +{:#x}: {}",
                    d.count,
                    d.moved(),
                    d.kept,
                    d.unwritable,
                    d.first,
                    self.called(id)
                ));
                for (at, was, now, old) in &d.samples {
                    say(format!(
                        "      +{at:#x}: recorded {was:#010x} ({}), replay {now:#010x} ({}), before {old:#010x}",
                        f32::from_bits(*was),
                        f32::from_bits(*now)
                    ));
                }
            }
        }
        let missed = if card.missed.is_empty() {
            String::new()
        } else {
            format!(
                "; submissions {:?} were not waited for in the recording (their writes came with the next)",
                card.missed
            )
        };
        match first {
            Some(i) => {
                say(format!(
                    "{} of {words} words the card wrote differ; the first submission that differs: {i}{missed}",
                    all.count
                ));
                say(format!(
                    "of them {all_moved} moved (the replay wrote their recorded values elsewhere in the buffer: the same values in another order, as appends through an atomic counter make them); {} the replay's card left as they were before the submission, the others it wrote with another value; {} no command of their submission may write (not even through a view a root constant may lead to, {REACH} slots, nor by title address or a view its data picks): the CPU's, written while the recorded submission ran and taken as the card's",
                    all.kept, all.unwritable
                ));
            }
            None => say(format!("all {words} words the card wrote are as in the recorded run{missed}")),
        }
        Ok(())
    }

    /// Of `parts` (recorded bytes of what the card wrote), the words the
    /// replay holds now: how many there are, and those that differ by
    /// buffer, against `before` (the same bytes before the submission);
    /// `may` says whether a command may write a byte of a resource.
    fn card_differs(
        &mut self,
        parts: &[&Delta],
        before: &[Vec<u8>],
        file: &File,
        may: impl Fn(u32, u64) -> bool,
    ) -> Result<(u64, Differ)> {
        let (mut n, mut differ) = (0u64, Differ::new());
        let have = self.card_parts(parts)?;
        for ((d, now), old) in parts.iter().zip(&have).zip(before) {
            let mut was = vec![0u8; d.len as usize];
            file.seek_read_exact(&mut was, d.file)?;
            for (w, ((a, b), c)) in now.chunks(4).zip(was.chunks(4)).zip(old.chunks(4)).enumerate() {
                n += 1;
                if a != b {
                    let at = d.at + 4 * w as u64;
                    let e = differ.entry(d.res).or_insert_with(|| Diff { first: at, ..Diff::default() });
                    e.count += 1;
                    e.kept += u64::from(a == c);
                    e.unwritable += u64::from(!may(d.res, at));
                    let word = |w: &[u8]| u32::from_le_bytes(w.try_into().unwrap_or([0; 4]));
                    *e.values.entry(word(b)).or_default() += 1;
                    *e.values.entry(word(a)).or_default() -= 1;
                    if e.samples.len() < SAMPLES {
                        e.samples.push((at, word(b), word(a), word(c)));
                    }
                }
            }
        }
        Ok((n, differ))
    }

    /// The bytes the replay holds now at each of `parts`.
    fn card_parts(&mut self, parts: &[&Delta]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::with_capacity(parts.len());
        let mut at = 0;
        while at < parts.len() {
            let mut end = at;
            let mut len = 0;
            while end < parts.len() && (end == at || len + parts[end].len <= BATCH) {
                len += parts[end].len;
                end += 1;
            }
            let asked: Vec<(ID3D12Resource, u64, u64)> = parts[at..end]
                .iter()
                .map(|d| (self.objects[&d.res].res.clone(), d.at, d.len))
                .collect();
            out.extend(self.slices(&asked)?);
            at = end;
        }
        Ok(out)
    }
}

/// Reads all of `buf` at `at`.
trait ReadExact {
    fn seek_read_exact(&self, buf: &mut [u8], at: u64) -> std::io::Result<()>;
}

impl ReadExact for File {
    fn seek_read_exact(&self, mut buf: &mut [u8], mut at: u64) -> std::io::Result<()> {
        while !buf.is_empty() {
            let n = self.seek_read(buf, at)?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[n..];
            at += n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_in_another_order_count_as_moved() {
        let mut d = Diff::default();
        // Recorded 1 2 3 9, replayed 2 3 1 7 where they differ: three moved,
        // one written with a value the recorded run did not write.
        for (was, now) in [(1, 2), (2, 3), (3, 1), (9, 7)] {
            d.count += 1;
            *d.values.entry(was).or_default() += 1;
            *d.values.entry(now).or_default() -= 1;
        }
        assert_eq!(d.moved(), 3);
    }
}
