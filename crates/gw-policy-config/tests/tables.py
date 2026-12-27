"""Print the model and Unicode tables that src/tables.rs embeds. Run with PYTHONPATH on the Python gateway.

    python3 tests/tables.py > data/tables.json
"""

import json
import sys
import unicodedata

from forgebench_gateway import standalone_discovery as discovery
from forgebench_gateway.gateway_core.deployment_pool import DEPLOYMENT_STRATEGIES
from forgebench_gateway.providers import (
    customer_gateway, direct_chat, json_operations, native, openai_response_contract, responses,
    standalone_batches, stored_history, vertex_chat, vertex_express,
)
from forgebench_gateway.providers.gemini import routes as gemini

POINTS = [chr(i) for i in range(sys.maxunicode + 1)]


def ranges(test):
    out = []
    for i, c in enumerate(POINTS):
        if test(c):
            if out and out[-1][1] == i - 1:
                out[-1][1] = i
            else:
                out.append([i, i])
    return out


def strings(values):
    return sorted(values)


tables = {
    "providers": strings(native.PROVIDERS),
    "customer_providers": strings(customer_gateway.FAMILIES),
    "operations": strings(native.PATHS | gemini.PATHS | {discovery.MODELS_PATH}),
    "strategies": list(DEPLOYMENT_STRATEGIES),
    "direct_models": {k: strings(v) for k, v in sorted(direct_chat.MODELS.items())},
    "endpoint_providers": strings({family for family, _ in json_operations.ENDPOINTS}),
    "vertex_express": strings(vertex_express.MODELS),
    "mantle": strings(responses.MANTLE_MODELS),
    "vertex_global": strings(set(vertex_chat._CLAUDE_LIMITS) | set(vertex_chat._OPENAPI_GLOBAL)),
    "openai_reasoning": strings(direct_chat.OPENAI_REASONING_MODELS),
    "stored": strings(m.removeprefix("openai-") for m in openai_response_contract.SUPPORTED_MODELS),
    "stored_text": strings(stored_history._MODELS),
    "batch_chat": strings(standalone_batches._CHAT),
    "batch_embeddings": strings(standalone_batches._EMBEDDINGS),
    # Python's own character classes. Rust's differ in places, such as U+001C.
    "space": ranges(str.isspace),
    "decimal": ranges(str.isdecimal),
    "unprintable": ranges(lambda c: not c.isprintable()),
    # Characters that urllib refuses in a host because NFKC turns them into a delimiter.
    "nfkc_delimiters": ranges(
        lambda c: ord(c) > 127 and not 0xD800 <= ord(c) <= 0xDFFF
        and any(d in unicodedata.normalize("NFKC", c) for d in "/?#@:")
    ),
}
lines = [f"{json.dumps(k)}: {json.dumps(v, separators=(',', ':'))}" for k, v in tables.items()]
print("{\n" + ",\n".join(lines) + "\n}")
