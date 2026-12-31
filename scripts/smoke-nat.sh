#!/bin/sh
# A local dual-IP, dual-port RFC 5780 STUN UDP responder on 127.0.0.1 and 127.0.0.2 for the smoke
# test, answering Test I/II/III and CHANGE-REQUEST (change_ip / change_port) probes on ports 18088
# and 18089, and updating network.nat in the smoke overrides JSON so CI never depends on external
# STUN servers.
#
# Usage: scripts/smoke-nat.sh <directory> <overrides json>
set -eu

fail() {
    echo "smoke-nat: $*" >&2
    exit 1
}

[ $# -eq 2 ] || fail "usage: scripts/smoke-nat.sh <directory> <overrides json>"
mkdir -p "$1"
dir=$(cd "$1" && pwd)
overrides=$2
port1=18088
port2=18089

cat > "$dir/server.py" <<'PY'
import socket
import struct
import sys
import threading

PORT1 = int(sys.argv[1])
PORT2 = int(sys.argv[2])
IP1 = "127.0.0.1"
IP2 = "127.0.0.2"
COOKIE = 0x2112A442


def ip_bytes(ip_str):
    return socket.inet_aton(ip_str)


def encode_xor_mapped(peer_ip, peer_port):
    xport = peer_port ^ (COOKIE >> 16)
    raw_ip = struct.unpack("!I", ip_bytes(peer_ip))[0] ^ COOKIE
    val = struct.pack("!BBHI", 0, 1, xport, raw_ip)
    return struct.pack("!HH", 0x0020, len(val)) + val


def encode_other_address(other_ip, other_port):
    val = struct.pack("!BBH", 0, 1, other_port) + ip_bytes(other_ip)
    return struct.pack("!HH", 0x802C, len(val)) + val


def parse_change_request(data):
    msg_len = struct.unpack("!H", data[2:4])[0]
    end = min(len(data), 20 + msg_len)
    pos = 20
    while pos + 4 <= end:
        atype, alen = struct.unpack("!HH", data[pos : pos + 4])
        vstart = pos + 4
        vend = vstart + alen
        if vend > end:
            break
        if atype == 0x0003 and alen >= 4:
            return struct.unpack("!I", data[vstart : vstart + 4])[0]
        pos = vstart + ((alen + 3) & ~3)
    return 0


def bind_udp(ip, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind((ip, port))
    return s


s_p1 = bind_udp(IP1, PORT1)
s_p2 = bind_udp(IP1, PORT2)
s_o1 = bind_udp(IP2, PORT1)
s_o2 = bind_udp(IP2, PORT2)


def serve(sock, is_primary_ip, is_primary_port):
    other_ip = IP2 if is_primary_ip else IP1
    other_port = PORT2 if is_primary_port else PORT1
    while True:
        try:
            data, peer = sock.recvfrom(1500)
        except OSError:
            return
        if len(data) < 20 or data[0:2] != b"\x00\x01" or data[4:8] != b"\x21\x12\xa4\x42":
            continue
        txid = data[8:20]
        flags = parse_change_request(data)
        attrs = encode_xor_mapped(peer[0], peer[1]) + encode_other_address(other_ip, other_port)
        resp = struct.pack("!HH", 0x0101, len(attrs)) + data[4:8] + txid + attrs

        change_ip = bool(flags & 0x04)
        change_port = bool(flags & 0x02)
        use_primary_ip = is_primary_ip ^ change_ip
        use_primary_port = is_primary_port ^ change_port
        if use_primary_ip and use_primary_port:
            sender = s_p1
        elif use_primary_ip and not use_primary_port:
            sender = s_p2
        elif not use_primary_ip and use_primary_port:
            sender = s_o1
        else:
            sender = s_o2
        try:
            sender.sendto(resp, peer)
        except OSError:
            pass


threads = [
    threading.Thread(target=serve, args=(s_p1, True, True), daemon=True),
    threading.Thread(target=serve, args=(s_p2, True, False), daemon=True),
    threading.Thread(target=serve, args=(s_o1, False, True), daemon=True),
    threading.Thread(target=serve, args=(s_o2, False, False), daemon=True),
]
for t in threads:
    t.start()
for t in threads:
    t.join()
PY

python3 "$dir/server.py" "$port1" "$port2" >/dev/null 2>&1 &
echo "$!" > "$dir/server.pid"

check_ready() {
    python3 - "$port1" <<'PY' >/dev/null 2>&1
import socket, sys
port = int(sys.argv[1])
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(0.2)
pkt = b"\x00\x01\x00\x00\x21\x12\xa4\x42" + b"\x11" * 12
s.sendto(pkt, ("127.0.0.1", port))
data, _ = s.recvfrom(512)
sys.exit(0 if len(data) >= 20 and data[0:2] == b"\x01\x01" else 1)
PY
}

tries=0
while ! check_ready; do
    tries=$((tries + 1))
    [ "$tries" -le 30 ] || fail "local RFC 5780 STUN responder did not start on 127.0.0.1:$port1"
    sleep 0.1
done

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
jq --argjson port "$port1" \
    '. + {"network.nat": {stun_host: "127.0.0.1", stun_port: $port, timeout_ms: 150, retries: 1}}' \
    "$overrides" > "$tmp"
mv "$tmp" "$overrides"
echo "smoke-nat: RFC 5780 STUN listens on 127.0.0.1:$port1 and 127.0.0.2:$port2; $overrides updated"
