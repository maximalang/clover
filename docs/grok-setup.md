# Running the Grok leaf

The leaf is off until at least one account is configured. Nothing else in the
engine changes: `/v1/chat/completions` and `/v1/models` answer for Grok as soon
as `clover.toml` names a model and has a cookie.

## 1. Take a cookie from a live browser session

Sign in to <https://grok.com> in the browser profile that will keep this account,
open the site's devtools, and copy the request header of any `/rest/` call. The
two cookies that matter are `sso` and `sso-rw`; if the site gave the session a
`cf_clearance`, it belongs to the same browser profile and helps.

Do not build the cookie by hand from a password, and do not reuse a cookie across
two engines: the session is bound to the fingerprint and egress it was created
with (see `docs/grok-wire.md`).

## 2. Declare the account

```toml
# clover.toml

[[grok_accounts]]
label = "main"                     # only used in logs and error messages
cookie = "sso=…; sso-rw=…"         # or just the bare sso value

# Optional, and worth setting once: the browser profile this account presents,
# permanently. Change it and the account looks like it swapped browsers, which is
# exactly what a session-invalidation check looks for.
# profile = "chrome145"

# Requests in flight per account. Leave at 1: a browser tab does not run two
# prompts on one cookie, and this is the first thing a fraud system notices.
# grok_max_inflight = 1

# Spacing between requests on one account, in seconds (jitter is added).
# grok_min_interval_secs = 3

# Wall-clock limit for one turn, in seconds.
# grok_timeout_secs = 300
```

The file holds the cookies, so it is created owner-only and listed in
`.gitignore`. A settings save from the web UI carries the accounts over; it never
prints them back.

## 3. Check it

```bash
curl -s localhost:8484/v1/models | jq -r '.data[].id'
# … grok-chat-fast, grok-chat-auto, grok-chat-expert, grok-chat-heavy

curl -s localhost:8484/v1/chat/completions \
  -H "Authorization: Bearer $CLOVER_PASSWORD" \
  -H 'content-type: application/json' \
  -d '{"model":"grok-chat-fast","messages":[{"role":"user","content":"hi"}]}' | jq .
```

## Building on Windows (MSYS bash)

`btls-sys` builds BoringSSL and runs bindgen, which loads `libclang.dll` by
absolute path. Two things have to be true or the build fails before any Rust code
compiles:

```bash
WINLIBS="/c/Users/<you>/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT.LLVM_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin"
export PATH="$WINLIBS:$PATH"
# Windows form on purpose: an MSYS path here makes bindgen report
# "couldn't find any valid shared libraries" even though the file is right there.
export LIBCLANG_PATH="C:/Users/<you>/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT.LLVM_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin"
unset SYSROOT
```

The WinLibs directory must also come first in `PATH`: `libclang.dll` from it links
against the WinLibs `libstdc++-6.dll`, and an MSYS2 `ucrt64` copy earlier in
`PATH` makes the load fail with "procedure not found".

## What the live run taught us (2026-12-14, free Google account)

* **Only `grok-chat-fast` is usable on a free account.** `auto`, `expert` and
  `heavy` answer `502 upstream_error` with "This model is temporarily
  unavailable": they need a paid tier. Keep `fast` as the default and treat the
  others as gated by the account, not by the engine.
* **The tool block must be asked for twice.** A single leading instruction is
  routinely ignored: the model narrates "Running the command now" and invents the
  output. The prompts that work put the contract before *and* a short reminder
  after the user request (this is what `ToolConfig::inject` now emits).
* **The model wraps the block in a code fence**, sometimes an empty `xml` pair
  first, and the closing fence often arrives after the call. The engine strips
  both; nothing after a taken call is forwarded.
* **Tool calling on `auto` is still a willingness problem, not a protocol one.**
  With the reminder in place it works for requests the model cannot answer from
  knowledge (host clock, hostname), and it may still answer in prose when it
  thinks it knows better. Passing `tool_choice: "required"` makes it reliable.
* Measured on this host: 11.5 MB resident idle, 17.6 MB during three concurrent
  streams, ~3 s per answer with `fast`, ~25 s when the model decides to search.
* **A fresh free account runs out after roughly a dozen `fast` messages.** The
  engine then answers `429 upstream_quota_exhausted` ("no quota left on the site")
  and parks the account for fifteen minutes; follow-up requests report the real
  remaining wait. Plan for one account per active user, not one per fleet.
* Compliance on `tool_choice: "auto"` measured at 1 of 2 completed attempts on the
  same prompt: the mechanism works, the model's willingness is not reliable. Any
  automation that depends on tool calls should send `tool_choice: "required"`.

## What each failure means

| what you see | what it means | what to do |
| --- | --- | --- |
| `401 upstream_auth_failed` | the cookie is dead or was never valid | import a fresh one for that account |
| `403 upstream_antibot` | the site does not believe the session's own client | check that the profile and egress match the browser the cookie came from |
| `429 upstream_quota_exhausted` | the account is out of quota on the site | wait, or add another account |
| `503 no_account` | every account is quarantined or none is configured | read the message: it names each account and why |

An account quarantined by a `401`/`403` is not retried automatically: those are
states, not hiccups, and retrying them is what escalates a flag.
