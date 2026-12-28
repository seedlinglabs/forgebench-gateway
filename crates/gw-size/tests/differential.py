"""Ask the Python gateway and the Rust crate the same questions and compare every number.

    ./run.sh diff python3 tests/differential.py SEED SECONDS [GROUP...]

Groups: text scan sizes caps routes audio media count. `count` needs tiktoken and GW_VOCABS. The binary comes from `cargo build --release --examples`.
"""
import base64, collections, json, os, random, struct, subprocess, sys, tempfile, time
from decimal import Decimal

from forgebench_gateway import prompt_sizing as ps
from forgebench_gateway.gateway_core import audio_duration as ad, document_probe as dp, media_sizing as ms, tokens as tk
from forgebench_gateway.gateway_core.token_count import InvalidTokenInput, count_tokens
from forgebench_gateway.providers import execution, request_json

BINARY = os.environ.get("GW_SIZE_BIN", "/target/release/examples/gwsize")
seed, seconds, groups = int(sys.argv[1]), float(sys.argv[2]), sys.argv[3:]
clock = time.monotonic
rng = random.Random(seed)
R, pick = rng.random, rng.choice

SCRIPTS = {
    "ASCII": ["the ", "hello world ", "def f(a):\n    return {\"k\": 'v'}\n", "x", " ", "4.5", "\n", "\t", "https://e.x/a?b=c", "a" * 63, '"', "\\", "/"],
    "Latin": ["é", "à la carte ", "ß", "ɏ", "Ḁ", "ỹ", "ﬁ", "Ā"],
    "Han": ["漢字", "这是一个测试。", "㐀", "𠀀", "，", "龥", "９"],
    "Kana": ["かな", "カタカナ", "・", "ｱ"],
    "Hangul": ["한국어 ", "ᄀ", "ㄱ", "안녕하세요 "],
    "Cyrillic": ["Привет ", "как дела? ", "ԯ", "԰"],
    "Arabic": ["مرحبا ", "ݐ", "ﭐ", "ﹰ", "؟"],
    "Devanagari": ["नमस्ते ", "ॿ", "।"],
    "Thai": ["ไทย", "สวัสดี", "๛"],
    "Greek": ["Ωμέγα ", "ἀ"],
    "Hebrew": ["שלום ", "ﬀ"],
    "Tamil": ["தமிழ் ", "௹"],
    "Emoji": ["😀", "🧑‍💻", "☀️", "⬀", "👍🏽", "\ufe0f", "\u200d"],
    "Odd": ["\x00", "\x1f", "\x7f", "\b\f\r", "\uffff", "\U0010ffff", "𝒳", "\u2028", "—", "“q”", "\u0250", "\u0300", "cache_control", "\xa0", "\x85", "ſ", "K"],
}
NAMES = list(SCRIPTS)

def text(big=False, script=None):
    names = [script or pick(NAMES)] + rng.sample(NAMES, pick((0, 0, 1, 1, 2, 4)))
    pieces = [p for n in names for p in SCRIPTS[n]]
    pieces = rng.sample(pieces, min(len(pieces), pick((1, 2, 5, 12))))
    return "".join(rng.choices(pieces, k=pick((0, 1, 1, 2, 3, 8, 30, 90)) * (8 if big else 1)))

def b64(data): return base64.b64encode(data).decode()

def damage(data, hard=1):
    b = bytearray(data)
    for _ in range(pick((1, 1, 2, 5)) * hard):
        p, at = R(), rng.randrange(len(b) + 1)
        if p < .35 and b: b[min(at, len(b) - 1)] = pick((0, 1, 4, 5, 8, 0x7f, 0x80, 0xff, 0xfe, rng.randrange(256)))
        elif p < .5: del b[at:at + pick((1, 2, 4, 8, 50))]
        elif p < .65: b[at:at] = pick((b"\0", b"\xff", b"\0" * 8, bytes(rng.randrange(256) for _ in range(4)), b"\xff\xfb\x90\0"))
        elif p < .8: b = b[:at]
        else: b[at:at + 4] = struct.pack(pick(("<I", ">I")), pick((0, 1, 2, 7, 8, 9, 2**31, 2**32 - 1, len(b), rng.randrange(2**32))))
    return bytes(b)

# ---- questions ----

class Batch:
    """Collect questions, run the binary once, compare."""
    def __init__(self): self.asked, self.stats = [], collections.Counter()
    def ask(self, op, payload, check): self.asked.append((op, payload, check))
    def run(self):
        if not self.asked: return
        with tempfile.TemporaryFile() as f:
            for op, payload, _ in self.asked: f.write(op.encode() + struct.pack("<I", len(payload)) + payload)
            f.seek(0)
            done = subprocess.run([BINARY], stdin=f, capture_output=True)
        lines = done.stdout.decode().split("\n")[:-1]
        if done.returncode or len(lines) != len(self.asked):
            op, payload, _ = self.asked[len(lines)]
            open("/tmp/crash", "wb").write(payload)
            raise SystemExit(f"binary failed on {op} {payload[:600]!r}: {done.stderr[-2000:]}")
        for (op, payload, check), got in zip(self.asked, lines):
            want = check(got)
            if want is not None and want != got:
                raise SystemExit(f"DIFFERENT seed {seed} op {op} size {len(payload)}\n payload {payload[:int(os.environ.get('SHOW', 600))]!r}\n python {want[:3000]}\n rust   {got[:3000]}")
            self.stats[op] += 1
        self.asked.clear()

batch = Batch()
kinds = collections.Counter()

MODELS = [None, "claude-sonnet-4-5", "gemini-2.5-pro", "gemini-3-flash", "vertex-gemini-2.0-flash", "vertex-express-gemini-2.5-flash", "openai-gpt-4o", "o3", "mistral-large", "", "Gemini-X", "foo-gpt"]
WINDOWS = [None, 200_000, 200_001, 1_000_000]
bits = lambda x: "%x" % struct.unpack("<Q", struct.pack("<d", x))
flag = lambda x: "true" if x else "false"

def show(prompt, completion, b):
    row = lambda items, f: "[" + ",".join("-" if x is None else f(x) for x in items) + "]"
    out = [str(prompt), str(min(completion, 2**64 - 1)), str(b.text), str(b.images), str(b.low_detail_images), flag(b.unbounded), flag(b.cache_writes),
           row(b.image_dims, lambda d: "%dx%d" % d), row(b.pdf_pages, str), row(b.audio_seconds, lambda s: bits(float(s))), str(b.audio_tokens), flag(b.audio_out), str(b.extra_text_tokens)]
    for m in MODELS:
        for w in WINDOWS:
            v = b.for_model(m, context_window=w)
            out.append("inf" if v == float("inf") else bits(v) if type(v) is float else str(v))
    return " ".join(out)

ERRORS = (TypeError, AttributeError, KeyError)
def ask_sizes(messages, extra, opaque=(), pdfs=False, native=None):
    """NATIVE: None, "chat" for claude_media_sizes without messages, or the native messages in a list."""
    case = {"messages": messages, "extra": {k: v for k, v in extra.items() if k != "messages"}, "opaque": list(opaque), "pdfs": pdfs}
    if native == "chat": case["claude"] = True
    elif native: case["claude"] = native[0]
    def want(got):
        try: sizes = ps.token_sizes(messages, extra, opaque=tuple(opaque), pdf_estimate=ps.claude_pdf_estimate if pdfs else None)
        except ERRORS: return got if got.startswith("error") else "error"
        if native: sizes = ps.claude_media_sizes(sizes, extra, None if native == "chat" else native[0])
        b = sizes[2]
        kinds["images"] += b.images; kinds["image sizes known"] += sum(d is not None for d in b.image_dims)
        kinds["PDFs"] += len(b.pdf_pages); kinds["PDF pages known"] += sum(p is not None for p in b.pdf_pages)
        kinds["sound clips"] += len(b.audio_seconds); kinds["sound lengths known"] += sum(s is not None for s in b.audio_seconds)
        return show(*sizes) + " u%d" % ps.usage_from_messages(messages)
    batch.ask("S", json.dumps(case, ensure_ascii=R() < .5).encode(), want)

# ---- values ----

def scalar():
    return pick((None, True, False, 0, 1, -1, 7, 2**53, 10**30, 0.5, 1.0, -0.0, 0.0, 0.001, 0.0001, 0.00001, 1e16, 1e15, 1.25, 1e-7, 1e300, 5e-324, 123456.789, -2.5, R(), R() * 10**rng.randrange(-9, 22), text(), text()))
def value(d=3):
    p = R()
    if d == 0 or p < .5: return scalar()
    if p < .7: return [value(d - 1) for _ in range(rng.randrange(4))]
    return {pick(("a", "b", "type", "content", "cache_control", "pattern", "é", text()[:9] or "k", "k%d" % rng.randrange(99))): value(d - 1) for _ in range(rng.randrange(5))}
def maybe(d, *extras):
    for k, v, p in extras:
        if R() < p: d[k] = v() if callable(v) else v
    items = list(d.items())
    if R() < .3: rng.shuffle(items)
    return dict(items)
CC = {"type": "ephemeral"}

# ---- attachments ----

def png(): return b"\x89PNG\r\n\x1a\n" + struct.pack(">I4sII5B", 13, b"IHDR", side(), side(), 8, 2, 0, 0, 0) + bytes(rng.randrange(99))
def side(): return pick((0, 1, 384, 385, 540, 960, 3840, 16383, 65535, 2**24, 2**32 - 1, rng.randrange(1, 5000)))
def gif(): return pick((b"GIF87a", b"GIF89a")) + struct.pack("<HH", side() & 65535, side() & 65535) + b"\0" * 9
def webp():
    k = pick((b"VP8 ", b"VP8L", b"VP8X"))
    if k == b"VP8 ": body = b"\0\0\0\x9d\x01\x2a" + struct.pack("<HH", side() & 65535, side() & 65535)
    elif k == b"VP8L": body = b"\x2f" + struct.pack("<I", rng.randrange(2**32)) + b"\0" * 5
    else: body = b"\x10\0\0\0" + struct.pack("<I", side() & 0xffffff)[:3] + struct.pack("<I", side() & 0xffffff)[:3]
    return b"RIFF" + struct.pack("<I", len(body) + 12) + b"WEBP" + k + struct.pack("<I", len(body)) + body
def jpeg():
    out = b"\xff\xd8"
    for _ in range(pick((0, 1, 2, 5, 300))):
        out += pick((b"\xff" * rng.randrange(1, 4), b"\xff\xd0", b"\xff\x01", b"\xff\xe0" + struct.pack(">H", 2 + (n := rng.randrange(20))) + bytes(n), b"\xff\xc4\0\3x"))
    return out + b"\xff" + bytes([pick((0xc0, 0xc2, 0xcf, 0xc8, 0xda, 0xd9))]) + struct.pack(">HBHHB", pick((8, 11, 17)), 8, side() & 65535, side() & 65535, 3) + b"\1\x11\0" * 3
def pdf():
    w = pick((b" ", b"", b"\n", b"\r\n\t", b"\x0b\x0c", b"\xa0"))
    objects = [pick((b"/Type%b/Page" % w, b"/Type%b/Page" % w, b"/Type /Pages", b"/Type /Page_", b"/Type /Page\xe9", b"/Type/Catalog", b"/Page", b"/Type/Type /Page")) + pick((b" ", b">>", b"/", b"")) for _ in range(pick((0, 1, 3, 20, 150)))]
    if R() < .1: objects.append(b"/ObjStm")
    return b"%PDF-1.4\n" + b"\n1 0 obj<<".join(objects) + b"%%EOF"
def wav():
    tag, ch, rate, width = pick((1, 1, 1, 3, 0xFFFE, 7, 2, 0, 0x163)), pick((1, 1, 2, 2, 0, 6)), pick((8000, 16000, 44100, 48000, 7999, 96000, 0)), pick((8, 16, 24, 32, 0, 4))
    fmt = struct.pack("<HHIIHH", tag, ch, rate, 1, pick((ch * width // 8, 0)), width) + (b"\x16\0\x16\0\0\0\0\0" + struct.pack("<H", pick((1, 3, 0, 6))) + b"\0" * 14 if tag == 0xFFFE or R() < .1 else b"")
    size = pick((0, 100, 3201, 32000, 400000))
    chunks = [b"fmt " + struct.pack("<I", len(fmt)) + fmt]
    if R() < .3: chunks.insert(0, b"LIST" + struct.pack("<I", 5) + b"INFOx\0")
    if R() < .4: chunks.append(b"fact" + struct.pack("<I", 4) + struct.pack("<I", pick((1, 16000, 160000, 2**32 - 1))))
    chunks.append(b"data" + struct.pack("<I", pick((size, size, 0, 2**32 - 1))) + bytes(size))
    if R() < .1: rng.shuffle(chunks)
    return b"RIFF" + struct.pack("<I", size + 36) + b"WAVE" + b"".join(chunks)
IMAGES = [("png", png), ("gif", gif), ("jpeg", jpeg), ("webp", webp)]

def blur(data):
    """The base64 a client might send for it."""
    t = b64(data if R() < .7 else damage(data))
    p = R()
    if p < .75: return t
    if p < .8: return t.rstrip("=")
    if p < .85: return t[:rng.randrange(len(t) + 1)]
    if p < .9: at = rng.randrange(len(t) + 1); return t[:at] + pick(("\n", " ", "=", "==", "é", "-", "_", "%", "A")) + t[at:]
    if p < .95: return t.replace("+", "-").replace("/", "_")
    return "\n".join(t[i:i + 76] for i in range(0, len(t), 76))
def uri(mime, data):
    if R() < .1: return pick((text(), "https://e.x/a.png", "data:", "data:,x", "data:;base64,", 5, None, ["x"]))
    head = pick((f"data:{mime};base64,",) * 6 + (f"DATA:{mime.upper()};BASE64,", f"data:{mime};charset=utf-8;base64,", "data:;base64,", f"data:{mime},", f"data:{mime};q=1,2;base64,", f"data:{mime}x;ba\u017fe64,", f"data:é/{mime.split('/')[-1]};base64,", f"data:{mime};;base64,", f"data:{mime};base64", f"data:{mime}/x;base64,"))
    return head + blur(data)
def image_part():
    name, make = pick(IMAGES); url = uri("image/" + name, make())
    return {"type": "image_url", "image_url": url if R() < .1 else maybe({"url": url}, ("detail", lambda: pick(("low", "low", "high", "auto", None, 1)), .5))}
def file_part():
    p = R()
    if p < .6: f = maybe({"file_data": uri("application/pdf", pdf())}, ("filename", lambda: pick(("a.pdf", "a.PDF", "b.txt", 5, None)), .5))
    elif p < .75: f = {"file_data": pick(("data:text/plain;base64,", "data:text/csv,", "data:TEXT/plain;base64,")) + pick((b64(b"hi" * 40), text()))}
    elif p < .9: f = {pick(("file_id", "filename", "file_url")): pick(("x.pdf", "x.PdF", "x.doc", ""))}
    else: f = {"file_data": uri("application/zip", b"PK" * 40)}
    return {"type": "file", "file": f if R() < .95 else pick((None, "x", []))}
def speech():
    """The WAV of a real client."""
    ch, rate, width = pick((1, 2)), pick((8000, 16000, 24000, 44100, 48000)), pick((8, 16, 24, 32)); n = rng.randrange(60000)
    return b"RIFF" + struct.pack("<I", n + 36) + b"WAVEfmt " + struct.pack("<IHHIIHH", 16, 1, ch, rate, rate * ch * width // 8, ch * width // 8, width) + b"data" + struct.pack("<I", n) + bytes(n)
def audio_input():
    data = blur(speech()) if R() < .5 else blur(wav()) if R() < .7 else blur(bytes(rng.randrange(4000)))
    a = maybe({"data": data if R() < .95 else pick((None, 5))}, ("format", lambda: pick(("wav", "wav", "WAV", "mp3", None, 1)), .9))
    return {"type": "input_audio", "input_audio": a if R() < .95 else pick((None, "x"))}
def history():
    return pick((lambda: {"type": "refusal", "refusal": pick((text(), None, 5))}, lambda: maybe({"type": "thinking", "thinking": pick((text(), text(), None))}, ("signature", lambda: pick((text(), None, [], "s")), .8)), lambda: maybe({"type": "redacted_thinking"}, ("data", lambda: pick((text(), 5)), .9))))()
def text_part(): return maybe({"type": "text", "text": text() if R() < .93 else value()}, ("cache_control", CC, .1), ("extra", 1, .03))
def part():
    p = R()
    if p < .45: return text_part()
    return pick((image_part, image_part, file_part, file_part, audio_input, history, lambda: pick(({"type": "video_url", "video_url": {"url": "u"}}, "text", 5, None, [], {"type": ["text"]}, {"text": "x"}, {"type": "text"}))))()
def tool(claude=False):
    schema = {"type": "object", "properties": {pick(("path", "pattern", "é", "limit")): {"type": "string", "description": text(), "default": value(1)}}, "additionalProperties": False}
    if claude: return maybe({"name": "t", "description": text(), "input_schema": schema}, ("cache_control", CC, .1))
    return maybe({"type": "function", "function": {"name": "a", "description": text(), "parameters": schema}}, ("cache_control", CC, .03))
def calls(): return [{"id": "c%d" % i, "type": "function", "function": {"name": "a", "arguments": json.dumps(value(2), ensure_ascii=R() < .5) if R() < .8 else text()}} for i in range(rng.randrange(4))]
def options():
    return maybe({}, ("tools", lambda: [tool() for _ in range(rng.randrange(4))] if R() < .95 else value(), .5), ("tool_choice", lambda: pick(("auto", {"type": "function", "function": {"name": "a"}}, None)), .15),
        ("response_format", lambda: pick(({"type": "json_object"}, {"type": "json_schema", "json_schema": {"name": "n", "schema": {"é": value()}}}, None)), .15), ("functions", lambda: value(2), .05), ("function_call", "auto", .05),
        ("max_tokens", lambda: pick((1, 16, 256, 4096, 0, -1, 1.0, True, None, 10**20, -10**20, 2**64 - 1)), .4), ("max_completion_tokens", lambda: pick((1, 9999, 5)), .1), ("max_output_tokens", lambda: pick((1, 9999, 5)), .05), ("n", lambda: pick((1, 3, 0, -2, 2.0, True, 10**25, 2**62)), .1),
        ("modalities", lambda: pick((["text", "audio"], ["text"], [], "audio", "xaudiox", {"audio": 1}, {"audio": None}, None, 0, 5, True, [["audio"]], "")), .06), ("metadata", lambda: value(2), .1), ("cache_control", None, .01), ("temperature", lambda: pick((0, 1, .7, 1e-9, None)), .2), ("stream", True, .3), ("user", text, .1))
def message(rich):
    m = {"role": pick(("user", "system", "assistant", "tool")), "content": text(True) if R() < .5 else [part() if rich else text_part() for _ in range(rng.randrange(5))] if R() < .95 else value()}
    return maybe(m, ("tool_calls", calls, .2), ("function_call", lambda: pick(({"name": "a", "arguments": text()}, None)), .04), ("content", None, .05), ("name", text, .05), ("reasoning_content", text, .05), ("tool_call_id", text, .1), ("weird", value, .05), ("cache_control", CC, .02))
def native_block(d=2):
    p = R()
    if p < .3: return {"type": "text", "text": text()}
    if p < .45: return {"type": "image", "source": {"type": "url", "url": "u"}}
    if p < .7:
        source = pick(({"type": "base64", "media_type": "application/pdf", "data": blur(pdf())},) * 3 + ({"type": "text", "data": text()}, {"type": "url", "url": "u"}, {"type": "text", "data": 5}, None, "x", {"type": "content", "content": [native_block(d - 1) for _ in range(rng.randrange(4))] if d else text()}))
        return maybe({"type": "document", "source": source}, ("title", lambda: pick((text(), None)), .3), ("context", text, .2))
    if p < .78: return {"type": "search_result", "title": text(), "source": text(), "content": [{"type": "text", "text": text()}, text()]}
    if p < .95: return {"type": pick(("tool_result", "tool_result", "web_search_tool_result", ["image"])), "content": pick((text(), native_block(d - 1) if d else None, [native_block(d - 1) for _ in range(rng.randrange(4))] if d else []))}
    return pick(({"type": "tool_use", "input": {"content": [{"type": "image"}]}}, "x", 5, None, [{"type": "image"}]))
def native_messages(): return [{"role": pick(("user", "assistant")), "content": text() if R() < .3 else [native_block() for _ in range(rng.randrange(5))]} if R() < .97 else native_block() for _ in range(rng.randrange(4))]

# ---- raw requests ----

def encode(b):
    raw = json.dumps(b, ensure_ascii=R() < .4, separators=pick(((",", ":"), (",", ":"), (", ", ": "), (" ,\n", " :\t"))), indent=2 if R() < .1 else None)
    if R() < .1: raw = raw.replace("/", "\\/")
    if R() < .05: raw = " \n" + raw + "\r\n "
    return raw.encode("utf-8", "surrogatepass")
def damage_json(raw):
    p = R(); at = rng.randrange(len(raw)); b = bytearray(raw)
    if p < .5: b[at] = pick(b'"\\{}[],:u0dD8 \x00\xff\x80\xe5e.-1n')
    elif p < .65: del b[at:at + pick((1, 1, 2, 9))]
    elif p < .8: b[at:at] = pick((b'"', b"\\", b",", b"\\ud83d", b"\\ud83d\\ude00", b"\\u0041", b"\\u000a", b"\\u007f", b"\xed\xa0\x80", b"\xc0\xaf", b"\xf4\x90\x80\x80", b"0", b"1e5", b"1e999", b"\xef\xbb\xbf", b"\\u00e9", b"\\ud83d\\u0041"))
    elif p < .9: b = bytearray(raw[:at])
    else:
        i = raw.find(b'{"', at)
        if i >= 0: b[i + 1:i + 1] = pick((b'"type":"text",', b'"role":"user",', b'"model":"g",', b'"content":"zz",', b'"k":1,', b'"text":"a",', b'"\\u0074ype":"text",', b'"content":null,'))
    return bytes(b)
def chat_body(): return maybe({"model": "gpt-4o", "messages": [message(R() < .05) for _ in range(rng.randrange(7))]}, *[(k, v, 1) for k, v in options().items()])
def claude_block():
    p = R()
    if p < .4: return maybe({"type": "text", "text": text()}, ("cache_control", CC, .1), ("citations", None, .05))
    if p < .7: return maybe({"type": "tool_result", "tool_use_id": "c", "content": text(True) if R() < .6 else [maybe({"type": "text", "text": text()}, ("cache_control", CC, .1)) for _ in range(rng.randrange(3))]}, ("is_error", False, .1), ("cache_control", CC, .1))
    if p < .9: return {"type": "tool_use", "id": "c", "name": "t", "input": value(2)}
    return pick(({"type": "thinking", "thinking": text(), "signature": "s"}, {"type": "redacted_thinking", "data": "d"}, native_block()))
def claude_body():
    ms = [{"role": pick(("user", "user", "assistant")), "content": text(True) if R() < .4 else [claude_block() for _ in range(rng.randrange(4))]} for _ in range(rng.randint(1, 6))]
    return maybe({"model": "claude", "messages": ms, "max_tokens": pick((1, 1024, 64000))}, ("system", lambda: text(True) if R() < .5 else [maybe({"type": "text", "text": text()}, ("cache_control", CC, .2)) for _ in range(rng.randrange(3))], .6), ("tools", lambda: [tool(True) for _ in range(rng.randrange(4))], .5), ("tool_choice", {"type": "auto"}, .2), ("thinking", {"type": "enabled", "budget_tokens": 1024}, .2), ("metadata", lambda: value(2), .2), ("stream", True, .5))
CHAT, MESSAGES = "/v1/chat/completions", "/v1/messages"
def ask_scan(raw, claude):
    def want(got):
        try: body = request_json.strict_json(raw)
        except (ValueError, RecursionError): body = None
        kind = got.split(" ")[0]; stat["scan " + kind] += 1
        if kind == "unsupported": unsupported[got] += 1; return None
        if kind == "invalid": return got if body is None else "valid"
        if not isinstance(body, dict): return "refused"
        try: call = execution.Call.from_request(MESSAGES if claude else CHAT, "m", "anthropic" if claude else "openai", False, {"model": "m", **body})
        except TypeError: return None  # Newer versions can't look into tools that aren't a list.
        nulls = 0 if claude else sum(type(m) is dict and "content" in m and m["content"] is None for m in body["messages"])
        tools = body.get("tools"); tools = len(tools) if isinstance(tools, list) else 0
        return "ok " + show(call.estimated_prompt_tokens, call.estimated_completion_tokens, call.prompt_bound) + f"|{len(body)} {nulls} {tools} true true"
    batch.ask("M" if claude else "C", raw, want)
stat, unsupported = collections.Counter(), collections.Counter()

# ---- sound ----

def mp3():
    head = bytes([0xff, pick((0xfb, 0xfb, 0xf3, 0xe3, 0xfd, 0xff, 0xf5)), pick((0x90, 0x50, 0xe4, 0x18, 0xa8, 0x92, 0xb0)), pick((0, 0xc0, 0x40))])
    tables = {3: {1: ad_v1l3, 2: ad_v1l2, 3: ad_v1l1}}
    v, l = head[1] >> 3 & 3, head[1] >> 1 & 3
    out = b""
    for i in range(pick((1, 4, 5, 6, 40, 1500))):
        h = bytearray(head)
        if R() < vbr: h[2] = pick((0x90, 0x50, 0xb0, 0xa0, 0x30)) | h[2] & 15
        out += bytes(h) + bytes(max(0, frame_length(h) - 4))
    if R() < .3:
        n = pick((b"Xing", b"Info", b"VBRI")); at = 4 + pick((0, 17, 32, 9))
        body = n + (struct.pack(">iii", pick((3, 1, 2, 0)), pick((100, 5000, -1, 0)), pick((99999, 100, -5))) if n != b"VBRI" else bytes(6) + struct.pack(">II", 50000, 900))
        out = out[:at] + body + out[at + len(body):]
    if R() < .3: size = pick((0, 5, 300)); out = b"ID3\4\0" + bytes([pick((0, 0x40)), 0, 0, size >> 7, size & 127]) + bytes(size) + out
    if R() < .2: out += b"TAG" + bytes(125)
    if R() < .1: out = b"\xff\xfb" + bytes(rng.randrange(256) for _ in range(rng.randrange(40))) + out
    return out
ad_v1l1 = ad_v1l2 = ad_v1l3 = None
def frame_length(h):
    from tinytag.tinytag import _MPEG as M
    v, l, b, s = h[1] >> 3 & 3, h[1] >> 1 & 3, h[2] >> 4, h[2] >> 2 & 3
    if l == 0 or v == 1 or s == 3: return 4
    slot, spf = M._SLOT_SIZES[l], M._SAMPLES_PER_FRAME[v][l]
    return ((spf // 8 // slot) * 1000 * M._BITRATE_VERSION_LAYERS[v][l][b] // M._SAMPLE_RATES[v][s] + (h[2] >> 1 & 1)) * slot
vbr = 0.2
def flac_info(): return struct.pack(">HH", 4096, 4096) + bytes(6) + struct.pack(">Q", pick((8000, 16000, 44100, 0, 1)) << 44 | 1 << 41 | 15 << 36 | pick((0, 16000, 441000, 2**36 - 1, 12345))) + bytes(16)
def flac():
    blocks = [(0, flac_info())]
    if R() < .3: blocks.append((4, struct.pack("<I", 3) + b"ven" + struct.pack("<I", 2) + struct.pack("<I", 3) + b"A=b" + struct.pack("<I", 0)))
    if R() < .2: blocks.append((6, struct.pack(">II", 3, 4) + b"mime" + struct.pack(">I", 2) + b"de" + bytes(16) + struct.pack(">I", 5) + b"12345"))
    if R() < .2: blocks.append((1, bytes(rng.randrange(50))))
    if R() < .1: blocks.append((0, flac_info()))
    if R() < .1: rng.shuffle(blocks)
    return b"fLaC" + b"".join(bytes([k | (0x80 if i == len(blocks) - 1 else 0)]) + len(b).to_bytes(3, "big") + b for i, (k, b) in enumerate(blocks)) + bytes(pick((0, 1000, 50000)))
def ogg():
    kind = pick(("vorbis", "opus", "flac", "speex", "mixed"))
    heads = {"vorbis": b"\x01vorbis" + struct.pack("<IBiiii", 0, 1, pick((8000, 44100, -1, 0)), 0, 64000, 0) + b"\xb8\1", "opus": b"OpusHead" + struct.pack("<BBHIhB", pick((1, 1, 0x11)), 1, pick((312, 0, 65535)), 48000, 0, 0),
             "flac": b"\x7fFLAC\1\0\0\1" + flac()[:60], "speex": b"Speex   " + bytes(20) + struct.pack("<iiiiiiii", 1, 80, pick((8000, 16000, 0)), 0, 0, 1, 8000, 0) + bytes(20)}
    packets = [heads[k] for k in (heads if kind == "mixed" else [kind])] + [pick((b"OpusTags", b"\x03vorbis")) + bytes(20)] + [bytes(pick((0, 10, 254, 255, 256, 700))) for _ in range(rng.randrange(5))]
    if R() < .1: rng.shuffle(packets)
    out, serial, g = b"", 7, 0
    for i, p in enumerate(packets):
        segs = [255] * (len(p) // 255) + [len(p) % 255]
        if R() < .1: segs.pop()
        g += pick((960, 48000, 480000, 0, -5))
        s = serial if R() < .95 else 8
        out += b"OggS\0" + bytes([pick((0, 0, 1, 4)) if i < len(packets) - 1 else pick((4, 4, 0))]) + struct.pack("<qIII", g, s, i, 0) + bytes([len(segs)]) + bytes(segs) + p
    return out + bytes(pick((0, 0, 5, 2000)))
def atom(name, body, wide=False): return struct.pack(">I", 1) + name + struct.pack(">Q", len(body) + 16) + body if wide else struct.pack(">I", len(body) + 8) + name + body
def mp4():
    mvhd = atom(b"mvhd", bytes(12) + struct.pack(">II", pick((1000, 44100, 0)), pick((5000, 441000, 0, 2**32 - 1))) + bytes(80) if R() < .6 else b"\1" + bytes(19) + struct.pack(">IQ", pick((1000, 3, 0)), pick((5000, 2**63 + 12345, 2**64 - 1))) + bytes(80), R() < .1)
    esds = bytes(41) + pick((b"\x19", b"\x80\x80\x80\x22")) + bytes(4) + pick((b"\x11", b"\x80\x14")) + b"\x40" + bytes(8) + struct.pack(">I", 64000) + pick((b"\5\2\x12\x10", b"", b"\5\2\xf8\x20", b"\6", b"\5\1\xf8", b"\5"))
    entry = pick((atom(b"mp4a", bytes(16) + b"\0\2" + bytes(4) + struct.pack(">I", 44100) + esds[26:]), atom(b"alac", bytes(pick((64, 63, 80))))))
    trak = atom(b"trak", atom(b"mdia", atom(b"minf", atom(b"stbl", atom(b"stsd", bytes(8) + entry)))))
    kids = [mvhd, trak] + ([atom(b"udta", atom(b"meta", bytes(4) + atom(b"ilst", b"")))] if R() < .3 else []) + ([mvhd] if R() < .1 else [])
    if R() < .3: rng.shuffle(kids)
    top = [atom(b"moov", b"".join(kids), R() < .1), atom(pick((b"mdat", b"stsd", b"meta", b"free")), bytes(pick((0, 4, 7, 5000, 90000))))]
    if R() < .5: top.reverse()
    return atom(b"ftyp", b"M4A \0\0\0\0isom") + b"".join(top)
def el(ident, body, unknown=False): return ident + (b"\x01" + b"\xff" * 7 if unknown else pick((bytes([0x80 | len(body)]) if len(body) < 127 else b"\x01" + len(body).to_bytes(7, "big"), b"\x01" + len(body).to_bytes(7, "big")))) + body
def webm():
    scale = pick((b"", el(b"\x2a\xd7\xb1", pick((b"\x0f\x42\x40", b"\x01", b"\0", b"", b"\xff" * 9, b"\x01" + bytes(20))))))
    dur = pick((b"", b"", el(b"\x44\x89", pick((struct.pack(">f", pick((0, 5000, float("inf"), float("nan"), 1e30))), struct.pack(">d", pick((12345.678, 0.0001, 0.4, -3, 1e300))), b"\0\0")))))
    clusters = b""
    for c in range(rng.randrange(4)):
        t = pick(((c * 5000).to_bytes(3, "big"), b"\xff" * pick((8, 15, 16)), b"")); blocks = b"".join(pick((lambda b: el(b"\xa3", b), lambda b: el(b"\xa0", el(b"\xa1", b), R() < .2)))(pick((b"\x81", b"\x40\x01", b"\0")) + struct.pack(">h", pick((0, 20, 4980, -9000))) + b"\0data") for _ in range(rng.randrange(4)))
        clusters += el(b"\x1f\x43\xb6\x75", el(b"\xe7", t) + blocks, R() < .5)
    return el(b"\x1a\x45\xdf\xa3", bytes(20)) + el(b"\x18\x53\x80\x67", el(b"\x15\x49\xa9\x66", scale + dur) + clusters, R() < .5) + bytes(pick((0, 0, 3000)))
def aiff(): return b"FORMftyp" + b"AIFF" + b"COMM" + struct.pack(">IhLhHQ", 18, 1, pick((0, 44100, 2**31)), 16, pick((0x400e, 0x403e, 0x4040, 0x3fff, 0, 0x7fff, 0x4090)), pick((0xAC44 << 48, 44100, 0, 2**64 - 1)))
def amr(): return b"#!AMR\n" + bytes(rng.randrange(9000))
FILES = [("mp3", mp3), ("flac", flac), ("ogg", ogg), ("m4a", mp4), ("webm", webm), ("wav", wav), ("aiff", aiff), ("amr", amr)]
def ask_audio():
    name, make = pick(FILES); data = make()
    if R() < .5: data = damage(data)
    if R() < .02: data = os.urandom(0) + bytes(rng.randrange(256) for _ in range(rng.randrange(60)))
    ext = name if R() < .6 else pick([n for n, _ in FILES] + ["opus", "wma", "FLAC", "Mp3", "mp4", "oga", "aif", "txt", ""])
    filename = None if R() < .3 else "clip." + ext
    limit = pick((600, 600, 10, 1, 0, 14400, 2**32 - 1))
    payload = struct.pack("<IBH", limit, filename is not None, len(filename or "")) + (filename or "").encode() + data
    def want(got):
        try: out = "ok %s" % ad.probe_seconds(data, filename, limit=limit)
        except (ad.AudioTooLong, ad.AudioInconsistent, ad.NotAudio) as e: out = str(e)
        except OverflowError:  # a WebM scale beyond any double: Python answers 500, Rust "too long"
            stat["sound: Python fails"] += 1; assert "about Infinity s" in got or "is about" in got, got; return None
        known = ad._from_header(data, filename) or ad._webm_seconds(data)
        stat[f"sound {name}: " + ("length read" if known else "size bound")] += 1
        stat["sound result: " + out.split(" ")[0] + (" too long" if "maximum" in out else " inconsistent" if "claims" in out else "")] += 1
        return out
    batch.ask("A", payload, want)

# ---- groups ----

def group_text():
    """Prompts in every script: as text, and as a request on both paths."""
    for script in NAMES:
        t = text(R() < .3, script); raw = t.encode()
        batch.ask("T", raw, lambda got, t=t: str(tk.estimate_tokens_and_bytes(t)))
        body = {"model": "gpt-4o", "messages": [{"role": "user", "content": t}]}; stat["prompts " + script] += 1
        ask_scan(encode(body), False); ask_sizes(body["messages"], {"model": "gpt-4o"})
def group_scan():
    claude = R() < .5; raw = encode(claude_body() if claude else chat_body())
    ask_scan(raw, claude)
    if R() < .7: ask_scan(damage_json(raw), claude)
def group_sizes():
    messages = [message(True) for _ in range(rng.randrange(5))]
    if R() < .02: messages.append(pick(("x", None, [])))
    p = R()
    native = None if p < .4 else "chat" if p < .6 else [native_messages()]
    ask_sizes(messages if native is None or native == "chat" else [], options(), pick(((), (), (text(), "é"))), R() < .4, native)
def group_caps():
    """Requests around the providers' limits on images, pages and hours."""
    small = lambda w, h: "data:image/gif;base64," + b64(b"GIF89a" + struct.pack("<HH", w, h))
    n = pick((1, 99, 100, 101, 599, 600, 601, 1499, 1500, 1501, 3599, 3600, 3601)) if R() < .4 else rng.randrange(30)
    pictures = [{"url": small(pick((10, 384, 385, 4000)), pick((10, 385, 1000)))}, {"url": small(4000, 10), "detail": "low"}, {"url": "u"}]
    parts = [{"type": "image_url", "image_url": pick(pictures[:pick((1, 2, 3))])} for _ in range(n)]
    pages = lambda k: {"type": "file", "file": {"file_data": "data:application/pdf;base64," + b64(b"/Type/Page " * k)}}
    parts += [pages(pick((1, 2, 50, 99, 100, 101, 599, 600, 601, 999, 1000, 1001))) for _ in range(pick((0, 0, 1, 2, 3)))]
    parts += [{"type": "input_audio", "input_audio": {"data": b64(speech()[:44]) + "A" * (4 * rng.randrange(pick((9, 9999, 10**6)))), "format": pick(("wav", "wav", "wav", "mp3"))}} for _ in range(pick((0, 0, 1, 2, 5, 9)))]
    if R() < .5: rng.shuffle(parts)
    ask_sizes([{"role": "user", "content": parts}], {}, pdfs=R() < .5, native=pick((None, "chat")))
    doc = lambda k: {"type": "document", "source": {"type": "base64", "data": b64(b"/Type/Page " * k)}}
    ask_sizes([], {}, native=[[{"role": "user", "content": [{"type": "image"}] * n + [doc(pick((1, 99, 101, 600, 601)))] * pick((0, 1, 3))}]])
def capture(call):
    """Run Call.from_request and ask Rust about what it sized."""
    seen = {}
    def token_sizes(messages, extra=None, *, opaque=(), pdf_estimate=None): seen.update(a=(messages, extra, opaque, pdf_estimate is not None)); return ps.token_sizes(messages, extra, opaque=opaque, pdf_estimate=pdf_estimate)
    def claude_media_sizes(sizes, extra, messages): seen["n"] = "chat" if messages is None else [messages]; return ps.claude_media_sizes(sizes, extra, messages)
    execution.token_sizes, execution.claude_media_sizes = token_sizes, claude_media_sizes
    try: out = call()
    except ERRORS: return None
    finally: execution.token_sizes, execution.claude_media_sizes = ps.token_sizes, ps.claude_media_sizes
    ask_sizes(*seen["a"], seen.get("n")); return out
def group_routes():
    from forgebench_gateway.providers import customer_gateway as cg
    p = R()
    if p < .4: path, provider, body = CHAT, pick(("openai", "anthropic", "gemini", "bedrock")), {"model": "m", **chat_body()}
    elif p < .7: path, provider, body = pick((MESSAGES, MESSAGES, execution.PATH_COUNT_TOKENS)), pick(("anthropic", cg.MESSAGES)), {**claude_body(), "messages": native_messages()} if R() < .5 else claude_body()
    else:
        item = lambda: pick(({"role": pick(("user", "assistant", "developer")), "content": pick((text(), [{"type": "input_text", "text": text()}]))}, {"type": "function_call", "call_id": "c", "name": "f", "arguments": text()}, {"type": "function_call_output", "call_id": "c", "output": text()}))
        path, provider = pick((execution.PATH_RESPONSES, execution.PATH_RESPONSES, execution.PATH_RESPONSES_INPUT_TOKENS, execution.PATH_RESPONSES_COMPACT)), pick(("openai", "azure", cg.RESPONSES))
        body = maybe({"model": "m", "input": text() if R() < .3 else [item() for _ in range(rng.randrange(5))]}, ("instructions", text, .4), ("text", {"format": {"type": "json_schema", "schema": {"a": "é"}}}, .3), ("tools", lambda: [tool()], .3), ("max_output_tokens", 99, .3))
    stat["route " + path] += 1
    capture(lambda: execution.Call.from_request(path, "m", provider, False, body, encrypted=(text(),) if path.startswith("/v1/responses") and R() < .3 else ()))
def group_media():
    name, make = pick(IMAGES); data = make() if R() < .5 else damage(make())
    batch.ask("I", data, lambda got: (lambda d: "None" if d is None else "Some((%d, %d))" % d)(ms.image_dims(data)))
    p = pdf() if R() < .6 else damage(pdf())
    batch.ask("P", p, lambda got: str(dp.pdf_pages(p) or "-"))
    u = uri(pick(("image/png", "application/pdf", "a/b+c")), bytes(rng.randrange(256) for _ in range(rng.randrange(120))))
    if isinstance(u, str):
        for op, limit in (("D", 48), ("E", None)):
            def want(got, limit=limit):
                mime, raw = dp.inline_bytes(u, limit)
                stat["data URI " + ("decoded" if raw else "refused")] += 1
                return "-" if raw is None else mime + "|[" + ", ".join("%02x" % c for c in raw) + "]"
            batch.ask(op, u.encode(), want)
def field(d=3):
    p = R()
    if p < .6 or d == 0: return maybe({"type": pick(("string", "integer", "number", "boolean", "null"))}, ("description", text, .4), ("enum", lambda: [pick((text(), 1, 1.5, 1e20, True, -0.0, "a")) for _ in range(rng.randrange(1, 4))] if R() < .5 else ["a", "b"], .2), ("minimum", 1, .02))
    if p < .75: return maybe({"type": "array", "items": field(d - 1)}, ("description", text, .2))
    return obj(d)
def obj(d=3):
    props = {pick(("a", "b", "é", "path", text()[:5])): field(d - 1) for _ in range(rng.randrange(4))}
    return maybe({"type": "object", "properties": props}, ("required", lambda: [k for k in props if R() < .5] + (["zz"] if R() < .03 else []), .5), ("additionalProperties", lambda: pick((False, True, False, {}, None)) if R() < .1 else False, .3), ("description", text, .2))
def group_count():
    f = lambda: maybe({"name": pick(("f", "g", "é") if R() < .97 else ("", 5))}, ("description", lambda: pick((text(), None)), .6), ("parameters", obj, .8), ("strict", lambda: pick((True, None, 1)) if R() < .1 else True, .2))
    m = lambda: maybe({"role": pick(("user", "system", "assistant", "tool", "")) if R() < .1 else "user", "content": text(True) if R() < .6 else [{"type": "text", "text": text()} if R() < .97 else pick(("x", {"type": "image"}, 5)) for _ in range(3)]},
        ("name", text, .1), ("content", None, .05), ("tool_calls", calls, .15), ("function_call", {"name": "a", "arguments": "{"}, .05), ("weird", scalar, .05), ("image", lambda: pick((None, "x")), .02), ("tool_call_id", "c", .1))
    body = maybe({"model": pick(("gpt-4o", "gpt-4", "o1", "claude", "é")) if R() < .97 else pick(("", "  ", "a\nb", 5, "x" * 513, "\u200b", "\xa0"))}, ("messages", lambda: [m() for _ in range(rng.randrange(4))], .9), ("prompt", text, .1), ("system", lambda: pick((text(), [], "", [{"type": "text", "text": text()}])), .3), ("tools", lambda: [{"type": "function", "function": f()} for _ in range(rng.randrange(3))], .5),
        ("contents", lambda: pick(([], [{}], None, 5, [5])), .05), ("call_endpoint", lambda: pick((False, True, None)), .05), ("temperature", lambda: pick((None, 1)), .03), ("tool_choice", "auto", .1))
    raw = encode(body)
    if tokenizers: batch.ask("K", raw, lambda got: counted(raw)); t = text(True); batch.ask("N", t.encode(), lambda got: "%d %d" % (tokenizers.for_model("?")(t), tokenizers.for_model("gpt-4o")(t)))
def counted(raw):
    from forgebench_gateway.providers.token_counter import TokenCounter
    import asyncio
    from fastapi import HTTPException
    class Request:
        scope = {}
        async def stream(self): yield raw
    try:
        body = asyncio.run(TokenCounter.read(Request())); model = body["model"]
        n = count_tokens(body, tokenizers.for_model(model)); stat["counted"] += 1
        return f"{n} " + TokenCounter.response(model, n).body.decode().replace("\n", "\\n")
    except HTTPException as e: stat["count refused"] += 1; return f"{e.status_code} {e.detail}"
    except InvalidTokenInput as e: stat["count refused"] += 1; stat["count refused: " + str(e)] += 1; return f"400 {e}"
tokenizers = None

def main():
    global tokenizers
    if "count" in groups:
        from forgebench_gateway.gateway_core.offline_tokenizer import load_tokenizers
        tokenizers = load_tokenizers(os.environ["GW_VOCABS"])
    end, rounds = clock() + seconds, 0
    table = {"text": group_text, "scan": group_scan, "sizes": group_sizes, "caps": group_caps, "routes": group_routes, "audio": ask_audio, "media": group_media, "count": group_count}
    while clock() < end:
        for g in groups:
            for _ in range(20 if g == "caps" else 300): table[g]()
        batch.run(); rounds += 1
    print("seed", seed, "questions", dict(batch.stats), "total", sum(batch.stats.values()))
    print(" ", dict(sorted(stat.items()))); print(" ", dict(kinds)); print(" ", dict(unsupported))
if __name__ == "__main__": main()
