//! Keeps guests out of the core: no guest CPU or console may be named in it.

const BARRED: &str = "mips r4300 r5900 vr4300 allegrex rsp rdp powerpc ppc gekko broadway espresso arm arm7 arm9 arm11 \
    aarch32 aarch64 thumb sh2 sh4 superh m68k 68k z80 sm83 6502 65816 x86 i386 spu spe cop0 cop1 cp0 cp1 tlb \
    nintendo n64 gamecube wii wiiu 3ds playstation ps1 ps2 ps3 psp vita dreamcast saturn xbox";

#[test]
fn the_core_names_no_guest() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut files = 0;
    for f in std::fs::read_dir(dir).unwrap() {
        let path = f.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        files += 1;
        for (i, line) in text.lines().enumerate() {
            for word in words(line) {
                let barred = BARRED.split_whitespace().any(|b| b == word);
                assert!(!barred, "{}:{}: names a guest: {word}", path.display(), i + 1);
            }
        }
    }
    assert!(files > 5);
}

/// The words of a line, also split at underscores and where a capital follows a small letter.
fn words(line: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut last = ' ';
    for c in line.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && last.is_lowercase()) {
            out.push(String::new());
        }
        if c.is_alphanumeric() {
            out.last_mut().unwrap().extend(c.to_lowercase());
        }
        last = c;
    }
    out
}

#[test]
fn words_are_split() {
    assert_eq!(
        words("fn is_mipsLike(N64: u8)").join(" ").split_whitespace().collect::<Vec<_>>(),
        ["fn", "is", "mips", "like", "n64", "u8"]
    );
}
