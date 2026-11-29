# 服务端部署：hbbs + 8 位码 sidecar

目标拓扑：

```text
客户端 A ──┐
           ├── hbbs（仅信令/打洞）──> A、B 直接 P2P
客户端 B ──┘

客户端 ── code sidecar（只做 8 位码映射，不转发会话）
```

**不部署 hbbr。** hbbs 启动时不要传 `-r/--relay-servers`，日志里应出现
`relay-servers=[]` 和 `ALWAYS_USE_RELAY=N`。21117/TCP 和 21119/TCP
必须保持关闭。

## 端口

| 端口 | 协议 | 用途 |
| --- | --- | --- |
| 21115 | TCP | hbbs NAT 类型检测 |
| 21116 | TCP | hbbs 信令 |
| 21116 | UDP | hbbs 打洞/心跳 |
| 21118 | TCP | hbbs WebSocket 信令 |
| 8080 | TCP | 8 位码 sidecar（生产环境建议换 HTTPS） |

## 域名

当前客户端默认使用 `www.lyy9458.tech`，它的 A 记录指向
`82.156.122.168`：

- hbbs 仍走 `21115/21116/21118`，不经过 80/443 上的 nginx。
- sidecar 走 `http://www.lyy9458.tech:8080`。
- 不要给该域名开 CDN 代理；21116、8080 这类非标准端口会被代理中断。
- 如果以后想分得更清楚，可以再加 `hbbs.lyy9458.tech` 和
  `code.lyy9458.tech` 的 A 记录，然后改
  [`src/rustdesknext_defaults.rs`](../src/rustdesknext_defaults.rs)。

## hbbs

从 `rustdesk/rustdesk-server` 的 release 下载 `1.1.16` Linux amd64 包，
只安装 `hbbs`，不要安装/启动 `hbbr`。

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

`-k -` 会让 hbbs 在 `WorkingDirectory` 生成持久化的
`id_ed25519`/`id_ed25519.pub`，并用该公钥限制客户端。客户端需要填写
同一份公钥；公钥在 `/opt/rustdeskNext/hbbs/id_ed25519.pub`。

## sidecar

```bash
cd code-service
cargo build --release
install -d -o rustdesknext -g rustdesknext -m 0750 /opt/rustdeskNext/code-service
install -o rustdesknext -g rustdesknext -m 0755 \
  target/release/rustdesknext-code-service \
  /opt/rustdeskNext/code-service/rustdesknext-code-service
```

`/etc/systemd/system/rustdesk-code.service`：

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
# Environment=CODE_SERVICE_TOKEN=change-me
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

启用：

```bash
systemctl daemon-reload
systemctl enable --now rustdesk-hbbs.service rustdesk-code.service
```

## 客户端配置

客户端已经把下列值编译成默认值，见
[`src/rustdesknext_defaults.rs`](../src/rustdesknext_defaults.rs)，首次启动
不需要手动填写：

- ID/信令服务器：`www.lyy9458.tech`（默认 21116 端口）
- Key：`s2yrLUjoE+JW+VTAZT3UoBmq4TwSrHSo0kpvUX2nw1U=`
- Relay Server：留空
- 首页 8 位码卡片的 sidecar 地址：`http://www.lyy9458.tech:8080`

设置页里手动填写的值优先级更高。换服务器时，改上面文件里的三个常量并
重新编译，或者在每台客户端的设置页里覆盖。启动时如果发现旧的
`relay-server` 非空，客户端会主动清空，避免回退到中继。

如果 sidecar 设置了 `CODE_SERVICE_TOKEN`，客户端还要设置同值的
`code-service-token`（目前没有编译默认值）。

## 迁移与备份

换服务器或云主机到期前，把下面两个文件加密备份到另一台机器：

```text
/opt/rustdeskNext/hbbs/id_ed25519
/opt/rustdeskNext/hbbs/id_ed25519.pub
```

新服务器恢复这两个文件后再启动 hbbs，客户端里的 Key 才继续有效。丢失
`id_ed25519` 会生成新 Key，所有客户端都要换 Key 或重新编译。sidecar 的
码只存在内存里，重启即失效，不需要备份。

## 验证

```bash
curl http://www.lyy9458.tech:8080/healthz
ss -lntup | grep -E ':(21115|21116|21118|8080)\b'
ss -lntup | grep -E ':(21117|21119)\b' || echo 'relay ports closed'
journalctl -u rustdesk-hbbs.service -n 30 --no-pager
journalctl -u rustdesk-code.service -n 30 --no-pager
```

外网验证时，`21115/21116/21118` 的 TCP 和 `21116/UDP`、`8080/TCP` 都要在
云厂商安全组放行；安全组未放行时，端口探测可能被云网络表现为“能连上但无响应”。
