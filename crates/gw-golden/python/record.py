"""Record the corpus, or check it against the current Python package.

    python record.py                  write every case under ../corpus
    python record.py --only GLOB      write matching cases only
    python record.py --stage strict   write the cases with strict holds under ../strict
    python record.py --check          re-record in memory and report what changed
"""

import argparse
import asyncio
import fnmatch
import multiprocessing
import re
import sys
import traceback
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SAFE_ID = re.compile(r"[a-z0-9_]+(/[a-zA-Z0-9_.@+-]+)+")


def folder(stages):
    """Cases with strict holds have a corpus of their own, which only the whole gateway replays."""
    return ROOT / ("strict" if stages == ["strict"] else "corpus")


def _work(job):
    index, count, only, stages = job
    import cases
    from recorder import Recorder, Writer

    async def run():
        recorder, writer, texts, problems = Recorder(), Writer(folder(stages)), {}, []
        try:
            chosen = [c for c in cases.all_cases(stages) if fnmatch.fnmatchcase(c.id, only)]
            seen = set()
            for case in chosen:
                if not SAFE_ID.fullmatch(case.id) or case.id.lower() in seen:
                    raise SystemExit(f"Bad or repeated case ID: {case.id}")
                seen.add(case.id.lower())
            # Neighbours share an application, so give each worker whole runs of them.
            chosen.sort(key=lambda c: (sorted(c.env.items()), c.accounting, str(c.policy), c.id))
            size = 40
            for at in range(index * size, len(chosen), count * size):
                if index == 0:
                    print(f"{at} of {len(chosen)}", file=sys.stderr, flush=True)
                for case in chosen[at:at + size]:
                    try:
                        texts[case.id] = writer.text(await recorder.record(case))
                    except Exception:
                        problems.append(f"{case.id}\n{traceback.format_exc(limit=-4)}")
        finally:
            await recorder.close()
        return texts, writer.blobs, problems

    return asyncio.run(run())


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--only", default="*")
    parser.add_argument("--stage", action="append", help="minimal, fields, pairs, refusals, endings, models, hard")
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--ignore-digest", action="store_true", help="with --check, compare behaviour only")
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    texts, blobs, problems = {}, {}, []
    with multiprocessing.get_context("spawn").Pool(args.jobs) as pool:
        for got, files, bad in pool.imap_unordered(_work, [(i, args.jobs, args.only, args.stage) for i in range(args.jobs)]):
            texts.update(got)
            blobs.update(files)
            problems += bad
    for problem in problems:
        print("FAILED", problem, file=sys.stderr)
    corpus = folder(args.stage)
    whole = args.only == "*" and not args.stage
    if args.check:
        sys.exit(check(corpus, texts, blobs, whole, args.ignore_digest, len(problems)) or bool(problems))
    if problems:
        sys.exit(f"{len(problems)} cases could not be recorded. Nothing was written.")
    files = {name: data for name, data in blobs.items()} | {f"{name}.json": text.encode() for name, text in texts.items()}
    # Other packages read the corpus while it is recorded, so leave unchanged files alone.
    old = {p.relative_to(corpus).as_posix(): p for p in corpus.rglob("*") if p.is_file()} if corpus.exists() else {}
    changed = 0
    for name, data in files.items():
        if name in old and old[name].read_bytes() == data:
            continue
        changed += 1
        (corpus / name).parent.mkdir(parents=True, exist_ok=True)
        (corpus / name).write_bytes(data)
    if whole:
        for name in old.keys() - files.keys():
            old[name].unlink()
        for directory in sorted((p for p in corpus.rglob("*") if p.is_dir()), reverse=True):
            if not any(directory.iterdir()):
                directory.rmdir()
    print(f"{changed} files changed.", end=" ")
    print(f"{len(texts)} cases, {len(blobs)} large bodies")


def check(corpus, texts, blobs, whole, ignore_digest, broken):
    def comparable(text):
        return re.sub(r'"python": "[0-9a-f]{64}"', '"python": ""', text, count=1) if ignore_digest else text

    changed = []
    stored = {p.relative_to(corpus).with_suffix("").as_posix() for p in corpus.rglob("*.json")} if whole else set(texts)
    for name in sorted(stored | set(texts)):
        file = corpus / f"{name}.json"
        if name not in texts:
            changed.append((name, "no longer generated"))
        elif not file.exists():
            changed.append((name, "not in the corpus"))
        elif (old := comparable(file.read_text())) != (new := comparable(texts[name])):
            line = next((n for n, (a, b) in enumerate(zip(old.splitlines(), new.splitlines()), 1) if a != b), 0)
            changed.append((name, f"line {line}"))
    changed += [(n, "blob changed") for n, d in blobs.items() if not (corpus / n).exists() or (corpus / n).read_bytes() != d]
    for name, what in changed[:40]:
        print(f"CHANGED {name}: {what}")
    print(f"{len(texts)} cases re-recorded, {len(changed)} differences, {broken} could not run")
    return bool(changed)


if __name__ == "__main__":
    main()
