# nabs-model-adapter

Backend-private library that lets the Registry assistant call an optional language model. It has no
deployment or wire format of its own. AI is off by default.

## Interface

- A provider describes one configured model profile: generation, structured proposals and optional
  embeddings with a fixed dimension.
- Every call carries byte and token ceilings, an absolute deadline and a cancellation future.
  Results that exceed them are rejected. Money budgets and aggregate quotas belong to the caller
  (Registry's `Metered` wrapper).
- Disabled, unavailable and timed-out calls tell the caller to use its deterministic path; nothing
  is fabricated. Refusals, budget violations and malformed results are errors. No retries, no
  second provider, never a partial answer.
- A structured proposal is a JSON object naming the caller's operation with an `arguments` object.
  It is untrusted: the caller validates it, and the owning service still checks identity, scope,
  revision and invariants on the separate, confirmed command.
- A fake provider returns fixed synthetic output for tests.

## HTTP provider

The provider talks to `POST /v1/chat/completions` (non-streaming) and `POST /v1/embeddings`:

- `ModelRequest::Chat { system, user }` and plain text generation; `with_json_mode` adds
  `response_format: {"type":"json_object"}`. `ModelRequest::Converse { messages }` sends a whole
  conversation with its tools in the protocol's own fields and a low temperature, never JSON mode. If the endpoint
  refuses that, the same request goes out once more with the tools as text and no temperature; the next request
  starts with the protocol's fields again.
- `into_embedding(dimensions)` returns an embedding provider; the response must be one finite vector
  of that dimension. The adapter stores and searches nothing.
- Plain HTTP only to a literal loopback address. HTTPS needs a pinned IP, DNS name, CA trust anchor
  and bearer token. No DNS lookups, proxies or redirects. Request body ≤ 1 MiB, response ≤ 256 KiB,
  60 s transport ceiling.
- The operator must verify the endpoint's maximum input tokens and that it honors
  `max_completion_tokens`; reported usage above the bounds is rejected.
- Credentials, transport errors and provider error bodies never appear in errors or logs.

## Tests

```sh
cargo test -p nabs-model-adapter --locked
```

Tests use the fake provider and loopback HTTP fixtures only.
