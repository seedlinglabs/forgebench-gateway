"""ForgeBench with a remote synthetic provider, for the AWS test only."""
import json, os
from dataclasses import replace
CLAUDE = "claude-sonnet-4-5-20250929"
def gateway():
    from forgebench_gateway.providers import anthropic_messages, openai_chat
    from forgebench_gateway.embedding import from_environment
    base = os.environ["MOCK_URL"]
    os.environ.update(FORGEBENCH_GATEWAY_MODELS=json.dumps({"gpt-4o-mini": "openai/gpt-4o-mini", CLAUDE: "anthropic/" + CLAUDE}),
        OPENAI_API_KEY="synthetic-provider", ANTHROPIC_API_KEY="synthetic-provider", FORGEBENCH_GATEWAY_HTTP_TRANSPORT="aiohttp",
        FORGEBENCH_GATEWAY_JSON_DECODER=os.environ.get("BENCH_DECODER", "msgspec"), FORGEBENCH_GATEWAY_MAX_ATTEMPTS="1")
    openai_chat.FAMILIES["openai"] = replace(openai_chat.FAMILIES["openai"], api_base=base + "/v1")
    anthropic_messages.API_BASE = base
    assert hasattr(anthropic_messages.MESSAGES, "base_url")
    anthropic_messages.MESSAGES.base_url = base
    app = from_environment()
    if os.environ.get("BENCH_FREEZE"):
        import gc
        gc.collect(); gc.freeze()
    return app
