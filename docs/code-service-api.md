# 8 位码服务接口约定

`rustdeskNext` 客户端只把 8 位码当作**信令映射**：码服务返回对方的
`device_id`，之后仍由 hbbs 完成打洞，屏幕、键鼠、文件数据不经过码服务，
也不允许回退到 hbbr 中继。

参考实现位于 [`code-service/`](../code-service/)，只使用内存存储，重启后
所有码失效。生产环境建议设置 `CODE_SERVICE_TOKEN` 并通过 HTTPS 暴露。

## 客户端配置

客户端通过 `Config` 选项读取：

| 选项 | 必填 | 说明 |
| --- | --- | --- |
| `code-service-url` | 是 | sidecar 根地址，例如 `http://127.0.0.1:8080` 或 `https://code.example.com` |
| `code-service-token` | 否 | 如果设置，请求头带 `Authorization: Bearer <token>` |
| `code-service-ttl` | 否 | 申请码的有效期，默认 `300` 秒，只接受 `60..=900` |

客户端首页的码卡片可以填写 `code-service-url`，保存后立即注册。开源客户端
在 [`src/rustdesknext_defaults.rs`](../src/rustdesknext_defaults.rs) 里带有
部署时的默认地址，手动配置的值优先。

## 接口

### 申请本机码

```http
POST /v1/codes
Content-Type: application/json

{
  "device_id": "123456789",
  "public_key": "<base64>",
  "ttl_secs": 300,
  "one_time": true
}
```

成功返回 `200` 或 `201`：

```json
{
  "code": "01234567",
  "expires_at": 1760000000
}
```

`code` 必须是 8 位 ASCII 数字字符串，允许前导零；`expires_at` 是 Unix
秒。服务端应对同一个 `device_id` 只保留一个有效码，注册新码时让旧码立即
失效，因为客户端不会保存重启前的旧码。

### 用码解析对方

```http
GET /v1/codes/01234567
```

成功返回 `200`：

```json
{
  "device_id": "987654321",
  "public_key": "<base64>",
  "expires_at": 1760000000
}
```

`public_key` 是客户端注册时提交的原始 base64 字符串，客户端目前只使用
`device_id` 进入原有连接流程。

### 撤销码

```http
DELETE /v1/codes/01234567
```

返回 `200` 或 `204`。码已经不存在时返回 `404` 也可以，客户端把撤销当作
幂等操作。

### 健康检查

```http
GET /healthz
```

返回 `200` 即视为可用，不要求 JSON。

## 错误格式与状态码

错误响应建议统一为：

```json
{
  "error": "code_expired",
  "message": "code expired"
}
```

客户端的状态码映射：

| HTTP | `error` | 客户端提示 |
| --- | --- | --- |
| 400 | `invalid_request` | 请求参数错误 |
| 401/403 | `unauthorized` | 码服务拒绝请求 |
| 404 | `code_not_found` | 码不存在 |
| 409 | `code_conflict` | 码冲突，重新申请 |
| 410 | `code_expired` | 码已过期 |
| 422 | `invalid_code` | 需要 8 位数字码 |
| 429 | `rate_limited` | 尝试过于频繁 |
| 5xx | `service_unavailable` | 码服务不可用 |

网络连接失败、DNS 失败、TLS 失败也统一按 `service_unavailable` 处理。

## 安全要求

8 位数字只有约 26.6 bit，不能当作密码使用。sidecar 至少需要：

- 使用密码学安全的随机数生成码，不能由 `device_id` 推导；
- 短 TTL，建议不超过 5 分钟；
- 每个 IP、每个码、每个 device 的解析频率限制；
- 一次性使用，或限制尝试次数；
- 被控端显示“是否接受连接”的确认，不因码正确就自动授予控制权；
- 可选地叠加 RustDesk 密码、2FA 或 SAS 校验；
- 生产环境使用 HTTPS，避免码和 token 在公网明文传输。

码服务只保存 `code -> device_id` 的短期映射，不转发任何会话数据。
