#!/bin/sh
set -eu

# Apply before Docker's DNS DNAT. The browser's relay alone can dial
# ChromeDriver over loopback. The player only sees the relay's Unix socket.
role=$1
shift
case "$role" in
    player)
        control=""
        ingress="tcp dport 8080 accept"
        ;;
    browser)
        control="meta skuid 65533 ip daddr 127.0.0.1 tcp dport 9515 accept"
        ingress="iifname lo ip saddr 127.0.0.1 tcp dport 9515 accept"
        set -- xvfb-run -a chromedriver --port=9515
        ;;
    *) exit 1 ;;
esac

if nft list table inet rezka_egress >/dev/null 2>&1; then
    nft delete table inet rezka_egress
fi
nft -f - <<EOF
table inet rezka_egress {
    set nonpublic_v4 {
        type ipv4_addr
        flags interval
        elements = {
            0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8,
            169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.0.2.0/24,
            192.88.99.0/24, 192.168.0.0/16, 198.18.0.0/15,
            198.51.100.0/24, 203.0.113.0/24, 224.0.0.0/3
        }
    }
    chain input {
        type filter hook input priority filter; policy drop;
        ct state established,related accept
        iifname lo ip daddr 127.0.0.11 accept
        $ingress
    }
    chain output {
        type filter hook output priority -150; policy drop;
        ct direction reply ct state established,related accept
        ip daddr 127.0.0.11 udp dport 53 accept
        ip daddr 127.0.0.11 tcp dport 53 accept
        ip daddr { 1.1.1.1, 9.9.9.9 } udp dport 53 accept
        ip daddr { 1.1.1.1, 9.9.9.9 } tcp dport 53 accept
        $control
        ip daddr @nonpublic_v4 reject
        meta nfproto ipv4 tcp dport { 80, 443 } accept
        reject
    }
}
EOF

unset REZKA_PROXIES HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
if [ "$role" = browser ]; then
    socket_dir=/run/webdriver/control
    case "${WEBDRIVER_GID:?}" in 65534|*[!0-9]*) exit 1 ;; esac
    install -d -m 0750 -o 65533 -g "$WEBDRIVER_GID" "$socket_dir"
    setpriv --reuid 65533 --regid "${WEBDRIVER_GID:?}" --clear-groups \
        --inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs -- \
        socat "UNIX-LISTEN:$socket_dir/chromedriver.sock,mode=0660,unlink-early,fork,max-children=16" \
        TCP4:127.0.0.1:9515 &
fi
exec setpriv --reuid "${RUN_UID:?}" --regid "${RUN_GID:?}" --clear-groups \
    --inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs -- "$@"
