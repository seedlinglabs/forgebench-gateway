"""Every code point below U+32400 and the tags: does the hand-written splitter cut where tiktoken cuts?"""
import sys
sys.argv = ["x", "0", "0", "count"]
from differential import *
import differential as d
from forgebench_gateway.gateway_core.offline_tokenizer import _O200K_MODELS, load_tokenizers
t = load_tokenizers(os.environ["GW_VOCABS"]); a, b = t.for_model("?"), t.for_model("gpt-4o")
def ask(s): batch.ask("N", s.encode(), lambda got: "%d %d" % (a(s), b(s)))
for c in list(range(0x32400)) + list(range(0xE0000, 0xE0200)):
    if 0xD800 <= c < 0xE000: continue
    c = chr(c)
    ask(f"a{c}b {c}{c}A 1{c}'s{c}Ab {c}\n{c} x{c}")
    if len(batch.asked) >= 50_000: batch.run()
batch.run(); print("code points", dict(batch.stats))
for m in sorted(_O200K_MODELS) + ["gpt-4", "gpt-4o-x", "openai/gpt-4o"]:
    raw = json.dumps({"model": m, "prompt": "Привет 漢字かな交じり文 don't"}).encode()
    batch.ask("K", raw, lambda got, m=m: str(t.for_model(m)("Привет 漢字かな交じり文 don't")) + " " + got.split(" ", 1)[1])
batch.run(); print("models", len(_O200K_MODELS), dict(batch.stats))
R = random.Random(5)
for _ in range(3000):
    k = R.choice((1, 2, 3)); alphabet = R.choice(("ab", "aA'sſ", " \n\t\r/.", "漢字", "ǅʰaA\u0300", "=-", "0１½ ")); s = "".join(R.choice(alphabet) for _ in range(R.choice((5, 40, 1023, 1024, 1025, 3000)))); ask(s)
batch.run(); print("runs", dict(batch.stats))
