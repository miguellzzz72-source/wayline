# Wayline with Docker Compose (Raspberry Pi / any Linux)

```sh
docker compose up -d
docker compose exec wayline wayline auth setup-token   # then open http://<host>:8053/
```

- `compose.yaml`: host networking (real client IPs and MAC addresses), read-only root
  filesystem, only `NET_BIND_SERVICE`, a healthcheck, and `./data` for lists, the query log, and users.
- `wayline.toml`: a starter config (DNS over TLS to Cloudflare and Quad9, one balanced
  blocklist, a 7-day query log). Edit it and reload with `docker compose kill -s HUP`.
- `WAYLINE_TAG=1.2.3 docker compose up -d` pins a release (default: `edge`, built from main).
- `e2e.sh IMAGE` is the CI test of this bundle.

Port 53 busy, running unprivileged, SD-card tips: see "Raspberry Pi and Linux" in
[docs/running.md](../../docs/running.md#raspberry-pi-and-linux).
