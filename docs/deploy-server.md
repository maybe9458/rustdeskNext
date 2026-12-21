# 服务端部署

两端先通过 `hbbs` 按设备 ID 尝试原生直连。失败后，会话协调服务向两端签发临时 `nextp2p` 会话凭证；独立组件 `nextp2p` 根据双方 NAT 精细画像自动路由：
- **双端 NAT4（NAT4 ↔ NAT4）**：走 `nat4-fastp2p` 专项引擎（步进/多队列交叉扫射 + 漂移补偿、PBA 二维生日网格、多出口分片梳状扫射、热区加权生日打洞及 TCP 低 TTL 交叉打洞）。
- **非双端 NAT4（含 LAN / IPv6 / NAT1–3 / NAT3 ↔ NAT4）**：走 `standard-direct` 直连引擎（LAN/IPv6 竞速、锥形双向打洞、NAT3↔NAT4 生日与预测打洞及 TCP 并发打洞）。
- 均失败时直接返回连接失败（全程无中继、无虚拟网卡/Wintun 驱动）。

| 端口 | 协议 | 用途 |
| --- | --- | --- |
| 21115 | TCP | `hbbs` NAT 检测 |
| 21116 | TCP、UDP | `hbbs` 信令、打洞、心跳 |
| 21118 | TCP | `hbbs` WebSocket 信令 |
| 443 | TCP | Nginx 提供会话协调接口 `/v1/nextp2p` |
| 11010 | TCP | `nextp2p-server` 同步信令与双引擎路由 |
| 11011–11014 | UDP | `nextp2p-server` 多端口 UDP NAT 画像回显探测 |
| 11011–11012 | TCP | `nextp2p-server` 多端口 TCP NAT 画像回显探测 |
| 8081 | 本机 TCP | Nginx 到会话协调服务 |

客户端默认使用 `www.lyy9458.tech`。已有 `hbbs` 服务可以继续使用当前配置和持久化密钥。

## hbbs

首次部署时，从 [rustdesk-server 的发行页](https://github.com/rustdesk/rustdesk-server/releases) 获取匹配架构的包，只部署 `hbbs`。

```bash
install -d -o root -g root -m 0755 /opt/rustdeskNext
install -d -o rustdesknext -g rustdesknext -m 0750 /opt/rustdeskNext/hbbs
install -o rustdesknext -g rustdesknext -m 0755 hbbs /opt/rustdeskNext/hbbs/hbbs
```

`/etc/systemd/system/rustdesk-hbbs.service`：

```ini
[Unit]
Description=rustdeskNext hbbs signaling server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=rustdesknext
Group=rustdesknext
WorkingDirectory=/opt/rustdeskNext/hbbs
Environment=HOME=/opt/rustdeskNext/hbbs
ExecStart=/opt/rustdeskNext/hbbs/hbbs -k - -p 21116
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

## 会话协调服务

```bash
cargo build --release --locked --manifest-path session-service/Cargo.toml
install -d -m 0755 /opt/rustdeskNext/session-service
install -m 0755 session-service/target/release/rustdesknext-session-service /opt/rustdeskNext/session-service/
```

将以下内容保存为 `/etc/systemd/system/rustdesk-session.service`：

```ini
[Unit]
Description=RustDeskNext NextP2P session coordination
After=network-online.target

[Service]
User=rustdesknext
Group=rustdesknext
Environment=SESSION_SERVICE_BIND=127.0.0.1:8081
ExecStart=/opt/rustdeskNext/session-service/rustdesknext-session-service
Restart=on-failure
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
```

将这个 location 加进现有域名的 HTTPS server 块：

```nginx
location = /v1/nextp2p {
    client_max_body_size 4k;
    proxy_pass http://127.0.0.1:8081;
}
```

## NextP2P 信令与多端口探测服务

在具备独立 `nextp2p/` 源码的构建机上编译 `nextp2p-server` 并上传到 `/opt/rustdeskNext/nextp2p/`，开放 `11010/TCP`、`11011–11014/UDP`、`11011–11012/TCP`：

```bash
cargo build --release --manifest-path nextp2p/Cargo.toml --bin nextp2p-server
install -d -m 0755 /opt/rustdeskNext/nextp2p
install -m 0755 nextp2p/target/release/nextp2p-server /opt/rustdeskNext/nextp2p/
```

`/etc/systemd/system/rustdesk-nextp2p.service`：

```ini
[Unit]
Description=RustDeskNext NextP2P signaling and NAT echo server
After=network-online.target

[Service]
User=rustdesknext
Group=rustdesknext
ExecStart=/opt/rustdeskNext/nextp2p/nextp2p-server --bind 0.0.0.0 --signal-port 11010 --udp-echo-ports 11011,11012,11013,11014 --tcp-echo-ports 11011,11012
Restart=on-failure
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
```

## 客户端打包说明

`nextp2p/` 为独立闭源组件目录（已加入 `.gitignore`，不随 `rustdeskNext` 源码提交）：
- **本机构建**：存在 `nextp2p/Cargo.toml` 时，`build.py` 会自动编译并随包分发 `nextp2p` / `nextp2p.exe`（无需虚拟网卡驱动或管理员权限）。
- **CI 构建**：通过环境变量 `NEXTP2P_BIN=/path/to/nextp2p` 或 `NEXTP2P_URL` + `NEXTP2P_SHA256` 传入预编译的闭源二进制即可随安装包打包。

## 上线验证

```bash
systemctl daemon-reload
systemctl enable --now rustdesk-session.service rustdesk-nextp2p.service
nginx -t && systemctl reload nginx
curl -fsS http://127.0.0.1:8081/healthz
ss -lntup | grep -E ':(443|8081|11010|11011|11012|11013|11014|21115|21116|21118)\b'
```
