# 运行与部署参考

## 代理行为

server 配置 `upstream_url: http://127.0.0.1:8080` 时，请求 `http://client.example.com:10080/foo/bar?a=1` 会转发到 `http://127.0.0.1:8080/foo/bar?a=1`。请求方法、路径、查询参数、业务请求头和正文保留；目标主机和端口由 server 配置决定。URI 不做 URL join、点路径归一化或查询参数重排。

- 返回下游真实状态码、业务响应头和正文，包括 404、302、重复 `Set-Cookie` 和二进制数据；不跟随重定向。
- `Host` 按下游 origin 生成，`Content-Length` 按正文重建或按无正文响应语义处理。移除连接级头、`Connection` 指定的头、代理认证头；`Expect` 在入口处理后不向下游转发。
- 普通请求与响应均完整缓冲。一条 RATLS 连接同时处理一个请求；并发入口请求有界等待。第一版不支持 SSE 实时流式输出、WebSocket、CONNECT、HTTP trailers 或 HTTP/2 入口。
- 每次下游调用使用新的 HTTP/1.1 连接，不自动重试业务请求。没有消息持久化、入队确认或消费 socket。
- 入口支持 HTTP/HTTPS，RATLS 链路仅 TLS 1.3；GTA 与下游地址支持 HTTP/HTTPS。使用 HTTPS 时验证证书，下游可配私有 CA。

## 错误、超时与连接生命周期

下游 HTTP 错误原样返回。代理自身产生的错误正文为 `{"status":"原因"}`：

| HTTP | 原因 | 含义 |
|---|---|---|
| 400 | `invalid_request_metadata` / `invalid_body` | 请求格式或元数据不符合限制 |
| 408 | `body_timeout` | 接收入口正文超时 |
| 413 | `body_too_large` | 入口正文超过上限 |
| 501 | `unsupported_protocol` | CONNECT 或协议升级不支持 |
| 502 | `upstream_failure` | 下游连接失败、协议错误或响应过大 |
| 502 | `response_unknown` | RATLS 连接故障，无法确定下游处理结果 |
| 503 | `server_unavailable` / `connections_full` / `client_busy` | 证明或建连失败、server 满额、入口等待容量已满 |
| 504 | `upstream_timeout` / `proxy_timeout` | 下游超时，或入口等待处理结果超时 |

入口正文读取有独立的 `timeout_secs`；读完后等待结果（包含等待队列、可能的建连和证明、业务往返）也最多 `timeout_secs`。取得响应后，入口响应写回另有独立的 `timeout_secs` 期限；调用者不读取导致写回超时时关闭连接并释放容量，已开始发送的响应无法再改成 504。超时的待处理请求会被跳过；已经发往下游的请求可能继续完成。502/504 不表示业务一定未执行，调用方应按业务幂等性决定是否重试。

client 复用通过证明的连接，每 30 秒发送心跳；断线后重新 TLS 握手并证明。后台建连重试间隔为 5、10、30、30… 秒，新请求也可触发建连。`connection_ttl_secs` 从证明通过起计时，默认 86400 秒、至少 30 秒；到期后不接纳新请求，已有请求可在操作期限内结束，再重连重新证明。

每个 client 同时只有一个 RATLS 请求在途，最多 `max_pending_requests` 个请求等待。server 最多接受 `max_connections` 条连接，连接之间可以并发调用下游。没有全局请求顺序保证。内存使用随正文上限、等待请求数及 server 连接数增长，依赖库和临时副本也占内存；按部署资源配置这些上限。关闭服务会中断在途及等待请求，不保证排空。

## 安装与部署

```bash
sudo ./scripts/install.sh
# 配置域名解析、GTA、agent 权限和 upstream_url 后：
sudo systemctl enable --now ratls
sudo systemctl enable --now ratls-client
journalctl -u ratls -f
journalctl -u ratls-client -f
```

脚本安装到 `/etc/ratls/`，使用无登录 shell 的系统用户 `ratls`；重复安装保留已有配置，不自动启动或重启服务。可传入二进制路径，也可通过 `DESTDIR` 暂存安装。私钥建议 `root:ratls`、`0640`，证书目录 `0750`。

仓库 `config/certs/` 仅提供本次部署的公开自签名证书。安装脚本和 RPM 将 `server-chain.pem`、`tls-ca.pem` 安装到 `/etc/ratls/certs/`，与配置路径一致；已有文件保留。安装脚本遇到已有服务端证书或私钥时，不再安装内置服务端证书，避免与已有私钥不匹配。客户端模板使用 `ratls.local:31443`，需通过 DNS 或 hosts 解析到实际服务端；也可使用证书 SAN 中的 IP。此证书不覆盖 `192.168.100.10`。

向客户端分发或导出时只复制 `config/certs/tls-ca.pem`（安装后为 `/etc/ratls/certs/tls-ca.pem`），无需导入系统信任库。该文件与 `server-chain.pem` 内容相同。有效期为 2026-11-12 01:59:44 UTC 至 2029-02-14 01:59:44 UTC。这组共享私钥已通过聊天提供，仅用于本次临时部署，正式部署应更换。仓库和 RPM 均不包含私钥；服务端须单独配置 `/etc/ratls/certs/server-key.pem`，客户端无需私钥。Docker 镜像仍通过挂载配置和证书使用，不内置私钥；GTA 与客户端 HTTPS 入口的证书另行配置。

server 与 GTA agent 应在同一受信任 guest，TLS 终止于 RATLS server。agent 必须启用 Unix socket 和所选证明插件，使用专用组授予 ratls 用户 socket 访问权限：

```bash
sudo groupadd --system ratls-agent
sudo usermod -aG ratls-agent ratls
getent group ratls-agent
```

在 agent 配置中将 `uds_socket_gid` 设为该 GID，`uds_socket_mode` 设为 `"660"`，启用 UDS 后重启 agent。RATLS 不需加入 root 组。

仅部署 client 的 Docker/Compose/Kubernetes 步骤见 [Client 容器部署说明](client-container.md)。RPM 可通过 `scripts/build-rpm.sh` 构建。部署模板不提供用户鉴权，应在既有受控网络/接入层管理访问权限。业务 `Authorization` 会作为业务请求头转发给下游。

## 日志与信任范围

YAML `log_level` 支持 `off/error/warn/info/debug/trace`；命令行 `--log-level` 覆盖 YAML。日志输出到 stderr，记录连接、证明阶段、状态和固定错误分类，不输出业务 URI、认证头或正文。

远程证明验证逻辑沿用现有实现：GTA 验证证据与 token，client 核对 nonce、TLS exporter 绑定及证明状态，通过后发送业务请求。GTA 的 HTTP 200 本身不代表证明通过。RATLS 不新增混淆服务的度量或业务策略；实际证明范围取决于 GTA 配置。

自有正文/帧缓冲使用 `SensitiveBytes`，HTTP body 直接持有该缓冲的所有权，最后一个引用释放时清零，不额外复制到普通正文缓冲；HTTP 元数据、依赖库、内核和外部服务的副本不在这一保证范围内。协议细节见 [docs/protocol.md](protocol.md)。
