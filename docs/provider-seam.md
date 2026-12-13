# Provider seam map (clewdr v0.13.8)

Source audit for adding a Grok upstream to the existing `/v1/chat/completions` and `/v1/models` endpoints. The code currently has one OpenAI-compatible chat route, bound to Claude Web; it does not have a provider registry or model-based upstream dispatch. Line references below are to the current worktree.

## 1. Current request flow

1. **Startup and route construction.** `main` builds `RouterBuilder::new().with_default_setup().build()` at `src/main.rs:114-120`. `RouterBuilder::with_default_setup` calls the endpoint builders at `src/router.rs:56-65`. The OpenAI-compatible web router registers `POST /v1/chat/completions -> api_claude_web` and `GET /v1/models -> api_get_models` at `src/router.rs:124-138`. These are the only registrations for those exact paths; the Claude Code variants are separately mounted under `/code/v1/...` at `src/router.rs:142-155`.
2. **Inbound auth.** The OpenAI-compatible route applies `RequireBearerAuth` at `src/router.rs:129-136`. `RequireBearerAuth::from_request_parts` reads the Bearer token and checks `CLEWDR_CONFIG.load().user_auth(&key)` at `src/middleware/auth.rs:60-78`; `ClewdrConfig::user_auth` compares it with the single shared `password` at `src/config/clewdr_config.rs:402-405`. Failure is `ClewdrError::InvalidAuth`, mapped to HTTP 401 by `ClewdrError::into_response` at `src/error.rs:159-215` (the error JSON is Claude-shaped, not a provider-specific OpenAI error).
3. **Request decoding and format selection.** Axum invokes `ClaudeWebPreprocess::from_request` (`src/middleware/claude/request.rs:274-308`), which calls `NormalizeRequest::from_request` (`:232-272`). `NormalizeRequest` infers OpenAI format only from the URI containing `chat/completions` (`:238-251`), deserializes `types::oai::CreateMessageParams`, then converts it to `anthropic_wire::CreateMessageParams` (`src/types/oai.rs:94-154`). It applies optional message sanitation, strips the `-thinking` suffix, and applies Claude `ModelTraits` sanitation (`src/middleware/claude/request.rs:252-270`). It does **not** choose a provider. `ClaudeWebPreprocess` checks the special test-message response, calculates the input-token estimate, and builds `ClaudeWebContext` (`:280-307`). `ClewdrError::TestMessage` is returned from the extractor and becomes its special HTTP-200 test response in `src/error.rs:176-190`.
4. **Provider call.** `api_claude_web` takes concrete `State<Arc<ClaudeWebProvider>>` plus `ClaudeWebPreprocess`, calls `provider.invoke(ClaudeInvocation::messages(...))`, and returns both `Extension<ClaudeContext>` and the response (`src/api/claude_web.rs:28-35`). `ClaudeWebProvider::invoke` initializes `ClaudeWebState`, copies stream/format/usage context, accepts only `ClaudeOperation::Messages`, and calls `state.try_chat(params)` (`src/providers/claude/mod.rs:103-145`). `ClaudeProviders` and its separate concrete `web`/`code` providers are constructed around shared cookie state (`:56-90`, `:218-221`). That `CookiePool` is Claude's credential lifecycle, not a generic provider credential store: it starts from the config in `src/services/cookie_pool.rs:367-378`, dispatches a cookie via `request` (`:407-414`), and receives it back via `return_cookie` (`:416-420`). Grok must use its configured upstream API key, not consume or mutate Claude cookies.
5. **Claude Web upstream call.** `ClaudeWebState::try_chat` retries, obtains a cookie, bootstraps, sends the chat, transforms the response, and returns `TooManyRetries` after configured attempts (`src/claude_web_state/chat.rs:39-77`). `send_chat` builds the conversation, calls `transform_request`, uploads images, and posts to the completion endpoint with `Accept: text/event-stream` (`:97-199`). `ClaudeWebState::transform_request` is in `src/claude_web_state/transform.rs:25-55`; it merges the system/messages into the web prompt format and adds only Clewdr's optional built-in web-search tool.
6. **Upstream response and SSE.** `ClaudeWebState::transform_response` selects streamed or buffered handling (`src/types/claude_web/response.rs:68-76`). The streamed path decodes bytes with `eventsource_stream::Eventsource`, accumulates `completion` text for usage, and yields each original SSE payload via `axum::response::sse::Event` / `Sse` (`:80-177`). The buffered path uses `merge_sse` (`:35-50`, `:185-222`) and returns an Anthropic `CreateMessageResponse`.
7. **Response middleware and client response.** `api_claude_web` attaches the context extension; the `/v1/chat/completions` route has `check_overloaded`, `apply_stop_sequences`, and `to_oai` response middleware (`src/router.rs:124-138`). `check_overloaded` checks stream content type and removes Claude context for non-SSE responses (`src/middleware/claude/response.rs:137-153`); `apply_stop_sequences` only operates on responses with `ClaudeContext` and Claude stream events (`src/middleware/claude/stop_sequences.rs:124-140`). `to_oai` passes through responses without `ClaudeContext`, Claude-format responses, and non-streaming/error cases it cannot parse; for OpenAI format it transforms JSON via `transforms_json` or parses SSE and calls `transform_stream` (`src/middleware/claude/response.rs:15-71`). The transformations are in `src/middleware/claude/claude2oai.rs:52-96` and `:98-143`.
8. **Separate Claude Code path.** `/code/v1/chat/completions` goes to `api_claude_code` and `ClaudeCodeProvider`, not the `/v1` web provider (`src/router.rs:142-155`, `src/api/claude_code.rs:19-27`, `src/providers/claude/mod.rs:159-215`). The model family classifier in `src/claude_code_state/chat.rs:504-513` only buckets usage; it is not provider selection.

### Current model routing facts

- There is **no model-to-provider resolver** and no model/route field in `ClewdrConfig` (`src/config/clewdr_config.rs:152-235`). Every request to `/v1/chat/completions` reaches `ClaudeWebProvider`, whatever its `model` string. `ModelTraits::of` is Claude request-parameter sanitation; unknown names are intentionally forwarded untouched (`src/types/model.rs:94-104`, `:159-169`).
- `/v1/models` is static Claude enumeration: `api_get_models` serializes `types::model::advertised_models()` with `owned_by: "clewdr"` (`src/api/misc.rs:248-265`). The active Claude IDs and `-thinking` variants live in `src/types/model.rs:299-321`.
- Consequently, adding another `.route("/v1/chat/completions", ...)` is not a valid registration strategy. One route must inspect `model` and dispatch internally (or via middleware) to Grok or the existing Claude handler.

## 2. Existing provider trait / seam

`src/providers/mod.rs:7-13` defines the complete trait:

```rust
#[async_trait]
pub trait LLMProvider: Send + Sync {
    type Request: Send;
    type Output: Send;

    async fn invoke(&self, request: Self::Request) -> Result<Self::Output, ClewdrError>;
}
```

Claude's concrete request/output are `ClaudeInvocation` and `ClaudeProviderResponse` (`src/providers/claude/mod.rs:18-54`). `ClaudeInvocation` crosses the seam with `anthropic_wire::CreateMessageParams`, Claude-only `ClaudeContext`, and `ClaudeOperation`; output crosses as `ClaudeContext` plus Axum `Response`. Both `ClaudeWebProvider` and `ClaudeCodeProvider` implement those associated types (`:103-108`, `:159-164`). The Axum handlers name those concrete providers and concrete preprocessors (`src/api/claude_web.rs:28-35`, `src/api/claude_code.rs:19-27`).

The trait is **generic syntactically, Claude-specific in practice**: it has no common chat request, model metadata, stream event, or normalized response type; each implementation chooses unrelated associated types, while the current endpoint and response middleware require Claude types/context. A Grok implementation can implement the trait with its own request/output, but that alone does not make the current handler dispatchable. Keep Claude provider and Claude middleware untouched; put dispatch and Grok's OpenAI wire handling beside them.

## 3. Grok integration design for the same endpoints

### Request dispatch

Use one `POST /v1/chat/completions` registration. Add a small dispatcher middleware around the existing `api_claude_web` handler: buffer the bounded request body, read only its `model`, and call Grok for exact IDs in `providers::grok::models::SUPPORTED_MODELS`; rebuild the original request body and call `next.run(req)` for all other names. This preserves current Claude preprocessing and the current behavior of forwarding unknown names to Claude. Keep the existing `RequireBearerAuth` outside/earlier than the dispatcher so the body is not inspected for unauthenticated callers. A recognized Grok model with no configured upstream key should fail closed with 503, not silently fall through to Claude. Do not select by a loose substring if an exact model registry is available.

The dispatcher must parse Grok's body into a **neutral OpenAI-compatible request type**, not `types::oai::CreateMessageParams`: `types/oai.rs` maps messages/tools into Anthropic types and drops `frequency_penalty` and `logit_bias` during its conversion (`src/types/oai.rs:94-154`). Add `src/types/openai.rs` for that neutral request/response contract and leave `types/oai.rs` unchanged for Claude.

### Models endpoint

Have `api_get_models` aggregate Claude's `advertised_models()` with Grok's `SUPPORTED_MODELS`/descriptors, de-duplicate IDs, set an accurate `owned_by` per provider, and only advertise Grok when the Grok provider is configured/available. Keep the OpenAI list envelope (`object: "list"`, `data`) that `api_get_models` currently emits (`src/api/misc.rs:250-264`). The same Grok model registry must drive dispatch and `/v1/models`; there is no existing config-driven model routing/list.

### Configuration and keys

Minimal new settings in `ClewdrConfig`:

| key | Rust type | serde/default | purpose |
|---|---|---|---|
| `grok_api_key` | `Option<String>` | `#[serde(default)]`; `None` in `impl Default` | xAI upstream credential; never log or forward the gateway Bearer token upstream |
| `grok_base_url` | `Option<Url>` | `#[serde(default)]`; `None` in `impl Default` | optional OpenAI-compatible upstream override; client falls back to the provider's xAI base URL |

There is no need for a `grok_enabled` duplicate: key presence is the readiness gate. Keep supported model IDs in `grok/models.rs` unless runtime model aliases are explicitly needed. Add the fields in `src/config/clewdr_config.rs` beside other API/upstream settings (`:190-235`) and initialize them in `Default` (`:237-272`). The generic loader already derives its TOML/environment type template from serialized `ClewdrConfig::default()` and reads `CLEWDR_`/`CLOVER_` keys (`src/config/clewdr_config.rs:426-447`, `src/config/loader.rs:15-21`, `:64-96`); no loader edit is otherwise required.

Inbound auth remains the existing shared gateway Bearer password (`RequireBearerAuth`); it is not an xAI key and is not provider-specific today. Grok must attach `grok_api_key` to its upstream request and must reject missing configuration. If separate *client-side* credentials per provider are a requirement, add a separate Grok ingress extractor/config key; do not conflate that with the upstream API key or use model routing as access control.

The admin config POST is a replacement, not a merge: `ClewdrConfig::from(ConfigApi)` fills omitted values from `Default` (`src/config/clewdr_config.rs:369-398`) and `api_post_config` stores that replacement (`src/api/config.rs:36-53`). If Grok secrets/URL are not exposed in `ConfigApi`, preserve the current `grok_api_key` and `grok_base_url` during that replacement in `src/api/config.rs`; otherwise saving unrelated settings silently clears them. Do not add `grok_api_key` to the returned `ConfigApi` without explicit redaction/write-only semantics: the current conversion copies `password` and `admin_password` into `ConfigApi` (`src/config/clewdr_config.rs:337-365`), despite the `api_get_config` comment saying secrets are elided (`src/api/config.rs:14-25`).

### Errors

`LLMProvider::invoke` currently returns `ClewdrError`. Its `IntoResponse` maps `InvalidAuth` to 401, `BadRequest` to 400, `TooManyRetries` to 504, `PathNotFound` to 404, and most other failures to 500; `ClaudeHttpError` preserves upstream status but always emits `ClaudeError` (`src/error.rs:159-215`). Do not reuse `ClaudeHttpError` for Grok. Add Grok-specific upstream/configuration error mapping (or a provider-neutral OpenAI upstream variant): upstream status + OpenAI-compatible `{"error":{...}}`, missing key -> 503, malformed client request -> 400, gateway auth failure -> 401. `ApiError` already has a 503 constructor but is currently the admin API error type (`src/api/error.rs:7-51`); it does not by itself change the `LLMProvider` error signature.

## 4. SSE contract and streaming details

- Dependencies: `eventsource-stream = "0.2"`, `async-stream = "0.3"`, `futures = "0.3"`, and Axum SSE are declared in `Cargo.toml:27-45`, `:70-76`. `Eventsource` parses byte streams into `eventsource_stream::Event`; `axum::response::Sse` emits `axum::response::sse::Event`.
- Claude's normalized event enum is **`anthropic_wire::StreamEvent`** (`anthropic-wire/src/lib.rs:1184-1212`): `MessageStart`, `ContentBlockStart`, `ContentBlockDelta`, `ContentBlockStop`, `MessageDelta`, `MessageStop`, `Ping`, and `Error`. Its delta enum **`ContentBlockDelta`** includes `TextDelta`, `InputJsonDelta`, `ThinkingDelta`, `SignatureDelta`, citation/compaction deltas, and `Unknown` (`anthropic-wire/src/lib.rs:1227-1255`). `MessageDeltaContent` carries `stop_reason`/`stop_sequence` (`:1257-1261`).
- Claude Web assembles its Axum SSE response in `src/types/claude_web/response.rs:80-177`: `.bytes_stream().eventsource()`, an `async_stream::try_stream!`, then `Sse::new(stream).keep_alive(...)`. It forwards upstream event data unchanged while accumulating the web `completion` field (`:100-116`). Claude Code assembles its SSE response in `src/claude_code_state/chat.rs:370-423`; it parses `anthropic_wire::StreamEvent` only to accumulate usage, then forwards each event unchanged into `Sse::new` (`:386-422`).
- Stop-sequence filtering re-parses Claude `StreamEvent` in `src/middleware/claude/stop_sequences.rs:59-122`; usage enrichment re-parses `MessageStart`/`MessageDelta` in `src/middleware/claude/response.rs:81-135` (the native Claude route wires `add_usage_info` at `src/router.rs:68-80`). OpenAI conversion is `to_oai` at `src/middleware/claude/response.rs:53-71`.
- The current OpenAI stream output types are private **`StreamEventData`**, **`StreamEventDelta`**, and public **`EventContent`** in `src/middleware/claude/claude2oai.rs:7-43`; `build_event` serializes them to an Axum SSE `Event` at `:45-56`. `transform_stream` only recognizes Claude `ContentBlockDelta::TextDelta` and `ThinkingDelta` (`:73-96`). It does not emit a full `chat.completion.chunk` envelope (no id/model/index/finish reason in these structs).
- For Grok, the clean path is to return an OpenAI-shaped response/SSE directly from `grok/stream.rs`, with no `ClaudeContext` response extension. The existing `check_overloaded`, `apply_stop_sequences`, and `to_oai` explicitly pass through responses without that extension (`src/middleware/claude/response.rs:53-60`, `:137-153`; `src/middleware/claude/stop_sequences.rs:124-130`). Define Grok-side `ChatCompletionResponse` and `ChatCompletionChunk` DTOs in `src/types/openai.rs`; stream normal OpenAI `choices[].delta` chunks, include `tool_calls` deltas where applicable, terminate with `data: [DONE]`, and preserve upstream errors/usage as intended. A provider choosing instead to feed the Claude transforms would have to emit the exact Anthropic `StreamEvent` sequence above; that is unnecessary and more coupled.

## 5. Existing Claude tool-call bridge (and gaps)

**Request side.** `types::oai::CreateMessageParams` declares `tools: Option<Vec<anthropic_wire::Tool>>` and `tool_choice: Option<anthropic_wire::ToolChoice>` (`src/types/oai.rs:194-200`), and its `From` conversion copies them directly (`:132-133`). Anthropic `Tool` supports custom/known/raw schemas (`anthropic-wire/src/lib.rs:748-794`); `ToolChoice` is Anthropic `Auto`/`Any`/`Tool`/`None` (`:901-927`). The custom deserializer accepts those Anthropic object tags and string choices `auto`, `any`/`required`, `none` (`:977-1005`), not the modern OpenAI `{type:"function", function:{...}}` choice object. Anthropic `Message` has only `system`, `user`, and `assistant` roles (`:443-461`); it does not model OpenAI `tool_calls` or the `tool` role.

For **the `/v1/chat/completions` route specifically**, the selected provider is Claude Web. Its `transform_request` never reads `value.tools` or `tool_choice`; it sets `WebRequestBody.tools` to the optional built-in `web_search` tool only (`src/claude_web_state/transform.rs:25-55`). `merge_messages` keeps text/images and drops other content blocks, including `ToolUse`/`ToolResult` (`:179-230`). So function tools are not currently bridged to Claude Web.

The Claude Code route posts the Anthropic `CreateMessageParams` to `/v1/messages` via `cch::serialize` (`src/claude_code_state/chat.rs:145-170`); the wire model includes `ContentBlock::ToolUse { id, name, input }` and `ToolResult { tool_use_id, content, ... }` (`anthropic-wire/src/lib.rs:525-545`). That is a native Anthropic path, not an OpenAI tool-call converter.

**Response side.** Non-stream `transforms_json` concatenates only `ContentBlock::Text`, and maps `StopReason::ToolUse` to `finish_reason: "tool_calls"` without serializing any tool-call payload (`src/middleware/claude/claude2oai.rs:98-143`). Streaming conversion handles only text/reasoning; `InputJsonDelta` and tool-use block events fall through and are dropped (`:73-96`). There is no current code that emits OpenAI `tool_calls` deltas. Grok should implement request tool mapping and response tool-call chunks itself in `grok/tools.rs` / `grok/stream.rs`; do not use Claude's incomplete output path as its bridge.

## 6. Add-provider checklist

### New files

- `src/providers/grok/mod.rs` — `GrokProvider`; implement `LLMProvider` with Grok/OpenAI request and output associated types; read config, validate readiness, and delegate to client/stream.
- `src/providers/grok/client.rs` — build the xAI-compatible URL, send JSON using `wreq`, set the configured upstream Bearer key, preserve status/headers, and produce typed Grok errors. Never copy inbound gateway authorization upstream.
- `src/providers/grok/stream.rs` — adapt upstream SSE/non-stream response to stable OpenAI wire output; ensure disconnect/error propagation, usage, finish reasons, `[DONE]`, and tool-call deltas.
- `src/providers/grok/tools.rs` — translate OpenAI `tools`/`tool_choice` to the upstream shape if necessary; preserve tool-call IDs, index/name, and incremental JSON arguments on output.
- `src/providers/grok/models.rs` — one source of truth for supported Grok model IDs, `supports_model`, and `/v1/models` descriptors. Populate with verified xAI IDs; do not copy the Claude list.
- `src/types/openai.rs` — provider-neutral OpenAI chat request/message/tool and completion/chunk/error DTOs. Include assistant `tool_calls` and `tool` role; do not alias Anthropic `Message`/`Tool`.
- `src/middleware/provider_dispatch.rs` — bounded body probe + exact model resolver; on Grok, parse the neutral request and call Grok; otherwise reconstruct the original request and pass it to the existing Claude handler. This is the compatibility layer that lets Claude implementation files remain unchanged.

### Eight required existing-file edits

1. `src/providers/mod.rs` — `pub mod grok;` (and, if desired, put the small provider-kind resolver here; keep associated types in the provider modules).
2. `src/types/mod.rs` — `pub mod openai;` so the generic request/response contract is reachable.
3. `src/middleware/mod.rs` — declare/export `provider_dispatch` for the router layer.
4. `src/router.rs` — construct/store `GrokProvider`; wrap the existing single `POST /v1/chat/completions` handler with the dispatcher, keeping `RequireBearerAuth` outermost and keeping exactly one route for that path. Leave `/v1/models` on the same route but point it at the aggregate handler.
5. `src/api/misc.rs` — change `api_get_models` to aggregate Claude and Grok descriptors and filter unavailable Grok configuration; retain the list response shape.
6. `src/config/clewdr_config.rs` — add `grok_api_key` and `grok_base_url`, `#[serde(default)]`, matching `Default` values, and appropriate accessors if needed.
7. `src/api/config.rs` — preserve those hidden Grok settings when replacing config from `ConfigApi`; do not expose the upstream key in GET/POST config JSON by accident. `src/clewdr-types/src/config.rs` need not change if these settings remain TOML/environment-only.
8. `src/error.rs` — map missing Grok credentials and upstream errors to 503 / OpenAI-compatible status bodies instead of `ClaudeHttpError` or generic 500.

No edit is needed in `src/config/loader.rs`: its type template and environment parsing are generic. No edit is needed in `src/api/mod.rs` if dispatch is implemented as middleware rather than a second public route. No changes are needed under `src/providers/claude/`, `src/middleware/claude/`, `src/types/oai.rs`, or `src/types/model.rs` for the dispatch design above.

### Claude-path risk list

- Registering a duplicate `/v1/chat/completions` route can shadow/conflict with the current Claude route; route once, dispatch by model.
- Parsing/consuming the request body and not rebuilding it breaks Claude's extractor; enforce Axum's existing 32 MiB body limit (`src/router.rs:206-210`) and restore the exact body for `next.run`.
- Placing the dispatcher outside/before `RequireBearerAuth` can expose model probing or bypass auth; keep shared bearer auth in front of both providers.
- Feeding Grok responses through Claude `ClaudeContext` or converting them to `anthropic_wire::StreamEvent` needlessly invokes Claude-specific stop/usage/OpenAI transforms. Return already-OpenAI responses without that extension.
- Routing all unknown names to Grok would change the current forward-unknown-to-Claude behavior; dispatch only exact Grok IDs and preserve Claude fallback unless deliberately changing compatibility.
- Reusing `types::oai::CreateMessageParams` loses OAI fields and enforces Anthropic schemas; use a neutral DTO for Grok.
- Listing models from a different source than the dispatch table creates IDs that are advertised but unroutable (or routable but hidden).
- Adding a secret only to `ClewdrConfig` but not preserving it in `api_post_config` silently resets it on any admin config save.
- Returning `ClaudeHttpError` for Grok exposes Claude's error envelope; generic `Whatever` instead becomes 500. Add explicit provider-aware mapping.
- The Claude Web stream forwards upstream event payloads unchanged (`types/claude_web/response.rs:100-116`), whereas the OAI stream transformer expects `anthropic_wire::StreamEvent` (`middleware/claude/claude2oai.rs:73-83`). Confirm this existing Claude Web/OpenAI streaming interaction with a regression test before refactoring the shared response chain.

## 7. Test conventions

- Most unit tests are inline `#[cfg(test)] mod tests` at the bottom of the module, using local helper constructors and direct assertions. Examples: model sanitizer tests (`src/types/model.rs:332-543`), config source tests (`src/config/clewdr_config.rs:632-786`), and request-preprocess tests (`src/middleware/claude/request.rs:417-490`). Test names are descriptive `snake_case` behavior statements; source unit tests generally omit a `test_` prefix.
- There are also root integration tests in `tests/`, currently `color_escape_test.rs` and `image_conversion_test.rs`. They wrap tests in a local `mod tests`, import the library as `clover`, and use direct serialized JSON/string fixtures (`tests/color_escape_test.rs:14-85`, `tests/image_conversion_test.rs:13-417`). Integration names currently use the `test_...` prefix.
- No Rust `tests/fixtures` directory or `include_str!`/`include_bytes!` fixture loader was found; fixture payloads are inline JSON, strings, or constructors. For Grok, add inline fixtures for model routing, request/tool JSON conversion, non-stream responses, SSE deltas/tool calls, `[DONE]`, error status mapping, missing-key behavior, and `/v1/models` agreement. Keep pure translation tests inline; use a local mock HTTP server only for client/header/status integration tests.

## Most painful seams

1. `LLMProvider`'s associated request/output types do not define a common endpoint contract, and `api_claude_web` is concretely typed to `ClaudeWebProvider`/`ClaudeWebPreprocess` (`src/providers/mod.rs:7-13`, `src/api/claude_web.rs:28-35`). A registry alone cannot dispatch the current handler.
2. The OAI converter is Anthropic-shaped, while response middleware requires `ClaudeContext`; a second provider needs a separate neutral request/response path to avoid touching Claude conversion (`src/types/oai.rs:1-5`, `src/middleware/claude/response.rs:53-70`).
3. Tool-call compatibility is incomplete: Claude Web drops tools, and Claude-to-OAI response conversion never emits tool-call payloads/deltas (citations above).
4. `/api/config` replaces rather than merges settings, so hidden provider config would be lost unless explicitly preserved (`src/api/config.rs:36-53`, `src/config/clewdr_config.rs:369-398`).
