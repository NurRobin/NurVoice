#!/bin/sh
# Seals the Connect container's bridge off from everything but the public
# internet: no other containers, no private or overlay networks, no
# services on the host itself. Replies to connections that come in (the
# reverse proxy, published UDP) still pass.
# Idempotent; nurvoice-connect-firewall.service runs it after Docker starts.
set -eu

BR=${1:-br-nvconnect}
FWD=NURVOICE-CONNECT
IN=NURVOICE-CONNECT-IN

# container -> anything routed through the host (DOCKER-USER sees forwarded traffic)
iptables -N "$FWD" 2>/dev/null || iptables -F "$FWD"
iptables -A "$FWD" -m conntrack --ctstate RELATED,ESTABLISHED -j RETURN
for net in 10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 100.64.0.0/10 169.254.0.0/16 \
           127.0.0.0/8 0.0.0.0/8 224.0.0.0/4 240.0.0.0/4; do
    iptables -A "$FWD" -d "$net" -j DROP
done
iptables -A "$FWD" -j RETURN
iptables -C DOCKER-USER -i "$BR" -j "$FWD" 2>/dev/null \
    || iptables -I DOCKER-USER 1 -i "$BR" -j "$FWD"

# container -> the host's own addresses (INPUT)
iptables -N "$IN" 2>/dev/null || iptables -F "$IN"
iptables -A "$IN" -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
iptables -A "$IN" -j DROP
iptables -C INPUT -i "$BR" -j "$IN" 2>/dev/null \
    || iptables -I INPUT 1 -i "$BR" -j "$IN"
