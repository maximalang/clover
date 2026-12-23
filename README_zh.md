<p align="center"><img src="clover-ui/assets/icon.png" width="72" height="72" alt="Clover"></p>
<h1 align="center">Clover</h1>

在 Windows 上使用一个便携应用连接 Claude、ChatGPT、Gemini 和 Grok。Clover 内置本地 HTTP 服务，只列出已确认当前账户可用的模型。

[下载 Windows x64 版 clover.exe](https://github.com/maximalang/clover/releases/latest/download/clover.exe) · [Русский](README.md) · [English](README.en.md)

1. 将 `clover.exe` 放到可写的独立文件夹并启动，无需单独安装服务。
2. 选择对应的服务并连接自己的账户。在 `[set]` 里复制地址和 API 密钥。默认地址为 `http://127.0.0.1:8484/v1`。
3. 支持 `/v1/models` 和 `/v1/chat/completions`。账户权限和服务限额会影响可用模型。

从 0.13.8 或 0.14.0 升级时，请先从托盘退出 Clover，只替换 `clover.exe`。0.14.0 可能在启动时崩溃。

程序在启动时及之后每小时检查稳定版本。点击 `[обн]` 可立即检查；`[жду]` 表示 GitHub 要求稍后再试。发现新版本时，`[нов]` 变为绿色。程序会自动下载并核对文件大小和 SHA-256，准备就绪后会更新提示，下次启动时生效。请勿分享包含账户信息的 `clover.toml`。

Clover 是一款独立的 Windows 应用，并非上述服务的官方客户端。

[许可证：AGPL-3.0](LICENSE) · [作者与本地引擎的来源（ClewdR 0.13.8）](NOTICE)

Windows 默认使用原生渲染。如果首帧无法显示，Clover 会等原进程退出后再用 OpenGL 重试一次。设置 `CLOVER_UI_RENDERER=gl` 可手动使用 OpenGL。
