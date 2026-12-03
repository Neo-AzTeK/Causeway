//! What the card wrote to memory the CPU sees, kept apart by the recorder
//! (`card.bin`): the replay's own writes compared with the recorded run's,
//! submission by submission. The first submission whose writes differ is the
//! earliest step of the frame that went another way.

use super::*;

/// Bytes read back at a time.
const BATCH: u64 = 256 << 20;

/// Differing words of a buffer in a submission: count, first offset.
type Differ = BTreeMap<u32, (u64, u64)>;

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
        let mut report = Report::default();
        self.set_merging(false)?;
        let submits = self.edited(o, &mut report, &[]);
        let built = self.build(&submits, o)?;
        self.restore(true)?;
        self.fresh = false;
        let file = File::open(self.folder.join("deltas.bin"))?;
        let (mut words, mut differing, mut first) = (0u64, 0u64, None);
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
            let all: Vec<Option<ID3D12CommandList>> = lists
                .iter()
                .map(|l| l.list.cast::<ID3D12CommandList>().map(Some))
                .collect::<std::result::Result<_, _>>()?;
            if !all.is_empty() {
                // SAFETY: closed lists, waited for.
                unsafe { self.worker.queue.ExecuteCommandLists(&all) };
                self.worker.idle().context("the card was lost")?;
            }
            let parts: Vec<&Delta> = card
                .submits
                .get(i)
                .into_iter()
                .flatten()
                .filter(|d| self.objects.contains_key(&d.res))
                .collect();
            let (n, differ) = self.card_differs(&parts, &file)?;
            words += n;
            let here: u64 = differ.values().map(|d| d.0).sum();
            differing += here;
            if here == 0 {
                continue;
            }
            first.get_or_insert(i);
            let mut worst: Vec<_> = differ.into_iter().collect();
            worst.sort_by_key(|w| std::cmp::Reverse(w.1.0));
            say(format!(
                "submission {i}: {here} of {n} words the card wrote differ from the recorded run's, in {} buffers",
                worst.len()
            ));
            for (id, (count, at)) in worst.into_iter().take(4) {
                say(format!(
                    "    {count} words, the first at +{at:#x}: {}",
                    self.called(id)
                ));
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
        say(match first {
            Some(i) => format!(
                "{differing} of {words} words the card wrote differ; the first submission that differs: {i}{missed}"
            ),
            None => format!("all {words} words the card wrote are as in the recorded run{missed}"),
        });
        Ok(())
    }

    /// Of `parts` (recorded bytes of what the card wrote), the words the
    /// replay holds now: how many there are, and those that differ by buffer.
    fn card_differs(&mut self, parts: &[&Delta], file: &File) -> Result<(u64, Differ)> {
        let (mut n, mut differ) = (0u64, Differ::new());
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
            let have = self.slices(&asked)?;
            for (d, now) in parts[at..end].iter().zip(&have) {
                let mut was = vec![0u8; d.len as usize];
                file.seek_read_exact(&mut was, d.file)?;
                for (w, (a, b)) in now.chunks(4).zip(was.chunks(4)).enumerate() {
                    n += 1;
                    if a != b {
                        let e = differ.entry(d.res).or_insert((0, d.at + 4 * w as u64));
                        e.0 += 1;
                    }
                }
            }
            at = end;
        }
        Ok((n, differ))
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
