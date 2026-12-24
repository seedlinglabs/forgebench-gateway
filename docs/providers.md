# Choose a provider

Set `FORGEBENCH_GATEWAY_MODELS` to a JSON object. Each key is the name clients
use. Each value pairs a provider prefix with the model ID or deployment name
that the provider expects. Set credentials only on the gateway.

```sh
export FORGEBENCH_GATEWAY_MODELS='{"chat":"openai/gpt-4o-mini","embed":"openai/text-embedding-3-small"}'
forgebench-gateway --check
```

Both aliases use `OPENAI_API_KEY`. Set a separate `FORGEBENCH_GATEWAY_TOKEN`
for clients when using a shared token. The check validates local configuration.
Some adapters validate model IDs only when handling a request. Exercise each
configured operation before rollout to confirm model support and permissions.

## Direct routes

The last column lists operations available across the provider's models.
A single model may support only some of them. Chat means
`/v1/chat/completions`. Messages means `/v1/messages`. The gateway also
[translates some Messages calls to Chat](guide.md#use-the-anthropic-messages-client-with-an-openai-model).

| Prefix | Credential | Other required settings | Operations |
| --- | --- | --- | --- |
| `anthropic` | `ANTHROPIC_API_KEY` | — | Chat, Messages, Messages token count |
| `anthropic_compatible` | `ANTHROPIC_COMPATIBLE_API_KEY` | `ANTHROPIC_COMPATIBLE_HOST` | Messages |
| `azure` | `AZURE_API_KEY` | `AZURE_OPENAI_RESOURCE` | Chat, Embeddings, Responses |
| `azureai` | `AZUREAI_API_KEY` | `AZURE_AI_RESOURCE` | Chat with plain text |
| `bedrock` | `BEDROCK_API_KEY` | `BEDROCK_REGION` | Chat with text and function tools |
| `bedrock_mantle` | `BEDROCK_MANTLE_API_KEY` | `BEDROCK_MANTLE_REGION` | Responses |
| `cohere` | `COHERE_API_KEY` | — | Chat with plain text, Embeddings, Rerank |
| `deepgram` | `DEEPGRAM_API_KEY` | — | Transcription |
| `deepinfra` | `DEEPINFRA_API_KEY` | — | Embeddings |
| `deepseek` | `DEEPSEEK_API_KEY` | — | Chat |
| `elevenlabs` | `ELEVENLABS_API_KEY` | — | Speech |
| `fireworks_ai` | `FIREWORKS_AI_API_KEY` | — | Embeddings, Rerank |
| `gemini` | `GEMINI_API_KEY` | — | Chat, Embeddings, Stateless text Interactions on Gemini Omni |
| `groq` | `GROQ_API_KEY` | — | Transcription, Chat |
| `jina_ai` | `JINA_AI_API_KEY` | — | Embeddings, Rerank |
| `minimax` | `MINIMAX_API_KEY` | — | Chat |
| `mistral` | `MISTRAL_API_KEY` | — | Transcription, Chat, Embeddings, Moderation, OCR |
| `moonshot` | `MOONSHOT_API_KEY` | — | Chat |
| `nvidia` | `NVIDIA_API_KEY` | — | Chat |
| `openai` | `OPENAI_API_KEY` | — | Speech, Transcription, Audio translation, Chat, Embeddings, Image edits, Image generation, Moderation, Responses, Responses compaction, Responses input token count |
| `openai_compatible` | `OPENAI_COMPATIBLE_API_KEY` | `OPENAI_COMPATIBLE_HOST` | Chat |
| `openai_compatible_embeddings` | `OPENAI_COMPATIBLE_API_KEY` | `OPENAI_COMPATIBLE_HOST` | Embeddings |
| `openai_compatible_responses` | `OPENAI_COMPATIBLE_API_KEY` | `OPENAI_COMPATIBLE_HOST` | Responses |
| `openrouter` | `OPENROUTER_API_KEY` | — | Chat, Embeddings, Responses |
| `sarvam` | `SARVAM_API_KEY` | — | Chat |
| `together_ai` | `TOGETHER_AI_API_KEY` | — | Chat, Embeddings |
| `vertex` | `VERTEX_ACCESS_TOKEN` | `VERTEX_PROJECT`, `VERTEX_LOCATION` | Chat, Embeddings |
| `vertex_express` | `VERTEX_EXPRESS_API_KEY` | — | Chat |
| `voyage` | `VOYAGE_API_KEY` | — | Embeddings, Rerank |
| `vultr` | `VULTR_API_KEY` | — | Chat |
| `xai` | `XAI_API_KEY` | — | Chat, Responses |
| `zai` | `ZAI_API_KEY` | — | Chat |

Check [usage settlement](guide.md#managed-storage-and-shared-policy-state)
when enabling budgets. A supported operation can still lack a price or a
way to verify final usage. For example, Interactions rejects budgeted
requests, and streamed Responses on OpenRouter, xAI and Bedrock Mantle
leave the hold pending.

## Provider settings

- For an Azure alias such as `{"chat":"azure/production"}`, use the deployment
  name and set `AZURE_OPENAI_RESOURCE` to the resource name.
  [Azure replica lists](guide.md#balance-traffic-between-equivalent-replicas)
  use a separate key for each resource.
- Azure Responses requires a single deployment, a [priced budget policy](budgets.md)
  and `FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION` set to `v1`, `preview` or
  `latest`. Replica lists and deployment pools support other operations.
- For Azure OpenAI, `openai_compatible` and the [direct Chat families](../forgebench_gateway/providers/direct_chat.py)
  in `MODELS`, send text as a string. Content arrays, including images, return
  HTTP 400. Cohere Chat also excludes function tools and `response_format`.
  Z.ai drops `response_format`, so clients must validate structured output.
- Azure AI Foundry Chat accepts plain text. Tools, tool history, content arrays
  and structured output formats are unsupported. Bedrock Chat supports function
  tools but excludes images and `response_format`.
- For a compatible endpoint, set the host to a trusted DNS name without a
  scheme, port or path. Use [dedicated credentials](guide.md#connect-your-own-gateway).
- For streaming Bedrock Chat, install the [bedrock extra](guide.md#optional-dependencies).
- Replace `VERTEX_ACCESS_TOKEN` and restart the gateway before the token
  expires. Use a region for `VERTEX_LOCATION` unless the selected Chat model
  supports `global`. The [Vertex adapter](../forgebench_gateway/providers/vertex_chat.py)
  lists partner models and their tool and streaming restrictions.

## Check a model ID

Use `forgebench-gateway --check` before rollout. The following lists define
the model IDs accepted by adapters in this checkout. The links point to the
source so they stay in sync with adapter changes.

- [Direct Chat models](../forgebench_gateway/providers/direct_chat.py) lists IDs
  under `MODELS` for DeepSeek, Groq, MiniMax, Mistral, Moonshot, NVIDIA, Sarvam,
  Together AI, xAI and Z.ai. Some families support additional IDs for other
  operations, such as Groq transcription.
- [Vertex Express](../forgebench_gateway/providers/vertex_express.py) uses
  `MODELS`. [Bedrock Mantle](../forgebench_gateway/providers/responses.py)
  uses `MANTLE_MODELS`.
- The [model catalog](../forgebench_gateway/routing/provider_catalog.json)
  records API modes for Anthropic, Gemini and OpenAI. A model also needs a
  compatible adapter, a configured alias and client permissions.

These are gateway capabilities. Confirm availability, quota and permissions
with the provider for your specific deployment.
