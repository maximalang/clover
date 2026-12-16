# Kill-switch по провайдерам

Флаг в `clover.toml`:

```toml
kill_switch = ["chatgpt", "gemini"]   # пусто = выключен везде
```

Имена: `chatgpt` (`gpt` тоже понимается), `gemini`, `grok`, `claude`. Регистр не
важен, неизвестное имя выбрасывается с предупреждением в лог, дубли схлопываются.

Что делает, пока провайдер в списке:

- лист обслуживает только аккаунты с `egress` (прокси-URL аккаунта);
- если прокси нет ни у одного аккаунта — запрос отклоняется `503` с кодом
  `kill_switch_blocked` и текстом `kill-switch is on for <name>: no account has
  an egress proxy and the leaf will not go direct`, ни один байт не уходит с
  IP хоста;
- если прокси задан, но недоступен — запрос падает на транспорте (прямого
  обхода нет: с `egress` wreq выключает системный прокси для этого клиента);
- у `grok` аккаунты без прокси вообще не попадают в реестр (и в fingerprint,
  так что включение/выключение флага пересобирает провайдера);
- у `claude` (legacy-путь, не лист) egress — глобальное поле `proxy`; без него
  при включённом флаге ответ `503`.

Как переключать без перезапуска — через `POST /api/config` (админ-токен):

```bash
curl -s -H "Authorization: Bearer $ADMIN" http://127.0.0.1:8484/api/config > cfg.json
# правим поле kill_switch в cfg.json
curl -s -X POST -H "Authorization: Bearer $ADMIN" -H 'content-type: application/json' \
     --data @cfg.json http://127.0.0.1:8484/api/config
```

`GET /api/config` показывает текущий список в поле `kill_switch`.

Проверено живьём (16.12.2026): при `["chatgpt","gemini","grok","claude"]` все
четыре модели отвечают `503 kill_switch_blocked`; при `["gemini"]` chatgpt
отвечает `200`, gemini — `503 kill_switch_blocked`; после `[]` chatgpt снова
`200`. Аккаунты и куки при сохранении конфига не теряются.
