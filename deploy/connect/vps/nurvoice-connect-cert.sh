#!/bin/sh
# Copies the certificate the host's reverse proxy holds for the Connect domain
# into /srv/nurvoice-connect/tls, readable only by the container user, and
# restarts the container when it changed. The relay needs it for QUIC address
# discovery, which runs on UDP and so cannot go through the proxy.
set -eu

# From the environment (the host's /srv/nurvoice-connect/site.env, see
# site.env.example): the name and where the proxy keeps certificate and key.
DOMAIN=${NVC_DOMAIN:?NVC_DOMAIN is not set}
CERT=${NVC_CERT_FILE:?NVC_CERT_FILE is not set}
KEY=${NVC_KEY_FILE:?NVC_KEY_FILE is not set}
DST=/srv/nurvoice-connect/tls
UID_GID=10001

if [ ! -s "$CERT" ] || [ ! -s "$KEY" ]; then
    echo "no certificate for $DOMAIN yet ($CERT)" >&2
    exit 0
fi

install -d -m 0750 -o "$UID_GID" -g "$UID_GID" "$DST"
changed=0
copy() { # src dst mode
    if ! cmp -s "$1" "$2"; then
        install -m "$3" -o "$UID_GID" -g "$UID_GID" "$1" "$2.new"
        mv -f "$2.new" "$2"
        changed=1
    fi
}
copy "$CERT" "$DST/fullchain.pem" 0644
copy "$KEY" "$DST/key.pem" 0600

if [ "$changed" = 1 ] \
    && [ "$(docker inspect -f '{{.State.Running}}' nurvoice-connect 2>/dev/null)" = true ]; then
    echo "certificate changed, restarting nurvoice-connect"
    docker restart nurvoice-connect >/dev/null
fi
