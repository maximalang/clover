# Grok fixtures

These are protocol examples written from the reference implementation's own
frame shapes (`chenyme/grok2api` v3.2.0, MIT, read at
`web2api/.ref-grok2api-v320`), not live captures: no authenticated grok.com
session was available when the leaf was built. They are enough to pin the
parser and the assembler offline; they are **not** evidence about what the site
sends today.

| file | what it represents |
| --- | --- |
| `stream-text.jsonl` | a plain answer: session, attach, two text deltas, the aggregate, `response.done` |
| `stream-toolcall.jsonl` | text, then a `<tool_calls>` block arriving as a delta, then `response.done` |
| `stream-error.jsonl` | text, then a quota error frame |

Each line is one server frame, verbatim. `tests/grok_replay_test.rs` replays
them through the real `parse_frame` + `Assembler` path.

When the first live capture exists, add it next to these files as
`live-<date>-*.jsonl` and keep the hand-written ones: they are the only fixtures
that exercise a specific protocol branch on purpose.
