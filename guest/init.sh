#!/bin/sh
# First program run inside a capOS microVM.
#
# The host shares a control directory as the virtiofs tag `capos-ctl`. It
# holds:
#   mounts   one line per granted workspace: "<virtiofs tag> <name> <ro|scratch|rw|out>"
#   changes  an empty directory. For each `rw` workspace this script leaves
#            `<tag>.tar` there: what the command changed in it
#   run.sh   the command to run
#   ca.pem   only when the VM was granted a destination: the certificate of
#            the host's proxy, which is then the VM's only way out
# This script writes stdout, stderr and the exit code back into it.
export PATH=/bin

mount -t virtiofs capos-ctl /ctl || exit 125

fail() {
    echo "capos-init: $1" > /ctl/stderr
    echo 125 > /ctl/exit
    exit 125
}

# Each boot gets a private home and build directory outside all exports.
mount -t tmpfs -o mode=1777,size=50% tmpfs /tmp || fail "cannot mount /tmp"
mount -t tmpfs tmpfs /work || fail "cannot mount /work"
export HOME=/tmp/home TMPDIR=/tmp/tmp CARGO_TARGET_DIR=/tmp/target
mkdir -m 700 "$HOME" "$TMPDIR" "$CARGO_TARGET_DIR" || fail "cannot prepare temporary directories"

# The virtual RTC can start a fraction of a second behind the host. A build
# then sees freshly staged sources as newer than its own outputs. run.sh is
# host-created after staging, before any guest command. Never take the time
# from a project file, which could have an arbitrary future timestamp.
if [ -s /ctl/mounts ] && [ /ctl/run.sh -nt "$CARGO_TARGET_DIR" ]; then
    staged=$(date -r /ctl/run.sh +%s.%N) || fail "cannot read staging time"
    now=$(date +%s%N) || fail "cannot read guest time"
    if [ "${staged%.*}${staged#*.}" -gt "$now" ]; then
        date -s "@$staged" >/dev/null || fail "cannot advance guest clock"
    fi
fi

# Every workspace is shared read-only. One that takes changes gets a layer
# on top, in memory, which holds everything the command writes. The host
# reads that layer afterwards and decides what to keep.
mount -t tmpfs -o size=75%,mode=0700 tmpfs /layers || fail "cannot mount /layers"
while read -r tag name mode; do
    mkdir -p "/work/$name" || fail "cannot create /work/$name"
    if [ "$mode" = out ]; then
        # No host directory backs this mount. Keep it on a separate filesystem
        # so a file cannot have another hard link outside the output tree.
        mount -t tmpfs -o mode=0700 tmpfs /work/artifacts || fail "cannot prepare artifacts"
    elif [ "$mode" = rw ] || [ "$mode" = scratch ]; then
        mkdir -p "/layers/$tag/below" "/layers/$tag/above" "/layers/$tag/scratch"
        mount -t virtiofs -o ro "$tag" "/layers/$tag/below" || fail "cannot mount $name"
        # The three features that are turned off would leave marks in the
        # layer that say "the content is somewhere else".
        mount -t overlay overlay -o "lowerdir=/layers/$tag/below,upperdir=/layers/$tag/above,workdir=/layers/$tag/scratch,redirect_dir=off,metacopy=off,index=off" \
            "/work/$name" || fail "cannot put a layer on $name"
    else
        mount -t virtiofs -o ro "$tag" "/work/$name" || fail "cannot mount $name"
    fi
done < /ctl/mounts

# A private loopback even on offline boots. This does not attach a NIC.
ip link set lo up || fail "cannot start guest loopback"
if [ -f /ctl/ca.pem ]; then
    # There is no network device. Programs reach the host's proxy through a
    # local port that socat carries over vsock.
    socat TCP-LISTEN:3128,bind=127.0.0.1,fork,reuseaddr VSOCK-CONNECT:2:1024 &
    tries=0
    until (exec 3<>/dev/tcp/127.0.0.1/3128) 2>/dev/null; do
        tries=$((tries + 1))
        [ "$tries" -gt 50 ] && fail "the proxy forwarder did not start"
        sleep 0.1
    done
    for name in HTTP_PROXY HTTPS_PROXY http_proxy https_proxy; do
        export "$name=http://127.0.0.1:3128"
    done
    # The proxy answers every TLS connection itself, so its certificate is
    # the only one to trust.
    for name in SSL_CERT_FILE CURL_CA_BUNDLE GIT_SSL_CAINFO CARGO_HTTP_CAINFO \
        NODE_EXTRA_CA_CERTS REQUESTS_CA_BUNDLE; do
        export "$name=/ctl/ca.pem"
    done
fi

cd /work
# In pipe mode /ctl is read-only. Separate FIFOs keep command stderr apart
# from relay diagnostics. A command that stops reading must not wait on stdin.
if [ -f /ctl/pipe ]; then
    mkfifo /tmp/in /tmp/out /tmp/err || exit 125
    socat -u VSOCK-CONNECT:2:1025 STDOUT > /tmp/in &
    input=$!
    socat -u STDIN VSOCK-CONNECT:2:1026 < /tmp/out &
    output=$!
    if [ -f /ctl/tty ]; then
        # A PTY combines stdout and stderr. Port 1027 now carries sizes
        # from the host, including the initial size before exec.
        mkfifo /tmp/window || exit 125
        socat -u VSOCK-CONNECT:2:1027 STDOUT > /tmp/window &
        resize=$!
        export TERM=xterm-256color SHELL=/bin/sh
        /capos-pty -qef -E always -c '
            exec 3</tmp/window
            read -r rows cols <&3 || exit 125
            stty rows "$rows" cols "$cols" || exit 125
            device=$(tty) || exit 125
            (
                trap "" INT QUIT TSTP TTOU
                while read -r rows cols; do
                    stty -F "$device" rows "$rows" cols "$cols" || break
                done
            ) <&3 >/dev/null 2>&1 &
            exec 3<&-
            exec /bin/sh /ctl/run.sh
        ' /dev/null < /tmp/in > /tmp/out
        status=$?
        kill "$resize" 2>/dev/null || :
    else
        socat -u STDIN VSOCK-CONNECT:2:1027 < /tmp/err &
        errors=$!
        /bin/sh /ctl/run.sh < /tmp/in > /tmp/out 2> /tmp/err
        status=$?
        wait "$errors" || exit 125
    fi
    kill "$input" 2>/dev/null || :
    wait "$output" || exit 125
    # Keep the VM alive until the host has drained both output streams.
    echo "$status" | socat -t 60 - VSOCK-CONNECT:2:1028
    exit "$status"
fi
/bin/sh /ctl/run.sh > /ctl/stdout 2> /ctl/stderr
status=$?

# Hand over the layers. A removed file is a device 0,0 in a layer, and a
# replaced directory carries the mark `trusted.overlay.opaque`; tar keeps
# both. The other two marks are kept so that the host can refuse an entry
# that has one. A file with more than one name is stored once under each
# name.
cd /
packed=yes
while read -r tag name mode; do
    if [ "$mode" = out ]; then
        # tar can silently skip sockets. Check for them and multiple names
        # before packing, and preserve link entries for host-side rejection.
        invalid=$(find /work/artifacts ! -type d ! \( -type f -links 1 \) -print -quit 2>> /ctl/stderr) || packed=no
        [ -z "$invalid" ] || packed=no
        tar --format=posix -C /work/artifacts -cf /ctl/changes/artifacts.tar . 2>> /ctl/stderr || packed=no
        continue
    fi
    [ "$mode" = rw ] || continue
    tar --xattrs --hard-dereference \
        --xattrs-include=trusted.overlay.opaque \
        --xattrs-include=trusted.overlay.redirect \
        --xattrs-include=trusted.overlay.metacopy \
        -C "/layers/$tag/above" -cf "/ctl/changes/$tag.tar" . 2>> /ctl/stderr || packed=no
done < /ctl/mounts

echo "$status" > /ctl/exit || exit 125
[ "$packed" = yes ] || exit 125
echo ok > /ctl/packed || exit 125
sync || exit 125
exit "$status"
