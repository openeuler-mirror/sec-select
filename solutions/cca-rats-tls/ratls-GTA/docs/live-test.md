# 2026-10-31 实际环境联调

> 历史记录：本文描述改为 HTTP 代理之前的消息队列版本。旧 `send`、`receive`、`/messages` 和消费 socket 操作不适用于当前版本；当前代理验收见 README 与集成测试。

## 环境与安装

- 本地：在线 GTA `https://127.0.0.1:8443`，租户 `test_01`，沿用部署中已有的 CA；API key 鉴权未启用。
- 服务端：`192.168.100.10:9443`，x86_64，已有 GTA agent 仅启用 TPM，因此本次两端显式配置 `attester_type: tpm`。
- RATLS 代码仍默认 `virt_cca`。本次结果证明 TPM 路径可用，不代表已完成 VirtCCA 硬件测试。
- 本地和远端二进制：`/etc/ratls/bin/ratls`；配置：`/etc/ratls/`；证书：`/etc/ratls/certs/`。
- 远端 `ratls.service` 已启动并设置开机启动；本地只安装客户端和 unit，没有启动本地 RATLS 服务。
- 远端 TLS 使用专用联调 CA 签发的 30 天证书，SAN 包含 `192.168.100.10`，客户端按 IP 严格校验。未关闭 TLS 验证。

agent 原配置的 UDS 为关闭。经用户确认后，将 `/etc/attestation_agent/agent_config.yaml` 中 `uds_enable` 改为 `true`，重启 agent；备份为同目录 `agent_config.yaml.before-ratls`。socket 为 `/var/run/attestation_agent.sock`。没有修改 GTA 源码、现有 TCP 监听或证明策略。

## 非 root 运行

后续已切换为专用系统用户 `ratls`（无登录 shell），systemd 的 `User`/`Group` 均为 `ratls`。agent 继续由 root 运行。

- 创建专用组 `ratls-agent`，ratls 为其成员；agent 的 `uds_socket_gid` 改为该组 GID，socket 权限仍为 `0660`。修改前备份为 `/etc/attestation_agent/agent_config.yaml.before-ratls-nonroot`。
- `/etc/ratls/server.yaml` 和 `certs/server-key.pem` 为 `root:ratls`、`0640`；证书目录为 `root:ratls`、`0750`。服务可读但不可改写。
- CA 私钥保持 `root:root`、`0600`，ratls 无法读取。
- systemd 创建 `/run/ratls` 为 `ratls:ratls`、`0700`；消费 socket 为 `ratls:ratls`、`0600`。
- 重启 agent 和 RATLS 后，进程实际用户为 ratls。本地客户端、远端服务端与远端读取命令均以 ratls 用户运行，真实 TPM/GTA 数据往返通过。

从 root 管理终端可用 `runuser -u ratls -- /etc/ratls/bin/ratls receive --socket /run/ratls/consumer.sock` 验证业务读取。其他业务用户需单独授权消费接口。

## 结果

1. 本机 GTA HTTPS challenge 返回 200。
2. 远端 systemd unit 验证通过，服务为 active、enabled。
3. 本地客户端完成 TLS、nonce 获取、远端 TPM 证据采集、在线 attest 和 token/verify，发送文本成功。
4. 远端从 `/run/ratls/consumer.sock` 读出的文本与发送文本一致。
5. `systemctl stop ratls` 后消费者 socket 清理成功；重新启动服务成功。
6. 重启后再次发送 16 KiB 二进制数据，读取后逐字节比较通过；SHA-256 均为：

```text
a1f259d4365ed4320c377ce26f5c8c56dcdc9a89e7b641bfd8eabfbbeac86654
```

## 重复操作

在本地发送（配置已指向远端及本机 GTA）：

```bash
/etc/ratls/bin/ratls send --config /etc/ratls/client.yaml --data 'hello'
```

在 `192.168.100.10` 上读取及管理服务：

```bash
/etc/ratls/bin/ratls receive --socket /run/ratls/consumer.sock
systemctl status ratls --no-pager
journalctl -u ratls -f
systemctl restart ratls
```

需要撤销 agent UDS 变更时，确认没有其他依赖后恢复备份并重启 agent。服务重启会丢弃所有尚未消费的内存消息。

# 2026-11-06 TPM 长连接与 HTTPS client 联调

## 环境和隔离

本次直接使用已有 TPM 设备、GTA agent 和重新编译的 GTA 服务，没有模拟证明结果。

- GTA：`https://127.0.0.1:8443`，租户 `test_01`；TLS 1.3 challenge 返回 200，沿用已有 CA，未关闭证书验证。
- TPM 主机：`192.168.100.10`，存在 `/dev/tpm0`、`/dev/tpmrm0`，agent UDS 为 `/var/run/attestation_agent.sock`。
- 新版 RATLS server 使用独立的 `19443` 端口、临时消费 socket 和 transient systemd unit，以 `ratls` 用户运行；`max_connections: 1`、`max_queue_messages: 8`。
- 本机 HTTPS client 入口为 `https://127.0.0.1:18443/messages`，`connection_ttl_secs: 300`，使用独立临时 HTTPS 证书并严格校验。
- 测试未覆盖或重启原 `ratls.service`（9443），未修改 agent/GTA 配置。原远端安装仍使用旧二进制和 `max_queue_bytes` 配置，本次未执行正式升级。
- 经用户授权，为 TPM 主机添加专用 SSH 公钥，本地私钥为 `/root/.ssh/ratls_tpm`，保留原有 authorized_keys。

Release 二进制 SHA-256：

```text
1ea3efaa3cd23703b28d2722edcbf3b9d00d000c0902d50f324848e4dc190f82
```

## 结果

整轮主测试耗时 324.4 秒，全部通过；无需修改 RATLS 代码。

| 检查 | 实际结果 |
|---|---|
| 首次 TPM 证明 | 在线 GTA attest、token verify 及连接绑定检查通过 |
| HTTPS 文本透传 | 19 字节中文文本，HTTP 200，下游字节完全一致 |
| HTTPS 二进制透传 | 16 KiB、1 MiB 消息，HTTP 200，下游逐字节比对一致 |
| 长连接复用 | 上述三条消息共用一次远程证明 |
| 心跳保活 | 空闲超过 100 秒后仍能发送，远超 server 的 90 秒空闲期限，证明次数仍为 1 |
| 有效期轮换 | 首次证明后约 300.2 秒完成第二次 TPM 证明；轮换后消息完整到达 |
| server 连接上限 | 一条已连接的 client 占满名额后，新 sender 明确报告 `server_connections_full` |
| HTTPS 满额响应 | 第二个 client 返回 HTTP 503 `connections_full` |
| server 停止 | 使用断开的连接发送返回 HTTP 502 `delivery_unknown`；下一次请求重连失败返回 HTTP 503 `server_unavailable` |
| 自动退避 | 依次记录 `retry_secs=5`、`10`、`30`；前两个实测重试间隔约 5.012 秒和 10.004 秒 |
| 请求提前重连 | server 恢复后，在已调度的 30 秒等待结束前收到请求，立即完成新证明并发送成功 |
| 无业务请求时恢复 | 再次中断并恢复测试 server，不提交新业务请求，client 在后台完成新证明；之后发送成功 |
| 消息大小限制 | 超过 client 配置上限返回 HTTP 413 `message_too_large` |
| 最小有效期 | 设置 299 秒时 client 服务拒绝启动，退出码为 1 |

轮换日志（转换为香港时间）：首次证明通过为 `10:19:36.697`，到期轮换为 `10:24:36.678`，新连接通过证明为 `10:24:36.842`。计时精度受 Tokio 定时器和系统时钟影响。

16 KiB 测试消息 SHA-256 与上次联调相同：

```text
a1f259d4365ed4320c377ce26f5c8c56dcdc9a89e7b641bfd8eabfbbeac86654
```

本次主要验证功能与连接生命周期，没有做带宽饱和测试，不据此承诺跑满网速。

## 清理和原始记录

本机 HTTPS 测试进程、额外满额测试 client、远端 transient RATLS unit 均已停止；原 `ratls.service` 和 `attestation_agent.service` 仍为 active。临时配置、二进制和日志保留用于排查，未安装为正式服务。

- 本机目录：`/tmp/ratls-tpm-live-33pqrzoy/`，包含 `results.json`、`negative-results.json`、`client.log`、`server.log` 及临时配置。
- 远端目录：`192.168.100.10:/tmp/ratls-tpm-live-33pqrzoy/`。
- 本机测试脚本：`/tmp/ratls_tpm_live.py`、`/tmp/ratls_tpm_negative.py`；脚本使用当时的临时目录和端口，重跑前应按新环境调整。

# 2026-11-06 50 MiB / 100 MiB 大消息测试

继续使用真实 TPM、agent 和 GTA，独立 server 端口 `19443`、HTTPS client 端口 `18443`。两端 `max_message_bytes` 均设为 `134217728`（128 MiB），client/server 的队列容量均设为 1，保留 `timeout_secs: 30` 和 `connection_ttl_secs: 300`。消费命令同时指定 `--max-message-bytes 134217728`。

发送不可压缩的随机二进制文件，HTTPS 返回入队成功后，通过远端 Unix socket 消费到文件，核对文件长度与 SHA-256：

| 大小 | 字节数 | HTTPS 到 server 入队耗时 | 单次有效速率 | 下游消费及哈希耗时 | 结果 |
|---|---:|---:|---:|---:|---|
| 50 MiB | 52,428,800 | 0.244537 秒 | 204.47 MiB/s | 0.231 秒 | HTTP 200，长度及 SHA-256 一致 |
| 100 MiB | 104,857,600 | 0.187016 秒 | 534.71 MiB/s | 0.334 秒 | HTTP 200，长度及 SHA-256 一致 |

两个消息在同一 RATLS 长连接中发送，总共仅完成一次 TPM 证明。单次速率由消息字节数除以 curl `time_total` 得到，包含本机 HTTPS 请求至 server 入队确认，不包含下游消费；这是本机到本地虚拟机环境的单次测量，存在预热和调度差异，不代表物理网络带宽或稳态吞吐量。

- 50 MiB SHA-256：`f1775e5dac2703722178d31291b0c375b643a342976109118603b9bb667010c6`。
- 100 MiB SHA-256：`7235521a5a31e8f3d939a505e7df646e6a70704c2174dba46d2dc47322d00168`。
- client 峰值 RSS（`VmHWM`）：144,272 KiB，约 140.9 MiB。
- server systemd cgroup `MemoryPeak`：107,315,200 字节，约 102.3 MiB；它与进程 RSS 的统计口径不同。

当前实现完整缓冲一条消息；使用大消息时需要同时规划队列容量和内存，不是磁盘流式转发。本次仅调整临时测试配置，仓库默认单条 16 MiB 及已安装服务配置保持原值。

测试进程已停止，原 RATLS/agent 服务仍为 active。原始结果、配置和日志保存在本机 `/tmp/ratls-tpm-large-lhtuusaq/`；下游文件保存在 `192.168.100.10:/tmp/ratls-tpm-large-lhtuusaq/`。测试脚本为 `/tmp/ratls_tpm_large.py`。

# 2026-11-07 Docker client 与正式 TPM systemd 服务联调

本次升级 TPM 主机 `192.168.100.10` 上正式安装的 `ratls.service`，监听 `9443`，不再使用临时服务端。先备份旧二进制、服务端配置和 unit，再更新 release 二进制与仓库中的服务端 unit；保留原 TPM 配置、TLS 证书、agent 及 socket 权限。服务仍以 `ratls` 用户运行并设置开机启动。

- 服务端备份：`192.168.100.10:/etc/ratls/backups/docker-tpm-20261107T025433Z/`。
- 已安装服务端二进制 SHA-256：`40311138d7160d61ee72302586ded2e6cf48c1f3a2da933febbbf47a44cc81fa`。
- 本地镜像：`ratls-client:local`，容器：`ratls-client-tpm`，UID/GID 为 `10001:10001`，只读文件系统、移除全部 capabilities。
- 容器配置：`/etc/ratls/docker-client/client.yaml`；专用证书和 CA 位于同目录 `certs/`。HTTPS 联调证书有效期为 30 天，SAN 包含 `localhost` 和 `127.0.0.1`。
- 原始记录：`/tmp/ratls-docker-tpm-20261107-105426/`；验证脚本：`/tmp/ratls-docker-tpm-live.py`。

## Docker 网络和启动方式

本机 Docker daemon 是 Docker Desktop。首次使用 host 网络、监听 `127.0.0.1:18443` 时，容器能连接真实 GTA 并完成 TPM 证明，但当前终端访问 client 入口被拒绝。因此最终使用 bridge 网络和显式回环端口映射。

GTA 的既有证书仅包含 `localhost`、`127.0.0.1`，因此将容器的 `localhost` 附加解析至 `host-gateway`，配置 `gta.url: https://localhost:8443`，不关闭证书验证。client 在容器内监听 `0.0.0.0:18443`，避免 `localhost:8443` 请求先命中 client 自身。首次 bridge 测试监听 `8443` 时，证书校验正确拒绝了这个错误目标。

本次容器通过以下命令启动；容器仍在运行时不要重复创建同名容器：

```bash
docker run -d --name ratls-client-tpm \
  --restart unless-stopped \
  --network bridge --add-host localhost:host-gateway \
  -p 127.0.0.1:18443:18443 \
  --read-only --cap-drop ALL --security-opt no-new-privileges:true \
  --stop-timeout 15 \
  --log-opt max-size=10m --log-opt max-file=3 \
  --mount type=bind,src=/etc/ratls/docker-client/client.yaml,dst=/etc/ratls/client.yaml,readonly \
  --mount type=bind,src=/etc/ratls/docker-client/certs,dst=/etc/ratls/certs,readonly \
  ratls-client:local
```

这一组地址解析配置用于已有本机 GTA 证书。生产部署应使用容器可达的 GTA 正式域名及其匹配证书。

## 实际消息验证

未模拟 TPM、agent 或 GTA。客户端使用 TLS 1.3，严格验证 RATLS server、GTA 和本地 HTTPS 入口的证书。

| 检查 | 实际结果 |
|---|---|
| Docker client 的首次真实 TPM 证明 | GTA challenge、attest、token verify 和连接绑定通过 |
| 中文文本 | 42 字节，HTTP 200，远端消费 socket 读出内容逐字节一致 |
| 16 KiB 二进制 | HTTP 200，远端内容及 SHA-256 一致 |
| 1 MiB 随机二进制 | HTTP 200，远端内容及 SHA-256 一致 |
| 上述三条消息复用连接 | 仅完成一次远程证明 |
| 空闲 100 秒后发送 | HTTP 200，远端内容一致，仍只有一次证明，心跳成功保持连接 |
| 重启正式 ratls.service | Docker client 自动重新证明，恢复后 HTTP 200，远端消费内容一致 |

结束时远端 `ratls.service` 为 active、enabled，`attestation_agent.service` 为 active；本地 `ratls-client-tpm` 为 running，配置了 `unless-stopped` 重启策略。保留这组服务和容器供后续使用，所有本次入队的测试消息均已消费。

1 MiB 消息 SHA-256：`f7800d192f9f1b3f1a91356ce0c702ee49d21e5032f84efc2192c76445f8e1b9`。

可继续使用保留的容器进行验证：

```bash
docker logs --tail 30 ratls-client-tpm
curl --cacert /etc/ratls/docker-client/certs/https.pem \
  -H 'Content-Type: application/octet-stream' \
  --data-binary 'hello from Docker client' \
  https://127.0.0.1:18443/messages
ssh -i /root/.ssh/ratls_tpm root@192.168.100.10 \
  'runuser -u ratls -- /etc/ratls/bin/ratls receive --socket /run/ratls/consumer.sock'
```

`queued` 表示服务端入队；最后一条命令才读取并核对实际业务内容。该入口无用户认证，仅发布到本机回环地址。
