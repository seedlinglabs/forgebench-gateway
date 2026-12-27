"""Writes src/unprintable.rs from the Python that runs it. Use the gateway's version."""
import pathlib
import sys

ranges, first = [], None
for code in range(0x110001):
    bad = code < 0x110000 and not chr(code).isprintable()
    if bad and first is None:
        first = code
    elif not bad and first is not None:
        ranges.append((first, code - 1))
        first = None
lines = [
    f"//! Generated from Python {sys.version_info[0]}.{sys.version_info[1]} by `tests/printable.py`. Do not edit.", "",
    "/// Code points for which `str.isprintable` is false, as first and last.", "#[rustfmt::skip]",
    "pub(crate) const UNPRINTABLE: &[(u32, u32)] = &[",
]
line = "   "
for a, b in ranges:
    text = f" (0x{a:x}, 0x{b:x}),"
    if len(line) + len(text) > 100:
        lines.append(line)
        line = "   "
    line += text
path = pathlib.Path(__file__).parent.parent / "src/unprintable.rs"
path.write_text("\n".join([*lines, line, "];"]) + "\n")
