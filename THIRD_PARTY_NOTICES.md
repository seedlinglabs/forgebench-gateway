# Third-party notices

- [LiteLLM v1.105.1](https://github.com/BerriAI/litellm/tree/v1.105.1)
  by Berri AI. The gateway uses LiteLLM material in its model catalog and
  provider adapters, including cloud Messages, Gemini, text embeddings,
  reranking and Mistral transcription. See the [MIT notice](forgebench_gateway/providers/NOTICE.litellm)
  and the [upstream license](forgebench_gateway/providers/gemini/LICENSE.litellm).
- [Google Generative AI for Python](https://github.com/google-gemini/generative-ai-python/blob/8f77cc6ac99937cd3a81299ecf79608b91b06bbb/google/generativeai/types/content_types.py#L419),
  copyright 2024 Google LLC. The [Gemini tool adapter](forgebench_gateway/providers/gemini/_tools.py)
  contains a modified version of the schema conversion code.
  See the [Apache License 2.0](forgebench_gateway/providers/gemini/LICENSE.google).
- [tiktoken 0.12.0](https://github.com/openai/tiktoken/tree/0.12.0)
  by OpenAI and Shantanu Jain. The [offline tokenizer](forgebench_gateway/gateway_core/offline_tokenizer.py)
  includes the MIT notice for its encoding patterns and vocabulary digests.
