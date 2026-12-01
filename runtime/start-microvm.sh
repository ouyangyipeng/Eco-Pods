#!/bin/bash
set -euo pipefail
umask 077

usage='Usage: bash runtime/start-microvm.sh ABSOLUTE_NEW_STATE_DIR ABSOLUTE_BIN_DIR [PORT]'
[[ $# -ge 2 && $# -le 3 ]] || { echo "$usage" >&2; exit 64; }
[[ $(uname -sm) == "Darwin arm64" ]] || { echo "This launcher requires Apple Silicon." >&2; exit 64; }
state=$1
tools=$2
port=${3:-21687}
fs_tools=${ECOPODS_E2FSPROGS_SBIN:-/opt/homebrew/opt/e2fsprogs/sbin}
[[ $state = /* && $tools = /* && $port =~ ^[1-9][0-9]{0,4}$ && $port -le 65535 ]] || { echo "$usage" >&2; exit 64; }
case "$state$tools" in *"'"*|*$'\n'*) echo "Paths may not contain an apostrophe or newline." >&2; exit 64 ;; esac

# These are the executables extracted from the official Apple Silicon release tarballs.
verify() {
    local digest
    digest=$(/usr/bin/shasum -a 256 "$tools/$1")
    [[ ${digest%% *} == "$2" ]] || { echo "OpenShell 0.1.10 checksum mismatch for $1" >&2; exit 65; }
}
verify openshell 8bac324f853253eaae4404ef19a75a17a15e3b4abbc4a2e198e1532cac839e9d
verify openshell-gateway 1b8c40f21777cd8475b3101ff4525466d63b041a6712be2d0a48e6e9333923a1
verify openshell-driver-vm 4e7d4fcd673ddc5334178c6222ca2c6d48997436efbc61c6784845135f63848a
for tool in mke2fs debugfs e2fsck; do
    [[ $fs_tools = /* && -x $fs_tools/$tool ]] || { echo "Set ECOPODS_E2FSPROGS_SBIN to the e2fsprogs sbin directory." >&2; exit 69; }
done

mkdir -m 700 "$state"
isolated=(/usr/bin/env -i "HOME=$HOME" "PATH=$fs_tools:/usr/bin:/bin"
    "XDG_CONFIG_HOME=$state/config" "XDG_STATE_HOME=$state/state" "XDG_CACHE_HOME=$state/cache"
    "OPENSHELL_LOCAL_TLS_DIR=$state/tls" "DOCKER_HOST=unix://$state/no-docker.sock" "DOCKER_CONFIG=$state/no-docker")
image='registry-1.docker.io/library/buildpack-deps@sha256:c1074fbc2283024832adb97a9dab3f7717bbbb49e606cd00ccbfcdcb4ca92c8d'
cat > "$state/gateway.toml" <<EOF
[openshell]
version = 2
[openshell.gateway]
bind_address = '127.0.0.1:$port'
compute_driver = 'vm'
guest_tls_ca = '$state/tls/ca.crt'
enable_gateway_service_routing = false
enable_loopback_service_http = false
[openshell.gateway.tls]
cert_path = '$state/tls/server/tls.crt'
key_path = '$state/tls/server/tls.key'
client_ca_path = '$state/tls/ca.crt'
[openshell.drivers.vm]
driver_dir = '$tools'
state_dir = '$state/vm'
default_image = '$image'
bootstrap_image = '$image'
vcpus = 1
mem_mib = 768
overlay_disk_mib = 256
EOF

"${isolated[@]}" "$tools/openshell-gateway" generate-certs --output-dir "$state/tls" --server-san localhost --server-san 127.0.0.1 --server-san host.openshell.internal
"${isolated[@]}" "$tools/openshell-gateway" --config "$state/gateway.toml" config preflight
"${isolated[@]}" "$tools/openshell" gateway add "https://127.0.0.1:$port" --local --name eco-pods
printf 'In the Eco-Pods client terminal:\nexport ECOPODS_OPENSHELL_BIN=%q XDG_CONFIG_HOME=%q XDG_STATE_HOME=%q\n' "$tools/openshell" "$state/config" "$state/state"
exec "${isolated[@]}" "$tools/openshell-gateway" --config "$state/gateway.toml"
