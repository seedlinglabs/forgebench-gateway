"""Change one byte of the Python package and show that the corpus notices.

    python prove.py              the fixed changes below, each of which must be caught
    python prove.py --random 20  random one-byte changes too, as a measure of how much slips through

Works on a copy in a temporary directory. The Python gateway itself is never touched. The source digest would catch
every change by itself, so it is ignored here: only behaviour counts.
"""

import argparse
import io
import os
import random
import shutil
import subprocess
import sys
import tempfile
import tokenize
from pathlib import Path

import forgebench_gateway

PACKAGE = Path(forgebench_gateway.__file__).parent
HERE = Path(__file__).resolve().parent
# File, text, replacement of the same length with one different byte, cases to try.
FIXED = [
    ("providers/anthropic_chat.py", '"end_turn": "stop"', '"end_turn": "stoq"', "anthropic/chat/*/minimal"),
    ("providers/anthropic_chat.py", '"claude-sonnet-4-5": 64000', '"claude-sonnet-4-5": 64001', "anthropic/chat/*/minimal"),
    ("providers/openai_chat.py", '"include_usage": True}', '"include_usagf": True}', "openai/chat/stream/clean"),
    ("providers/bedrock_stream.py", '"throttlingException": 429', '"throttlingException": 428', "bedrock/chat/stream/error*"),
    ("providers/cohere.py", 'prompt + completion', 'prompt - completion', "cohere/chat/*"),
    ("providers/execution.py", 'total == prompt + completion', 'total == prompt - completion', "openai/chat/stream/*"),
    ("gateway_core/text_pricing.py", 'self.input_per_token', 'self.input_per_tokem', None),
    ("prompt_sizing.py", "_TOOLS_OVERHEAD_TOKENS = 1024", "_TOOLS_OVERHEAD_TOKENS = 1025", "openai/chat/field/tools*"),
    ("providers/responses.py", 'https://api.x.ai/v1/responses', 'https://api.x.ai/v2/responses', "xai/responses/*/minimal"),
    ("standalone_response.py", '"x-should-retry"', '"x-should-retrz"', None),
    ("providers/gemini/request.py", '"high": 4096', '"high": 4097', "gemini/chat/field/*"),
]
FAMILIES = {
    "providers/anthropic_chat.py": "anthropic/chat/*", "providers/bedrock_converse.py": "bedrock/*", "providers/bedrock_stream.py": "bedrock/*", "providers/cohere.py": "cohere/chat/*",
    "providers/gemini/request.py": "gemini/*", "providers/gemini/response.py": "gemini/*", "providers/gemini/stream.py": "gemini/*", "providers/foundry_chat.py": "azureai/*",
    "providers/azure_chat.py": "azure/*", "providers/text_embeddings.py": "*/embeddings/*", "providers/google_embeddings.py": "*/embeddings/*", "providers/deepgram.py": "deepgram/*",
    "providers/speech.py": "*/speech/*", "providers/images.py": "openai/image*", "providers/text_rerank.py": "*/rerank/*", "providers/json_operations.py": "[mo]*/[!c]*",
    "providers/messages_bridge.py": "openai/messages_via_chat/*", "providers/messages_reply.py": "openai/messages_via_chat/*", "gemini_formats.py": "*/google_*",
}


def check(root, only):
    """True if the corpus notices. Also returns the last lines of output."""
    done = subprocess.run(
        [sys.executable, "record.py", "--check", "--ignore-digest", "--only", only or "*", "--jobs", "2"], cwd=HERE, capture_output=True, text=True,
        env={**os.environ, "PYTHONPATH": os.pathsep.join([str(root), *os.environ.get("PYTHONPATH", "").split(os.pathsep)[1:]])},
    )
    lines = [line for line in done.stdout.splitlines() if line]
    return done.returncode != 0, lines[-1] if lines else "the package no longer runs"


def places(source, chance):
    """A random byte inside a number, name, operator or string of the code. Comments and docstrings don't count."""
    tokens = list(tokenize.generate_tokens(io.StringIO(source).readline))
    starts = [0]
    for line in source.splitlines(keepends=True):
        starts.append(starts[-1] + len(line))
    good = []
    for before, token in zip(tokens, tokens[1:]):
        alone = token.type == tokenize.STRING and before.type in (tokenize.INDENT, tokenize.NEWLINE, tokenize.NL)
        if token.type in (tokenize.NUMBER, tokenize.NAME, tokenize.OP, tokenize.STRING) and not alone:
            good.append(token)
    token = chance.choice(good)
    at = starts[token.start[0] - 1] + token.start[1] + chance.randrange(len(token.string))
    old = source[at]
    pool = "0123456789" if old.isdigit() else "abcdefghijklmnopqrstuvwxyz_" if old.isalpha() else "+-*<>=.,:"
    return at, chance.choice([c for c in pool if c != old])


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--random", type=int, default=0)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--skip-fixed", action="store_true")
    args = parser.parse_args()
    missed = 0
    with tempfile.TemporaryDirectory() as directory:
        copy = Path(directory) / PACKAGE.name
        shutil.copytree(PACKAGE, copy, ignore=shutil.ignore_patterns("__pycache__"))
        noticed, what = check(directory, "openai/chat/*/minimal")
        if noticed:
            sys.exit(f"The unchanged copy already differs: {what}")
        for name, old, new, only in [] if args.skip_fixed else FIXED:
            file, original = copy / name, (PACKAGE / name).read_text()
            if original.count(old) < 1 or len(old) != len(new):
                sys.exit(f"{name} no longer contains {old!r}")
            file.write_text(original.replace(old, new, 1))
            noticed, what = check(directory, only or "openai/chat/*")
            file.write_text(original)
            missed += not noticed
            print("caught" if noticed else "MISSED", name, f"{old!r} to {new!r}.", what, flush=True)
        chance, slipped = random.Random(args.seed), 0
        for _ in range(args.random):
            name = chance.choice(sorted(FAMILIES))
            file, original = copy / name, (PACKAGE / name).read_text()
            at, letter = places(original, chance)
            file.write_text(original[:at] + letter + original[at + 1:])
            noticed, what = check(directory, FAMILIES[name])
            file.write_text(original)
            slipped += not noticed
            line = original.count("\n", 0, at) + 1
            text = original.splitlines()[line - 1].strip()
            print("caught" if noticed else "slipped", f"{name}:{line} {original[at]!r} to {letter!r} in `{text}`.", what, flush=True)
        if args.random:
            print(f"{args.random - slipped} of {args.random} random changes were caught")
    sys.exit(missed > 0)


if __name__ == "__main__":
    main()
