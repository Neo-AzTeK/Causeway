// Throwaway: decodes hex words given on the command line (not committed).
fn main() {
    let wave64 = std::env::var("WAVE64").is_ok();
    let words: Vec<u32> = std::env::args()
        .skip(1)
        .map(|w| u32::from_str_radix(&w.replace('_', ""), 16).unwrap())
        .collect();
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    for i in victory_shader::gfx10::decode(&code).unwrap() {
        println!("{:4x}: {}", i.offset, i.text(wave64));
    }
}
