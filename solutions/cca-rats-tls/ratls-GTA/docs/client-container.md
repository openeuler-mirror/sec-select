# Client 容器部署

以下示例使用 HTTPS 入口，部署 HTTP/HTTPS 转发客户端 `client-serve`。RATLS server 与在线 GTA 需已部署并可访问；client 无需本地 agent、TPM 设备、特权容器或 hostNetwork。镜像沿用项目的 `ratls` 二进制，默认仅启动 client，不部署 server。

## 配置和证书

从仓库根目录执行命令。复制 [client 配置模板](../config/client.yaml) 到部署机的 `/etc/ratls/client.yaml`，填写 `server`、`attester_type`、`gta.url` 和 `gta.user_id`。`gta.url` 支持 HTTP 和 HTTPS；使用 HTTP 时可删除 `gta.ca`。仓库模板默认使用 HTTP `0.0.0.0:10080`。本文示例采用 HTTPS：删除模板的 `http` 块，取消 `https` 块的注释，监听保持 `0.0.0.0:10443`。如果使用 HTTP，则保留 `http` 块，将下文容器端口映射、Service 和探针端口改为 `10080`，curl 使用 `http://` 且无需入口证书或 `--cacert`。RATLS server 的 CA 仍然需要。HTTPS 示例挂载后的路径为：

```text
/etc/ratls/client.yaml
/etc/ratls/certs/tls-ca.pem     # RATLS server CA
/etc/ratls/certs/https.pem      # client HTTPS 证书及中间证书链
/etc/ratls/certs/https-key.pem  # client HTTPS 私钥
/etc/ratls/certs/gta-ca.pem     # GTA 私有 CA；使用公共 CA 时可删除 gta.ca
```

`server` 域名/IP 必须匹配 server 证书 SAN；`https.pem` 的 SAN 必须覆盖调用者使用的 client 域名（Kubernetes 中例如 `ratls-client.ratls.svc.cluster.local`）。容器中的 `localhost` 指容器或 Pod 本身，不能用来访问宿主机或其他 Pod 的 server/GTA。两条出站连接都需要 DNS 和对应 TCP 端口可达。

默认不启用 GTA API key，也不要求 `ratls-client-gta` Secret。GTA 开启 API-key 鉴权时，取消配置中 `gta.api_key: GTA_API_KEY` 的注释，通过环境变量提供真实值；该配置保存环境变量名。Kubernetes 部署还需取消 Deployment 中 `env` 段的注释并创建对应 Secret。以下 API key 输入和 Secret 创建步骤仅在启用鉴权时执行。

镜像使用 UID/GID `10001:10001`。Docker bind mount 的配置、证书及其父目录必须允许该用户读取/遍历。例如将文件设为 `root:10001`、`0640`，证书目录设为 `root:10001`、`0750`；只调整专用于该 client 的文件。Kubernetes 通过 `fsGroup: 10001` 和 Secret 的 `0440` 权限提供读取访问。

## Docker

编译底座为 `rust:1.90-bookworm`，运行底座为 `debian:bookworm-slim`，两阶段均使用 Debian 12。ARM64 机器需要对应的 `linux/arm64` 镜像；镜像归档传到目标机器后，可通过 `docker load -i 镜像文件.tar.gz` 导入。

运行阶段在执行 APT 前，将 Debian 软件源和安全更新源切换至[中科大镜像](https://mirrors.ustc.edu.cn/help/debian.html)，再安装 `ca-certificates`。Rust 的 RsProxy 配置与 APT 源分别生效。

多阶段镜像从源码构建，运行层包含系统 CA，不包含部署配置、私钥或 API key。`.dockerignore` 仅允许构建所需文件进入上下文。仓库的 `.cargo/config.toml` 将 crates.io 替换为字节跳动 [RsProxy](https://rsproxy.cn/) 的 sparse 源，本地 Cargo 编译和 Docker 编译均使用该配置；Docker 编译阶段的 Rustup 工具链下载地址也配置为 RsProxy。需要可访问 RsProxy 和基础镜像仓库的构建环境：

```bash
docker build -t ratls-client:local .
read -rsp 'GTA API key: ' GTA_API_KEY
echo
export GTA_API_KEY
docker run -d --name ratls-client \
  --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges:true \
  --stop-timeout 15 \
  -p 127.0.0.1:10443:10443 \
  --mount type=bind,src=/etc/ratls/client.yaml,dst=/etc/ratls/client.yaml,readonly \
  --mount type=bind,src=/etc/ratls/certs,dst=/etc/ratls/certs,readonly \
  -e GTA_API_KEY \
  ratls-client:local
unset GTA_API_KEY
docker logs -f ratls-client
```

也可使用 Compose，API key 仍从当前环境读取：

```bash
read -rsp 'GTA API key: ' GTA_API_KEY
echo
export GTA_API_KEY
docker compose -f deploy/docker/compose.yaml up -d --build
unset GTA_API_KEY
docker compose -f deploy/docker/compose.yaml logs -f client
docker compose -f deploy/docker/compose.yaml down
```

Compose 支持通过 `RATLS_CLIENT_IMAGE`、`RATLS_CLIENT_CONFIG`、`RATLS_CLIENT_CERTS` 覆盖镜像名和宿主机路径；建议使用绝对路径。每次执行 `up` 时都应先设置 `GTA_API_KEY`，否则容器会得到空值，可能导致 GTA 认证失败；`logs`/`down` 无需设置。生产构建应将 Dockerfile 的基础镜像固定到已验证的版本或 digest。

默认只将入口发布到宿主机回环地址。需要远程访问时，将端口映射的 `127.0.0.1` 改为受信任网络的接口地址，并限制网络访问；该 HTTPS 入口没有用户认证。

### GTA 与 Docker 位于同一台机器

bridge 容器内的 `127.0.0.1` 指容器本身。访问宿主机 GTA 时，应使用容器可达的地址，并保证该地址匹配 GTA 证书 SAN。`host.docker.internal` 或 `host-gateway` 可以解决地址可达性，但不会改变证书校验要求。

本仓库的本机 GTA 联调证书只包含 `localhost` 和 `127.0.0.1`。实际 Docker Desktop 联调采用 `--add-host localhost:host-gateway`、`gta.url: https://localhost:8443`，并将 client 的 `https.listen` 设为 `0.0.0.0:18443`、端口映射设为 `127.0.0.1:18443:18443`。client 不监听容器内的 `8443`，避免 GTA 请求先命中 client 自身；地址解析中的宿主机网关随后用于访问真实 GTA。该方式仅用于这一组本机联调配置；生产环境应为 GTA 使用正式域名和匹配证书。

本次环境中 Docker daemon 运行在 Docker Desktop 虚拟机，`--network host` 配合容器监听 `127.0.0.1` 时，当前终端无法访问该监听端口；不能直接假设它与原生 Linux daemon 的 host 网络相同。具体命令和验证结果见 [实际环境联调记录](live-test.md)。

## Kubernetes

先将镜像推送到集群可拉取的仓库，并将 `deploy/k8s/deployment.yaml` 中的 `image` 改为对应版本。私有仓库还需配置 `imagePullSecrets`。镜像架构必须与节点一致；可在对应架构机器构建，或使用已配置的 Docker Buildx 多架构构建环境。

```bash
docker tag ratls-client:local registry.example.com/team/ratls-client:0.1.0
docker push registry.example.com/team/ratls-client:0.1.0
# 修改 deploy/k8s/deployment.yaml 中的 image 后执行：
kubectl create namespace ratls --dry-run=client -o yaml | kubectl apply -f -
kubectl -n ratls create configmap ratls-client-config \
  --from-file=client.yaml=/etc/ratls/client.yaml \
  --dry-run=client -o yaml | kubectl apply -f -
kubectl -n ratls create secret generic ratls-client-certs \
  --from-file=tls-ca.pem=/etc/ratls/certs/tls-ca.pem \
  --from-file=https.pem=/etc/ratls/certs/https.pem \
  --from-file=https-key.pem=/etc/ratls/certs/https-key.pem \
  --from-file=gta-ca.pem=/etc/ratls/certs/gta-ca.pem \
  --dry-run=client -o yaml | kubectl apply -f -
kubectl -n ratls apply -f deploy/k8s/
kubectl -n ratls rollout status deployment/ratls-client
kubectl -n ratls logs -f deployment/ratls-client
```

若 GTA 使用系统信任的 CA，删除 `gta.ca`，并移除创建 Secret 命令中的 `--from-file=gta-ca.pem=...`。不要将生成的 Secret YAML 提交到仓库。

若 GTA 需要 API key，先取消 Deployment 中 `env` 段和配置中 `gta.api_key` 的注释，创建以下 Secret 后再执行上述部署命令：

```bash
read -rsp 'GTA API key: ' GTA_API_KEY
echo
# 从 stdin 创建 Secret，避免将 key 放入 kubectl 命令行参数。
printf '%s' "$GTA_API_KEY" | kubectl -n ratls create secret generic ratls-client-gta \
  --from-file=GTA_API_KEY=/dev/stdin \
  --dry-run=client -o yaml | kubectl apply -f -
unset GTA_API_KEY
```

Secret 的键决定 Pod 内的文件名。例如宿主机文件名为 `ratls-tls-ca.pem`、`server.crt` 时，可分别使用 `--from-file=tls-ca.pem=/path/to/ratls-tls-ca.pem`、`--from-file=gta-ca.pem=/path/to/server.crt`；Pod 配置仍应使用 `/etc/ratls/certs/tls-ca.pem` 和 `/etc/ratls/certs/gta-ca.pem`。后一个文件必须是用于信任 GTA 证书的正确证书。

若 Pod 停留在 `ContainerCreating` 或 `CreateContainerConfigError`，先通过 `kubectl -n ratls describe pod <pod-name>` 的 Events 检查 Secret 和镜像错误。若监听日志为 `10443`，但探针失败，检查配置、Deployment 和 Service 的端口是否一致。若日志显示 `TCP connection failed`，从 Pod 内检查服务端域名解析（例如 `getent hosts ratls.local`），并检查到服务端 `31443` 的网络；需要自定义域名映射时，在 `spec.template.spec.hostAliases` 中配置实际服务端 IP，且域名必须匹配证书 SAN。

Service 默认仅集群内可访问，地址为 `ratls-client.ratls.svc.cluster.local:10443`。本地验证可使用：

```bash
kubectl -n ratls port-forward service/ratls-client 10443:10443
```

外部接入可按集群环境配置四层负载均衡或 TLS 透传，并保证入口证书 SAN 匹配实际调用域名。限制入口网络访问；本例不创建公共 Ingress 或 LoadBalancer。

TCP startup/readiness 探针仅表示 HTTPS 端口已监听，不代表 RATLS server/GTA 可用或证明成功。检查日志中的 `RATLS connection established and attestation verified`，并用实际请求验证链路。默认请求/响应正文上限 `max_body_bytes: 16777216`（16 MiB）、等待请求上限 `max_pending_requests: 16`，内存上限设置为 1 GiB；根据并发、正文大小和等待请求数调整资源，避免 OOM。

更新 ConfigMap、证书 Secret 或 API key Secret 后，执行 `kubectl -n ratls rollout restart deployment/ratls-client` 并等待 rollout 完成。配置通过 `subPath` 挂载，不会自动热更新，证书和环境变量也需要重启才能重新加载。

## 验证与停止

在 Docker 宿主机或已运行 port-forward 的机器，使用 client 证书包含的真实域名。例如证书 SAN 包含 `client.example.com`：

```bash
curl --cacert /path/to/client-https-ca.pem \
  --resolve client.example.com:10443:127.0.0.1 \
  -H 'Content-Type: application/octet-stream' \
  --data-binary @message.bin \
  https://client.example.com:10443/your/api?key=value
```

server 配置 `upstream_url`（例如 `http://127.0.0.1:8080`）后，该请求转发至下游 `/your/api?key=value`，返回下游真实状态码、业务响应头和正文；下游 404 原样返回。下游未启动返回 502，等待下游超时返回 504；503 表示连接、证明或入口容量问题。502/504 可能发生在下游已经处理请求之后，RATLS 不自动重试。

Docker 使用镜像的 `SIGINT` 停止信号，Kubernetes 的 `preStop` 显式发送 `SIGINT`。当前 client 停止会取消在途请求和内存等待队列，不保证排空；计划更新前应暂停新请求并等待已发请求完成。滚动更新期间可能同时存在新旧 client 连接，应预留 server 连接容量。

```bash
docker stop ratls-client
docker rm ratls-client
# 或删除 Kubernetes 工作负载与 Service；保留配置和 Secret 供下次部署。
kubectl -n ratls delete -f deploy/k8s/
```
