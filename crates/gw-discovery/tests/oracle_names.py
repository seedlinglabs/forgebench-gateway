"""Print [family, model, mode, Chat parameters] for real model names and damaged ones.

    python3 oracle_names.py COUNT SEED
"""

import json
import random
import sys

from oracle_discovery import MODELS

from forgebench_gateway import standalone_discovery as discovery
from forgebench_gateway.provider_snapshot import read_snapshot
from forgebench_gateway.providers import chat_parameters, direct_chat, native, vertex_chat, vertex_express
from forgebench_gateway.providers.native import Target

PARTS = [
    "embed-", "english-", "multilingual-", "light-", "v3.0", "v3", "v10.25", "rerank-", "-fast", "-pro", "text-embedding-", "gemini-2.5-",
    "gemini-3-", "gemini-3.1-", "gemini-3.-", "gemini-4-", "claude-", "gpt-image-", "tts-1", "gpt-4o-mini-tts", "-", ".", "_", "x", "7", "\n", " ",
    "é", "@", "/", "gemini-embedding-", "textembedding-gecko@", "voyage-", "mistral-embed", "codestral-embed", "jina-embeddings-", "bge-m3",
    "BAAI/", "whisper-large-v3", "gpt-4o-transcribe", "gpt-4o-mini-transcribe", "-turbo", "omni-moderation-", "mistral-ocr-", "\x1c",
    "accounts/fireworks/models/", "fireworks/", "qwen3-embedding-", "qwen3-reranker-", "0p6b", "8b", "embedding-", "text-multilingual-embedding-",
    "thenlper/gte-base", "nomic-ai/nomic-embed-text-v1", ".5", "pro-preview-06-05", "٣",
]


def main():
    count, rng = int(sys.argv[1]), random.Random(sys.argv[2])
    names = {family: set(models) for family, models in MODELS.items()}
    for family in native.PROVIDERS:
        known = names.setdefault(family, {"zq"})
        known |= set(read_snapshot()["providers"].get(family, {})) | set(direct_chat.MODELS.get(family, ()))
    names["vertex"] |= set(vertex_chat._CLAUDE_LIMITS) | set(vertex_chat._OPENAPI) | names["gemini"]
    names["vertex_express"] |= set(vertex_express.MODELS)
    names["openai"] |= direct_chat.OPENAI_REASONING_MODELS | direct_chat.OPENAI_SEARCH_MODELS
    names = {family: sorted(models) for family, models in names.items()}
    pairs = [(family, model) for family, models in names.items() for model in models]
    everything = sorted({model for _, model in pairs})
    families = sorted(names)
    for _ in range(count):
        family = rng.choice(families)
        model = rng.choice(names[family] if rng.random() < .7 else everything)
        for _ in range(rng.choice([1, 1, 2, 3])):
            at, action = rng.randrange(len(model) + 1), rng.random()
            if action < .4:
                model = model[:at] + rng.choice(PARTS) + model[at:]
            elif action < .6:
                model = model[:at] + model[at + rng.randint(1, 3):]
            elif action < .8:
                model = "".join(rng.choices(PARTS, k=rng.randint(1, 4)))
            else:
                model = model[:at] + rng.choice(PARTS)
        pairs.append((family, model))
    for family, model in pairs:
        params = chat_parameters.for_model(family, model)
        mode = discovery.non_chat_mode(Target(family, model, "k", (), 1.0))
        print(json.dumps([family, model, mode, None if params is None else sorted(params)]))


main()
