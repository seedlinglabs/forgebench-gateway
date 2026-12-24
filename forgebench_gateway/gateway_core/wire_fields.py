"""Protocol fields accepted by the gateway."""

# Bound emitted calls independently of the number of declared functions.
MAX_TOOLS = 1024

# Keep gateway controls and private routing parameters outside the wire body.
RESPONSES_FIELDS = frozenset({
    "model", "input", "instructions", "max_output_tokens", "temperature", "top_p",
    "stream", "tools", "tool_choice", "parallel_tool_calls", "reasoning", "text",
    "truncation", "store", "include", "previous_response_id", "user",
    "service_tier", "prompt_cache_key", "prompt_cache_retention", "safety_identifier",
    "background", "conversation", "max_tool_calls", "prompt", "stream_options",
    "top_logprobs", "context_management",
    "access_programs", "moderation", "prompt_cache_options",
})
