# Host-created in the read-only control mount. Only the numeric guest port
# comes from the caller. No host addresses or port numbers come from a peer.
port=$(cat /ctl/forward-port) || exit 1
if [ "$1" = relay ]; then
    # Wait for a host client before opening a service connection.
    read -r start || exit 1
    [ "$start" = go ] || exit 1
    exec socat -t 0.2 - "TCP4:127.0.0.1:$port"
fi

# Follow the first IPv4 listening socket, not a later occupant of the port.
hex=$(printf '%04X' "$port")
listener() {
    awk -v p="$hex" '$4 == "0A" && ($2 == "0100007F:" p || $2 == "00000000:" p) {print $10; exit}' /proc/net/tcp
}
while [ -z "${inode:-}" ]; do
    inode=$(listener) || exit 1
    [ -n "$inode" ] || sleep 0.05
done
for lane in 1 2 3 4; do
    (
        while [ "$(listener)" = "$inode" ]; do
            socat -t 0.2 VSOCK-CONNECT:2:1030 'EXEC:/bin/sh /ctl/forward.sh relay'
            sleep 0.05
        done
    ) &
done
{
    printf '+'
    while [ "$(listener)" = "$inode" ]; do sleep 0.05; done
    printf '-'
} | socat -u - VSOCK-CONNECT:2:1031
