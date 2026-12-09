//! `victory replay`: a captured frame run again (docs/replay.md).

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, ValueEnum};
use victory_gpu::replay::play::{self, Options};

#[derive(Clone, Copy, ValueEnum)]
enum Timing {
    /// Each list.
    Lists,
    /// Each command (adds some time of its own).
    Detailed,
}

#[derive(Clone, Copy, ValueEnum)]
enum Buffers {
    AsRecorded,
    /// All in the card's memory.
    Vram,
    /// All in the PC's memory.
    Sysmem,
}

#[derive(Args)]
pub(crate) struct Replay {
    /// The folder given as VICTORY_RECORD (its last capture) or a capture.
    folder: PathBuf,
    /// How often the frame is run.
    #[arg(long, default_value_t = 5)]
    loops: u32,
    /// Do not put back, between runs, what a run changed.
    #[arg(long)]
    no_restore: bool,
    #[arg(long, value_enum, default_value_t = Timing::Lists)]
    timing: Timing,
    /// Pipelines listed with detailed timing.
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Where the picture goes (default: replay.png in the capture).
    #[arg(long)]
    image: Option<PathBuf>,
    /// Run the frame unchanged first, and print both.
    #[arg(long)]
    compare: bool,
    /// Leave out unordered-access barriers.
    #[arg(long)]
    no_barriers: bool,
    /// Join barrier calls with no work between them.
    #[arg(long)]
    merge_barriers: bool,
    /// Leave out the argument clamps: what they bound is kept from a first run.
    #[arg(long)]
    skip_clamps: bool,
    /// Leave out the hash and compare passes over card buffers.
    #[arg(long)]
    skip_hash_passes: bool,
    /// Where buffers lie.
    #[arg(long, value_enum, default_value_t = Buffers::AsRecorded)]
    buffers: Buffers,
    /// With --buffers, only the buffers all of these match: `name=<text>`,
    /// `min=<bytes>`, `max=<bytes>`, `seen=<No, Cached, Combined>`,
    /// `id=<a>..<b>`, or `!` and one of those (may be given several times).
    #[arg(long)]
    only_buffers: Vec<String>,
    /// One ExecuteCommandLists for the whole frame.
    #[arg(long)]
    one_submit: bool,
    /// Let copies of what the CPU wrote also overwrite what the card wrote in
    /// the replay (as the recorded commands say).
    #[arg(long)]
    no_merge: bool,
    /// A full wait after every draw, dispatch, copy and clear.
    #[arg(long)]
    wait_all: bool,
    /// Each list sent on its own, and waited for.
    #[arg(long)]
    wait_lists: bool,
    /// Milliseconds to wait after sending each submission: the card stands
    /// idle between them, as it does while the title prepares the next.
    #[arg(long, default_value_t = 0.0)]
    pace: f64,
    /// Present to a small window after each loop: frame capture tools
    /// (Nsight Graphics, PIX) cut frames at presents.
    #[arg(long)]
    present: bool,
    /// The system's breadcrumbs after every command (VICTORY_D3D12_DRED=light).
    #[arg(long)]
    breadcrumbs: bool,
    /// Run only these lists, by their place in the frame (`3..7`, or `5`);
    /// of the others only barriers.
    #[arg(long)]
    only: Option<String>,
    /// Leave out what runs a pipeline whose name or DXIL hash has this in it
    /// (may be given several times).
    #[arg(long = "skip-shader")]
    skip_shader: Vec<String>,
    /// Run this submission's barriers alone, nothing else of it (several
    /// times, or separated by commas); `--listing` says which lists are of
    /// which submission and queue kind.
    #[arg(long = "skip-submission", value_delimiter = ',')]
    skip_submission: Vec<u32>,
    /// Find the commands that make identical runs differ: each list is run
    /// this often from the same memory.
    #[arg(long, num_args = 0..=1, default_missing_value = "3")]
    diverge: Option<u32>,
    /// Find where the picture's variants are decided: from each list on, the
    /// rest of the frame is run this often from the same memory.
    #[arg(long, num_args = 0..=1, default_missing_value = "5")]
    diverge_picture: Option<u32>,
    /// Run each draw of one list (--lists) whose pipeline's name has this in
    /// it alone, --diverge times: how many outcomes it has.
    #[arg(long)]
    draws: Option<String>,
    /// Say which lists (with --lists: commands) change words of buffers:
    /// `<resource>:<offset>:<bytes>` (hexadecimal; repeatable).
    #[arg(long)]
    watch: Vec<String>,
    /// With --diverge-picture and one list in --lists: its commands (`0..900`)
    /// and how many are stepped over at a time.
    #[arg(long)]
    commands: Option<String>,
    #[arg(long, default_value_t = 1)]
    step: usize,
    /// With --diverge and --diverge-picture: only these lists (`3..7`).
    #[arg(long)]
    lists: Option<String>,
    /// With --diverge: the most commands named of one list.
    #[arg(long, default_value_t = 4)]
    roots: u32,
    /// Name resources the frame changes that the replay does not put back.
    #[arg(long)]
    check_written: bool,
    /// Run the frame twice and say which words the copies of the CPU's sides
    /// of card buffers bring that the card holds another value of, and what
    /// shaders wrote that was not declared as written.
    #[arg(long)]
    upcopies: bool,
    /// Run the frame once and compare, submission by submission, what the
    /// card wrote to memory the CPU sees with the recorded run (a capture
    /// with `card.bin`): the first submission that differs.
    #[arg(long)]
    check_card: bool,
    /// Hash what a loop may change as loaded, run the frame once, restore,
    /// and say which resources differ: where a later loop starts elsewhere.
    #[arg(long)]
    check_restore: bool,
    /// Name what the heap slots hold that a command's constants name:
    /// `<list>:<command>`.
    #[arg(long)]
    slots: Option<String>,
    /// Only write the DXIL of pipelines with this in their name to the
    /// capture's `shaders` folder.
    #[arg(long)]
    dump: Option<String>,
    /// Only write the frame's buffers and the commands of these lists (`3..7`).
    #[arg(long)]
    listing: Option<String>,
    /// Only write what the dispatches of these lists have bound (`3..7`).
    #[arg(long)]
    flow: Option<String>,
    /// With --flow: draws too.
    #[arg(long)]
    flow_draws: bool,
    /// Which commands write a resource: `<resource>[.<subresource>][:<from>..<to>]`
    /// (the number, or text in the name; bytes of a buffer in decimal or
    /// `0x`; repeatable). From the capture alone, no device is made.
    #[arg(long)]
    writers: Vec<String>,
    /// Which commands read a resource (as --writers).
    #[arg(long)]
    readers: Vec<String>,
    /// What the frame reads that the capture does not hold, and which of our
    /// detiling dispatches would reach outside their buffers. From the
    /// capture alone, no device is made.
    #[arg(long)]
    missing: bool,
    /// With --missing: reads listed one by one, at most.
    #[arg(long, default_value_t = 200)]
    missing_lines: usize,
    /// Our detiling dispatches that would reach outside their buffers (see
    /// --missing) run as recorded: by default they run with no groups.
    #[arg(long)]
    keep_outside: bool,
    /// Also make the committed textures nothing of the frame names (no
    /// command, view or present): by default they are left out, which keeps
    /// a big frame within the card's memory. For looking at one of them.
    #[arg(long)]
    all_resources: bool,
    /// With --writers or --readers: only the last one before `<list>:<command>`.
    #[arg(long)]
    before: Option<String>,
    /// With --writers or --readers: leave out views that only a root constant
    /// may lead to.
    #[arg(long)]
    bound_only: bool,
    /// With --writers or --readers: how many slots after a root constant that
    /// is a place in the heap count as reachable by it.
    #[arg(long, default_value_t = 16)]
    reach: u32,
    /// With --writers (one buffer): run the frame with a copy of the range after
    /// each command that may write it, and say which changed bytes.
    #[arg(long)]
    measured: bool,
    /// With --writers, --readers (of --lists, else the whole frame) or
    /// --extract: run the frame once and take the heap views each draw and
    /// dispatch was seen to pick (the shaders' read marks), not those within
    /// --reach of a root constant. The capture's shaders are translated
    /// once more to mark every heap view they take (into a folder beside
    /// the capture, one per translator build, kept), not only those at a
    /// computed index. What
    /// is measured is kept (`picked.txt` in the capture's folder) and
    /// answers later questions of the same lists without a run.
    #[arg(long)]
    picked: bool,
    /// With --picked: measure even when the capture keeps a measurement of
    /// these lists (`picked.txt` in its folder), and keep the new one there.
    #[arg(long)]
    measure_again: bool,
    /// With --flow: heap slots shown from each place named.
    #[arg(long, default_value_t = 40)]
    flow_slots: u32,
    /// Run the frame once and save textures as pictures in this folder, with
    /// what values they hold (see --texture, --until).
    #[arg(long)]
    images: Option<PathBuf>,
    /// With --images: `<resource>[.<subresource>]` (repeatable); none: all
    /// that the frame's shaders write.
    #[arg(long)]
    texture: Vec<String>,
    /// With --images and no --texture: from this many texels on.
    #[arg(long, default_value_t = 4096)]
    least: u64,
    /// With --images: the widest picture.
    #[arg(long, default_value_t = 960)]
    width: u32,
    /// With --images: the values too.
    #[arg(long)]
    raw: bool,
    /// The last command that runs, `<list>:<command>`; after it only barriers.
    #[arg(long)]
    until: Option<String>,
    /// Say which commands change the pixel: `<x>,<y>` of the presented
    /// picture, or `<resource>[.<subresource>]:<x>,<y>` of a texture
    /// (repeatable). With --lists, only those are looked into.
    #[arg(long)]
    pixel: Vec<String>,
    /// With --pixel: the size of the picture the points are of (`1280x720`),
    /// if it is another than the presented one's.
    #[arg(long)]
    of: Option<String>,
    /// With --pixel: depth targets too.
    #[arg(long)]
    depth: bool,
    /// With --pixel: leave out textures that shaders may write (unordered
    /// access).
    #[arg(long)]
    targets_only: bool,
    /// With --pixel: indirect calls whose draws are run one by one:
    /// `<list>:<command>` (repeatable).
    #[arg(long)]
    split: Vec<String>,
    /// With --pixel: a direct draw run in pieces of some primitives each,
    /// each named: `<list>:<command>[:<primitives a piece>]` (1 when not
    /// given; a list topology; repeatable).
    #[arg(long)]
    primitives: Vec<String>,
    /// Take shaders from this folder where it has them (`<hash>.dxil`, by the
    /// hash the runtime names the title's shader by).
    #[arg(long)]
    shaders: Option<PathBuf>,
    /// With --compare: the folder the second run's shaders are from.
    #[arg(long)]
    shaders_b: Option<PathBuf>,
    /// Pipeline state changed where the pipelines are made:
    /// `<pipeline>:<field>=<value>[,...]`, a pipeline by number, `*` or text
    /// in its name or DXIL hash; fields `depth.func`, `depth.write`,
    /// `stencil.*`, `blend[N].*`, `raster.*` (see docs/replay.md; repeatable).
    #[arg(long)]
    pso: Vec<String>,
    /// Root signatures changed: `<root>:flags=...` or `sampler[N].<field>=...`;
    /// the root by number, `*` or text as for --pso (repeatable).
    #[arg(long)]
    root: Vec<String>,
    /// Sampler descriptors changed: `<slot|a..b|*>:filter=point,address=clamp,...`
    /// (repeatable).
    #[arg(long)]
    sampler: Vec<String>,
    /// Root arguments of some draws or dispatches alone:
    /// `<list>:<command>[..<command>]:c<param>[<offset>]=<value>` (a root
    /// constant), `t<param>=<slot>` (where a table starts) or
    /// `v<param>=<resource>[+<offset>]`, `v<param>+=<n>`, `v<param>-=<n>` (a
    /// root view rebound or moved by bytes), joined by `,`; put back after
    /// each (repeatable).
    #[arg(long = "arg")]
    args: Vec<String>,
    /// With --compare: what each texture and buffer the frame writes holds after
    /// each run, as a difference per target (the `--top` largest are listed).
    #[arg(long)]
    diff_targets: bool,
    /// Only translate the capture's shaders, into this folder (for --shaders),
    /// with the translator's settings of this run. Containers are looked up in
    /// `containers` beside the capture, and first collected there from the
    /// title's files.
    #[arg(long)]
    retranslate: Option<PathBuf>,
    /// Save one draw or dispatch as a small capture of its own (`<list>:<command>`,
    /// repeatable; see --out, --reach): play the capture up to it, keep the
    /// pipeline, bindings and exactly the resources it can touch, and what it
    /// wrote. `victory sim` runs that.
    #[arg(long)]
    extract: Vec<String>,
    /// One lane's register values at a draw or dispatch, `<list>:<command>`,
    /// with --lane: its shaders are translated once more to record every
    /// register an instruction writes, of that lane alone, in order (`victory
    /// shader-info --disasm` names the places). Into `values-shaders` beside
    /// the capture, made again each run.
    #[arg(long)]
    values: Option<String>,
    /// With --values: `<x>,<y>`, the pixel shader's lane at that pixel of
    /// its target, or `<group x>,<group y>,<group z>,<thread>`, a compute
    /// lane (the host thread's flat index in its group). Repeat it, or
    /// separate lanes with `;`, for up to 16 lanes of the command in one run.
    #[arg(long)]
    lane: Vec<String>,
    /// With --extract: the folder (with several commands, one folder
    /// `<list>-<command>` each inside it).
    #[arg(long)]
    out: Option<PathBuf>,
    /// With --extract: the most megabytes of contents a capture may hold.
    #[arg(long, default_value_t = 2048)]
    max_mb: u64,
    /// With --extract: keep buffers whole, not only what their views name.
    #[arg(long)]
    whole: bool,
    /// With --extract: another resource (by number) to keep whole with all its
    /// views in the heaps (repeatable).
    #[arg(long)]
    also: Vec<u32>,
    /// With --extract: leave out what the commands before it in its list wrote.
    #[arg(long)]
    no_locals: bool,
    /// Use the software adapter (WARP) instead of the card.
    #[arg(long)]
    warp: bool,
    /// Use the D3D12 debug layer (slow).
    #[arg(long)]
    debug_layer: bool,
}

/// `victory sim`: the one command of a capture made by `--extract`, run again.
#[derive(Args)]
pub(crate) struct Sim {
    /// The folder `victory replay --extract` made.
    folder: PathBuf,
    /// Run this folder's shaders in place of the recorded ones (`<hash>.dxil`,
    /// from `victory replay <capture> --retranslate <folder>`).
    #[arg(long)]
    shaders: Option<PathBuf>,
    /// Run on the software adapter (WARP) instead of the card.
    #[arg(long)]
    warp: bool,
    /// Values that differ by no more than this, relative to their size (at
    /// least 1), are the same (default: 0 on the card, 0.001 with --warp).
    #[arg(long)]
    tolerance: Option<f64>,
    /// How many of the first different places are listed for each output.
    #[arg(long, default_value_t = 8)]
    show: usize,
    /// Also check that every input is in its resource as saved after loading.
    #[arg(long)]
    inputs: bool,
    /// Compare with the outputs the recorded program made on this machine
    /// (`--make-baseline`) in place of the recorded ones.
    #[arg(long)]
    baseline: bool,
    /// Run the recorded program and save what it makes as the baseline.
    #[arg(long)]
    make_baseline: bool,
    /// After the checked run, run the command this many times more (what
    /// each run changed put back before the next) and report the card's
    /// own time: the median and the fastest.
    #[arg(long, default_value_t = 0)]
    repeat: u32,
    /// Use the D3D12 debug layer (slow).
    #[arg(long)]
    debug_layer: bool,
}

/// Runs the command; the exit code is 1 when an output differs.
pub(crate) fn simulate(s: Sim) -> Result<()> {
    let options = Options {
        shaders: s.shaders,
        warp: s.warp,
        debug: s.debug_layer,
        ..Default::default()
    };
    let check = play::sim::Check {
        tolerance: s.tolerance.unwrap_or(if s.warp { 1e-3 } else { 0.0 }),
        show: s.show,
        inputs: s.inputs,
        baseline: s.baseline,
        make_baseline: s.make_baseline,
        repeat: s.repeat,
    };
    let done = play::sim::simulate(&s.folder, &options, &check)?;
    print!("{}", done.text());
    if !done.same() {
        std::process::exit(1);
    }
    Ok(())
}

/// `3..7` (both included) or `5`.
fn range(text: &str) -> Option<(u32, u32)> {
    match text.split_once("..") {
        Some((a, b)) => Some((a.trim().parse().ok()?, b.trim().parse().ok()?)),
        None => text.trim().parse().ok().map(|n| (n, n)),
    }
}

/// Two numbers with `by` between them.
fn pair(text: &str, by: char) -> Option<(u32, u32)> {
    let (a, b) = text.split_once(by)?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

pub(crate) fn run(r: Replay) -> Result<()> {
    if let Some(text) = &r.dump {
        for line in play::dump(&r.folder, text)? {
            println!("{line}");
        }
        return Ok(());
    }
    if let Some(text) = &r.listing {
        let lists = range(text).with_context(|| format!("--listing {text}"))?;
        return play::listing(&r.folder, lists, &mut |line| println!("{line}"));
    }
    if let Some(text) = &r.flow {
        let lists = range(text).with_context(|| format!("--flow {text}"))?;
        return play::look::flow(&r.folder, lists, r.flow_draws, r.flow_slots, &mut |line| println!("{line}"));
    }
    if let Some(into) = &r.retranslate {
        return retranslate(&r.folder, into, false);
    }
    if !r.writers.is_empty() || !r.readers.is_empty() {
        return queries(&r);
    }
    if r.missing {
        return play::missing::report(&r.folder, r.missing_lines, &mut |line| println!("{line}"));
    }
    let until = match &r.until {
        Some(text) => Some(
            text.split_once(':')
                .and_then(|(l, c)| Some((l.parse().ok()?, c.parse().ok()?)))
                .with_context(|| format!("--until {text}: not <list>:<command>"))?,
        ),
        None => None,
    };
    let only = match &r.only {
        Some(text) => Some(
            range(text)
                .with_context(|| format!("--only {text}: not a list or a range of lists (3..7)"))?,
        ),
        None => None,
    };
    let tweaks = victory_gpu::replay::tweak::Tweaks::parse(&r.pso, &r.root, &r.sampler).map_err(|e| anyhow::anyhow!(e))?;
    let args = r
        .args
        .iter()
        .map(|a| victory_gpu::replay::edit::ArgEdit::parse(a))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!(e))?;
    let options = Options {
        loops: r.loops.max(1),
        restore: !r.no_restore,
        detailed: matches!(r.timing, Timing::Detailed),
        top: r.top,
        image: r.image,
        buffers: match r.buffers {
            Buffers::AsRecorded => play::Buffers::AsRecorded,
            Buffers::Vram => play::Buffers::Card,
            Buffers::Sysmem => play::Buffers::Pc,
        },
        only_buffers: r.only_buffers,
        no_barriers: r.no_barriers,
        merge_barriers: r.merge_barriers,
        skip_clamps: r.skip_clamps,
        skip_hash_passes: r.skip_hash_passes,
        one_submit: r.one_submit,
        merge: !r.no_merge,
        wait_all: r.wait_all,
        wait_lists: r.wait_lists,
        pace: r.pace,
        present: r.present,
        only,
        until,
        skip_shaders: r.skip_shader,
        skip_submissions: r.skip_submission,
        shaders: r.shaders,
        shaders_b: r.shaders_b,
        compare: r.compare,
        debug: r.debug_layer,
        breadcrumbs: r.breadcrumbs,
        tweaks,
        args,
        diff_targets: r.diff_targets,
        warp: r.warp,
        keep_outside: r.keep_outside,
        all_resources: r.all_resources,
        marks: false,
    };
    if let Some(text) = &r.values {
        return values(&r.folder, text, &r.lane, options);
    }
    if !r.extract.is_empty() {
        let out = r.out.clone().context("--extract needs --out <folder>")?;
        let mut at = Vec::new();
        for text in &r.extract {
            let place = text
                .split_once(':')
                .and_then(|(l, c)| Some((l.trim().parse().ok()?, c.trim().parse().ok()?)))
                .with_context(|| format!("--extract {text}: not <list>:<command>"))?;
            at.push(place);
        }
        // Measured in a run of its own (or kept from one): the shaders that
        // mark every read are not the ones the extract keeps, nor the run it
        // is taken from.
        let picked = if r.picked {
            let lists = (at.iter().map(|a| a.0).min().unwrap_or(0), at.iter().map(|a| a.0).max().unwrap_or(0));
            Some(measured_picks(&r.folder, &options, lists, r.measure_again, false)?)
        } else {
            None
        };
        let mut player = play::Player::load(&r.folder, &options)?;
        for place in &at {
            let folder = if at.len() == 1 { out.clone() } else { out.join(format!("{}-{}", place.0, place.1)) };
            let x = play::sim::Extract { at: *place, folder, reach: r.reach, most: r.max_mb << 20, whole: r.whole, also: r.also.clone(), locals: !r.no_locals, picked: picked.clone() };
            player.extract(&options, &x, &mut |line| println!("{line}"))?;
        }
        return Ok(());
    }
    if let Some(text) = &r.slots {
        let (list, command) = text
            .split_once(':')
            .and_then(|(l, c)| Some((l.parse().ok()?, c.parse().ok()?)))
            .with_context(|| format!("--slots {text}: not <list>:<command>"))?;
        let mut player = play::Player::load(&r.folder, &options)?;
        return player.slots(list, command, &mut |line| println!("{line}"));
    }
    if let Some(folder) = &r.images {
        let mut which = Vec::new();
        for text in &r.texture {
            let (id, sub) = text.split_once('.').unwrap_or((text, "0"));
            let bad = || format!("--texture {text}");
            which.push((id.parse().with_context(bad)?, sub.parse().with_context(bad)?));
        }
        let images = play::look::Images {
            which,
            least: r.least,
            folder: folder.clone(),
            width: r.width,
            raw: r.raw,
        };
        let mut player = play::Player::load(&r.folder, &options)?;
        return player.images(&options, &images, &mut |line| println!("{line}"));
    }
    if !r.pixel.is_empty() {
        let mut player = play::Player::load(&r.folder, &options)?;
        let mut pixels = play::pixel::Pixels {
            depth: r.depth,
            written: !r.targets_only,
            ..Default::default()
        };
        if let Some(text) = &r.lists {
            pixels.lists = Some(range(text).with_context(|| format!("--lists {text}"))?);
        }
        let of = match &r.of {
            Some(text) => Some(pair(text, 'x').with_context(|| format!("--of {text}"))?),
            None => None,
        };
        for text in &r.pixel {
            let bad = || format!("--pixel {text}");
            match text.split_once(':') {
                Some((what, at)) => {
                    let (id, sub) = what.split_once('.').unwrap_or((what, "0"));
                    let (x, y) = pair(at, ',').with_context(bad)?;
                    let id = id.parse().with_context(bad)?;
                    let sub = sub.parse().with_context(bad)?;
                    pixels.texels.push((id, sub, x, y));
                }
                None => {
                    let (mut x, mut y) = pair(text, ',').with_context(bad)?;
                    if let (Some((w, h)), Some((pw, ph))) = (of, player.picture_size()) {
                        x = x * pw / w.max(1);
                        y = y * ph / h.max(1);
                    }
                    pixels.points.push((x, y));
                }
            }
        }
        for text in &r.split {
            pixels
                .split
                .push(pair(text, ':').with_context(|| format!("--split {text}"))?);
        }
        for text in &r.primitives {
            let (at, per) = match text.matches(':').count() {
                2 => text.rsplit_once(':').map(|(at, per)| (at, per.trim().parse().ok())).unwrap_or((text, None)),
                _ => (text.as_str(), Some(1)),
            };
            let ((list, command), per) = pair(at, ':')
                .zip(per)
                .with_context(|| format!("--primitives {text}: expected <list>:<command>[:<primitives a piece>]"))?;
            pixels.primitives.push((list, command, per));
        }
        return player.pixel(&options, &pixels, &mut |line| println!("{line}"));
    }
    if r.check_written {
        let mut player = play::Player::load(&r.folder, &options)?;
        return player.check_written(&mut |line| println!("{line}"));
    }
    if r.upcopies {
        let mut player = play::Player::load(&r.folder, &options)?;
        return player.upcopies(&options, &mut |line| println!("{line}"));
    }
    if r.check_restore {
        let mut player = play::Player::load(&r.folder, &options)?;
        return player.check_restore(&options, &mut |line| println!("{line}"));
    }
    if r.check_card {
        let mut player = play::Player::load(&r.folder, &options)?;
        return player.check_card(&options, &mut |line| println!("{line}"));
    }
    let mut watched = Vec::new();
    for text in &r.watch {
        let mut n = text
            .split(':')
            .map(|p| u64::from_str_radix(p.trim_start_matches("0x"), 16));
        let mut next = || {
            n.next()
                .and_then(Result::ok)
                .with_context(|| format!("--watch {text}"))
        };
        let id = text
            .split(':')
            .next()
            .and_then(|p| p.parse().ok())
            .with_context(|| format!("--watch {text}"))?;
        let _ = next();
        watched.push((id, next()?, next()?));
    }
    if let Some(runs) = r
        .diverge
        .or(r.diverge_picture)
        .or((!watched.is_empty()).then_some(2))
    {
        let lists = match &r.lists {
            Some(text) => Some(range(text).with_context(|| format!("--lists {text}"))?),
            None => None,
        };
        let search = play::diverge::Search {
            runs: runs.max(2),
            lists,
            roots: r.roots,
            wait_all: options.wait_all,
            options: options.clone(),
        };
        let mut player = play::Player::load(&r.folder, &options)?;
        if !watched.is_empty() {
            return player.watch(&search, &watched, &mut |line| println!("{line}"));
        }
        if let Some(text) = &r.draws {
            return player.diverge_draws(&search, text, &mut |line| println!("{line}"));
        }
        if r.diverge_picture.is_some() {
            let commands = match &r.commands {
                Some(text) => Some(range(text).with_context(|| format!("--commands {text}"))?),
                None => None,
            };
            return player
                .diverge_picture(&search, commands, r.step, &mut |line| println!("{line}"));
        }
        return player.diverge(&search, &mut |line| println!("{line}"));
    }
    let reports = play::replay(&r.folder, &options)?;
    for (what, report) in &reports {
        println!("{}", report.text(what));
    }
    if let [(_, before), (_, after)] = &reports[..] {
        println!("{:+.2} ms", after.median_ms() - before.median_ms());
    }
    Ok(())
}

/// `--writers` and `--readers`.
fn queries(r: &Replay) -> Result<()> {
    use play::query::{Query, Target};
    let before = match &r.before {
        Some(text) => Some(
            text.split_once(':')
                .and_then(|(l, c)| Some((l.parse().ok()?, c.parse().ok()?)))
                .with_context(|| format!("--before {text}: not <list>:<command>"))?,
        ),
        None => None,
    };
    let lists = match &r.lists {
        Some(text) => Some(range(text).with_context(|| format!("--lists {text}"))?),
        None => None,
    };
    let targets = |all: &[String], flag: &str| -> Result<Vec<Target>> {
        all.iter()
            .map(|t| Target::parse(t).with_context(|| format!("{flag} {t}: not <resource>[.<subresource>][:<from>..<to>]")))
            .collect()
    };
    let query = |writes: bool, targets| Query {
        targets,
        writes,
        before,
        span: r.reach,
        bound_only: r.bound_only,
        lists,
        picked: None,
    };
    let mut asked = Vec::new();
    if !r.writers.is_empty() {
        asked.push(query(true, targets(&r.writers, "--writers")?));
    }
    if !r.readers.is_empty() {
        asked.push(query(false, targets(&r.readers, "--readers")?));
    }
    if r.measured {
        let [q] = &asked[..] else {
            anyhow::bail!("--measured is of --writers alone");
        };
        let [t] = &q.targets[..] else {
            anyhow::bail!("--measured is of one resource");
        };
        let options = Options::default();
        let mut player = play::Player::load(&r.folder, &options)?;
        return player.measure(&options, q, t, &mut |line| println!("{line}"));
    }
    if r.picked && !asked.is_empty() {
        let picked = measured_picks(&r.folder, &Options::default(), lists.unwrap_or((0, u32::MAX)), r.measure_again, true)?;
        for q in &mut asked {
            q.picked = Some(picked.clone());
        }
    }
    for q in &asked {
        play::query::ask(&r.folder, q, &mut |line| println!("{line}"))?;
    }
    Ok(())
}

/// The lanes `--lane` names: each value may hold several, separated by `;`.
fn lanes(given: &[String]) -> Result<Vec<(String, victory_shader::emit::ValueProbe)>> {
    use victory_shader::emit::ValueProbe;
    let mut out = Vec::new();
    for lane in given.iter().flat_map(|g| g.split(';')).map(str::trim).filter(|l| !l.is_empty()) {
        let n: Vec<u32> = lane
            .split(',')
            .map(|v| v.trim().parse())
            .collect::<std::result::Result<_, _>>()
            .with_context(|| format!("--lane {lane}: numbers"))?;
        let probe = match n[..] {
            [x, y] => ValueProbe::Pixel { x, y },
            [gx, gy, gz, thread] => ValueProbe::Thread { group: [gx, gy, gz], thread },
            _ => anyhow::bail!("--lane {lane}: <x>,<y> or <group x>,<group y>,<group z>,<thread>"),
        };
        out.push((lane.to_owned(), probe));
    }
    Ok(out)
}

/// `--values`: the lanes' traces, one block each.
fn values(folder: &std::path::Path, text: &str, lane: &[String], options: Options) -> Result<()> {
    use victory_shader::emit::{VALUE_PROBE_LANES, VALUE_PROBE_RECORDS, VALUE_PROBE_SCALAR, ValueProbes};
    let named = lanes(lane)?;
    anyhow::ensure!(!named.is_empty(), "--values needs --lane");
    // A lane given twice is traced once.
    let mut probes: Vec<victory_shader::emit::ValueProbe> = Vec::new();
    for (_, p) in &named {
        if !probes.contains(p) {
            probes.push(*p);
        }
    }
    anyhow::ensure!(probes.len() <= VALUE_PROBE_LANES, "--lane: at most {VALUE_PROBE_LANES} lanes in one run");
    let at = match play::values::in_extract(folder, text)? {
        Some(at) => at,
        None => text
            .split_once(':')
            .and_then(|(l, c)| Some((l.trim().parse().ok()?, c.trim().parse().ok()?)))
            .with_context(|| format!("--values {text}: not <list>:<command>"))?,
    };
    if options.shaders.is_some() {
        anyhow::bail!("--values takes its own shaders: not with --shaders");
    }
    let began = std::time::Instant::now();
    let wanted = play::values::shaders_at(folder, at)?;
    let into = kept_beside(folder, "values-shaders")?;
    if into.exists() {
        std::fs::remove_dir_all(&into)?;
    }
    let shader_options = victory_shader::emit::Options {
        view_marks: true,
        view_reads: true,
        value_probe: ValueProbes::new(&probes),
        ..Default::default()
    };
    translate_shaders(folder, &into, &wanted, shader_options)?;
    let translated = began.elapsed();
    let options = Options { shaders: Some(into), marks: true, ..options };
    let mut player = play::Player::load(folder, &options)?;
    let loaded = began.elapsed();
    let traces = player.values(&options, at, probes.len())?;
    // The process ends after the traces are printed: destroying the pipelines
    // and resources one by one took 53 s on an extract (the load took as long).
    std::mem::forget(player);
    eprintln!(
        "--values: translated {:.1} s, loaded {:.1} s, traced {:.1} s",
        translated.as_secs_f64(),
        (loaded - translated).as_secs_f64(),
        (began.elapsed() - loaded).as_secs_f64()
    );
    for (lane, probe) in &named {
        let (asked, all) = &traces[probes.iter().position(|p| p == probe).expect("a lane traced")];
        let kept = if *asked as usize > all.len() { format!(", the first {} kept", all.len()) } else { String::new() };
        println!("{text} {lane}: {asked} register values written by the lane{kept}");
        if *asked == 0 {
            println!("  (no instruction ran in that lane: no such pixel or thread in this command, or its stage has none)");
        }
        for v in all {
            let reg = if v.reg & VALUE_PROBE_SCALAR != 0 { format!("s{}", v.reg & 0xFF) } else { format!("v{}", v.reg) };
            println!(
                "  {:#06x}{} {reg} = {:#010x}  {} / {}",
                v.place,
                if v.k > 0 { format!(".{}", v.k) } else { String::new() },
                v.value,
                float(f32::from_bits(v.value)),
                v.value as i32
            );
        }
        if *asked > VALUE_PROBE_RECORDS {
            println!("  (the lane wrote more than {VALUE_PROBE_RECORDS}: loops)");
        }
    }
    Ok(())
}

/// `name` beside a capture, or inside a one-command capture (an extract keeps
/// its own: several extracts of one folder do not share it).
fn kept_beside(folder: &std::path::Path, name: &str) -> Result<PathBuf> {
    let capture = play::find(folder)?;
    Ok(if capture.join("sim.bin").exists() { capture.join(name) } else { capture.with_file_name(name) })
}

/// A float as people read it: the very small and very large with an
/// exponent.
fn float(f: f32) -> String {
    let a = f.abs();
    if f == 0.0 || !f.is_finite() || (1e-4..1e7).contains(&a) { format!("{f}") } else { format!("{f:e}") }
}

/// The heap slots each draw and dispatch of `lists` took (`--picked`):
/// from the capture's kept measurement when it has these lists (no device),
/// else measured in a run of its own and kept. A run of `options` that plays
/// the frame otherwise than recorded is measured and not kept. `ends`: the
/// process ends after the answer, so the player is not taken down (that
/// takes a long time on a whole frame).
fn measured_picks(
    folder: &std::path::Path,
    options: &Options,
    lists: (u32, u32),
    again: bool,
    ends: bool,
) -> Result<play::picked::Picked> {
    if options.shaders.is_some() {
        anyhow::bail!("--picked takes its own shaders: not with --shaders");
    }
    let capture = play::find(folder)?;
    let as_recorded = !options.edited() && options.until.is_none();
    if as_recorded && !again
        && let Some(saved) = play::picked::saved(&capture)?
        && saved.covers(lists)
    {
        let picked = saved.of(lists);
        println!(
            "--picked: {} draws and dispatches, measured before ({})",
            picked.len(),
            capture.join(play::picked::SAVED).display()
        );
        return Ok(picked);
    }
    let measuring = picking(folder, options.clone())?;
    let mut player = play::Player::load(folder, &measuring)?;
    let picked = player.picked(&measuring, lists)?;
    let frame_lists = player.lists();
    if ends {
        std::mem::forget(player);
    } else {
        drop(player);
    }
    println!("--picked: {} draws and dispatches measured", picked.len());
    if as_recorded {
        match play::picked::save(&capture, frame_lists, lists, &picked) {
            Ok(()) => println!("--picked: kept in {}", capture.join(play::picked::SAVED).display()),
            Err(e) => eprintln!("--picked: not kept ({e:#})"),
        }
    }
    Ok(picked)
}

/// `options` for `--picked`: the capture's shaders translated to mark every
/// view they take from a heap (kept in `picked-shaders` beside the capture),
/// and the marks' view added to every root signature.
fn picking(folder: &std::path::Path, options: Options) -> Result<Options> {
    if options.shaders.is_some() {
        anyhow::bail!("--picked takes its own shaders: not with --shaders");
    }
    let capture = play::find(folder)?;
    let into = play::picked::folder(&capture);
    // (`done` names the translator's build that made them.)
    let done = into.join("done");
    if !std::fs::read(&done).is_ok_and(|b| b == victory_shader::BUILD_HASH.as_bytes()) {
        retranslate(folder, &into, true)?;
        std::fs::write(&done, victory_shader::BUILD_HASH)?;
    }
    Ok(Options {
        shaders: Some(into),
        marks: true,
        ..options
    })
}

/// Translates the capture's shaders into `into`; `all`: every view taken
/// from a heap is marked (`view_reads_all`), not only those at a computed
/// index.
fn retranslate(folder: &std::path::Path, into: &std::path::Path, all: bool) -> Result<()> {
    let wanted = play::title_shaders(folder)?;
    // As the runtime makes them (`shader_cache::host_shader`), with this
    // host's other choices at their defaults.
    let options = victory_shader::emit::Options {
        view_marks: true,
        view_reads: true,
        view_reads_all: all,
        ..Default::default()
    };
    translate_shaders(folder, into, &wanted, options)
}

/// Translates the shaders `wanted` (stage, title hash) of a capture into
/// `into` with `options`, their containers found in the title's files
/// (kept in `containers` beside the capture).
fn translate_shaders(
    folder: &std::path::Path,
    into: &std::path::Path,
    wanted: &std::collections::BTreeSet<(String, String)>,
    options: victory_shader::emit::Options,
) -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let kept = kept_beside(folder, "containers")?;
    std::fs::create_dir_all(&kept)?;
    std::fs::create_dir_all(into)?;
    let mut missing: std::collections::HashSet<&str> = wanted
        .iter()
        .map(|w| w.1.as_str())
        .filter(|h| !kept.join(format!("{h}.cdxil")).exists())
        .collect();
    if !missing.is_empty() {
        println!("{} of {} containers are looked for in the title's files", missing.len(), wanted.len());
        for root in crate::default_paths(Vec::new())? {
            for entry in walkdir::WalkDir::new(root).into_iter().filter_map(std::result::Result::ok) {
                let size = entry.metadata().map_or(0, |m| m.len());
                if missing.is_empty() || !entry.file_type().is_file() || size > crate::shader::MAX_FILE {
                    continue;
                }
                let Ok(data) = std::fs::read(entry.path()) else { continue };
                for source in crate::shader::sources(&data) {
                    let Some(bytes) = source.bytes() else { continue };
                    let hash = blake3::hash(&bytes).to_hex()[..16].to_owned();
                    if missing.remove(hash.as_str()) {
                        std::fs::write(kept.join(format!("{hash}.cdxil")), &bytes[..])?;
                    }
                }
            }
        }
    }
    println!("{} containers not found", missing.len());
    let all: Vec<_> = wanted.iter().collect();
    let (next, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let started = std::time::Instant::now();
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()) {
            s.spawn(|| {
                while let Some((stage, hash)) = all.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let Ok(bytes) = std::fs::read(kept.join(format!("{hash}.cdxil"))) else { continue };
                    match victory_shader::emit::translate_with(&bytes, options) {
                        Ok(t) => {
                            if std::fs::write(into.join(format!("{hash}.dxil")), &t.dxil).is_ok() {
                                done.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(e) => println!("{stage} {hash}: {e}"),
                    }
                    // A compute program's form for dispatches counted in
                    // threads, which the runtime makes beside the plain one
                    // (`--shaders` swaps it in for those pipelines).
                    if stage == "compute" {
                        let counted = victory_shader::emit::Options { thread_totals: true, ..options };
                        match victory_shader::emit::translate_with(&bytes, counted) {
                            Ok(t) => {
                                drop(std::fs::write(into.join(format!("{hash}.counted.dxil")), &t.dxil));
                                // Where it reads the totals: `--shaders`
                                // tells an older capture's counted
                                // pipelines by it.
                                if let Some(at) = t.thread_totals {
                                    drop(std::fs::write(into.join(format!("{hash}.counted.at")), at.to_string()));
                                }
                            }
                            Err(e) => println!("{stage} {hash} counted: {e}"),
                        }
                    }
                }
            });
        }
    });
    println!("{} of {} shaders translated, {:.1} s", done.into_inner(), all.len(), started.elapsed().as_secs_f64());
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn ranges() {
        assert_eq!(super::range("3..7"), Some((3, 7)));
        assert_eq!(super::range("5"), Some((5, 5)));
        assert_eq!(super::range("x"), None);
        assert_eq!(super::pair("12,7", ','), Some((12, 7)));
        assert_eq!(super::pair("12", ','), None);
        assert_eq!(super::range("1..x"), None);
    }
}
