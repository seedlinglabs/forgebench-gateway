"""Ordinary text token counts using verified, local tiktoken vocabularies."""

from __future__ import annotations

from base64 import b64decode
from collections.abc import Callable
from dataclasses import dataclass
from hashlib import sha256
from io import BytesIO
from pathlib import Path


# Patterns and vocabulary digests from tiktoken_ext/openai_public.py in tiktoken 0.12.0.
# MIT License
#
# Copyright (c) 2022 OpenAI, Shantanu Jain
#
# Permission is hereby granted, free of charge, to any person obtaining a copy
# of this software and associated documentation files (the "Software"), to deal
# in the Software without restriction, including without limitation the rights
# to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
# copies of the Software, and to permit persons to whom the Software is
# furnished to do so, subject to the following conditions:
#
# The above copyright notice and this permission notice shall be included in all
# copies or substantial portions of the Software.
#
# THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
# IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
# FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
# AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
# LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
# OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
# SOFTWARE.
_CL100K_PATTERN = (
    r"'(?i:[sdmt]|ll|ve|re)|[^\r\n\p{L}\p{N}]?+\p{L}++|\p{N}{1,3}+|"
    r" ?[^\s\p{L}\p{N}]++[\r\n]*+|\s++$|\s*[\r\n]|\s+(?!\S)|\s"
)
_O200K_PATTERN = "|".join((
    r"[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]*[\p{Ll}\p{Lm}\p{Lo}\p{M}]+(?i:'s|'t|'re|'ve|'m|'ll|'d)?",
    r"[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]+[\p{Ll}\p{Lm}\p{Lo}\p{M}]*(?i:'s|'t|'re|'ve|'m|'ll|'d)?",
    r"\p{N}{1,3}",
    r" ?[^\s\p{L}\p{N}]+[\r\n/]*",
    r"\s*[\r\n]+",
    r"\s+(?!\S)",
    r"\s+",
))
_CL100K_SHA256 = "223921b76ee99bde995b7ff738513eef100fb51d18c93597a113bcffe865b2a7"
_O200K_SHA256 = "446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d"
_MAX_VOCAB_BYTES = 4 * 1024 * 1024

# Match exact upstream IDs. Prefix matching would also recognize invented snapshots.
_O200K_MODELS = frozenset({
    "chatgpt-4o-latest",
    "gpt-4o",
    "gpt-4o-2024-05-13",
    "gpt-4o-2024-08-06",
    "gpt-4o-2024-11-20",
    "gpt-4o-mini",
    "gpt-4o-mini-2024-07-18",
    "gpt-4o-search-preview",
    "gpt-4o-search-preview-2025-03-11",
    "gpt-4o-mini-search-preview",
    "gpt-4o-mini-search-preview-2025-03-11",
    "gpt-4.1",
    "gpt-4.1-2025-04-14",
    "gpt-4.1-mini",
    "gpt-4.1-mini-2025-04-14",
    "gpt-4.1-nano",
    "gpt-4.1-nano-2025-04-14",
    "gpt-4.5-preview",
    "gpt-4.5-preview-2025-02-27",
    "gpt-5",
    "gpt-5-2025-08-07",
    "gpt-5-chat-latest",
    "gpt-5-mini",
    "gpt-5-mini-2025-08-07",
    "gpt-5-nano",
    "gpt-5-nano-2025-08-07",
    "gpt-5-search-api",
    "gpt-5-search-api-2025-10-14",
    "gpt-5.1",
    "gpt-5.1-2025-11-13",
    "gpt-5.1-chat-latest",
    "gpt-5.2",
    "gpt-5.2-2025-12-11",
    "gpt-5.2-chat-latest",
    "gpt-5.3-chat-latest",
    "gpt-5.4",
    "gpt-5.4-2026-03-05",
    "gpt-5.4-mini",
    "gpt-5.4-mini-2026-03-17",
    "gpt-5.4-nano",
    "gpt-5.4-nano-2026-03-17",
    "gpt-5.5",
    "gpt-5.5-2026-04-23",
    "o1",
    "o1-2024-12-17",
    "o1-preview",
    "o1-preview-2024-09-12",
    "o1-mini",
    "o1-mini-2024-09-12",
    "o3",
    "o3-2025-04-16",
    "o3-mini",
    "o3-mini-2025-01-31",
    "o4-mini",
    "o4-mini-2025-04-16",
})


@dataclass(frozen=True, slots=True)
class OfflineTokenizers:
    """An immutable pair of counters, loaded once for reuse across requests."""

    _cl100k: Callable[[str], int]
    _o200k: Callable[[str], int]

    def for_model(self, model: str) -> Callable[[str], int]:
        """Select by canonical model ID, with cl100k_base for unknown IDs.

        The gateway resolves configured aliases and provider prefixes before
        calling this method. An unresolved prefix is part of the unknown ID.
        """
        return self._o200k if model in _O200K_MODELS else self._cl100k


def load_tokenizers(directory: str) -> OfflineTokenizers:
    """Load both canonical .tiktoken files from directory using local reads.

    A missing or unreadable file raises OSError. An oversized file or a
    digest mismatch raises ValueError. tiktoken is needed at load time.
    """
    root = Path(directory)
    return OfflineTokenizers(
        _load_counter(root / "cl100k_base.tiktoken", _CL100K_SHA256, _CL100K_PATTERN),
        _load_counter(root / "o200k_base.tiktoken", _O200K_SHA256, _O200K_PATTERN),
    )


def _load_counter(path: Path, digest: str, pattern: str) -> Callable[[str], int]:
    with path.open("rb") as source:
        data = source.read(_MAX_VOCAB_BYTES + 1)
    if len(data) > _MAX_VOCAB_BYTES:
        raise ValueError(f"Tokenizer vocabulary exceeds 4 MiB: {path}")
    if sha256(data).hexdigest() != digest:
        raise ValueError(f"SHA-256 mismatch for tokenizer vocabulary: {path}")

    try:
        from tiktoken import Encoding
    except ImportError as exc:
        raise RuntimeError(
            "Local token counting requires the optional packages in requirements-tokenizer.txt"
        ) from exc

    ranks = {}
    for line in BytesIO(data):
        token, rank = line.split()
        ranks[b64decode(token)] = int(rank)

    encode = Encoding(
        path.stem, pat_str=pattern, mergeable_ranks=ranks, special_tokens={}
    ).encode_ordinary

    def count(text: str) -> int:
        # Match the 1.105.1 proxy's default chunk boundary. This also bounds
        # the tokenizer's work on very long unbroken strings.
        return sum(len(encode(text[i:i + 1024])) for i in range(0, len(text), 1024))

    return count
