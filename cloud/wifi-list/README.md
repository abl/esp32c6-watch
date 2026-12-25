# WiFi list for the watches

A Cloudflare Worker that keeps the WiFi networks the watches may join, and a web page to edit them.

| Path | Who | Protection |
|---|---|---|
| `/admin` | people | Cloudflare Access, checked again by the Worker |
| `/device/networks` | watches | bearer token, one shared by all watches |

- The list is stored AES-256-GCM encrypted in a Durable Object. The key is a Worker secret, so Cloudflare
  can technically decrypt it. Watches receive it decrypted, over TLS.
- The page never shows a saved password. Leaving it empty while editing keeps the old one.
- Without the Access settings below, `/admin` answers 403 to everyone.

## Set up

```sh
npm test
wrangler deploy --domain <hostname>
wrangler secret bulk secrets.json   # LIST_KEY: base64 of 32 random bytes; DEVICE_TOKEN_SHA256: hex
wrangler secret put ACCESS_TEAM_DOMAIN   # <team>.cloudflareaccess.com
wrangler secret put ACCESS_AUD           # the Access application's "Application Audience (AUD) Tag"
```

In Cloudflare Zero Trust, add a self-hosted Access application for `<hostname>`, path `admin`, with an
Allow policy listing the editors' email addresses. Do not cover `/device`: watches cannot sign in.

Watches: set `WIFI_LIST_HOST` and `WIFI_LIST_TOKEN` in `.cargo/config.toml` (gitignored) and rebuild.
Losing `LIST_KEY` loses the list. To revoke a lost watch, change the token and update the others.
Until a watch is online once with a network it already knows, it cannot fetch the list.
