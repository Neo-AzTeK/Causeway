use super::*;

const W: usize = 480;
const H: usize = 270;

/// Value of a synthetic picture: blocks of different levels on a slow wave,
/// so there are edges everywhere and no two places alike.
fn level(x: i64, y: i64, seed: i64) -> u8 {
    let block = ((x.div_euclid(24) * 7 + y.div_euclid(18) * 13 + seed) * 2_654_435_761i64)
        .rem_euclid(97) as f64;
    let wave = 30.0 * ((x as f64 / 31.0).sin() * (y as f64 / 23.0).cos());
    (60.0 + block + wave).clamp(0.0, 255.0) as u8
}

fn picture(seed: i64) -> Image {
    sampled(|x, y| level(x, y, seed), 1.0)
}

/// A picture whose pixel (x, y) is `f(x, y)`, scaled by `gain`.
fn sampled(f: impl Fn(i64, i64) -> u8, gain: f64) -> Image {
    let mut rgb = Vec::with_capacity(W * H * 3);
    for y in 0..H as i64 {
        for x in 0..W as i64 {
            let v = (f64::from(f(x, y)) * gain) as u8;
            rgb.extend([v, v, v]);
        }
    }
    Image {
        width: W,
        height: H,
        rgb,
    }
}

fn flat(rgb: [u8; 3]) -> Image {
    Image {
        width: W,
        height: H,
        rgb: rgb.repeat(W * H),
    }
}

fn copy(image: &Image) -> Image {
    Image {
        width: image.width,
        height: image.height,
        rgb: image.rgb.clone(),
    }
}

fn whole() -> Rect {
    Rect {
        x0: 0.0,
        y0: 0.0,
        x1: W as f64,
        y1: H as f64,
    }
}

fn scene(name: &str, refs: Vec<Image>, regions: &[(&str, [f64; 4])], valid: Rect) -> Scene {
    let boxed = Rect {
        x0: 100.0,
        y0: 50.0,
        x1: 380.0,
        y1: 220.0,
    };
    Scene {
        name: name.into(),
        size: (W as f64, H as f64),
        ref_size: (W as f64, H as f64),
        map: Map::from_boxes(boxed, boxed),
        area: boxed.grown(150.0),
        valid,
        regions: regions
            .iter()
            .map(|(n, r)| {
                (
                    (*n).to_owned(),
                    Rect {
                        x0: r[0],
                        y0: r[1],
                        x1: r[2],
                        y1: r[3],
                    },
                )
            })
            .collect(),
        refs: refs
            .into_iter()
            .enumerate()
            .map(|(i, image)| {
                Reference::new(
                    format!("ref{i}"),
                    Source::Memory(copy(&image)),
                    &image,
                    (W as f64, H as f64),
                )
            })
            .collect(),
    }
}

fn fields(image: &Image) -> (Field, Field) {
    (
        Field::new(image, COARSE, W as f64),
        Field::new(image, FINE, W as f64),
    )
}

const STRAIGHT: Params = Params {
    k: 1.0,
    dx: 0.0,
    dy: 0.0,
};

#[test]
fn alignment_finds_a_known_shift_and_ignores_brightness() {
    let s = scene("s", vec![picture(1)], &[], whole());
    // Ours shows the picture 14 px to the left and 8 px down, 12 times darker.
    let ours = sampled(|x, y| level(x + 14, y - 8, 1), 1.0 / 12.0);
    let (c, f) = fields(&ours);
    let (score, found) = locate(&s, &c, &f);
    let found = found.expect("the same picture, shifted, is found");
    assert!((found.params.dx - 14.0).abs() <= 2.0, "{found:?}");
    assert!((found.params.dy + 8.0).abs() <= 2.0, "{found:?}");
    assert!((found.params.k - 1.0).abs() < 0.02, "{found:?}");
    assert!(score > 0.7, "{score}");
}

#[test]
fn alignment_finds_a_scale() {
    let s = scene("s", vec![picture(2)], &[], whole());
    // Ours is the picture shrunk by 4 % about the landmark's centre.
    let (cx, cy) = (240.0, 135.0);
    let at = |v: f64, c: f64| (c + (v - c) * 1.04) as i64;
    let ours = sampled(|x, y| level(at(x as f64, cx), at(y as f64, cy), 2), 1.0);
    let (c, f) = fields(&ours);
    let found = locate(&s, &c, &f).1.expect("found");
    assert!((found.params.k - 1.04).abs() <= 0.012, "{found:?}");
}

#[test]
fn the_closest_picture_and_scene_are_chosen_and_strangers_refused() {
    let scenes = [
        scene("a", vec![picture(3), picture(4)], &[], whole()),
        scene("b", vec![picture(5)], &[], whole()),
    ];
    let ours = sampled(|x, y| level(x + 6, y, 4), 0.2);
    match analyse(&scenes, &ours).unwrap() {
        Outcome::Matched(m) => assert_eq!((m.scene, m.reference.as_str()), (0, "ref1")),
        Outcome::Unmatched { structure, .. } => panic!("not matched: {structure}"),
    }
    let stranger = sampled(|x, y| level(x * 3 + y, y * 5, 99), 1.0);
    assert!(matches!(
        analyse(&scenes, &stranger).unwrap(),
        Outcome::Unmatched { .. }
    ));
    assert!(matches!(
        analyse(&scenes, &flat([9, 9, 9])).unwrap(),
        Outcome::Unmatched { .. }
    ));
}

#[test]
fn region_numbers_are_right() {
    // The region is 64 grey in ours and 128 grey in the reference: 2.07 stops.
    let region = [100.0, 60.0, 200.0, 160.0];
    let s = scene("s", vec![flat([128; 3])], &[("r", region)], whole());
    let mut ours = flat([128; 3]);
    for y in 60..160 {
        for x in 100..200 {
            ours.rgb[(y * W + x) * 3..][..3].copy_from_slice(&[64, 64, 64]);
        }
    }
    let theirs = flat([128; 3]);
    let stats = measure(&s, &ours, &theirs, STRAIGHT);
    let r = &stats[0];
    assert_eq!(r.name, "r");
    assert!((r.stops() + 2.07).abs() < 0.03, "{}", r.stops());
    assert_eq!(r.verdict(), "dark");
    assert_eq!((r.ours_rgb[0], r.ref_rgb[2]), (64.0, 128.0));
    assert!((r.ours_luma - 0.0513).abs() < 0.001 && (r.ref_luma - 0.2158).abs() < 0.001);
    assert_eq!(r.diff, 64.0);
    // The whole frame: most of it is the same, its median too.
    let w = stats.last().unwrap();
    assert_eq!(w.name, NAME_FRAME);
    assert!(
        w.stops().abs() < 0.01 && w.diff > 0.0 && w.diff < 10.0,
        "{} {}",
        w.stops(),
        w.diff
    );
    // A colour cast reads as a cast.
    let cast = measure(&s, &flat([200, 100, 50]), &theirs, STRAIGHT);
    assert_eq!(cast[0].ours_rgb, [200.0, 100.0, 50.0]);
    assert_eq!(cast[0].ref_rgb, [128.0; 3]);
}

#[test]
fn pixels_outside_the_pictures_valid_part_are_not_counted() {
    let all = [("all", [0.0, 0.0, 480.0, 270.0])];
    let bars = Rect {
        x0: 0.0,
        y0: 100.0,
        x1: W as f64,
        y1: H as f64,
    };
    let (with, without) = (
        scene("s", vec![flat([9; 3])], &all, bars),
        scene("s", vec![flat([9; 3])], &all, whole()),
    );
    let count = |s: &Scene| measure(s, &flat([9; 3]), &flat([9; 3]), STRAIGHT)[0].n;
    let (a, b) = (count(&with), count(&without));
    assert!(a < b && a > b / 2, "{a} {b}");
}

#[test]
fn a_scenes_file_is_read() {
    let text = r#"
        [window]
        refs = ["a.jpg", "dir"]
        ours_box = [505, 68, 1222, 910]
        ref_box = [520.5, 70, 1240, 925]
        valid = [0, 14, 1920, 1066]
        [window.regions]
        wall = [0, 200, 300, 900]
        bunk = [1300, 0, 1920, 1080]
    "#;
    let loaded = std::cell::RefCell::new(Vec::new());
    let scenes = parse_scenes(text, |entry| {
        loaded.borrow_mut().push(entry.to_owned());
        let image = flat([1, 2, 3]);
        Ok(vec![(
            format!("{entry}-1"),
            copy(&image),
            Source::Memory(image),
        )])
    })
    .unwrap();
    assert_eq!(*loaded.borrow(), ["a.jpg", "dir"]);
    let s = &scenes[0];
    assert_eq!(s.name, "window");
    assert_eq!(s.refs.len(), 2);
    let names: Vec<&str> = s.regions.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["bunk", "wall"]);
    assert_eq!(
        s.valid,
        Rect {
            x0: 0.0,
            y0: 14.0,
            x1: 1920.0,
            y1: 1066.0
        }
    );
    assert_eq!(s.size, (1920.0, 1080.0));
    // The landmark centres map onto each other.
    let (x, y) = s.map.to_ref(863.5, 489.0, STRAIGHT);
    assert!(
        (x - 880.25).abs() < 1e-9 && (y - 497.5).abs() < 1e-9,
        "{x} {y}"
    );
    let bad = parse_scenes("[w]\nrefs = [\"a\"]\nours_box = [1, 2, 3, 4]\n", |_| {
        Ok(vec![])
    });
    assert!(format!("{:#}", bad.err().unwrap()).contains("ref_box"));
}

#[test]
fn png_rows_with_every_filter_are_read() {
    let (w, h) = (7usize, 6usize);
    let rgb: Vec<u8> = (0..w * h * 3).map(|i| (i * 37 % 251) as u8).collect();
    let stride = w * 3;
    let mut raw = Vec::new();
    for y in 0..h {
        let filter = (y % 5) as u8;
        raw.push(filter);
        for x in 0..stride {
            let a = if x >= 3 { rgb[y * stride + x - 3] } else { 0 };
            let b = if y > 0 { rgb[(y - 1) * stride + x] } else { 0 };
            let c = if x >= 3 && y > 0 {
                rgb[(y - 1) * stride + x - 3]
            } else {
                0
            };
            let predicted = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                _ => paeth(a, b, c),
            };
            raw.push(rgb[y * stride + x].wrapping_sub(predicted));
        }
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8; 4], body: &[u8]| {
        png.extend((body.len() as u32).to_be_bytes());
        png.extend(kind);
        png.extend(body);
        png.extend([0; 4]);
    };
    let mut header = Vec::new();
    header.extend((w as u32).to_be_bytes());
    header.extend((h as u32).to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(b"IHDR", &header);
    chunk(
        b"IDAT",
        &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6),
    );
    chunk(b"IEND", &[]);
    let image = read_picture(&png).unwrap();
    assert_eq!((image.width, image.height), (w, h));
    assert_eq!(image.rgb, rgb);
    assert!(read_picture(b"GIF89a").is_err());
}

#[test]
fn a_folder_gives_its_frames_in_number_order() {
    let dir = std::env::temp_dir().join(format!("refcmp-test-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("frames")).unwrap();
    for name in [
        "frame-10.png",
        "frame-2.png",
        "frame-30.png",
        "frame-30-03-0x1.png",
        "x.png",
    ] {
        std::fs::write(dir.join("frames").join(name), b"").unwrap();
    }
    let names = |v: Vec<PathBuf>| -> Vec<String> { v.iter().map(|p| label_of(p)).collect() };
    assert_eq!(
        names(pictures_of(&dir, 1, None).unwrap()),
        ["2", "10", "30"]
    );
    assert_eq!(names(pictures_of(&dir, 2, None).unwrap()), ["2", "30"]);
    assert_eq!(names(pictures_of(&dir, 1, Some(10)).unwrap()), ["10"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

fn matched(structure: f64, ours_luma: f64) -> Match {
    let whole = RegionStat {
        name: NAME_FRAME.into(),
        n: 1,
        ours_luma,
        ref_luma: 0.1,
        ours_rgb: [1.0; 3],
        ref_rgb: [1.0; 3],
        diff: 0.0,
    };
    Match {
        scene: 0,
        reference: "r".into(),
        found: Found {
            reference: 0,
            params: STRAIGHT,
            structure,
        },
        stats: vec![whole],
    }
}

#[test]
fn a_scenes_representative_frame_is_well_aligned_and_nearest_in_brightness() {
    // Washed out (+3 stops) but aligned; dark (-2 stops) and aligned; a half-arrived
    // room that happens to be as bright as the reference but is badly aligned.
    let (washed, dark, arriving) = (matched(0.67, 0.8), matched(0.6, 0.025), matched(0.27, 0.1));
    assert!(dark.closer_than(&washed) && !washed.closer_than(&dark));
    assert!(dark.closer_than(&arriving) && !arriving.closer_than(&dark));
    // Between equally bright frames, the better aligned.
    assert!(matched(0.7, 0.05).closer_than(&matched(0.6, 0.05)));
}

#[test]
fn tint_is_red_over_blue_against_the_reference() {
    let mut s = matched(0.6, 0.1).stats.remove(0);
    s.ours_rgb = [200.0, 100.0, 50.0];
    s.ref_rgb = [128.0; 3];
    assert!((s.tint() - 1.98).abs() < 0.01, "{}", s.tint());
    s.ours_rgb = [50.0, 100.0, 200.0];
    assert!(s.tint() < -1.9);
}
