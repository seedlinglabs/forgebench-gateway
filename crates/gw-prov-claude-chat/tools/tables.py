"""Write src/tables.rs: what Python 3.12 knows about characters."""
import sys, unicodedata

def ranges(test):
    out, start = [], None
    for c in range(0x110001):
        yes = c < 0x110000 and test(chr(c))
        if yes and start is None: start = c
        if not yes and start is not None: out.append((start, c - 1)); start = None
    return out

def table(name, doc, test):
    print(f"/// {doc}\npub(crate) static {name}: &[(u32, u32)] = &[")
    line = "   "
    for a, b in ranges(test):
        item = f" ({a:#x}, {b:#x}),"
        if len(line) + len(item) > 100: print(line); line = "   "
        line += item
    print(line + "\n];")

print(f"//! Written by tools/tables.py from Python {sys.version.split()[0]}, Unicode {unicodedata.unidata_version}.\n")
table("UNPRINTABLE", "`not c.isprintable()`.", lambda c: not c.isprintable())
print()
table("WORD", "`c.isalnum()`.", str.isalnum)
print()
table("HIDES_DELIMITER", "Characters whose NFKC form holds one of `/?#@:`.",
      lambda c: ord(c) > 127 and any(x in unicodedata.normalize("NFKC", c) for x in "/?#@:"))
