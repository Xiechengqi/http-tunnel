# Deployment

Build and run:

```bash
./build.sh
./target/release/http-tunnel-server
```

The supported runtime artifact is the binary itself. This project does not publish or document a container runtime path.
The dashboard is built as a Next.js static export and embedded into the server binary during the binary build; no Node.js runtime is required on the server host.

Without `--config`, the server uses `$HOME/.http-tunnel/server.toml`, `sqlite://$HOME/.http-tunnel/http-tunnel.sqlite3`, and `$HOME/.http-tunnel` for local data. Pass `--config` or set `HTTP_TUNNEL_CONFIG` only when a deployment needs a different location.

The public dashboard source map is a country-level heat map. Cloudflare proxy deployments use trusted `CF-Connecting-IP` headers for client IP detection. Country data comes only from the client report sent at registration and refreshed while connected; the server does not read proxy country headers or resolve countries locally from IP addresses.

The server owns setup, admin, public API, tunnel WebSocket, and subdomain proxy traffic on one HTTP listener. A request whose host is an existing tunnel always goes to that tunnel, including paths such as `/admin`, `/assets/...`, and `/api/v1/...`. Open the admin console on the root domain, or on a subdomain that no tunnel uses.

## Running without a domain

`domain` is optional. When it is empty, the server runs on a bare `http://<ip>:<port>` and serves tunnels at `/t/<name>/` instead of `<name>.<domain>`. Use `public_scheme = "http"` unless TLS is terminated in front of the server: with `https`, admin cookies are marked `Secure` and login does not work over plain HTTP.

Public URLs are built from the `Host` header of the request that asks for them, so connect the client with the same address that visitors use.

How requests are mapped:

- `/t/<name>` is stripped before forwarding and sent to the target as `X-Forwarded-Prefix`.
- `Location` headers and cookie `Path` attributes from the target are mapped back below `/t/<name>`.
- Root-absolute URLs such as `/assets/app.js` are redirected to the tunnel of the page that references them, using the `Referer` header.

Limits, which do not apply when a domain is configured:

- WebSocket URLs must include the prefix (`ws://<ip>:<port>/t/<name>/ws`), because browsers send no `Referer` for them.
- Paths the server owns are never redirected: `/`, `/admin`, `/icon.png`, `/icon.svg`, `/metrics`, `/gh` and its existing `/api/v1/...` and `/api/admin/...` endpoints.
- Single-page apps that rewrite the address bar to a root-absolute path lose the prefix. Configure the app's base path as `/t/<name>/` if it supports one.
- `github_proxy_server_path_prefix` cannot be `/t` or start with `/t/`.

Tunneled pages share the admin console's origin; read [Security](security.md#path-routed-tunnels) before exposing such a server.

## Service

Example systemd unit:

```ini
[Unit]
Description=http-tunnel server
After=network-online.target

[Service]
Environment=HOME=/opt/http-tunnel
ExecStart=/opt/http-tunnel/http-tunnel-server
WorkingDirectory=/opt/http-tunnel
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

Set `HTTP_TUNNEL_SYSTEMD_UNIT=http-tunnel.service` or save `systemd_unit = "http-tunnel.service"` in config to allow admin restart/upgrade to request a service-manager restart. The server tries a transient `systemd-run` restart first, then direct `systemctl restart --no-block`, then a Unix exec restart of the current binary with the original command-line arguments.

Upgrade requirements:

- `release_repo` points to `owner/repo`; if omitted, the official `Xiechengqi/http-tunnel` repository is used.
- `release_tag` is `latest` or a concrete tag. Automatic upgrades only track `latest`.
- `github_proxy` optionally prefixes GitHub release asset downloads, for example `https://gh-proxy.org/https://github.com/...`.
- `auto_upgrade_enabled` defaults to `false`. When enabled, it controls the background 5-minute update check. Automatic replacement waits until tunnel proxy traffic has been idle for 10 seconds.
- Release asset name matches `http-tunnel-server-linux-amd64` or `http-tunnel-server-linux-arm64`.
- A SHA256 checksum asset is published as `<asset>.sha256`, `<asset>.sha256sum`, `SHA256SUMS`, `SHA256SUMS.txt`, or `checksums.txt`.
- Admin upgrade replacements reject missing or unparsable checksums.
- The downloaded binary must pass `--help` before replacement.
- The old binary is backed up as `<current_exe>.bak`.

GitHub Proxy Server:

- `github_proxy` and `github_proxy_server_*` are intentionally separate. `github_proxy` is only used by this server when it downloads upgrade assets through an external proxy.
- `github_proxy_server_enabled` defaults to `true` and exposes a public root-domain GitHub proxy at `github_proxy_server_path_prefix`, default `/gh`. An explicit `false` in an existing `server.toml` is kept.
- The proxy has no authentication and uses this server's bandwidth. Restrict it with `github_proxy_server_white_list` or disable it on public servers that do not need it.
- Example public URL: `https://example.com/gh/https://github.com/owner/repo/releases/download/v1.0/app.tar.gz`.
- This mode requires the server itself to reach GitHub directly. It does not help the server self-upgrade through GitHub when direct GitHub access is unavailable.
- `github_proxy_server_path_prefix` changes require restart because routes are registered at startup. Other `github_proxy_server_*` behavior settings are hot-reloadable.

Offline restore:

```bash
systemctl stop http-tunnel.service
./http-tunnel-server restore --backup "$HOME/.http-tunnel/backup.zip" --dry-run
./http-tunnel-server restore --backup "$HOME/.http-tunnel/backup.zip"
systemctl start http-tunnel.service
```

Restore writes the config and SQLite database paths declared by the backup config. Existing target files are copied to `.restore-bak` before replacement.

Expected release asset names:

```text
http-tunnel-server-linux-amd64
http-tunnel-client-linux-amd64
http-tunnel-server-linux-arm64
http-tunnel-client-linux-arm64
```

For aggregate checksum files, include the matching server asset filename on the same line as the 64-character SHA256 value.

Smoke test after deployment:

```bash
curl http://127.0.0.1/api/v1/health
curl http://127.0.0.1/api/v1/ready
http-tunnel-client connect --server http://127.0.0.1 --subdomain demo --target http://127.0.0.1:3000
curl -H 'Host: demo.example.com' http://127.0.0.1/
```

For Prometheus scraping, keep `metrics_public = false` unless the endpoint is already protected by the deployment boundary. Prefer scraping from a trusted peer IP or using the dedicated metrics bearer token.
