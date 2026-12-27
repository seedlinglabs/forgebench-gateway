//! Prints `first last class` for the letter classes of tiktoken's patterns. gen_unicode.py reads it.
use regex_syntax::hir::{Class, HirKind};

fn main() {
    let sets = [("[\\p{Lu}\\p{Lt}]", 1), ("\\p{Ll}", 2), ("[\\p{Lm}\\p{Lo}]", 3), ("\\p{M}", 4), ("\\p{N}", 5)];
    for (pattern, class) in sets {
        let hir = regex_syntax::parse(pattern).expect("pattern");
        let HirKind::Class(Class::Unicode(set)) = hir.kind() else { panic!("not a class") };
        for range in set.ranges() {
            println!("{} {} {class}", range.start() as u32, range.end() as u32);
        }
    }
}
