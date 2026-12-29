"""Compares gw-json with the Python gateway: oracle.py BINARY SEED COUNT.

Client texts are judged by the gateway's own strict_json, provider texts by json.loads. Output is
compared with json.dumps in six styles. Every known difference is counted under its own name."""
import collections, json, math, random, struct, subprocess, sys

from forgebench_gateway.providers.request_json import strict_json

STYLES = [dict(ensure_ascii=a, sort_keys=s, separators=p) for a, s, p in [
    (True, True, (",", ":")), (False, True, (",", ":")), (True, False, (",", ":")),
    (True, False, None), (False, False, None), (False, False, (",", ":"))]]
CHARS = ['"', "\\", "/", "\b", "\f", "\n", "\r", "\t", "\0", "\x1f", "\x7f", "\x80", "é", "\u07ff", "\u0800",
         "\u2028", "日", "\ud7ff", "\ue000", "\ufeff", "\uffff", "\U00010000", "😀", "\U0010ffff", "u", "n"]
SHORT = {'"': '\\"', "\\": "\\\\", "/": "\\/", "\b": "\\b", "\f": "\\f", "\n": "\\n", "\r": "\\r", "\t": "\\t"}
WORDS = ["model", "messages", "role", "content", "a", "b", "", "é", "😀", "\uffff", "stream", "k" * 8, "k" * 16, "long key " * 5]
NUMBERS = ["0", "-0", "0.0", "-0.0", "1", "-1", "1.0", "1e5", "1E+5", "1e-5", "0.0001", "0.00001", "1e15", "1e16", "1e17",
           "9999999999999999.0", "123456789012345678", "9007199254740993", "9007199254740993.0", "18446744073709551616",
           "1.7976931348623157e308", "1.7976931348623158e308", "1.7976931348623159e308", "1e309", "-1e999", "1e-999",
           "5e-324", "2.4e-324", "2.5e-324", "2.2250738585072011e-308", "0e999", "-12.50E-07", "1e0000000001"]
TOKENS = [t.encode() if isinstance(t, str) else t for t in [
    '"', "\\", "{", "}", "[", "]", ",", ":", "\0", "\x1f", "\x7f", " ", "\ufeff", "\\ud800", "\\udc00", "\\uD83D", "\\ud83d\\ude00",
    "\\ud83d\\u0041", "\\u12", "\\u00g0", "\\u+123", "\\x", "0", "-", "e", ".", "tru", "null", "true", "01", "1.", ".5", "+1", "1e",
    "NaN", "Infinity", "-Infinity", "0x1", "1_0", "1e+", "--1", "00", "1e999", '"a":1', "//", "'",
    b"\xc0\x80", b"\xed\xa0\x80", b"\xf4\x90\x80\x80", b"\xff", b"\xc3", b"\xe2\x82", b"\x80", b"\xc2\xa0"]]


def number(r):
    k = r.random()
    if k < .25: return r.choice(NUMBERS)
    if k < .4: return str(r.randrange(-1000, 100000))
    if k < .5:
        n = r.choice([19, 20, 39, 100, 308, 309, 310]) if r.random() < .97 else r.choice([4299, 4300, 4301])
        return r.choice(["", "-"]) + str(r.randrange(1, 10)) + "".join(r.choices("0123456789", k=n - 1)) + r.choice(["", "", ".5", "e-9"])
    if k < .75:
        f = struct.unpack("<d", r.randbytes(8))[0]  # any double
        while not math.isfinite(f): f = struct.unpack("<d", r.randbytes(8))[0]
    elif k < .8:  # exact ties between two shortest texts
        f = r.randrange(1 << 50, 1 << 53) / 4 * 2.0 ** r.choice([0, 0, r.randrange(-40, 40)])
    elif k < .87:
        f = math.ldexp(1, r.randrange(-1074, 1024))  # powers of two and their neighbours
        f = r.choice([f, math.nextafter(f, 0), math.nextafter(f, math.inf)])
    else: f = r.choice([r.random(), r.uniform(-1e6, 1e6), r.uniform(0, 1e18), round(r.uniform(0, 100), r.randrange(4)), 10.0 ** r.randrange(-30, 30)])
    if not math.isfinite(f): f = 1.5
    return repr(f) if r.random() < .6 else "%.*e" % (r.randrange(25), f)


def quote(r, s):
    out = []
    for c in s:
        k = r.random()
        if c in SHORT and k < .6: out.append(SHORT[c])
        elif c in '"\\' or c < " " or k < .08:
            for x in struct.unpack(f"<{len(c.encode('utf-16-le')) // 2}H", c.encode("utf-16-le")):
                out.append("\\u" + (("%04x" if r.random() < .5 else "%04X") % x))
        else: out.append(c)
    return '"' + "".join(out) + '"'


def text(r):
    if r.random() < .3: return r.choice(WORDS)
    n = r.choice([0, 1, 3, 7, 15, 16, 17, 31, 40, 61, 62, 63, 64, 65, 66, 127, 128, 129, 200])
    special = r.choice([0, 0, .02, .1, .5, 1])
    return "".join(r.choice(CHARS) if r.random() < special else r.choice("abc xyz") for _ in range(n))


def space(r): return "" if r.random() < .85 else "".join(r.choices(" \t\n\r", k=r.choice([1, 1, 2, 3, 9, 40])))


def value(r, depth):
    k = r.random()
    if depth == 0 or k < .5:
        return r.choice([lambda: quote(r, text(r)), lambda: number(r), lambda: number(r), lambda: r.choice(["true", "false", "null"])])()
    n = r.choice([0, 1, 2, 3, 5]) if r.random() < .98 else r.randrange(11, 40)
    if k < .7: return "[" + space(r) + (space(r) + "," + space(r)).join(value(r, depth - 1) for _ in range(n)) + space(r) + "]"
    keys = [r.choice(WORDS) if r.random() < .7 else text(r) for _ in range(n)]
    if n > 5: keys = [f"k{i}" for i in range(n)]
    if r.random() < .97: keys = list(dict.fromkeys(keys))
    elif keys: keys.append(r.choice(keys))
    return "{" + space(r) + (space(r) + "," + space(r)).join(
        quote(r, k) + space(r) + ":" + space(r) + value(r, depth - 1) for k in keys) + space(r) + "}"


def deep(r):
    n = r.choice([200, 254, 255, 256, 511, 512, 513, 2000])
    inside = r.choice(["", "1", '"\\ud83d\\ude00"', '"\\ud83d"', "x"])
    return "[" * n + inside + "]" * n if r.random() < .5 else '{"a":' * n + (inside or "1") + "}" * n


def mutate(r, b):
    b = bytearray(b)
    for _ in range(r.choice([1, 1, 1, 2, 4])):
        i, k = r.randrange(len(b) + 1), r.random()
        if k < .35: b[i:i] = r.choice(TOKENS)
        elif k < .5: del b[i:i + r.choice([1, 1, 2, 7])]
        elif k < .65 and i < len(b): b[i] = r.randrange(256)
        elif k < .8: b[i:i + 1] = r.choice(TOKENS)
        elif k < .85: del b[i:]
        else:
            j = r.randrange(len(b) + 1)
            b[i:i] = b[min(i, j):max(i, j)][:100]
    return bytes(b)


def survey(v):
    """Nesting, and whether a string can't be UTF-8."""
    most, lone, stack = 0, False, [(v, 0)]
    while stack:
        x, d = stack.pop()
        if isinstance(x, str): lone = lone or any("\ud800" <= c <= "\udfff" for c in x)
        elif isinstance(x, (dict, list, tuple)):
            most = max(most, d + 1)
            stack += [(y, d + 1) for y in x]
            if isinstance(x, dict): stack += [(y, d + 1) for y in x.values()]
    return most, lone


def client(raw):
    """(accepted, value, name of a known difference)"""
    try: v = strict_json(raw)
    except RecursionError: return False, None, None
    except ValueError as e:
        if "depth exceeded" not in str(e): return False, None, None
        # The surrogate check runs a serializer that gives up at 255 levels.
        v = json.loads(raw)
        most, lone = survey(v)
        return (not lone and most <= 512), v, "python stops at 255 levels beside a surrogate escape"
    return (True, v, None) if survey(v)[0] <= 512 else (False, None, "deeper than 512")


def provider(raw):
    dropped, constant = [], []
    def pairs(p):
        d = dict(p)
        if len(d) != len(p): dropped.extend(p)  # a dict forgets earlier copies, the scanner reads them
        return d
    try: v = json.loads(raw.decode(), object_pairs_hook=pairs, parse_constant=lambda c: constant.append(c))
    except (ValueError, RecursionError): return False, None, None, False
    most, lone = survey([v, dropped])
    if most > 513: return False, None, "deeper than 512", False
    if constant: return False, None, "provider NaN or Infinity", False
    if lone: return False, None, "provider unpaired surrogate", False
    return True, v, None, bool(dropped)


def dump(v, style):
    try: return json.dumps(v, allow_nan=False, **style).encode()
    except ValueError: return b"Enumber out of range"


def ask(binary, cases):
    data = b"".join(m + struct.pack("<I", len(b)) + b for m, b in cases)
    p = subprocess.run([binary], input=data, stdout=subprocess.PIPE, check=True)
    at, out = 0, []
    while at < len(p.stdout):
        n, = struct.unpack_from("<I", p.stdout, at)
        out.append(p.stdout[at + 4:at + 4 + n])
        at += 4 + n
    assert len(out) == len(cases)
    return out


def main(binary, seed, count):
    r, tally = random.Random(seed), collections.Counter()
    for start in range(0, count, 5000):
        cases = []
        for _ in range(min(5000, count - start)):
            b = (deep(r) if r.random() < .002 else space(r) + value(r, 4) + space(r)).encode()
            cases.append((b"C" if r.random() < .7 else b"P", mutate(r, b) if r.random() < .5 else b))
        for (mode, raw), got in zip(cases, ask(binary, cases)):
            if mode == b"C": (ok, v, why), repeated = client(raw), False
            else: ok, v, why, repeated = provider(raw)
            want = (b"A" if repeated else b"K") + b"".join(dump(v, s) + b"\xff" for s in STYLES) if ok else None
            if (got[:1] != b"E") if want is None else got != want:
                a = next((i for i, (x, y) in enumerate(zip(want or b"", got)) if x != y), 0)
                print(f"first difference at {a}: want {(want or b'')[max(a - 60, 0):a + 60]!r} got {got[max(a - 60, 0):a + 60]!r}")
                raise SystemExit(f"MISMATCH seed {seed} {mode} {raw!r}\nwant {want!r}\ngot  {got!r}")
            tally[{b"C": "client", b"P": "provider"}[mode] + (" accepted" if ok else " refused")] += 1
            if why: tally["known difference: " + why] += 1
    print(f"seed {seed}: {count} cases agree", dict(tally))


def floats(binary):
    """Every power of two with its neighbours, and a million ties and random doubles."""
    r = random.Random(0)
    fs = [math.nextafter(2.0 ** e, to) for e in range(-1074, 1024) for to in (0, 2.0 ** e, math.inf)]
    fs += [r.randrange(1 << 50, 1 << 53) / 4 for _ in range(500_000)]
    fs += [r.randrange(1 << 52, 1 << 53) * 2.0 ** r.randrange(-90, 12) for _ in range(250_000)]
    fs += [struct.unpack("<d", r.randbytes(8))[0] for _ in range(250_000)]
    fs = [f for f in fs if math.isfinite(f)]
    got, = ask(binary, [(b"C", json.dumps(fs).encode())])
    for f, text in zip(fs, got[1:].split(b"\xff")[0][1:-1].split(b","), strict=True):
        if repr(f).encode() != text: raise SystemExit(f"MISMATCH {f!r} {text!r}")
    print(len(fs), "floats agree")


if __name__ == "__main__":
    if sys.argv[2:] == ["floats"]: floats(sys.argv[1])
    else: main(sys.argv[1], int(sys.argv[2]), int(sys.argv[3]))
