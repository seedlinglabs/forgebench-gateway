"""Dependencies of the release binary: a CycloneDX list, licences, duplicates and the notices to ship. No network.

    python3 supply.py META.json TREE.txt OUT_DIR VERSION     META.json is `cargo metadata --locked --offline --filter-platform TARGET`,
    TREE.txt is `cargo tree --locked --offline --target TARGET -e normal,build --prefix none`. Metadata also names crates whose feature is off.

It walks the graph from gw-server: `normal` crates are in the binary, `build` crates (and proc macros) only ran during the build.
"""
import collections, hashlib, json, re, sys
from pathlib import Path

meta, out, version = json.loads(Path(sys.argv[1]).read_text()), Path(sys.argv[3]), sys.argv[4]; out.mkdir(parents=True, exist_ok=True)
packages = {p["id"]: p for p in meta["packages"]}; nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}; root = next(i for i, p in packages.items() if p["name"] == "gw-server")
macro = lambda p: any("proc-macro" in t["kind"] for t in p["targets"])
used = {tuple(line.split()[:2]) for line in Path(sys.argv[2]).read_text().splitlines() if line.strip()}; kind, stack = {}, [(root, "normal")]
while stack:
    i, k = stack.pop()
    if (packages[i]["name"], "v" + packages[i]["version"]) not in used: continue
    if kind.get(i) == "normal" or kind.get(i) == k: continue
    kind[i] = k
    for d in nodes[i]["deps"]:
        kinds = {x["kind"] for x in d["dep_kinds"]}
        if None in kinds: stack.append((d["pkg"], "build" if k == "build" or macro(packages[d["pkg"]]) else "normal"))
        if "build" in kinds: stack.append((d["pkg"], "build"))
ours = [i for i in kind if packages[i]["source"] is None]; theirs = sorted((i for i in kind if packages[i]["source"]), key=lambda i: (packages[i]["name"], packages[i]["version"]))

# C code inside crates, which no crate list shows. Versions come from the sources that were compiled.
def find(name, *patterns):
    p = next((packages[i] for i in theirs if packages[i]["name"] == name), None)
    if not p: return None
    base = Path(p["manifest_path"]).parent
    for pattern, expression in patterns:
        for f in sorted(base.glob(pattern)):
            if m := re.search(expression, f.read_text(errors="replace")): return m[1]
    return None
native = [("SQLite", find("libsqlite3-sys", ("sqlite3/sqlite3.h", r'#define SQLITE_VERSION\s+"([\d.]+)"')), "blessing", "libsqlite3-sys", "sqlite"), ("AWS-LC", find("aws-lc-sys", ("aws-lc/include/openssl/base.h", r'AWSLC_VERSION_NUMBER_STRING "([\d.]+)"'), ("aws-lc/include/openssl/service_indicator.h", r'AWSLC_VERSION_NUMBER_STRING "([\d.]+)"')), "ISC AND (Apache-2.0 OR ISC) AND OpenSSL", "aws-lc-sys", "aws-lc"),
    ("mimalloc", (lambda v: v and (f"{v[0]}.{int(v[1:-2] or 0)}.{int(v[-2:])}" if len(v) > 3 else f"{v[0]}.{v[1]}.{v[2]}"))(find("libmimalloc-sys", ("c_src/mimalloc*/v2/include/mimalloc.h", r"#define MI_MALLOC_VERSION (\d+)"), ("c_src/mimalloc*/include/mimalloc.h", r"#define MI_MALLOC_VERSION (\d+)"), ("c_src/**/include/mimalloc.h", r"#define MI_MALLOC_VERSION (\d+)"))), "MIT", "libmimalloc-sys", "mimalloc")]

# Allowed without a question. In an OR expression one allowed side is enough.
ALLOWED = {"MIT", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "0BSD", "Unicode-3.0", "Unlicense", "CDLA-Permissive-2.0", "BSL-1.0", "CC0-1.0", "MIT-0", "OpenSSL"}
def allowed(text):
    text = (text or "").replace("/", " OR "); tokens = re.findall(r"\(|\)|\bOR\b|\bAND\b|[^\s()]+(?: WITH [^\s()]+)?", text)
    def expression():
        value = term()
        while tokens and tokens[0] == "OR": tokens.pop(0); value = term() or value
        return value
    def term():
        value = atom()
        while tokens and tokens[0] == "AND": tokens.pop(0); value = atom() and value
        return value
    def atom():
        t = tokens.pop(0)
        if t == "(": value = expression(); tokens.pop(0); return value
        return t in ALLOWED
    return bool(tokens) and expression()
purl = lambda p: f"pkg:cargo/{p['name']}@{p['version']}"
lock = {}
for block in Path(packages[root]["manifest_path"]).with_name("Cargo.lock").read_text().split("[[package]]")[1:]:
    get = lambda k: (re.search(rf'^{k} = "(.*)"$', block, re.M) or [None, None])[1]; lock[get("name"), get("version")] = get("checksum")
components = [{"type": "library", "bom-ref": purl(p), "name": p["name"], "version": p["version"], "purl": purl(p), "scope": "required" if kind[i] == "normal" else "excluded", "licenses": [{"expression": (p["license"] or "NOASSERTION").replace("/", " OR ")}],
    "hashes": [{"alg": "SHA-256", "content": lock[p["name"], p["version"]]}], **({"externalReferences": [{"type": "vcs", "url": p["repository"]}]} if p["repository"] else {})} for i in theirs for p in [packages[i]]]
components += [{"type": "library", "bom-ref": f"c:{name}", "name": name, "version": v or "unknown", "scope": "required", "licenses": [{"expression": l}], "purl": f"pkg:generic/{slug}@{v}", "description": f"C source compiled in from the crate {crate}"} for name, v, l, crate, slug in native]
components += [{"type": "library", "bom-ref": f"own:{packages[i]['name']}", "name": packages[i]["name"], "version": packages[i]["version"], "scope": "required" if kind[i] == "normal" else "excluded", "licenses": [{"license": {"name": packages[i]["license"] or "Proprietary"}}]} for i in sorted(ours) if i != root]
ref = lambda i: purl(packages[i]) if packages[i]["source"] else ("app" if i == root else f"own:{packages[i]['name']}")
bom = {"bomFormat": "CycloneDX", "specVersion": "1.5", "version": 1, "metadata": {"component": {"type": "application", "bom-ref": "app", "name": "forgebench-gateway", "version": version}, "properties": [{"name": "rustc", "value": "1.93.1"}]}, "components": components,
    "dependencies": [{"ref": ref(i), "dependsOn": sorted({ref(d["pkg"]) for d in nodes[i]["deps"] if d["pkg"] in kind and any(x["kind"] != "dev" for x in d["dep_kinds"])} | {f"c:{n[0]}" for n in native if packages[i]["name"] == n[3]})} for i in sorted(kind)]}
(out / "sbom.cdx.json").write_text(json.dumps(bom, indent=1, sort_keys=True) + "\n")

shipped = [i for i in theirs if kind[i] == "normal"]; bad = [packages[i] for i in theirs if not allowed(packages[i]["license"])]; versions = collections.defaultdict(list)
for i in theirs: versions[packages[i]["name"]].append((packages[i]["version"], kind[i]))
lines = [f"{len(shipped)} crates in the binary, {len(theirs) - len(shipped)} only for the build, {sum(kind[i] == 'normal' for i in ours)} own crates", "", "C code: " + ", ".join(f"{n} {v} ({l})" for n, v, l, _, _ in native), "", "Not on the list of permissive licences: " + (", ".join(f"{p['name']} {p['version']} ({p['license']})" for p in bad) or "none"), "",
    "More than one version: " + ("; ".join(f"{n} " + ", ".join(f"{v} ({k})" for v, k in sorted(vs)) for n, vs in sorted(versions.items()) if len(vs) > 1) or "none"), "", "Licences of the crates in the binary:"]
lines += [f"  {n:4} {l}" for l, n in collections.Counter((packages[i]["license"] or "?").replace("/", " OR ") for i in shipped).most_common()]
(out / "licences.txt").write_text("\n".join(lines) + "\n"); print("\n".join(lines))

# The texts to ship. Equal texts appear once.
texts = collections.defaultdict(list); missing = []
for i in shipped:
    p = packages[i]; base = Path(p["manifest_path"]).parent; found = sorted(f for f in base.iterdir() if f.is_file() and re.match(r"(?i)(licen[cs]e|copying|notice|unlicense|copyright)", f.name))
    if not found: missing.append(f"{p['name']} {p['version']} ({p['license']})")
    for f in found: texts[f.read_text(errors="replace").strip()].append(f"{p['name']} {p['version']}: {f.name}")
extra = Path(packages[root]["manifest_path"]).parents[1]
for f in sorted(extra.glob("*/NOTICE*")): texts[f.read_text().strip()].append(f"forgebench-gateway: {f.relative_to(extra)}")
aws = next(Path(packages[i]["manifest_path"]).parent for i in shipped if packages[i]["name"] == "aws-lc-sys")
for f in sorted(aws.glob("aws-lc/LICENSE")): texts[f.read_text(errors="replace").strip()].append("AWS-LC: LICENSE")
for f in sorted(next(Path(packages[i]["manifest_path"]).parent for i in shipped if packages[i]["name"] == "libmimalloc-sys").glob("c_src/**/LICENSE"))[:1]: texts[f.read_text().strip()].append("mimalloc: LICENSE")
bar = "\n\n" + "=" * 80 + "\n"
(out / "THIRD_PARTY_NOTICES.txt").write_text("Third-party code in forgebench-gateway\n\nSQLite is in the public domain. The Rust standard library is under MIT or Apache-2.0.\nCrates that ship no licence file: " + (", ".join(missing) or "none") + bar + bar.join("\n".join(sorted(names)) + "\n\n" + text for text, names in sorted(texts.items(), key=lambda x: sorted(x[1])[0])) + "\n")
print("crates without a licence file:", ", ".join(missing) or "none")
