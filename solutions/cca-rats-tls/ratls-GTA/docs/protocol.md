# RATLS HTTP 代理协议

## 帧格式

所有整数使用无符号大端序。每帧为 `uint32 length | uint8 type | payload`，`length` 包含 type 的 1 字节，不包含前缀。零长度非法。读取端先检查类型和长度，再分配 payload。

| type | 名称 | payload |
|---|---|---|
| 1 | AttestRequest | JSON `{"nonce":"完整 GTA nonce","max_body_bytes":16777216}` |
| 2 | AttestResponse | JSON `{"evidence":{...agent 响应...}}` |
| 3 | AttestFinished | 空 |
| 7 | Ping | 空，空闲时发送 |
| 8 | Pong | 空 |
| 9 | HttpRequest | JSON 请求元数据 |
| 10 | RequestBody | 原始请求正文字节，可为空 |
| 11 | HttpResponse | JSON 响应元数据 |
| 12 | ResponseBody | 原始响应正文字节，可为空 |
| 255 | Error | 固定协议拒绝描述；当前为 `connections full` |

元数据/控制 payload 上限 64 KiB，证明响应上限 4 MiB，正文上限仅由 client 的 `max_body_bytes` 配置，默认各 16 MiB。client 在 AttestRequest 中告知 server，server 校验大于 0 且小于 uint32 上限，并在本连接的请求读取和下游响应读取时执行该限制。server 无重复配置项。

请求元数据示例（header 值为字节数组，不强制 UTF-8）：

```json
{"method":"POST","uri":"/api/chat?a=1","headers":[["content-type",[97,47,98]]]}
```

响应元数据示例：

```json
{"status":404,"headers":[["content-type",[97,47,98]]]}
```

头字段使用有序条目数组，保留同名字段的多个值。请求 method、URI 和 header 均按 HTTP 类型校验。URI 必须为 origin-form（以 `/` 开头、不含 scheme/authority/fragment）。server 始终连接配置的 `upstream_url`，直接传递 path/query，不进行 URI 归一化；不接受由请求指定目标主机。

正文与元数据分帧发送，避免把二进制正文转成 JSON。每次请求必须完整收到两帧后才调用下游；每次响应也完整读取两帧后才返回 HTTP/HTTPS 调用者。没有请求 ID 或多路复用，同一连接只能有一个在途请求。

入口与下游各自处理 HTTP 的连接级头。移除 `Connection` 及其指名字段、`Keep-Alive`、`TE`、`Trailer`、`Transfer-Encoding`、`Upgrade` 和代理认证头；重建下游 `Host` 与正文长度。普通业务头（如 `Authorization`、`Content-Type`、`Set-Cookie`）保留。HEAD/204/304 不发送响应正文，HTTP 库按状态和方法处理 Content-Length。trailers 不转发。

## GTA 流程

验证方（客户端）和采集方（服务端）各自独立从当前 TLS 会话计算：

```text
TLS-Exporter(label="EXPORTER-Channel-Binding", context=empty, length=32)
```

`attester_data` 固定为：

```json
{"tls_exporter":"标准 Base64 编码的本端 exporter"}
```

1. 客户端通过 HTTP 或 HTTPS `GET /global-trust-authority/service/v1/challenge` 获取完整 `nonce` 字符串。所有 GTA 请求携带 `User-Id`，按配置携带 `API-Key`。
2. 客户端在 TLS 连接中发送 nonce；服务端只接受 nonce，不接受对端提供的 exporter。
3. 服务端通过本地 UDS HTTP `POST /global-trust-authority/agent/v1/evidences`，请求 `nonce_type: verifier`、`token_fmt: eat`、完整 nonce、本端 `attester_data` 及所选证明类型的固定采集模板：`virt_cca` 请求 `ima_log`，`tpm` 请求 `ima_log` 和 `boot_log`（默认 `virt_cca`）。
4. agent 和 GTA 按既有实现计算硬件 challenge：`SHA256(Base64Decode(nonce) || ASCII(Base64(attester_data.to_string())))`。RATLS 不额外哈希或自行替换 nonce，不修改 GTA。
5. 服务端返回 agent 的证据响应。客户端将证据提交 GTA，由 GTA 执行证明与策略验证；客户端检查 GTA 返回的验证结果。
6. 客户端将证据提交到 HTTP 或 HTTPS `POST /global-trust-authority/service/v1/attest`，要求响应恰好一个、对应 node_id 的 EAT token。若指定 `--policyids` 或 `--ref_value_id`，提交前将对应字段写入配置证明类型的 evidence；最终由客户端检查 GTA 验证结果中的 nonce、TLS 绑定和证明状态。
7. 客户端调用 HTTP 或 HTTPS `POST /global-trust-authority/service/v1/token/verify`，请求 `{"token":"..."}`。必须有 `verification_pass: true`，经验证的 `token_body` 中 `nonce_type: verifier`、`eat_nonce` 等于本次完整 nonce、`attester_data` 等于本端预期值、`status: pass` 且配置类型对应的 `<attester_type>.attestation_status: pass`。签名及 token 时间有效性依托 GTA token/verify，HTTP 200 本身不足以通过。
8. 以上全部通过后客户端发送空 AttestFinished，再发送 HTTP 请求元数据和正文；服务端调用下游并回传响应元数据和正文。

GTA nonce 的签名和有效期校验不提供一次性消费语义；RATLS 每连接独立申请并保留预期 nonce，以 exporter 区分连接，通过结果只在当前连接有效期内复用。nonce、exporter 和绑定数据均不记入正常日志。

GTA 没有请求级 skip-policy 开关。省略 policy_ids 会执行租户默认策略和 all 默认策略；没有策略则遵循 GTA 的无 policy 结果。此协议不承诺固定 RIM/业务镜像身份。

对照的 GTA 源文件（相邻 `global-trust-authority` 仓库）：

- `attestation_agent/challenge/src/evidence.rs`、`nonce_util.rs`
- `attestation_server/attestation/src/entities/attest_request.rs`
- `attestation_server/attestation/src/chain/handlers/nonce_processing_handler.rs`
- `attestation_server/attestation/src/entities/token/eat_token.rs`
- `attestation_server/token/src/manager.rs`

## 生命周期与错误

```text
TLS_HANDSHAKE → ATTEST_REQUEST → ATTEST_RESPONSE → ATTEST_FINISHED
  → (HTTP_REQUEST → REQUEST_BODY → 下游调用 → HTTP_RESPONSE → RESPONSE_BODY)*
```

服务端状态：`Handshaking → WaitingRequest → CollectingEvidence → WaitingFinished → ReceivingRequest → Forwarding → ReceivingRequest`。允许空闲时 `PING → PONG`；非法类型、重复证明、缺帧、超限或传输超时关闭连接。应用帧只能在 Finished 后发送。

客户端 GTA 校验包括 token 验证结果、nonce、TLS exporter 绑定、证明类型及策略状态。未全部通过，不发送 Finished 或业务请求。服务端收到 Finished 是状态同步，不构成客户端身份认证，也不证明对端实际执行了验证。

RATLS 仅 TLS 1.3，关闭恢复、票据和 0-RTT。每条连接证明一次，`connection_ttl_secs` 从证明成功起计时；到期不再接纳新请求，已有请求在操作期限内完成后重建 TLS 并重新证明。30 秒心跳维持空闲连接，server 等待下一帧首字节最多 90 秒。

客户端建连失败按 5、10、30、30… 秒后台重试；新请求也可触发建连。只重试建连，不重试业务请求。请求已经发出但结果丢失时返回 502 `response_unknown`；不把它当成未执行的确认。

server 按 `upstream_timeout_secs` 限制整个下游往返，超时返回 504 `upstream_timeout`；连接失败、无效响应、超大响应返回 502 `upstream_failure`。下游返回的 HTTP 状态（包括 4xx/5xx/3xx）直接传回，不跟随重定向。每次下游调用建立独立连接，无请求重试或 HTTP 代理环境变量介入。

入口完整读取正文后放入有界等待队列，最长等待结果时间为 client 的 `timeout_secs`，超时返回 504 `proxy_timeout`。已取消/超时且尚未转发的请求会跳过；已经开始的调用不保证撤销。证明失败返回 503，HTTP 请求正文过大返回 413。取得最终响应后，入口响应写回另有独立的 client `timeout_secs` 期限；超时直接关闭连接并释放连接名额和正文缓冲。已发送响应不能再次改写为错误状态。详见 README 错误表。

## 模块与内存

`common::http_proxy` 管理 HTTP 元数据、连接级头处理及固定 origin 下游调用；`core::client` 负责证明和已证明连接上的请求响应；`core::client_service` 提供 HTTP/HTTPS 入口及串行连接调度；`core::server` 负责证明证据采集和转发。

帧与自有正文缓冲使用 `SensitiveBytes`（`Zeroizing<Vec<u8>>`），HTTP body 通过 `Bytes::from_owner` 接管该缓冲，不复制正文；最后一个引用释放、错误或取消时清零。HTTP 头、依赖库、TLS/内核缓冲及外部服务的副本不在此保证内。代理有界缓冲但不是流式实现，内存随正文上限和并发数增长。
