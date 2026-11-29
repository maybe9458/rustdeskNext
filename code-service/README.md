# rustdeskNext code service

Minimal sidecar for the 8-digit code flow. It only stores a short-lived
`code -> device_id + public_key` mapping in memory; it never relays session
data. See `../docs/code-service-api.md` for the HTTP contract.

## Build

```bash
cd code-service
cargo build --release
```

The binary is `target/release/rustdesknext-code-service`.

## Run

```bash
CODE_SERVICE_BIND=0.0.0.0:8080 \
CODE_SERVICE_TOKEN='optional-bearer-token' \
./rustdesknext-code-service
```

`CODE_SERVICE_TOKEN` is optional. If set, every endpoint except `/healthz`
requires `Authorization: Bearer <token>`, and the client must have the same
`code-service-token` option configured.

The map is in memory only. Restarting the service invalidates all codes.
Codes expire after `ttl_secs` (60–900, default 300). A code registered with
`one_time: true` is removed on its first successful resolve.

## systemd example

```ini
[Unit]
Description=rustdeskNext 8-digit code service
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=rustdesknext
Group=rustdesknext
WorkingDirectory=/opt/rustdeskNext/code-service
Environment=CODE_SERVICE_BIND=0.0.0.0:8080
ExecStart=/opt/rustdeskNext/code-service/rustdesknext-code-service
Restart=always
RestartSec=3
LimitNOFILE=65536
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=full
ProtectHome=true

[Install]
WantedBy=multi-user.target
```

## Tests

```bash
cargo test --release
```
