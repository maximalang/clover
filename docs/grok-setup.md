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

## What each failure means

| what you see | what it means | what to do |
| --- | --- | --- |
| `401 upstream_auth_failed` | the cookie is dead or was never valid | import a fresh one for that account |
| `403 upstream_antibot` | the site does not believe the session's own client | check that the profile and egress match the browser the cookie came from |
| `429 upstream_quota_exhausted` | the account is out of quota on the site | wait, or add another account |
| `503 no_account` | every account is quarantined or none is configured | read the message: it names each account and why |

An account quarantined by a `401`/`403` is not retried automatically: those are
states, not hiccups, and retrying them is what escalates a flag.
