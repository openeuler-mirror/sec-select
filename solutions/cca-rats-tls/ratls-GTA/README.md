# RATLS

通过远程证明后才转发业务请求的 HTTP 反向代理，保留请求方法、路径、查询参数和正文，并返回下游真实响应。

```text
用户 → HTTP(S) client → TLS 1.3 + GTA 远程证明 → RATLS server → 下游服务
```

## 构建与打包

需要 Rust 2024 工具链；测试还需要 OpenSSL、curl 和本地 socket 权限。

```bash
cargo build --release --locked
cargo test --all-targets --locked

# RPM：在目标发行版上执行，需要 rpm、rpmbuild
./scripts/build-rpm.sh
# 输出：dist/<arch>/ratls-<version>-<release>.<arch>.rpm
```

也可直接安装构建结果：

```bash
sudo ./scripts/install.sh
```

安装目录为 `/etc/ratls/`，安装脚本和 RPM 均附带证书、配置和 systemd 服务；保留已有配置，不自动启动服务。

## 部署配置

完整配置见 [server.yaml](config/server.yaml) 和 [client.yaml](config/client.yaml)。安装后编辑 `/etc/ratls/` 下对应文件：

| 位置 | 配置项 | 默认值 / 需要填写的内容 |
|---|---|---|
| server | `listen` | `0.0.0.0:31443` |
| server | `upstream_url` | 下游服务地址，如 `http://127.0.0.1:8080`，不含业务路径 |
| server | `agent_socket` | `/var/run/attestation_agent.sock`，需授予 ratls 用户访问权限 |
| client | `server` | `ratls.local:31443`，将域名解析到服务端 IP |
| client | `http.listen` | `0.0.0.0:10080`；仅本机调用时改为 `127.0.0.1:10080` |
| client | `gta.url` / `gta.user_id` | GTA 地址和租户 ID，必须替换模板占位值 |
| 两端 | `attester_type` | 默认 `virt_cca`，也支持 `tpm`，两端必须一致 |

server 与 agent 部署在同一受信任 guest；client 无需本地 agent。GTA 使用私有 HTTPS 证书时配置 `gta.ca`；使用系统信任证书或 HTTP 时删除模板中的该项。GTA 开启 API-key 鉴权时，按客户端模板配置环境变量。

## 证书

[config/certs/](config/certs/) 已提供本次临时部署使用的证书，安装后路径与配置一致：

| 文件 | 用途 |
|---|---|
| `/etc/ratls/certs/server-chain.pem` | 服务端证书 |
| `/etc/ratls/certs/server-key.pem` | 服务端私钥，由服务端单独配置，不随仓库或安装包分发 |
| `/etc/ratls/certs/tls-ca.pem` | 客户端信任证书，与服务端证书内容相同 |

向客户端单独导出证书时，只复制 `tls-ca.pem`，无需导入 openEuler 系统信任库。保留 `ratls.local` 并修改 DNS/hosts 即可更换服务端 IP；直接填写 IP 时，必须属于证书 SAN。

内置证书有效期至 **2029-02-14 01:59:44 UTC**。仓库和安装包只包含公开证书；客户端无需服务端私钥。正式部署应更换这组临时凭据。

## 启动与调用

配置完成后，在对应机器启动服务：

```bash
# 服务端
sudo systemctl enable --now ratls

# 客户端
sudo systemctl enable --now ratls-client

# 调用：将 /your/api 换成下游实际接口
curl -H 'Content-Type: application/json' \
  --data-binary @request.json http://127.0.0.1:10080/your/api
```

查看日志：`journalctl -u ratls -f` 或 `journalctl -u ratls-client -f`。

默认入口为 HTTP，无用户鉴权，适用于本机或受控网络；HTTPS 入口配置见客户端模板。请求与响应完整缓冲，不支持 SSE 实时流、WebSocket 或 CONNECT，也不会自动重试业务请求。

## 更多说明

- [运行、错误码与部署细节](docs/operations.md)
- [Docker / Compose / Kubernetes 客户端部署](docs/client-container.md)
- [协议说明](docs/protocol.md)
- [代理联调记录](docs/proxy-test.md)
