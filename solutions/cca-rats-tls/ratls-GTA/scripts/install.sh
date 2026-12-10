#!/usr/bin/env bash
# Install files only. Configure endpoints/agent before starting the service.
set -euo pipefail
repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
binary=${1:-"$repo_dir/target/release/ratls"}
staging_root=${DESTDIR:-}
if [[ -z "$staging_root" && $EUID -ne 0 ]]; then
    echo 'Run as root, or set DESTDIR for a staging install.' >&2
    exit 1
fi
if [[ ! -x "$binary" ]]; then
    echo "Executable not found: $binary (run cargo build --release --locked first)" >&2
    exit 1
fi
if [[ -z "$staging_root" ]]; then
    if ! getent group ratls >/dev/null; then
        groupadd --system ratls
    fi
    if ! id ratls >/dev/null 2>&1; then
        useradd --system --gid ratls --home-dir /nonexistent --no-create-home \
            --shell "$(command -v nologin)" ratls
    fi
    if [[ $(id -u ratls) -eq 0 ]]; then
        echo 'Refusing to run RATLS with a UID 0 account.' >&2
        exit 1
    fi
fi
install_dir="$staging_root/etc/ratls"
unit_dir="$staging_root/etc/systemd/system"
install -d -m 0755 "$install_dir" "$install_dir/bin" "$unit_dir"
install -d -m 0750 "$install_dir/certs"
# Atomic binary replacement permits upgrades without rewriting a running executable.
new_binary=$(mktemp "$install_dir/bin/.ratls.XXXXXX")
trap 'rm -f -- "$new_binary"' EXIT
install -m 0755 "$binary" "$new_binary"
mv -f -- "$new_binary" "$install_dir/bin/ratls"
# Preserve edited settings; migrate the previous config/ layout on upgrade.
for name in server client; do
    if [[ ! -e "$install_dir/$name.yaml" ]]; then
        if [[ -f "$install_dir/config/$name.yaml" ]]; then
            mv -- "$install_dir/config/$name.yaml" "$install_dir/$name.yaml"
        else
            install -m 0600 "$repo_dir/config/$name.yaml" "$install_dir/$name.yaml"
        fi
    fi
done
if [[ -d "$install_dir/config" ]]; then
    rmdir -- "$install_dir/config" 2>/dev/null || true
fi
# Install public certificates only; server private keys are provisioned separately.
if [[ ! -e "$install_dir/certs/server-chain.pem" && ! -e "$install_dir/certs/server-key.pem" ]]; then
    install -m 0644 "$repo_dir/config/certs/server-chain.pem" "$install_dir/certs/server-chain.pem"
fi
if [[ ! -e "$install_dir/certs/tls-ca.pem" ]]; then
    install -m 0644 "$repo_dir/config/certs/tls-ca.pem" "$install_dir/certs/tls-ca.pem"
fi
if [[ -z "$staging_root" ]]; then
    # Root retains write access; the service only needs read access.
    chown root:ratls "$install_dir/server.yaml" "$install_dir/client.yaml" "$install_dir/certs"
    chmod 0640 "$install_dir/server.yaml" "$install_dir/client.yaml"
    for key in server-key https-key; do
        if [[ -f "$install_dir/certs/$key.pem" ]]; then
            chown root:ratls "$install_dir/certs/$key.pem"
            chmod 0640 "$install_dir/certs/$key.pem"
        fi
    done
fi
for unit in ratls ratls-client; do
    install -m 0644 "$repo_dir/deploy/systemd/$unit.service" "$install_dir/$unit.service"
    ln -sfn "/etc/ratls/$unit.service" "$unit_dir/$unit.service"
done
if [[ -z "$staging_root" ]]; then
    systemctl daemon-reload
fi
printf '%s\n' "Installed into $install_dir" \
    'Grant ratls access to the agent socket group and configured TLS key.' \
    'Public certificates installed where absent; provision the server private key and configure endpoints, then:' \
    '  systemctl enable --now ratls' \
    '  journalctl -u ratls -f' \
    'For HTTPS forwarding, configure client.yaml and the HTTPS certificate/key, then:' \
    '  systemctl enable --now ratls-client' \
    '  journalctl -u ratls-client -f'
