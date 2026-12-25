# Watch cloud sync, WiFi list & HTTPS OTA

A Cloudflare Worker (Durable Objects + R2) serving the watches over verified TLS:

| Path | Who | Protection | Purpose |
|---|---|---|---|
| `/admin` | people | Cloudflare Access (checked by edge + Worker) | Edit WiFi list, view watches, send notifications |
| `/device/networks` | watches | bearer token (`WIFI_LIST_TOKEN`) | Fetch WiFi list (`wifi1`, ETag/304) |
| `/device/sync` | watches | bearer token (`WIFI_LIST_TOKEN`) | Report battery/build telemetry, fetch unseen notifications + pending OTA build (`sync1`) |
| `/device/ota/manifest` | watches | bearer token (`WIFI_LIST_TOKEN`) | Fetch Ed25519-signed OTA manifest from R2 |
| `/device/ota/firmware` | watches | bearer token (`WIFI_LIST_TOKEN`) | Stream OTA app binary from R2 |

- The WiFi list is stored AES-256-GCM encrypted in `WifiStore` (Durable Object).
- Telemetry and notifications live in `FleetStore` (SQLite-backed Durable Object).
- Firmware images and signed manifests live in R2 (`watch-ota`):
  - `builds/<epoch>/watch.bin`
  - `builds/<epoch>/watch.bin.manifest`
  - `targets/default` (and optional per-watch `targets/<sigil>`)
- Watches verify every OTA manifest's Ed25519 signature against `OTA_SIGNING_PUBKEY` (`crates/ota-proto/src/lib.rs`) before writing flash, so even a compromised Worker/token cannot flash unsigned firmware.

## Set up & deploy

```sh
npm test
wrangler r2 bucket create watch-ota
wrangler deploy --domain <hostname>
wrangler secret bulk secrets.json   # LIST_KEY: base64 of 32 random bytes; DEVICE_TOKEN_SHA256: hex
wrangler secret put ACCESS_TEAM_DOMAIN   # <team>.cloudflareaccess.com
wrangler secret put ACCESS_AUD           # the Access application's "Application Audience (AUD) Tag"
```

## Publish an OTA firmware update

```sh
tools/cloud_ota_push.sh                     # fleet-wide (targets/default)
tools/cloud_ota_push.sh --target <sigil>    # one watch only
```
