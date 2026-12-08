# 服务端部署

两端先通过 hbbs 按设备 ID 尝试原生直连。失败后，会话协调服务向两端分配临时 EasyTier 网络。EasyTier 引导节点协助交换打洞信息，桌面数据走两端的 EasyTier 直连。

| 端口 | 协议 | 用途 |
| --- | --- | --- |
| 21115 | TCP | hbbs NAT 检测 |
| 21116 | TCP、UDP | hbbs 信令、打洞、心跳 |
| 21118 | TCP | hbbs WebSocket 信令 |
| 443 | TCP | Nginx 提供会话协调接口 |
| 11010 | TCP、UDP | EasyTier 引导节点 |
| 8081 | 本机 TCP | Nginx 到会话协调服务 |

客户端默认使用 `www.lyy9458.tech`。已有 hbbs 服务可以继续使用当前配置和持久化密钥。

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

`-k -` 会让 hbbs 在 `WorkingDirectory` 生成持久化的
`id_ed25519`/`id_ed25519.pub`，并用该公钥限制客户端。客户端需要填写
同一份公钥；公钥在 `/opt/rustdeskNext/hbbs/id_ed25519.pub`。

## 会话协调服务

```bash
cargo build --release --locked --manifest-path session-service/Cargo.toml
install -d -m 0755 /opt/rustdeskNext/session-service
install -m 0755 session-service/target/release/rustdesknext-session-service /opt/rustdeskNext/session-service/
```

将以下内容保存为 `/etc/systemd/system/rustdesk-session.service`。

```ini
[Unit]
Description=RustDeskNext EasyTier session coordination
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

将这个 location 加进现有域名的 HTTPS server 块。

```nginx
location = /v1/easytier {
    client_max_body_size 4k;
    proxy_pass http://127.0.0.1:8081;
}
```

## EasyTier 引导节点

从 [EasyTier v2.7.1](https://github.com/EasyTier/EasyTier/releases/tag/v2.7.1) 下载匹配服务器架构的 Linux 压缩包。将其中的 `easytier-core` 安装到 `/opt/rustdeskNext/easytier/`，开放 `11010/TCP` 和 `11010/UDP`，使用以下 systemd 单元。

```ini
[Unit]
Description=RustDeskNext EasyTier signaling
After=network-online.target

[Service]
User=rustdesknext
Group=rustdesknext
ExecStart=/opt/rustdeskNext/easytier/easytier-core --no-tun --listeners tcp://0.0.0.0:11010 udp://0.0.0.0:11010 --rpc-portal 127.0.0.1:0 --disable-relay-data --relay-all-peer-rpc
Restart=on-failure
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
```

## 上线验证

```bash
systemctl daemon-reload
systemctl enable --now rustdesk-session.service rustdesk-easytier.service
nginx -t && systemctl reload nginx
curl -fsS http://127.0.0.1:8081/healthz
ss -lntup | grep -E ':(443|8081|11010|21115|21116|21118)\b'
```

Windows Flutter 构建会下载并校验 EasyTier v2.7.1，把 `easytier-core.exe`、`easytier-cli.exe`、DLL 和驱动放进成品。在 Windows 上运行 `python build.py --flutter --portable`，可生成单文件便携版 `rustdesk-2.0.0-portable.exe`。备用连接需要创建虚拟网卡，验证时请在两台机器上以管理员身份运行便携版。被控端配置 IP 白名单时，仍使用原生连接来按真实来源 IP 校验。首页右下角通过独立 STUN 测试显示 UDP NAT 类型。

用两台新版 Windows 客户端验证设备 ID 原生直连、原生失败后 EasyTier 接通、关闭远控会话后 EasyTier 退出。新版验证通过并替换旧客户端后，再停用原有 `rustdesk-code.service`。迁移 hbbs 时应一并保留现有的 `id_ed25519` 和 `id_ed25519.pub`。
