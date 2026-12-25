<p align="center"><img src="clover-ui/assets/icon.png" width="72" height="72" alt="Clover"></p>
<h1 align="center">Clover</h1>
<p align="center"><strong>Four services. One window.</strong><br>Connect your own Claude, ChatGPT, Gemini and Grok accounts to your apps through one local API.</p>
<p align="center"><a href="https://github.com/maximalang/clover/releases/latest/download/clover.exe"><strong>↓ Download for Windows x64</strong></a> · <a href="https://github.com/maximalang/clover/releases">All releases</a></p>
<p align="center"><a href="README.md">Русский</a> · <a href="README.en.md">English</a> · <a href="README_zh.md">中文</a></p>

---

## First launch

1. Download **`clover.exe`** from Releases. Put it in its own writable folder and run it. No installer or separate server is needed.
2. **Open the petal** for the service you want and connect your own account. The model list may stay empty until access is confirmed.
3. **Open `[set]`** and copy the API address and key into any app that supports OpenAI Chat Completions.

## Connect an app

| Client field | Value |
| --- | --- |
| Default base URL | `http://127.0.0.1:8484/v1` |
| API key | Local Clover key from `[set]`, not your provider password |
| Model | Choose an available model from `GET /v1/models` |

<details>
<summary>Check the connection and explore the API</summary>

On the same computer, open `http://127.0.0.1:8484/healthz` to check Clover without sending a model request. The response shows server status and readiness for each service.

| Route | Returns |
| --- | --- |
| `GET /v1/models` | Available models |
| `POST /v1/chat/completions` | A complete response or a stream with `stream: true` |

Requests to `/v1` need `Authorization: Bearer <Clover key>`. Account entitlements, provider limits and verification requirements still apply. If you receive `429`, wait until the retry period ends.

The API implements Chat Completions, not `/v1/responses`. The web providers do not guarantee API sampling, stop sequences or output token caps; do not treat these options as enforced limits. Claude plain-text streaming supports `stop` as a string or an array.

</details>

## Updates and rollback

Windows uses the native renderer by default. If it cannot present the first frame, Clover tries OpenGL once in a new process after the original exits. To select OpenGL explicitly, launch with `CLOVER_UI_RENDERER=gl`; `native` forces the native renderer without retry. Closing a working window never triggers a restart.

Clover checks stable releases at startup and once an hour. Select `[обн]` to check now; `[жду]` means GitHub has requested a pause. Green `[нов]` appears when a newer release is found. Clover downloads and verifies the file automatically, then updates the tooltip when it is ready for the next launch. Your current chat is not interrupted.

If you use **0.13.8 or 0.14.0**, update manually once: exit Clover from the system tray and replace only `clover.exe`. Version 0.14.0 could crash on startup.

<details>
<summary>Verify a download, disable update checks or roll back</summary>

The updater checks file size and SHA-256 against the GitHub release. To disable background checks, set `CLOVER_DESKTOP_UPDATES=0` before launch. Manual checks remain available.

To roll back, exit Clover from the tray, keep a separate copy of the current executable, then rename the appropriate `clover-previous-*.bak` backup to `clover.exe`.

</details>

### Keep local data private

Do not publish or send `clover.toml`: this file next to the executable contains settings and access credentials. To share Clover, share a release link, not your working folder.

---

Clover is an independent Windows app, not an official client of the listed services.

[Build for Windows](docs/build-windows.md) · [License: AGPL-3.0](LICENSE) · [Credits and origin of the local engine (ClewdR 0.13.8)](NOTICE)
