"""Write src/unicode.rs from the Unicode data of this Python. It has to be 3.12, the version the rules follow.

    python3.12 tools/unicode.py > src/unicode.rs
"""
import unicodedata


def table(name, doc, test):
    changes = [c for c in range(1, 0x110000) if test(chr(c)) != test(chr(c - 1))]
    assert not test("\0")
    print(f"\n/// {doc}\n#[rustfmt::skip]\npub(crate) static {name}: [u32; {len(changes)}] = [")
    line = "   "
    for c in changes:
        if len(line) + len(f" {c},") > 100:
            print(line)
            line = "   "
        line += f" {c},"
    print(f"{line}\n];")


print(f"//! Written by tools/unicode.py from Unicode {unicodedata.unidata_version}, the version of Python 3.12. Do not edit.")
table("WORD", "Where Python's `\\w` switches between false and true, starting with true.", lambda c: c.isalnum() or c == "_")
table("PRINTABLE", "Where `str.isprintable` switches between false and true, starting with true.", str.isprintable)
