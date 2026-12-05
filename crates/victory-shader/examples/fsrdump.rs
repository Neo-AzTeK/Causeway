// Throwaway: dumps containers of a file at given offsets (not committed).
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).unwrap();
    for spec in &a[2..] {
        let (off, name) = spec.split_once(':').unwrap();
        let off = usize::from_str_radix(off.trim_start_matches("0x"), 16).unwrap();
        let u = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap()) as usize;
        // An SGD5 record (marker, packed length, unpacked size, deflate)
        // or a bare container.
        let bytes = if &data[off..off + 4] == b"DXBC" {
            data[off..off + u(off + 24)].to_vec()
        } else {
            miniz_oxide::inflate::decompress_to_vec_with_limit(
                &data[off + 12..off + u(off + 4)],
                u(off + 8),
            )
            .unwrap()
        };
        if std::env::var("TRANSLATE").is_ok() {
            match victory_shader::emit::translate(&bytes) {
                Ok(_) => println!("{name}: emitted"),
                Err(e) => println!("{name}: {e}"),
            }
            continue;
        }
        let c = victory_shader::Container::parse(&bytes).unwrap();
        let part = c
            .part(victory_shader::FourCC::DXIL)
            .or(c.part(victory_shader::FourCC::ACCC))
            .unwrap();
        let p = victory_shader::native_programs(part.data)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let mut text = format!("{:?} wave64={} vgprs={}\n", p.stage, p.wave64, p.vgprs);
        for u in &p.used {
            text += &format!("  {u:?}\n");
        }
        for i in victory_shader::gfx10::decode(&p.code).unwrap() {
            text += &format!("{:5x}: {}\n", i.offset, i.text(p.wave64));
        }
        std::fs::write(
            format!("{}/{name}.txt", std::env::var("DUMP_DIR").unwrap()),
            text,
        )
        .unwrap();
    }
}
