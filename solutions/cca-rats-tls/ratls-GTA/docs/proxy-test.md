# 虚拟机 fake HTTP 服务联调

## 测试环境

本次使用虚拟机 `192.168.100.10` 的真实 TPM 和已有 GTA agent，在独立目录和端口启动测试服务：

| 组件 | 地址或名称 |
|---|---|
| fake HTTP 下游 | 虚拟机 `127.0.0.1:18080` |
| RATLS test server | `192.168.100.10:19443` |
| RATLS test client | 本机 `https://127.0.0.1:18443` |
| 本机容器 | `ratls-proxy-test-client` |
| 测试镜像 | `ratls-proxy-test:20261111` |
| 两端测试目录 | `/tmp/ratls-proxy-test-20261111` |
| 虚拟机临时 systemd 服务 | `ratls-proxy-test-server`、`ratls-proxy-test-fake` |

现有虚拟机 `ratls.service`（9443）和 agent 保持运行。fake 只模拟下游业务接口，不模拟远程证明。源码位于 `scripts/fake-http-service.py`。

GTA 运行于 Docker Desktop 的 Linux host 网络，测试容器通过 bridge 网关 `172.17.0.1:30443` 访问；容器内配置 `ratls.local → 172.17.0.1`，按 GTA 证书中的 `ratls.local` SAN 验证。这里的网关是本次机器实际值，换环境应先检查 `docker network inspect bridge`，不要直接照搬。

## 实测结果

2026-11-11 已完成真实虚拟机端到端联调，使用真实 TPM、agent 和 GTA。8 项代理测试全部通过：

| 测试 | 实际结果 |
|---|---|
| `/health` | 200，返回 fake 服务标识 |
| PATCH `/echo/demo?a=1&b=2` | 200，method、URI、业务头和正文一致 |
| `/echo/a/../b?x=%2f&x=2` | 200，原始路径与查询参数未被归一化 |
| `/v1/chat/completions` | 200，收到固定 fake chat 回答 |
| `/not-found` | 404，原样返回下游错误正文 |
| `/slow` | 约 2 秒返回 504 `upstream_timeout` |
| 停止 fake 后访问 `/health` | 502 `upstream_failure` |
| 恢复 fake 后访问 `/health` | 200 |

包含初次健康检查在内共 9 次代理响应，client 日志只有一次 `remote attestation verified`，确认同一连接复用了证明。fake 已恢复，测试容器和虚拟机两个测试服务保留运行，方便重复调用；原有 `ratls.service` 和 agent 均保持 active。

本机结果文件：`/tmp/ratls-proxy-test-20261111/results.json`；验证日志：`/tmp/ratls-proxy-test-20261111/client-verified.log`；自动检查脚本：`/tmp/ratls-proxy-test-20261111/check-proxy.py`。

## 测试租户与证书

当前 GTA 原先缺少虚拟机 TPM 的背书 CA。经用户明确授权，已将虚拟机现有 `/root/tpm/test-ca.crt` 的公有证书登记到独立测试租户，未关闭验证或修改既有租户：

- 租户：`ratls-proxy-test-20261111`。
- 证书 ID：`d01e1b63c9c05f018edd7c5ce9df9968`。
- 类型：`tpm`；查回确认 `is_default=false`。
- CA SHA-256：`D5:DC:22:9B:CB:1C:CF:65:3F:30:EC:84:86:46:4D:49:35:0B:C0:3B:34:9D:38:82:17:68:50:B7:28:E6:84:E7`。

该 CA 已验证能签发虚拟机当前 AK 证书；私钥没有复制。证书记录为重复测试保留，仅停止测试服务不会删除它，彻底清理时需在上述租户中删除该证书 ID。

## 通过代理测试

在本机执行。HTTPS 测试证书有效期为 7 天，测试文件在 `/tmp`，机器重启或清理临时目录后可能需要重新部署。

```bash
TEST_CA=/tmp/ratls-proxy-test-20261111/certs/https.pem
TEST_URL=https://127.0.0.1:18443

# 1. 正常访问：预期 HTTP 200，service=ratls-fake。
curl --noproxy '*' --cacert "$TEST_CA" -i "$TEST_URL/health"

# 2. 方法、URI、查询参数、业务头和正文回显：预期 HTTP 200。
curl --noproxy '*' --cacert "$TEST_CA" -i -X PATCH \
  -H 'Content-Type: application/json' -H 'X-Test: proxy-demo' \
  --data-binary '{"hello":"ratls"}' \
  "$TEST_URL/echo/demo?a=1&b=2"

# 3. 模拟 chat 调用：预期 HTTP 200，choices 中返回固定 fake 回答。
curl --noproxy '*' --cacert "$TEST_CA" -i \
  -H 'Content-Type: application/json' \
  --data-binary '{"model":"fake","messages":[{"role":"user","content":"hello"}]}' \
  "$TEST_URL/v1/chat/completions"

# 4. 不存在的接口：预期保留下游 HTTP 404 和 not_found 正文。
curl --noproxy '*' --cacert "$TEST_CA" -i "$TEST_URL/not-found"

# 5. 下游延迟 5 秒，server 等待期限 2 秒：预期 HTTP 504 upstream_timeout。
curl --noproxy '*' --cacert "$TEST_CA" -i "$TEST_URL/slow"
```

第 2 项应返回：

```json
{"method":"PATCH","uri":"/echo/demo?a=1&b=2","content_type":"application/json","test_header":"proxy-demo","body":"{\"hello\":\"ratls\"}"}
```

## 服务未启动与恢复

只停止本次创建的 fake 服务，然后通过相同 client 调用。完成后恢复 fake：

```bash
ssh -i /root/.ssh/ratls_tpm root@192.168.100.10 \
  'systemctl stop ratls-proxy-test-fake'

# 预期 HTTP 502 upstream_failure；不是 404。
curl --noproxy '*' --cacert "$TEST_CA" -i "$TEST_URL/health"

ssh -i /root/.ssh/ratls_tpm root@192.168.100.10 \
  'systemd-run --unit=ratls-proxy-test-fake --property=User=ratls /usr/bin/python3 /tmp/ratls-proxy-test-20261111/fake-http-service.py --port 18080'

# 预期再次返回 HTTP 200。
curl --noproxy '*' --cacert "$TEST_CA" -i "$TEST_URL/health"
```

这些是 transient systemd unit，停止并卸载后用 `systemd-run` 重新创建。若 unit 仍在 systemd 中，则可以用 `systemctl start ratls-proxy-test-fake`。

## 异常场景实测

2026-11-11 在同一独立测试环境执行。这里的入口并发限制属于 client 等待转发的 HTTP 请求容量；server 没有业务消息队列、消费 socket 或入队确认。

| 场景 | 实际结果 |
|---|---|
| 请求正文超过 1 MiB | 413 `body_too_large`，未调用下游 |
| 请求正文一直未发完 | 约 30 秒后返回 408 `body_timeout`，未调用下游 |
| WebSocket Upgrade / CONNECT | 501 `unsupported_protocol`，未调用下游 |
| 星号形式请求目标 `*` | 400 `invalid_request_metadata`，未调用下游 |
| 下游响应正文超过 1 MiB | 502 `upstream_failure` |
| 下游收到请求后直接断连 | 502 `upstream_failure` |
| 下游返回非法 HTTP 响应 | 502 `upstream_failure` |
| 下游返回 500 | 保留 500 和 `fake_internal_error` 正文 |
| 下游返回 302 | 保留 302，没有跟随重定向 |
| 下游耗时超过 2 秒 | 504 `upstream_timeout` |
| 10 个并发慢请求 | 5 个因入口繁忙返回 503，5 个到达下游后超时返回 504 |
| 测试 RATLS server 停止，已建连接再次使用 | 502 `response_unknown` |
| 测试 RATLS server 持续不可达 | 503 `server_unavailable` |
| 测试 RATLS server 恢复 | 新证明完成后返回 200 |
| client 使用没有 TPM CA 的测试租户 | 503，日志 `gta_http_400`，下游调用数为 0 |
| client 使用与 server 证书 SAN 不匹配的主机名 | 503，日志 `tls_hostname_mismatch`，下游调用数为 0 |
| GTA 不可达 | 503，日志 `io_ConnectionRefused`，下游调用数为 0 |
| curl 使用错误的入口 CA | TLS 校验失败（退出码 60），下游调用数为 0 |

通过 fake 的 `/stats` 计数核实，超大响应、断连、非法响应、500、302、超时这些请求各只调用下游一次。入口拒绝的请求和证明失败的请求均没有到达下游。负向 client 使用临时容器，测试结束即删除，没有修改 GTA 的信任配置。全部异常测试结束后的健康请求返回 200，正式 RATLS、agent、测试 server 与 fake 四项服务均为 active。

注意：`#fragment` 不属于正常 HTTP 路径。用原始请求目标强行发送 `/bad#fragment` 时，当前 HTTP 库在解析阶段移除 fragment，下游收到 `/bad` 并返回 404；该情况不作为代理返回 400 的保证。需要在路径中传递字面量 `#` 时使用 `%23`。

异常测试结果文件：`/tmp/ratls-proxy-test-20261111/error-results.json`。测试脚本：`/tmp/ratls-proxy-test-20261111/check-errors.py`，会短暂停止并恢复独立测试 server，不操作正式服务。

## 证明失败时是否能建立代理通道

针对这一问题额外使用无 TPM 背书 CA 的租户 `ratls-proxy-negative-no-ca-20261111` 启动临时 client，访问 `/health`、`/echo/proof-denied` 和 `/v1/chat/completions`。三个请求均返回 503 `server_unavailable`。

日志确认 TLS 握手已完成，但真实 GTA `/attest` 返回 400；没有 `remote attestation verified` 或 `RATLS connection established and attestation verified`。fake 计数在这三个请求前后均为 19，即业务转发次数为 0。作为对照，使用已配置信任 CA 的正常 client 在测试前后都返回 200。临时负向容器已删除。

结论：当前标准 client 可以先建立用于证明交换的 TLS 连接，但只有证明通过后才获得可发送业务请求的代理连接。该结论针对当前 client 的验证与转发流程，不代表 server 对客户端进行身份认证。

原始结果：`/tmp/ratls-proxy-test-20261111/proof-gate-result.json`；日志：`/tmp/ratls-proxy-test-20261111/proof-gate-client.log`。

## 查看证明与服务日志

```bash
docker logs --tail 50 ratls-proxy-test-client
ssh -i /root/.ssh/ratls_tpm root@192.168.100.10 \
  'journalctl -u ratls-proxy-test-server -n 50 --no-pager'
```

client 日志应出现 `remote attestation verified attester="tpm"` 和 `RATLS connection established and attestation verified`，之后多次请求仅记录响应。测试连接有效期为 300 秒，到期或断线后重新证明。

## 测试完成后停止

```bash
docker stop ratls-proxy-test-client
docker rm ratls-proxy-test-client
ssh -i /root/.ssh/ratls_tpm root@192.168.100.10 \
  'systemctl stop ratls-proxy-test-server ratls-proxy-test-fake'
```

以上操作只针对本次测试实例，不停止现有 `ratls.service` 或 agent。
