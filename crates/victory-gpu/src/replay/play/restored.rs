//! `--check-restore`: whether a loop starts from what the first one started
//! from. Each resource a loop may change (the card writes it, the CPU's
//! copies do, or the replay keeps a copy to restore it from) is hashed as
//! loaded, then again after one run and the restore: the ones that differ
//! are where a later loop starts elsewhere.

use super::*;

/// Subresources of a texture hashed at most.
const MOST_SUBS: u32 = 16;

impl Player {
    /// The resources a loop may change, as `(id, sub)`.
    fn restorable(&self) -> Vec<(u32, u32)> {
        let mut ids: HashSet<u32> = self.card_writes.clone();
        ids.extend(self.delta_parts.iter().flatten().map(|(d, _)| d.res));
        ids.extend(self.masters.iter().map(|(id, _)| *id));
        ids.extend(self.reload.iter().copied());
        let mut all: Vec<(u32, u32)> = ids
            .into_iter()
            .filter_map(|id| {
                let o = self.objects.get(&id)?;
                let r = &self.frame.resources[o.index];
                let back = matches!(&r.place, Place::Committed { props, .. } if gpu::seen(props) == Seen::ReadBack);
                (!r.idle && !back && r.desc.samples[0] <= 1 && !matches!(r.place, Place::BackBuffer {}))
                    .then_some((id, o.subs.min(MOST_SUBS)))
            })
            .flat_map(|(id, subs)| (0..subs).map(move |s| (id, s)))
            .collect();
        all.sort_unstable();
        all
    }

    fn hashes_of(&mut self, all: &[(u32, u32)]) -> Result<HashMap<(u32, u32), (u64, Vec<u8>)>> {
        let mut out = HashMap::new();
        for &(id, sub) in all {
            if let Some(bytes) = self.contents_of(id, sub)? {
                // Small ones are kept whole, to say where they differ.
                let kept = if bytes.len() <= 1 << 16 { bytes.clone() } else { Vec::new() };
                out.insert((id, sub), (xxhash_rust::xxh3::xxh3_64(&bytes), kept));
            }
        }
        Ok(out)
    }

    /// Hashes what a loop may change as loaded, runs the frame once,
    /// restores, and says what differs.
    pub fn check_restore(&mut self, o: &Options, say: &mut dyn FnMut(String)) -> Result<()> {
        if !self.fresh {
            bail!("the frame has run already");
        }
        let all = self.restorable();
        let before = self.hashes_of(&all)?;
        say(format!("{} subresources of {} resources a loop may change, hashed as loaded", before.len(), {
            let ids: HashSet<u32> = all.iter().map(|a| a.0).collect();
            ids.len()
        }));
        let plain = o.plain();
        let mut made = self.prepare(&plain)?;
        self.once(&plain, &mut made)?;
        self.restore(true)?;
        let after = self.hashes_of(&all)?;
        let copies: HashSet<u32> = self.masters.iter().map(|(id, _)| *id).collect();
        let files: HashSet<u32> = self.reload.iter().copied().collect();
        let mut differ: Vec<(u32, u32)> = all
            .iter()
            .copied()
            .filter(|k| match (before.get(k), after.get(k)) {
                (Some(a), Some(b)) => a.0 != b.0,
                (a, b) => a.is_some() != b.is_some(),
            })
            .collect();
        differ.sort_unstable();
        say(format!(
            "{} of them differ after one run and the restore (restored from: copy, the capture's files, or not restored)",
            differ.len()
        ));
        for (id, sub) in differ {
            let o = &self.objects[&id];
            let r = &self.frame.resources[o.index];
            let how = if copies.contains(&id) {
                "copy"
            } else if files.contains(&id) {
                "files"
            } else {
                "not restored"
            };
            let place = match &r.place {
                Place::Placed { .. } => "placed",
                Place::Committed { .. } => "committed",
                _ => "other",
            };
            let card = self.card_writes.contains(&id);
            let cpu = self.delta_parts.iter().flatten().any(|(d, _)| d.res == id);
            let buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
            let held = self.frame.contents.iter().find(|c| {
                c.res == id && (buffer || (c.first..c.first + u64::from(c.count)).contains(&u64::from(sub)))
            });
            let contents = match held {
                Some(c) if c.file == wire::ZERO => "zero",
                Some(_) => "held",
                None => "none",
            };
            let mut line = format!(
                "  #{id} sub {sub} '{}' {place}{}, {how}; contents in the capture: {contents}; written by the card: {card}, by the CPU's copies: {cpu}",
                r.name,
                if r.late { ", made during the frame" } else { "" }
            );
            if let (Some((_, a)), Some((_, b))) = (before.get(&(id, sub)), after.get(&(id, sub)))
                && !a.is_empty()
                && a.len() == b.len()
            {
                let n = a.iter().zip(b).filter(|(x, y)| x != y).count();
                let first = a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(0);
                line += &format!("; {n} of {} bytes, first at {first:#x}", a.len());
            }
            say(line);
        }
        Ok(())
    }
}
