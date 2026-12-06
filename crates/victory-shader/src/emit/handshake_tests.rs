//! Stores one thread group makes for another to read in title memory: a
//! synthetic GFX10 program in which the two groups of each pair read each
//! other's data early, store their own through a root UAV, wait for the
//! store, count themselves in with an atomic, and the one that comes second
//! reads what the first stored. Builders that climb a tree from its leaves
//! do this. The root UAV is title memory there (`emit` "Title memory"): its
//! loads and stores must see the same memory within a dispatch.

use super::host::{Dispatch, Host, Root, View};
use super::{HostShader, lower, validator};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

/// Groups, one thread each.
const GROUPS: u32 = 1024;
/// Byte offsets in the memory, after the groups' data.
const COUNTS: u32 = 4 * GROUPS;
const READ: u32 = 8 * GROUPS;
const ORDER: u32 = 12 * GROUPS;
const EARLY: u32 = 16 * GROUPS;
const WAIT: u32 = 20 * GROUPS;
const SIZE: u32 = 24 * GROUPS;
/// Atomics each group chains between its early read and its store, so that
/// its partner's early read comes before the store.
const DELAY: usize = 64;
/// The title address of the memory (`memory_tests::page_table` maps it).
const TITLE: u64 = super::memory_tests::TITLE;

const S_WAITCNT_ALL: u32 = 0xBF8C_0000;
const S_WAITCNT_VSCNT: u32 = 0xBBFD_0000;
const GLC: u32 = 1 << 14;
const GLC_DLC: u32 = GLC | 1 << 15;

/// MUBUF `op` (offen) of `data` at `s[12:15] + v[addr]`, with cache bits.
const fn buffer(op: u32, data: u32, addr: u32, cache: u32) -> [u32; 2] {
    [0x38 << 26 | op << 18 | 1 << 12 | cache, 0x80 << 24 | 3 << 16 | data << 8 | addr]
}

/// VOP2 `op` (its first byte) `dst`, inline constant `n`, `src`.
const fn vop2(op: u32, dst: u32, n: u32, src: u32) -> u32 {
    op << 24 | dst << 17 | src << 9 | (128 + n)
}

/// `v_add_nc_u32 dst, literal, src`.
const fn add(dst: u32, literal: u32, src: u32) -> [u32; 2] {
    [0x4A << 24 | dst << 17 | src << 9 | 0xFF, literal]
}

/// The program, its loads of the other group's data with `cache` bits,
/// `delay` chained atomics between the early load and the store; `probe`:
/// where far stores are recorded, and how much further the last store goes.
fn program(cache: u32, delay: usize, probe: Option<(u32, u32)>) -> HostShader {
    const LOAD: u32 = 0x0C;
    const STORE: u32 = 0x1C;
    const ATOMIC_ADD: u32 = 0x32;
    const LSHL: u32 = 0x34;
    const LSHR: u32 = 0x2C;
    const XOR: u32 = 0x3A;
    let mut w = vec![
        0xBE8C_0306, // s_mov_b32 s12, s6: the root UAV's buffer descriptor
        0x880D_FF07,
        0x0001_0000, // s_or_b32 s13, s7, stride 1
        0xBE8E_03C1, // s_mov_b32 s14, -1
        0xBE8F_03FF,
        0x1101_4FAC,          // s_mov_b32 s15, (the console's buffer word 3)
        0x7E14_0208,          // v_mov_b32 v10, s8 (the group)
        0x7E18_0280,          // v_mov_b32 v12, 0
        0xDC30_8000,          // global_load_dword v11, v12, s[0:1]: a pointer in
        0x0B00_000C,          // root constants, so the program uses title memory
        vop2(LSHL, 1, 2, 10), // v1: its data
        vop2(XOR, 2, 1, 10),
        vop2(LSHL, 2, 2, 2), // v2: the other group's data
    ];
    // Read early, so that a cache may hold what was there before.
    w.extend(buffer(LOAD, 3, 2, cache));
    w.push(S_WAITCNT_ALL);
    w.push(0x7E12_0280); // v_mov_b32 v9, 0
    w.extend(add(7, WAIT, 1));
    for _ in 0..delay {
        // Each adds what the one before returned (always 0).
        w.extend(buffer(ATOMIC_ADD, 9, 7, GLC));
        w.push(S_WAITCNT_ALL);
    }
    w.push(vop2(0x4A, 4, 1, 10));
    w.extend(buffer(STORE, 4, 1, GLC)); // data[group] = group + 1
    w.push(S_WAITCNT_VSCNT);
    w.push(0x7E0A_0281); // v_mov_b32 v5, 1
    w.push(vop2(LSHR, 6, 1, 10));
    w.push(vop2(LSHL, 6, 2, 6));
    w.extend(add(6, COUNTS, 6)); // v6: the pair's count
    w.extend(buffer(ATOMIC_ADD, 5, 6, GLC)); // v5: who came before
    w.push(S_WAITCNT_ALL);
    w.extend(add(7, ORDER, 1));
    w.extend(buffer(STORE, 5, 7, 0));
    w.extend(add(7, EARLY, 1));
    w.extend(buffer(STORE, 3, 7, 0));
    w.push(0x7DAA_0A80); // v_cmpx_ne_u32 0, v5
    w.extend(buffer(LOAD, 8, 2, cache));
    w.push(S_WAITCNT_ALL);
    if probe.is_some() {
        // v_mbcnt_lo_u32_b32 v13, -1, 0: the program depends on its lanes,
        // as the tree builders do (`Lower::thread_id` then relabels them).
        w.extend([0xD765_000D, 0x0001_00C1]);
    }
    w.extend(add(7, READ + probe.map_or(0, |p| p.1), 1));
    w.extend(buffer(STORE, 8, 7, 0));
    w.push(0xBF81_0000); // s_endpgm
    let param = |root, sgprs, user_data, slot| RootParam {
        root,
        table_offset_dwords: 0,
        sgprs,
        base_register: 0,
        user_data,
        slot,
    };
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 14,
        layout: vec![
            param(RootType::Constants, 4, 0, 0),
            param(RootType::Descriptor, 2, 6, 1),
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Descriptor,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 1,
            dwords: 4,
            user_data: 6,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 8 << 1 | 1 << 7, // the group's x after eight user SGPRs
            threads: [1, 1, 1],
        }),
        code: w.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
    let io = io::raise(&p, &native).expect("io::raise");
    let l = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
        min_lod_clamp: false,
        mesh_compute: false,
        wave64_native: false,
        thread_totals: false,
        store_probe: probe.map(|p| super::StoreProbe { at: p.0, stores: true, places: [u32::MAX; 4], loops: false }),
        value_probe: None,
        view_marks: false,
        view_reads: false,
        view_reads_all: false,
    })
    .expect("lower");
    assert!(l.memory && l.memory_writes, "the program uses title memory");
    assert!(l.root_uavs.is_empty(), "the root UAV is title memory");
    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: l.dxil,
        user_data: l.user_data,
        samplers: l.samplers,
        static_samplers: Vec::new(),
        root_cbvs: l.root_cbvs,
        root_srvs: l.root_srvs,
        root_uavs: l.root_uavs,
        memory: l.memory,
        memory_writes: l.memory_writes,
        view_addresses: l.view_addresses,
        heap: l.heap,
        heap_writes: l.heap_writes,
        view_marks: l.view_marks,
        wave64_why: None,
        thread_totals: None,
    };
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        v.validate(&mut shader.dxil.clone())
            .expect("DXIL validation failed");
    }
    shader
}

/// A raw UAV's handle annotation: globally coherent or not.
const COHERENT: &str = "{ i32 20491, i32 0 }";
const PLAIN: &str = "{ i32 4107, i32 0 }";
const FENCE: &str = "@dx.op.barrier(i32 80, i32 2)";

/// Loads past the caches (glc) tell that groups read each other's stores,
/// which only globally coherent UAVs promise: waits for stores and atomics
/// that return a value are fences there.
#[test]
fn loads_past_the_caches_make_uavs_coherent_and_store_waits_fences() {
    let (Some(coherent), Some(plain)) = (
        super::tests::dump_dxil(&program(GLC_DLC, 0, None).dxil),
        super::tests::dump_dxil(&program(0, 0, None).dxil),
    ) else {
        eprintln!("no dxc.exe; DXIL check skipped");
        return;
    };
    assert!(coherent.contains(COHERENT) && !coherent.contains(PLAIN), "{coherent}");
    // One after the store's wait, one after the atomic that counts the group.
    assert_eq!(coherent.matches(FENCE).count(), 2, "{coherent}");
    let fence = coherent.find(FENCE).expect("a fence");
    let store = coherent.find("call void @dx.op.rawBufferStore").expect("a store");
    assert!(store < fence, "the store comes before its wait");
    // A program that reads through the caches is as it was.
    assert!(plain.contains(PLAIN) && !plain.contains(COHERENT), "{plain}");
    assert!(!plain.contains(FENCE), "{plain}");
}

/// The raw loads of a DXIL dump that go through a UAV.
fn uav_loads(dxil: &str) -> usize {
    // Bit 12 of the first property dword: a UAV, whatever its other bits.
    let uav = |l: &str| {
        let props = l.split_once("ResourceProperties { i32 ")?.1;
        let props: u32 = props.split(',').next()?.parse().ok()?;
        (props & 0x1000 != 0).then_some(())
    };
    let uavs: Vec<&str> = dxil
        .lines()
        .filter(|l| l.contains("@dx.op.annotateHandle") && uav(l).is_some())
        .filter_map(|l| Some(l.split_once(" = ")?.0.trim()))
        .collect();
    let loads = dxil.lines().filter(|l| l.contains("call") && l.contains("@dx.op.rawBufferLoad"));
    loads
        .filter_map(|l| l.split_once("%dx.types.Handle ")?.1.split(',').next())
        .filter(|h| uavs.contains(&h.trim()))
        .count()
}

/// Only loads that may come after a write go through a UAV: the one after
/// the store and the atomic, and any that goes past the caches. The early
/// ones have nothing before them that orders them.
#[test]
fn only_loads_that_may_follow_a_write_go_through_the_uav() {
    let (Some(past), Some(plain)) = (
        super::tests::dump_dxil(&program(GLC_DLC, 0, None).dxil),
        super::tests::dump_dxil(&program(0, 0, None).dxil),
    ) else {
        eprintln!("no dxc.exe; DXIL check skipped");
        return;
    };
    assert_eq!(uav_loads(&plain), 1, "the late load: {plain}");
    assert_eq!(uav_loads(&past), 2, "both loads of the other group's data: {past}");
}

/// Far stores are recorded ([`super::Options::store_probe`]): each second
/// group's last store goes 3 GiB past the root UAV's address; the others
/// stay near and are not recorded.
#[test]
fn far_stores_are_recorded() {
    const MARKS: u32 = 2 * 4096 / 8;
    const FAR: u32 = 0xC000_0000;
    let shader = program(0, 0, Some((MARKS, FAR)));
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let memory = vec![0u32; (SIZE / 4) as usize];
    let mut ran = 0;
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {label} device; skipped");
            continue;
        };
        if !host.has_waves_of(32) {
            eprintln!("no waves of 32 on {label}; skipped");
            continue;
        }
        let (root, pso) = host.compute_pipeline(&shader).expect("pipeline");
        let mut ud = vec![0u32; shader.user_data_dwords() as usize];
        for u in &shader.user_data {
            ud[u.index as usize] = match u.root {
                RootType::Constants if u.dword < 2 => (TITLE >> (32 * u.dword)) as u32,
                RootType::Descriptor => (TITLE >> (32 * u.dword)) as u32,
                _ => 0,
            };
        }
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![
                        (0, Root::Constants(ud)),
                        (
                            1,
                            Root::View {
                                srv: true,
                                data: super::memory_tests::page_table(0, 2),
                            },
                        ),
                        (2, Root::Uav((MARKS + super::STORE_PROBE_BYTES) / 4)),
                    ],
                    views: &[
                        View::Memory(&memory),
                        View::More,
                        View::NullMemory,
                        View::More,
                    ],
                    samplers: &[],
                    groups: [GROUPS, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let seconds = (0..GROUPS).filter(|g| out[0][(ORDER / 4 + g) as usize] == 1);
        let seconds: Vec<u32> = seconds.collect();
        assert_eq!(seconds.len() as u32, GROUPS / 2, "{label}");
        let records = &out[1][(MARKS / 4) as usize..];
        assert_eq!(records[0], GROUPS / 2, "{label}: far stores");
        let size = (super::STORE_PROBE_RECORD / 4) as usize;
        let kept = (super::STORE_PROBE_BYTES / super::STORE_PROBE_RECORD - 1) as usize;
        let all = records[size..].chunks_exact(size).take(kept.min(seconds.len()));
        let mut groups = Vec::new();
        for r in all {
            let place = r[0];
            assert!(place > 0, "{label}: the store's place");
            assert_eq!(place, records[size], "{label}: one store is far");
            let group = r[4];
            assert_eq!(r[1], READ + FAR + 4 * group, "{label}: the offset");
            assert_eq!([r[2], r[3]], [TITLE as u32, (TITLE >> 32) as u32], "{label}: the address");
            assert_eq!(r[5], 0, "{label}: the thread");
            groups.push(group);
        }
        groups.sort_unstable();
        groups.dedup();
        assert_eq!(groups.len(), kept.min(seconds.len()), "{label}: one record a group");
        assert!(groups.iter().all(|g| seconds.contains(g)), "{label}: second groups only");
        ran += 1;
    }
    if ran == 0 {
        eprintln!("no device with waves of 32; only the translation was checked");
    }
}

/// Where the host drops writes to a copy ([`super::MEMORY_DROPS_WRITES`]),
/// loads through the same root UAV still read it: only writes take the null
/// UAV. The groups' data ends a page whose copy drops writes; what they
/// write about it goes to the next page, in a copy that takes writes. Both
/// pages are marked as written, and nothing is missed.
#[test]
fn loads_read_memory_whose_writes_are_dropped() {
    const PAGE: u32 = 0x1_0000;
    let shader = program(GLC_DLC, DELAY, None);
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let data: Vec<u32> = (0..PAGE / 4).map(|k| 0x5000_0000 + k).collect();
    let results = vec![0u32; ((SIZE - COUNTS) / 4) as usize];
    let address = TITLE + u64::from(PAGE - COUNTS);
    let mut table = super::memory_tests::page_table(super::MEMORY_DROPS_WRITES, 4);
    let next = 4096 + 2 * (4096 + (TITLE as u32 >> 16 & 0xFFF) as usize + 1);
    table[next..next + 2].copy_from_slice(&[2, TITLE as u32 + PAGE]);
    let mut ran = 0;
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {label} device; skipped");
            continue;
        };
        let (root, pso) = host.compute_pipeline(&shader).expect("pipeline");
        let mut ud = vec![0u32; shader.user_data_dwords() as usize];
        for u in &shader.user_data {
            ud[u.index as usize] = match u.root {
                RootType::Constants if u.dword < 2 => (TITLE >> (32 * u.dword)) as u32,
                RootType::Descriptor => (address >> (32 * u.dword)) as u32,
                _ => 0,
            };
        }
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![
                        (0, Root::Constants(ud)),
                        (
                            1,
                            Root::View {
                                srv: true,
                                data: table.clone(),
                            },
                        ),
                        (2, Root::Uav(2 * 4096 / 32)),
                    ],
                    views: &[
                        View::Memory(&data),
                        View::More,
                        View::Memory(&results),
                        View::More,
                        View::NullMemory,
                        View::More,
                    ],
                    samplers: &[],
                    groups: [GROUPS, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(out[0], data, "{label}: writes are dropped");
        let entry = 4096 + (TITLE as u32 >> 16 & 0xFFF) as usize;
        let marks = &out[2];
        let marked: Vec<usize> = (0..marks.len() * 32).filter(|&b| marks[b / 32] >> (b % 32) & 1 != 0).collect();
        assert_eq!(marked, [entry, entry + 1], "{label}: pages");
        let at = |offset: u32, group: u32| out[1][((offset - COUNTS) / 4 + group) as usize];
        let first = (PAGE - COUNTS) / 4;
        for group in 0..GROUPS {
            let held = data[(first + (group ^ 1)) as usize];
            assert_eq!(at(EARLY, group), held, "{label}: group {group}'s early load");
            if at(ORDER, group) == 1 {
                assert_eq!(at(READ, group), held, "{label}: group {group}'s late load");
            }
        }
        ran += 1;
    }
    assert!(ran > 0, "neither hardware nor WARP SM 6.6 device available");
}

#[test]
fn the_second_group_of_a_pair_reads_what_the_first_stored() {
    handshake("loads past the caches", GLC_DLC);
}

/// As above where the code only waits for its store before the atomic (its
/// loads go through the caches): one of the title's tree builders does.
#[test]
fn the_second_group_reads_the_store_without_loads_past_the_caches() {
    handshake("plain loads", 0);
}

fn handshake(what: &str, cache: u32) {
    let shader = program(cache, DELAY, None);
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let memory = vec![0u32; (SIZE / 4) as usize];
    let mut ran = 0;
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {label} device; skipped");
            continue;
        };
        let (root, pso) = host.compute_pipeline(&shader).expect("pipeline");
        let (mut stale, mut seconds, mut early) = (0, 0, 0);
        for _ in 0..16 {
            let mut ud = vec![0u32; shader.user_data_dwords() as usize];
            for u in &shader.user_data {
                ud[u.index as usize] = match u.root {
                    RootType::Constants if u.dword < 2 => (TITLE >> (32 * u.dword)) as u32,
                    RootType::Descriptor => (TITLE >> (32 * u.dword)) as u32,
                    _ => 0,
                };
            }
            let out = host
                .dispatch(
                    &root,
                    &pso,
                    &Dispatch {
                        roots: vec![
                            (0, Root::Constants(ud)),
                            (
                                1,
                                Root::View {
                                    srv: true,
                                    data: super::memory_tests::page_table(0, 2),
                                },
                            ),
                            (2, Root::Uav(2 * 4096 / 32)),
                        ],
                        views: &[
                            View::Memory(&memory),
                            View::More,
                            View::NullMemory,
                            View::More,
                        ],
                        samplers: &[],
                        groups: [GROUPS, 1, 1],
                    },
                )
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            let at = |offset: u32, group: u32| out[0][(offset / 4 + group) as usize];
            for group in 0..GROUPS {
                let other = group ^ 1;
                assert_eq!(at(0, group), group + 1, "{label}: the store of {group}");
                assert_eq!(
                    at(ORDER, group) + at(ORDER, other),
                    1,
                    "{label}: one of {group} and {other} came first"
                );
                if at(ORDER, group) == 1 {
                    seconds += 1;
                    early += u32::from(at(EARLY, group) == 0);
                    stale += u32::from(at(READ, group) != other + 1);
                }
            }
        }
        eprintln!("{label}, {what}: {stale} stale of {seconds} ({early} read the old value early)");
        assert!(early > 0, "{label}, {what}: no read came before its store: the test shows nothing");
        assert_eq!(
            stale, 0,
            "{label}, {what}: of {seconds} second groups, these read a stale value"
        );
        ran += 1;
    }
    assert!(ran > 0, "neither hardware nor WARP SM 6.6 device available");
}
