# The request and what comes back

Facts of December 2026. They age fast: look at the maker's page (below) before you rely on one.

## Why did it end?

| | OpenAI Responses | OpenAI Chat Completions | Anthropic Messages | Gemini Interactions | Gemini generateContent (older) |
|---|---|---|---|---|---|
| finished | `status: completed` | `finish_reason: stop` | `stop_reason: end_turn`, `stop_sequence` | `status: completed` | `finishReason: STOP` |
| wants a tool | item `function_call` | `tool_calls` | `tool_use` | `requires_action` | part `functionCall` |
| cut | `status: incomplete`, reason `max_output_tokens` | `length` | `max_tokens`, `model_context_window_exceeded` | `incomplete` | `MAX_TOKENS` |
| refused | part `refusal`, also with `completed`; reason `content_filter` | `message.refusal`, `content_filter` | `refusal` | HTTP 400, code `safety`, `blocklist` and others | `promptFeedback.blockReason`, `SAFETY`, `RECITATION` and others |

- Write the branch for "finished" and "wants a tool". Everything else, also a word you do not know, is a failure with its
  own message. More output helps for "cut", never for "refused". Anthropic's `pause_turn` goes on when you send the answer
  back.
- Models that think can use up the whole limit before the first visible word. OpenAI advises to start with 25,000 tokens
  for both, then to lower it by what you measure.
- An answer consists of parts. Collect all text parts; do not read only the first one, it may be a thought or a tool call.

## The next turn of a chat or tool loop

- Store and send back every part as it came, in order, also thinking parts whose text is empty: their signature holds the
  content. At OpenAI that means the reasoning items beside the function calls. Or let the maker keep the chat
  (`previous_response_id`, `previous_interaction_id`).
- Anthropic's newest models compare all that stood before a thinking part. If the system prompt, the tools or an older
  turn changed, the request can fail with 400 ("bound to a different conversation"). So a new date, mode or file goes
  into the newest message. If your own code cuts old turns, take the thinking parts out of the turns you keep.
- Cut in large steps: each cut also loses the cache.
- OpenAI Responses and Gemini Interactions store each request at the maker for weeks unless you send `store: false`.
  Decide this for personal data and report it.

## Count and price

- The fields differ. Anthropic's `input_tokens` leaves out what came from or went into the cache: the whole input is
  `input_tokens + cache_read_input_tokens + cache_creation_input_tokens`. At OpenAI and Gemini the cached part is
  included. Gemini reports thinking apart from the output and bills it as output: add it.
- A stream of OpenAI Chat Completions brings no usage unless you send `stream_options: {"include_usage": true}`.
- Do not carry a token count from one model to another. The same text has about 30 percent more tokens in
  Anthropic's newer models. Four characters a token is wrong for code, tables and many languages.
- Prices sit in one table with date and source. An unknown model has the cost "unknown", not 0.

## A schema that holds

- OpenAI strict mode wants every field in `required` and `additionalProperties: false`; an optional field is one that
  may be `null`.
- Dropped without an error: `minLength` and `maxLength` at Anthropic and Gemini, at Gemini also `uniqueItems` and
  `minProperties`. Anthropic answers 400 to `minimum` and `maximum`. Check all of these in your code.
- "Too complex" (400): flatten, make fields required and nullable, shorten long value lists.
- Put the evidence (quote, reason) before the verdict. OpenAI and Anthropic write the required fields of a JSON answer in
  the order of the schema, so the verdict can rest on the evidence.
- An address that is "compatible" with another maker's API may ignore fields it does not know. Prove that the schema holds:
  allow only `{"answer": "zebra"}` and ask for the capital of France. If you read Paris, it does not.

## Limits and repeats

- Limits count requests and tokens per minute for the organization or project, not for the key: all workers share one
  pace. A sudden rise brings a 429 below the limit too, so raise a big job in steps. At OpenAI a needlessly high output
  limit can also bring one.
- Do not repeat, tell the operator: OpenAI codes `credit_balance_exhausted`, `…_spend_limit_exceeded` and
  `…_usage_limit_exceeded`, or the type `insufficient_quota`; Anthropic `enforced_spend_limit_reached`; any answer with
  `x-should-retry: false`.
- Repeat after the time in `retry-after`, else with growing waits: other 429, 408, 5xx.
- The Python and TypeScript clients of OpenAI and Anthropic repeat twice by themselves and wait 10 minutes for each try,
  so one call can hold for half an hour. Set both. If your queue repeats, switch the client's repeats off.
- An answer that does not fit the schema is no network fault: it has its own small count, or two layers multiply.

## Streaming

- The end: `response.completed`, `.incomplete` or `.failed` (OpenAI Responses), `[DONE]` after a chunk with
  `finish_reason` (Chat Completions), `message_stop` (Anthropic), `interaction.completed` (Gemini Interactions; read its
  `status`). An error or a refusal can arrive inside a stream with status 200, after text was shown.
- A network chunk is neither an event nor a whole character. Leave it to the maker's client, or split at the empty line
  and decode with a decoder that keeps state (`TextDecoder` with `stream: true`).
- Do not repeat by yourself once text was shown. Never run a tool call whose arguments did not arrive whole.
- Behind nginx send `X-Accel-Buffering: no`, or all comes at once at the end. See it with `curl -N`.
- The reader leaves: cancel the request to the maker too. Set a limit for the silence between two events.
- Stream long answers in jobs too: a silent connection gets cut, and Anthropic's TypeScript client refuses more than
  21,333 output tokens without a stream.

## Caches

| | shortest beginning | kept for | writing costs |
|---|---|---|---|
| OpenAI (GPT-5.6 and later) | 1,024 tokens | 30 minutes, or 12 hours | 1.25 times input, or 2.5 times |
| Anthropic, needs `cache_control` | 512 to 4,096, by model | 5 minutes, or 1 hour | 1.25 times, or 2 times |
| Gemini 4 | 4,096 tokens | not promised, from 12 January 2027 5 minutes | nothing, from then on 1.25 times |

- Below the shortest beginning nothing is cached and nobody says so. With a price on writing, a prompt that does not
  come again in time gets dearer: switch writing off there (OpenAI: `prompt_cache_options.mode: "explicit"`, no mark).
- It breaks by a date, name or id near the top, keys or tools in changing order, a changed schema or old turn.
- Many at once with the same beginning: send one, wait for its first token, then the others.

## Work that can wait

The batch services of all three makers cost half and take up to 24 hours. Answers come in any order: match them by the
id you gave. Single ones fail or expire: read the error of each line.

## Servers of your own

- Ollama may load a model with 4k tokens of context, by graphics memory, whatever the model could do. `ollama ps` shows
  it under CONTEXT; the OpenAI-style address cannot set it, `OLLAMA_CONTEXT_LENGTH` does. `/api/chat` drops the oldest
  messages without a word: send `"truncate": false`, and compare `prompt_eval_count` with your own count. An answer that
  was cut has `done_reason: length`.
- vLLM removed `guided_json` in 0.12; the field is now `structured_outputs`.

## Sources

developers.openai.com/api/docs/guides (error-codes, rate-limits, reasoning, prompt-caching, your-data);
platform.claude.com/docs/en (handling-stop-reasons, errors, prompt-caching, preserved-thinking/prefix-checks);
aistudio.google.com/docs (interactions-overview, thinking, safety-settings, structured-output, caching);
docs.ollama.com (context-length); docs.vllm.ai (structured outputs)
