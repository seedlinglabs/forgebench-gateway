"""Print one line per recorded case: status, sends, charge and any error text."""
import fnmatch, json, sys
from pathlib import Path
root = Path(__file__).resolve().parent.parent / "corpus"
only = sys.argv[1] if len(sys.argv) > 1 else "*"
for f in sorted(root.rglob("*.json")):
    c = json.loads(f.read_text())
    if not fnmatch.fnmatchcase(c["id"], only): continue
    r = c["response"]
    body = r.get("body", "".join(w for w in r.get("writes", []) if isinstance(w, str)))
    err = body[:170] if r["status"] != 200 or "rror" in str(body) else ""
    p = (c["outcome"] or {}).get("proof")
    print(c["id"], r["status"], r.get("end", ""), len(c["provider"]), json.dumps(p), c["held"], c["charged"], err.replace("\n", "|"))
