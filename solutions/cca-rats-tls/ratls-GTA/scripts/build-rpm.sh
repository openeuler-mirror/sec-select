#!/usr/bin/env bash
# Build a binary RPM; run this on the target distribution for ABI compatibility.
set -euo pipefail
repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
binary=
output_dir="$repo_dir/dist"
offline=()
usage() {
    cat <<'HELP'
Usage: scripts/build-rpm.sh [--binary PATH] [--output DIR] [--offline]

By default, builds with cargo build --release --locked, then packages both
systemd services, configuration templates and bundled TLS files. --binary packages an existing
native binary instead. RPM_RELEASE overrides the package release (default: 1).
Output: dist/<arch>/ratls-<version>-<release>.<arch>.rpm
HELP
}
while (($#)); do
    case "$1" in
        --binary|--output)
            if (($# < 2)) || [[ -z "$2" ]]; then
                echo "Missing value for $1" >&2; exit 2
            fi
            if [[ "$1" == --binary ]]; then binary=$2; else output_dir=$2; fi
            shift 2 ;;
        --offline) offline=(--offline); shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done
for tool in rpmbuild rpm tar awk; do
    command -v "$tool" >/dev/null || { echo "Required command not found: $tool" >&2; exit 1; }
done
if [[ -z "$binary" ]]; then
    command -v python3 >/dev/null || { echo 'Required command not found: python3' >&2; exit 1; }
    cargo build --manifest-path "$repo_dir/Cargo.toml" --release --locked "${offline[@]}"
    # Respect Cargo's target-dir configuration and environment override.
    metadata=$(cargo metadata --manifest-path "$repo_dir/Cargo.toml" --no-deps --format-version 1 "${offline[@]}")
    target_dir=$(printf '%s' "$metadata" | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
    binary="$target_dir/release/ratls"
fi
if [[ ! -x "$binary" ]]; then
    echo "Executable not found: $binary" >&2; exit 1
fi
version=$(awk -F '"' '/^version[[:space:]]*=/ {print $2; exit}' "$repo_dir/Cargo.toml")
release=${RPM_RELEASE:-1}
if [[ ! "$version" =~ ^[0-9][A-Za-z0-9.]*$ || ! "$release" =~ ^[A-Za-z0-9][A-Za-z0-9._]*$ ]]; then
    echo 'Version/release must be valid RPM version components.' >&2; exit 1
fi
mkdir -p -- "$output_dir"
output_dir=$(cd -- "$output_dir" && pwd)
build_dir=$(mktemp -d /tmp/ratls-rpm.XXXXXX)
trap 'rm -rf -- "$build_dir"' EXIT
mkdir -p "$build_dir"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS,tmp}
stage="$build_dir/ratls-$version"
mkdir -p "$stage/config/certs" "$stage/deploy/systemd" "$stage/docs"
install -m 0755 "$binary" "$stage/ratls"
cp "$repo_dir"/config/{client,server}.yaml "$stage/config/"
install -m 0644 "$repo_dir"/config/certs/{server-chain,tls-ca}.pem "$stage/config/certs/"
cp "$repo_dir"/deploy/systemd/{ratls,ratls-client}.service "$stage/deploy/systemd/"
cp "$repo_dir"/docs/{protocol,live-test,client-container,proxy-test,operations}.md "$stage/docs/"
cp "$repo_dir"/{README.md,LICENSE} "$stage/"
tar -C "$build_dir" -czf "$build_dir/SOURCES/ratls-$version.tar.gz" "ratls-$version"
rpmbuild -bb "$repo_dir/deploy/rpm/ratls.spec" \
    --define "_topdir $build_dir" \
    --define "_tmppath $build_dir/tmp" \
    --define "_rpmdir $output_dir" \
    --define "ratls_version $version" \
    --define "ratls_release $release" \
    --define '_build_id_links none'
printf 'RPM output: %s\n' "$output_dir"
