#!/bin/sh
# Linux only. Namespace creation must succeed before any network changes.
set -eu
probe=${1:-target/debug/examples/seat_v2_synthetic}
relay=${2:-iroh-relay}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/relay.toml" <<'TOML'
enable_relay = true
http_bind_addr = "127.0.0.1:3340"
enable_quic_addr_discovery = false
enable_metrics = false
TOML
unshare --user --map-root-user --net sh -eu -c '
    ip link set lo up
    nft add table inet localtest
    nft "add chain inet localtest out { type filter hook output priority 0; policy accept; }"
    nft add rule inet localtest out meta l4proto udp counter drop
    "$2" --dev --config-path "$3/relay.toml" >"$3/relay.log" 2>&1 &
    pid=$!
    trap "kill $pid 2>/dev/null || true" EXIT
    for i in $(seq 1 50); do
        kill -0 "$pid"
        if ss -H -ltn "sport = :3340" | grep -q "127.0.0.1:3340"; then
            timeout 55 "$1" --require-relay http://127.0.0.1:3340
            exit 0
        fi
        sleep 0.1
    done
    echo "Local relay did not start" >&2
    exit 1
' sh "$probe" "$relay" "$tmp"
