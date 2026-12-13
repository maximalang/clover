# Grok web wire, as implemented by `chenyme/grok2api` v3.2.0 (MIT)

Reference read on 2026-12-14 from the tree at
`Desktop/all/tools/web2api/.ref-grok2api-v320`. This file records the contract
the Rust leaf has to reproduce; it is not a copy of their code.

## Transport: a WebSocket, not the old HTTP endpoint

Clewdr-era knowledge said "POST `/rest/app-chat/conversations/new`, SSE back".
That still exists for image generation (`image.go`), but **chat in v3.2.0 goes
over the mgw WebSocket**:

```
wss://grok.com/ws/mgw/?uid=<account user id, a UUID>
```

Handshake headers (`gatewayHeaders`):

| header | value |
| --- | --- |
| `Origin` | `https://grok.com` |
| `User-Agent` | the account's browser UA (pinned with the fingerprint) |
| `Accept-Language` | `zh-CN,zh;q=0.9,en;q=0.8` in the reference; any consistent value works but must not drift |
| `Cache-Control`, `Pragma` | `no-cache` |
| `Cookie` | `sso=…; sso-rw=…[; cf_clearance=…]` **plus** `x-userid=<uid>` |

`uid` is required twice — path query and cookie. It is the account's own id,
not a session artefact, so it is resolved once per account and cached with the
account (the reference fetches it via `sessionidentity.FetchWithLease` when an
imported account only has an SSO cookie).

## Frames

Both directions are JSON text frames. Every client frame is
`{"session_id": <string, omit for session.create>, "event": {...}}`.

Client → server, in order:

1. **session.create**
   ```json
   {"event": {"type": "session.create", "event_id": "evt_init_<uuid4>",
     "session": {"model": "<mode>", "x_grok": {
        "protocol_capabilities": ["conversation_attached", "custom_methods_v1"],
        "use_chunk": true, "enable_side_by_side": true, "force_side_by_side": false,
        "enable_image_generation": true, "image_generation_count": 2,
        "disable_text_follow_ups": false, "disable_artifact": true, "force_concise": false,
        "keep_context": false, "is_temporary": true, "disable_memory": true
     }}}}
   ```
   `model` is the **mode** string (`fast` / `auto` / `expert` / `heavy`), not a
   model id. Continuing a conversation swaps the last three `x_grok` keys for
   `{"conversation_id": <id>, "load_existing": true, "needs_history": false}`
   and the frame gains a top-level `session_id` equal to that conversation id.

2. **conversation.item.create** — sent only after the server has both
   `session.created` and `conversation.attached`:
   ```json
   {"session_id": "<id>", "event": {"type": "conversation.item.create",
     "event_id": "evt_msg_<unix millis>",
     "item": {"type": "message", "role": "user",
       "x_grok": {"client_message_id": "<uuid4>",
                  "input_chunks": [{"text": {"text": "<prompt>"}}]}}}}
   ```
   Attachments add `{"mention": {"target": {"file_mention": {"file_id": …}}}}`
   chunks and a `file_attachment_ids` array on both the item and the event.
   When continuing, the event carries `"parent_response_id": <previous response id>`.

3. **response.create** — immediately after (2), same `session_id`:
   ```json
   {"session_id": "<id>", "event": {"type": "response.create", "event_id": "evt_resp_<ms>"}}
   ```

4. **ping** — every 25 s while waiting:
   ```json
   {"event": {"type": "ping", "event_id": "evt_hb_<ms>"}}
   ```

Server → client event types that matter (`parseGatewayEvent`):

| `event.type` | meaning | what we take |
| --- | --- | --- |
| `session.created` | session accepted, `session_id` is the conversation id | matches `client_event_id` of our create |
| `conversation.attached` | conversation bound; `event.conversation.id` must equal the session id | conversation id for continuation |
| `response.chunk` | incremental output: `event.chunk.text.{text,channel}`, plus `tool_usage_card`, `tool_result`, `render_citation` sub-objects | text delta / reasoning delta |
| `response.output_text.delta` | older spelling of the same delta | text delta |
| `response.output_text.done` | full text, used only if no deltas arrived | text |
| `response.done` | terminal; `event.response.id` is the **parent response id** for the next turn; `event.response.status` must be `completed` | stop, continuation state |
| `response.search.result` | one web result | citation source |
| `response.grok.output` | may carry `stream_error` | error |
| `error` | `event.error.{message, code}` | mapped error |
| `session.ended` | session closed early | error |

`channel` is uppercased and matched: containing `ANALYSIS`/`REASONING` → reasoning
text; empty or `CHANNEL_ASSISTANT_RESPONSE` → assistant text; **anything else is
dropped** (side-by-side variants, tool chatter).

### Error shapes seen on the wire

`{"event":{"type":"error","error":{"message":"…","code":<int>}}}`. Two messages
are special-cased: `code == 7` or a message containing `anti-bot` is an
anti-bot rejection (a Cloudflare/UA/egress mismatch — retrying with the same
account cannot succeed), and a message containing `usage limit` or
`usage quota` is the account's quota, not a transient failure.

## Tools are prompt-injected, not native

There is no `tools` field in the mgw protocol. The reference injects a system
block in front of the prompt and parses XML back out:

```
[system]
You have access to the following tools.

AVAILABLE TOOLS:
Tool: <name>
Description: <description>
Parameters: <json schema>

TOOL CALL FORMAT - follow these rules exactly:
- When calling a tool, output only the XML block below, with no text before or after it.
- <parameters> must contain one valid JSON object.
- Put multiple calls inside one <tool_calls> element.
- Do not use Markdown code fences.

<tool_calls>
  <tool_call>
    <tool_name>TOOL_NAME</tool_name>
    <parameters>{"key":"value"}</parameters>
  </tool_call>
</tool_calls>

WHEN TO CALL: <choice instruction>

<prompt>
```

`WHEN TO CALL` is `Call a tool when it is clearly needed. Otherwise respond in
plain text.` for `auto`, `You MUST call the tool named "<n>" and must not write a
plain-text reply.` for a named choice, and `You MUST call at least one available
tool and must not write a plain-text reply.` for `required`. `tool_choice: "none"`
injects nothing.

Parsing accepts three spellings, in order: `<tool_calls>…</tool_calls>` with
`<tool_call><tool_name>…</tool_name><parameters>…</parameters></tool_call>`,
`<function_call><name>…</name><arguments>…</arguments></function_call>`, and a
bare JSON `{"tool_calls":[…]}` in the text. Only names declared in the request
are kept; arguments must be a JSON object (`{}` when absent). The matched block
is removed from the visible text.

Continuation renders previous calls back into the transcript as
`<tool_calls><tool_call><tool_name>…</tool_name><parameters>…</parameters></tool_call></tool_calls>`
and tool results as `Tool result (<tool_call_id>): <text>`.

## Transcript flattening (chat/completions)

The site has no multi-message request. The reference builds one prompt:

```
[<role>]
<text>
[<role>]
<text>
```

with `role` lowercased, an assistant message's `tool_calls` appended as the XML
block above, `role: "tool"` prefixed `Tool result (<id>): `, and blank lines
between turns. Messages with no text (and no tool calls) are skipped. Content
parts other than text are handled as attachments; this leaf rejects them for now
(see `docs/provider-seam.md` for why a silent drop is worse).

## Where this implementation deliberately differs from the reference

* **Error statuses.** The reference's inference handler rewrites an upstream
  401/403 into HTTP `503`. This leaf answers `401 upstream_auth_failed` and
  `403 upstream_antibot` instead: those two states need different reactions from
  a human (import a fresh cookie vs. fix the fingerprint/egress), and a `503`
  hides which one it is.
* **Retries.** The reference retries inside the adapter. Here the classification
  lives in `GrokError` and the account breaker decides, so an anti-bot rejection
  is never retried at all.
* **Tool prompt.** Kept byte-identical to the reference on purpose — it is
  load-bearing, and improving the wording would change how often calls happen
  with nothing to compare against.

## Provenance of the protocol knowledge

Read from the reference source at `web2api/.ref-grok2api-v320` (MIT) on
2026-12-14. No live grok.com session existed on this host, so nothing here is
confirmed against the site; `tests/fixtures/grok/` are protocol examples, not
recordings. A recorded A/B baseline against the Go binary was attempted twice and
not produced: driving the reference end-to-end needs its full handler stack plus
an egress stub, which is a bigger harness than the port itself. The first thing to
do with a live account is record one real turn and diff it against these frames.

## Differences from the plan's assumptions

* No `eventsource-stream`: the old HTTP path was SSE, the mgw path is JSON text
  frames.
* No `modelName`/`modelMode` body: `session.model` takes the mode string.
* No native tool calling: it is a prompt convention, so quality is the model's
  willingness to follow the XML block, not a protocol guarantee.
