# Per-Watch Family Agent (`cloud/watch-agent`)

Cloudflare Worker + SQLite Durable Objects giving each watch in the family fleet an isolated, auditable voice assistant with online parental controls, auditable memories, safe tools (`get_time`, `get_weather`, `calculate`, `remember`, `forget`, `get_minecraft_realm`), Minecraft Bedrock Realm presence polling + watch shade join alerts, and OpenTelemetry traces.

## Endpoints

| Path | Who | Protection |
|---|---|---|
| `GET /v1/voice` (WebSocket) | watches | bearer token (`DEVICE_TOKEN_SHA256`) + `X-Watch-Sigil` — single-connection STT → LLM → TTS pipeline (`mode=ask\|stt`, `speak=1\|0`) |
| `POST /v1/chat/completions` | watches | bearer token (`DEVICE_TOKEN_SHA256`) + `X-Watch-Sigil` |
| `GET /v1/models` | watches | bearer token (`DEVICE_TOKEN_SHA256`) |
| `GET /device/networks` | watches | bearer token (`DEVICE_TOKEN_SHA256` or optional `WIFI_LIST_TOKEN_SHA256`) — WiFi list (`wifi1`, ETag/304) |
| `POST /device/sync` | watches | bearer token — telemetry, unseen notifications, pending OTA (`sync1`) |
| `GET /device/ota/manifest`, `/device/ota/firmware` | watches | bearer token — Ed25519-signed OTA manifest & R2 firmware slices |
| `GET /health` | anyone | none (returns `{ ok: true }`) |
| `/admin`, `/admin/api/*` | parents | Cloudflare Access JWT (`ACCESS_TEAM_DOMAIN` + `ACCESS_AUD`) |

## Test & Deploy (uses `cf` CLI)

```sh
npm test
cf deploy --dry-run
cf deploy
```

Set secrets (using `cf deploy --secrets-file secrets.json` or `npx wrangler secret put <NAME> --name watch-agent`):

- `DEVICE_TOKEN_SHA256` — hex SHA-256 of the watch bearer token (`AGENT_API_KEY` in `.cargo/config.toml`)
- `DEEPGRAM_API_KEY` — Deepgram API key for server-side STT + TTS proxying on `/v1/voice` (watches no longer need this key)
- `UPSTREAM_BASE_URL` — e.g. `https://llm.abl.dev`
- `UPSTREAM_API_KEY` — Bifrost gateway API key
- `ACCESS_TEAM_DOMAIN` — e.g. `alexlash.cloudflareaccess.com`
- `ACCESS_AUD` — Cloudflare Access Application Audience Tag for `agent.abl.dev/admin`
- `WIFI_LIST_TOKEN_SHA256` *(optional)* — legacy `watch-wifi-list` token hash accepted on `/device/*` during fleet migration
- `HONEYCOMB_TRACE_URL_TEMPLATE` *(optional)* — e.g. `https://ui.honeycomb.io/<team>/environments/<env>/trace?trace_id={traceId}`

## Minecraft Bedrock Realm Presence

A cron trigger (`*/2 * * * *`) polls `RealmMonitor` (SQLite Durable Object) against `pocket.realms.minecraft.net`, pushes join alerts into `watch-wifi-list`'s `FleetStore` via the `FLEET` Durable Object binding, and powers the `get_minecraft_realm` voice tool ("Is anyone on Minecraft?").

1. Deploy `watch-agent` (`cf deploy`). Ensure `watch-wifi-list` is already deployed so the `FLEET` binding resolves.
2. Open `/admin` → **Minecraft Realm** → click **Connect Microsoft Account** and complete the one-time device-code sign-in as the Realm owner.
3. Optionally assign friendly player nicknames (e.g. `Sam`) and choose which watch sigils receive join notifications.

## OpenTelemetry Traces

Traces are enabled at 100% sampling (`persist: true` in Cloudflare Workers Traces). To also stream OTLP traces to Honeycomb or `otlp.abl.dev`:

1. Create an OTel trace destination in Cloudflare Observability (e.g. `honeycomb-traces` pointing at `https://api.honeycomb.io/v1/traces` with `x-honeycomb-team`).
2. Deploy with `OTEL_TRACE_DESTINATIONS=honeycomb-traces cf deploy`.
