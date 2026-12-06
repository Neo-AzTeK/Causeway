//! `cfg_reason <file.spv>...`: the rule the emitter's in-process CFG check
//! finds broken in each module (`spirv::check_structured_cfg`), to set
//! against what `spirv-val` says of the same module. A dumped container
//! (`<stage>_<hash>.bin`) prints instead its program's block graph as the
//! emitter gets it: structure only, no instructions.

fn main() {
    for path in std::env::args().skip(1) {
        let bytes = std::fs::read(&path).expect("read");
        if path.ends_with(".bin") {
            print_graph(&path, &bytes);
            continue;
        }
        let words: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        let name = std::path::Path::new(&path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        match victory_shader::emit::spirv::check_structured_cfg(&words) {
            Ok(()) => println!("{name}: ok"),
            Err(e) => println!("{name}: {e}"),
        }
    }
}

fn print_graph(path: &str, bytes: &[u8]) {
    use victory_shader::ir::Exit;
    let c = victory_shader::Container::parse(bytes).expect("container");
    let dxil = c
        .part(victory_shader::FourCC::DXIL)
        .or(c.part(victory_shader::FourCC::ACCC))
        .expect("DXIL part");
    for native in victory_shader::native_programs(dxil.data).expect("programs") {
        let (p, _) =
            victory_shader::range::build(&native.patched_code(), native.wave64, native.vgprs)
                .expect("build");
        println!(
            "{path}: {:?}, {} blocks, wave64 {}",
            native.stage,
            p.blocks.len(),
            p.wave64
        );
        for (i, b) in p.blocks.iter().enumerate() {
            let exit = match b.exit {
                Exit::Jump(t) => format!("jump {t}"),
                Exit::Branch { taken, not_taken } => format!("branch {taken} {not_taken}"),
                Exit::End => "end".into(),
                Exit::Indirect => "indirect".into(),
            };
            println!(
                "  b{i}: preds {:?} phis {} insts {} -> {exit}",
                b.preds,
                b.phis.len(),
                b.insts.len()
            );
        }
    }
}
