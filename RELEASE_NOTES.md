# Clover v0.15.8 — Windows x64

## Русский

- Чат API теперь показывает обычный код по мере генерации, даже когда модели доступны инструменты. Исправили повтор текста перед вызовом инструмента и появление служебной разметки в ответе. При достижении лимита сохраняется уже готовая часть ответа.
- В списке моделей ChatGPT учитываются тип аккаунта и доступный маршрут. При повторном входе Clover сохраняет настройки выбранного аккаунта.
- Если прямое подключение запрещено, первый аккаунт можно добавить через «Прокси» → «Войти через прокси». Сохранение адреса само по себе не включает прокси. При ошибке записи Clover сообщает о ней и не меняет выбор.
- Исправили ошибку, из-за которой фоновое сохранение аккаунтов Claude могло вернуть старые настройки прокси после перезапуска.

## English

- The chat API streams ordinary code as it arrives when tools are available. Fixed repeated text before tool calls and stray tool markup in replies. If the output limit is reached, Clover keeps the usable part of the reply.
- The ChatGPT model list now accounts for the account type and available route. Signing in again preserves the selected account’s settings.
- When direct connections are blocked, you can sign in to a first account through a selected proxy. Saving an address does not enable it. If saving fails, Clover reports the error and keeps the previous selection.
- Fixed a race where background saves of Claude accounts could restore older proxy settings after a restart.

# Clover v0.15.7 — Windows x64

## Русский

- Чат с необязательными инструментами выдаёт обычный текст по мере генерации. Незавершённые команды не попадают в ответ. Исправлена обработка обрывов и повторяющихся фрагментов.
- Аккаунты открываются в лепестке своего провайдера. Первый вход запускается прямо оттуда; ожидание входа можно отменить, не прерывая сохранение другого аккаунта.
- В разделе «Прокси» можно вставить адрес, проверить формат и сохранить его без подключения. Выбор из сохранённых адресов и подключение разделены. Повторный вход сохраняет прокси аккаунта.

## English

- Chat streams plain text incrementally with optional tools, holds back incomplete tool syntax and handles interrupted streams and repeated fragments.
- Manage accounts inside each provider petal. Start the first sign-in directly and cancel a pending login without interrupting an account already being saved.
- Paste and validate a proxy endpoint, then save it without connecting. Selecting a saved endpoint and enabling it are separate actions. Re-authentication retains the account route.

# Clover v0.15.6 — Windows x64

## Русский

- Claude Chat Completions: стоп-маркер больше не попадает в текст ответа, включая разбитые SSE-фрагменты и начальный блок; сохранены параметры стрима и финальное событие с usage.
- Некорректный ответ upstream в режиме стриминга теперь возвращает структурированную ошибку вместо ложного успешного HTTP 200; поле `stop` принимает строку или массив.

## English

- Claude Chat Completions excludes stop markers from streamed text, including split SSE frames and opening text blocks; stream options and the final usage frame are preserved.
- Unexpected non-streaming upstream replies now return a structured error instead of a misleading HTTP 200; `stop` accepts either a string or an array.

# Clover v0.15.5 — Windows x64

## Русский

- API и streaming сохраняют завершённые вызовы инструментов и корректно передают структурированные ошибки, вместо того чтобы терять результат агента.
- Настройки закрываются при осознанном перетаскивании окна; кнопки, ползунки и обычные клики не превращаются в drag.

## English

- API and streaming preserve completed tool turns and structured errors instead of losing agent results.
- Starting an intentional window drag dismisses settings and continues the same gesture, without stealing controls or ordinary clicks.

# Clover v0.15.4 · Windows x64

## Русский

- Аккаунты: панель переделана. Каждый аккаунт — одна строка: имя, почта, справа подписка или состояние («нужен вход»). На странице пять строк; если аккаунтов больше, сверху и снизу списка появляется письменное «…» — нажатие листает аккаунты. Высота панели при листании не меняется.
- Кнопки — текстовые, в скобках `[ слово ]`: у выбранного аккаунта войти заново · проверить · переименовать · удалить, внизу «+ войти» цветом лепестка; закрытие — кликом мимо.
- Добавление аккаунта сохраняется только после проверки сайтом; после успешного входа пауза и «нужен вход» у аккаунта снимаются.

## English

- Accounts: the panel is redone. Each account is a single row: name, email, and subscription or state at the right. Five rows per page; when there are more accounts, a written "…" appears above and below the list — tapping it pages through accounts. The panel height stays put while paging.
- Buttons are plain text in brackets `[ word ]`: for the selected account sign in again · check · rename · delete, with "+ sign in" centred in the petal colour; click outside to close.
- A new account is stored only after the site accepts it; after a successful sign-in the account's pause and "needs sign-in" state are cleared.

# Clover v0.15.3 · Windows x64

## Русский

- Ядро: круг ещё меньше — 20 px на экране вместо 26, заливка теперь ровно как у лепестков, без плотного диска.
- Иконка настроек — круглая шестерёнка: обод и восемь зубьев вокруг, в той же тонкой линии, что лепестки.

## English

- Center: the disc is smaller again — 20 px on screen instead of 26 — and its fill now matches the petals exactly.
- Settings icon is a round gear: a rim with eight teeth, drawn in the same thin line as the petals.

# Clover v0.15.2 · Windows x64

## Русский

- Аккаунты: вернул вход через браузер. «+ вход» открывает страницу провайдера в отдельном окне Edge/Chrome (свой профиль, порт CDP), после логина приложение само забирает cookie и добавляет аккаунт — в 0.14.0 захват потерялся, кнопка просто открывала ссылку.
- Новый аккаунт получает имя `gpt1` / `gemini1` / `grok1` вместо общего «unnamed» и больше не затирает прежний; в списке без имени показывается почта, «имя» сразу даёт пустое поле для ввода.

## English

- Accounts: browser sign-in is back. "+ вход" opens the provider page in a separate Edge/Chrome window (own profile, CDP port); after login the app picks up the cookie itself and adds the account — the 0.14.0 rewrite lost the capture and the button merely opened a link.
- A new account is named `gpt1` / `gemini1` / `grok1` instead of a shared "unnamed" and no longer overwrites the previous one; nameless rows show the email, and "имя" starts from an empty field.

# Clover v0.15.1 · Windows x64

## Русский

- Ядро: круг стал ещё меньше — вдвое меньше исходного (26 px вместо 52 на экране). Тонкие значки прежние: ползунки настроек сверху и круговая стрелка обновления снизу; обводки и зелёной точки нет.

## English

- Center: the disc is smaller again — half the original size (26 px instead of 52 on screen). Thin icons stay: settings sliders on top and the refresh ring below; no outline and no green dot.

# Clover v0.15.0 · Windows x64

## Русский

- Анимации контура теперь перерисовывают только изменившийся участок: каждый кадр заново рисуется прямоугольник вокруг светового пятна, остальное окно не пересчитывается и не отправляется в окно. Все шесть стилей на месте — волна, пульс, искры, дождь, отклик и «нет».
- Свет стал локальным: у «пульса» вместо общего дыхания всего контура — мягкое пятно, которое медленно идёт по лепесткам; «отклик» перерисовывается только пока горит вспышка, в покое окно не просыпается.
- Частота кадров подобрана под стиль: волна и дождь — 15 кадров в секунду, пульс и искры — 12, отклик — 30 только на время вспышки, простой — один кадр раз в ~2 секунды.
- Ядро: компактный тёмный диск без обводки — на треть меньше прежнего; две тонкие векторные иконки в одну линию с лепестками: ползунки настроек сверху и круговая стрелка обновления снизу. Наведение подсвечивает выбранную половину, цвет стрелки показывает состояние обновления (зелёный — есть новая версия).

## English

- Contour animations now redraw only the changed region: each frame re-rasterizes the rectangle around the light spot and leaves the rest of the window untouched and un-uploaded. All six styles stay — wave, pulse, sparks, rain, response and "none".
- The light is local now: "pulse" no longer breathes over the whole contour but moves a soft spot slowly along the petals; "response" redraws only while the flash is alive and the window stays asleep at rest.
- Frame rate follows the style: wave and rain run at 15 fps, pulse and sparks at 12 fps, response at 30 fps only during the flash, and idle wakes once in ~2 seconds.
- Center: a smaller borderless dark disc — a third smaller than before — with two thin vector icons in the same line weight as the petals: settings sliders on top and the refresh ring below. Hover highlights the chosen half; the ring colour reports update state (green — a new version is available).

# Clover v0.14.9 · Windows x64

## Русский

- Центр: круглая подложка залита тем же фоном, что и лепестки (та же плотность и прозрачность), — больше не выделяется на их фоне и меняется вместе с ним.
- Панель аккаунтов показывает настоящую почту и подписку, которые сообщает сам сайт (ChatGPT, Claude, Gemini, Grok); где сайт не ответил — прочерк.
- `/v1/models` показывает по одной лучшей бесплатной модели на подключённый лист: `gpt-6`, `gemini-4-hydrogen`, `grok-chat-fast`, `claude-fable-5`. Платные модели из общего списка убраны; запросить их по id по-прежнему можно.
- Кнопка обновления теперь сама перезапускает Clover: после установки новой версии старый процесс закрывается, и новая версия сразу начинает работать.

## English

- Center: the round backdrop now uses the same fill as the petals (same density and opacity) — it no longer stands out and follows the petal background.
- The accounts panel shows the real email address and subscription reported by the site itself (ChatGPT, Claude, Gemini, Grok); a dash where the site did not tell.
- `/v1/models` lists one best free model per connected leaf: `gpt-6`, `gemini-4-hydrogen`, `grok-chat-fast`, `claude-fable-5`. Paid models are no longer printed in the list; requesting them by id still works.
- The update button now restarts Clover itself: after installing a new build the old process closes and the new version starts right away.

# Clover v0.14.8 · Windows x64

## Русский

- Колесо мыши: масштаб меняется медленнее (шаг 3,5 % вместо 6,5 % за щелчок) и плавнее — переход длится 0,42 с.
- Анимации контура снова идут непрерывно, пока выбран любой стиль кроме «нет», и плавнее — 30 кадров в секунду.
- Центр: подложка стала круглой; надписи кнопки обновления — по-английски (upd, n/a, ok, new, wait).
- Заливка лепестка точно соответствует выбранному контуру: символьные стили используют общую ленту глифов, «нить», «бисер» и «огранка» — точно до внутреннего края своей линии.

## English

- Mouse wheel: zoom changes slower (3.5% per detent instead of 6.5%) and smoother — the transition now spans 0.42 s.
- Contour animations run continuously again while any style other than "none" is selected, and smoother — 30 frames per second.
- Center: the backdrop is round; update button labels are English (upd, n/a, ok, new, wait).
- The petal fill now matches the selected contour exactly: glyph styles use the shared glyph band, "thread", "beads" and "facets" stop at the inner edge of their own ink.

# Clover v0.14.7 · Windows x64

## Русский

- Масштабирование колесом на большом окне: кадр растеризуется параллельно по горизонтальным полосам (до 16 потоков; результат пиксель-в-пиксель прежний), а во время анимации зума окно обновляется одним общим копированием без построчного сравнения — на окне ~3000 px кадр стал примерно вдвое быстрее.

## English

- Zooming a large window: frames are rasterized concurrently across horizontal row bands (up to 16 threads, pixel-identical output) and, while the zoom tween runs, presented with one bulk copy instead of a per-row diff — about twice as fast at a ~3000 px window.

# Clover v0.14.6 · Windows x64

## Русский

- Масштабирование колесом, кнопками и ползунком «размер окна» начинает переход в кадре ввода. Нативный рендерер быстрее рисует длинные участки одинакового цвета. Каждый кадр остаётся отрисованным в исходной геометрии, без растягивания снимка окна.
- При перетаскивании ползунка размера шкала остаётся под указателем, пока сами лепестки меняют размер. После отпускания панель плавно занимает новое место.
- Значок Clover занимает больше места в стандартных размерах Windows, сохраняя исходные цвета, прозрачность и силуэт. Окно и область уведомлений продолжают выбирать вариант под текущий DPI.

## English

- Wheel and window-size controls start the zoom transition in the input frame. The native renderer draws uniform source-color spans more efficiently without stretching a previous frame or changing the artwork.
- The window-size slider stays under the pointer while the four petals resize live. The settings panel eases into its final position after release.
- The Clover icon fills more of each standard Windows icon size while retaining the original colors, transparent background and silhouette. The window and notification area still use DPI-aware artwork.

# Clover v0.14.5 · Windows x64

## Русский

- Нативное окно стало основным: OpenGL больше не нужен для обычного запуска. Если первый кадр не удалось показать, Clover один раз пробует OpenGL в новом процессе, не дублируя сервер. Для ручного отката задайте `CLOVER_UI_RENDERER=gl`.
- Исправлен выбор значка в окне и области уведомлений при изменении DPI. Исполняемый файл и ярлыки используют те же девять кадров значка.
- Настройки локального API читаются как TOML: учитываются только корневые порт и пароль. Вложенные поля не могут их подменить; без явного порта используется стандартный порт сервера.

## English

- The native renderer is now the Windows default. If it cannot present the first frame, Clover retries OpenGL once in another process after the original exits. `CLOVER_UI_RENDERER=gl` explicitly selects OpenGL.
- The window and notification area now select the appropriate icon at DPI changes. The executable and shortcuts share the same nine authored frames.
- Desktop API settings now use the same TOML parser as the server. Nested tables no longer override the root port or password, and an omitted port uses the server default.

# Release Notes — v0.14.4

## Features

- Enrich `/v1/models` entries with additive pricing metadata (`pricing.tier` /
  `pricing.label`) where Clover has a real account-tier signal. The API keeps
  the standard OpenAI fields, exposes one curated free default per provider,
  marks subscription-only models as paid, and leaves Claude unclassified.
- Keep the regular model feed limited to enabled providers, eligible configured
  accounts, account tier, and confirmed access; `?candidates=true` remains the
  explicit bootstrap view.

## 更新内容

- `/v1/models` 为有真实账号档位信号的模型添加定价元数据
  (`pricing.tier` / `pricing.label`)，保留 OpenAI 标准字段；每个可分类的
  服务商只展示一个精选免费默认模型，付费档模型明确标记为 Paid；Claude
  因没有套餐信号而不分类。
- 普通模型列表仍只显示已启用服务商、已配置且符合账号档位的账号以及已
  确认可用的模型；`?candidates=true` 保留为明确的首次探测候选列表。

<!-- Previous release notes are retained below. -->

# Release Notes — v0.14.3

## Features

- Route ChatGPT accounts to models available to their subscription tier and
  site picker; expose site-quota and Thinking-lane model choices accurately.
- Add copy-to-clipboard controls in the desktop UI and use a per-machine API
  key for desktop access.
- Replace the desktop renderer with glow/OpenGL, reduce unused accessibility
  and graphics dependencies, and improve transparent-window zoom behavior.
- Improve ChatGPT tool-call parsing and retry handling for tool turns that
  report no access.

## Fixes and security

- Preserve generated desktop authentication keys at TOML root scope, even when
  account tables are present.
- Fail closed when ChatGPT requires a Turnstile challenge; do not send the
  conversation request without a supported challenge token.
- Format the release candidate and make the Windows BoringSSL build use the
  no-assembly static-CRT toolchain in CI.

## 更新内容

- 按账号订阅档位和站点模型选择器路由 ChatGPT 模型，准确呈现站点配额与
  Thinking 通道可用的模型。
- 桌面界面增加复制到剪贴板控件，并使用每台机器独立的 API 密钥。
- 桌面渲染切换到 glow/OpenGL，减少未使用的无障碍和图形依赖，并修复
  透明窗口缩放时的原生边框与滚动条残留。
- 改进 ChatGPT 工具调用解析及“无权限”工具轮次的重试处理。
- 即使配置中存在账号表，也将生成的桌面认证密钥保留在 TOML 根级；
  上游要求 Turnstile 时安全失败，不发送缺少挑战令牌的对话请求。
- Windows CI 采用无汇编静态 CRT 的 BoringSSL 工具链构建。

<!-- Previous release notes are retained below. -->

## Previous release: v0.13.8

## Features

- Align Claude Code API requests with the CLI User-Agent, Stainless headers,
  API version, and beta query while keeping the 2.1.316 version metadata.
- Expand cookie-issued OAuth scopes and use the CLI's JSON token refresh flow.
  Accounts continue to be added through cookies.

## Fixes

- Compute the billing CCH checksum from the final request bytes and replace
  existing billing blocks instead of adding duplicates.
- Preserve the stored refresh token when a refresh response omits it, and save
  rotated tokens automatically. Re-authorize through the cookie when needed.
- Retry rejected scope expansion with the existing grant for older accounts.
- Decode the response compression formats advertised by the API client.

## 更新内容

- 保留 Claude Code 2.1.316 版本信息，对齐 CLI User-Agent、Stainless 请求头、
  API 版本和 beta 查询参数。
- 扩展 Cookie 换取 OAuth token 时的授权范围，使用 CLI 的 JSON 刷新流程；
  账号仍通过 Cookie 添加。
- 根据最终请求字节计算 billing CCH 校验值，替换已有 billing 块，避免重复注入。
- 刷新响应省略 refresh token 时保留旧值，自动保存轮换后的 token；必要时使用
  Cookie 重新授权。
- 扩展授权范围被拒绝时按原授权范围重试，兼容旧账号。
- 支持解码 API 客户端声明的响应压缩格式。
