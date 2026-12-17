#!/usr/bin/env bash
# Runs on the host (a user who may use sudo), fed by deploy.sh:
#   ssh $NVC_HOST 'bash -c "<this script>" install.sh <sha> <sha256> [<site>]' < snapshot.tar
# <site> is the host's site.env (see site.env.example), base64; without it
# the example values apply.
# The repository snapshot (git archive) comes in on stdin and lands in a
# private mktemp directory; its SHA-256, computed on the deploying machine,
# is checked before anything is unpacked as root.
# Installs or updates NurVoice Connect under /srv/nurvoice-connect. Idempotent.
set -euo pipefail

# Copies stdin to <dir>/src.tar and checks it against <sha256>.
receive_snapshot() {
    local dir=${1:?dir} want=${2:?sha256} got
    cat >"$dir/src.tar"
    got=$(sha256sum "$dir/src.tar" | cut -d' ' -f1)
    if [[ $got != "$want" ]]; then
        echo "snapshot checksum mismatch: got $got, expected $want" >&2
        return 1
    fi
}

# Sets domain, cert_file, key_file, subnet, proxy and the APNs key (apns_file,
# apns_key_id, apns_team_id, apns_topic) and the App Attest app id
# (attest_app_id) and the grant gate (gate, gate_processor, gate_mailbox,
# gate_sandbox, gate_production) from the NVC_ lines of
# <site> (base64 of site.env); what it does not name keeps the example value.
# Nothing of it is evaluated: every value is matched against what it may be.
read_site() {
    local line name value
    domain=connect.example.org
    cert_file=
    key_file=
    subnet=10.212.41.0/28
    proxy=10.212.41.1
    apns_file=
    apns_key_id=
    apns_team_id=
    apns_topic=
    attest_app_id=
    gate=
    gate_processor=
    gate_mailbox=
    gate_sandbox=
    gate_production=
    while IFS= read -r line; do
        [[ -z $line ]] && continue
        if ! [[ $line =~ ^(NVC_[A-Z_]+)=([A-Za-z0-9._:/@-]*)$ ]]; then
            echo "site: not a NVC_NAME=value line" >&2
            return 1
        fi
        name=${BASH_REMATCH[1]} value=${BASH_REMATCH[2]}
        case "$name" in
            NVC_DOMAIN) domain=$value ;;
            NVC_CERT_FILE) cert_file=$value ;;
            NVC_KEY_FILE) key_file=$value ;;
            NVC_SUBNET) subnet=$value ;;
            NVC_PROXY) proxy=$value ;;
            NVC_APNS_KEY_FILE) apns_file=$value ;;
            NVC_APNS_KEY_ID) apns_key_id=$value ;;
            NVC_APNS_TEAM_ID) apns_team_id=$value ;;
            NVC_APNS_TOPIC) apns_topic=$value ;;
            NVC_ATTEST_APP_ID) attest_app_id=$value ;;
            NVC_GATE) gate=$value ;;
            NVC_GATE_PROCESSOR) gate_processor=$value ;;
            NVC_GATE_CLOUD_MAILBOX) gate_mailbox=$value ;;
            NVC_GATE_SANDBOX_CLASS) gate_sandbox=$value ;;
            NVC_GATE_PRODUCTION_CLASS) gate_production=$value ;;
            *) echo "site: unknown name $name" >&2; return 1 ;;
        esac
    done < <(base64 -d <<<"${1:-}" 2>/dev/null)
    : "${cert_file:=/etc/letsencrypt/live/$domain/fullchain.pem}"
    : "${key_file:=/etc/letsencrypt/live/$domain/privkey.pem}"
    [[ $domain =~ ^[A-Za-z0-9.-]+$ && $cert_file == /* && $key_file == /* \
        && $subnet =~ ^[0-9.]+/[0-9]+$ && $proxy =~ ^[0-9.]+$ ]] || {
        echo "site: a value is not what its name asks for" >&2
        return 1
    }
    # push to Apple: all three or none
    if [[ -n $apns_file || -n $apns_key_id || -n $apns_team_id ]]; then
        [[ $apns_file == /* && $apns_key_id =~ ^[A-Z0-9]{10}$ && $apns_team_id =~ ^[A-Z0-9]{10}$ ]] || {
            echo "site: NVC_APNS_KEY_FILE (absolute), NVC_APNS_KEY_ID and NVC_APNS_TEAM_ID (10 characters) go together" >&2
            return 1
        }
    fi
    [[ -z $apns_topic || $apns_topic =~ ^[A-Za-z0-9.-]+$ ]] || {
        echo "site: NVC_APNS_TOPIC is a bundle id" >&2
        return 1
    }
    [[ -z $attest_app_id || $attest_app_id =~ ^[A-Z0-9]{10}\.[A-Za-z0-9.-]+$ ]] || {
        echo "site: NVC_ATTEST_APP_ID is the team id, a dot and the bundle id" >&2
        return 1
    }
    # The grant gate: [gate] is written only for NVC_GATE=1, and the app it
    # serves is the one of NVC_ATTEST_APP_ID. Its other values would be lost
    # silently without the switch, so they are refused then.
    [[ -z $gate || $gate == 1 ]] || {
        echo "site: NVC_GATE is 1 or not set" >&2
        return 1
    }
    if [[ -z $gate ]]; then
        [[ -z $gate_processor && -z $gate_mailbox && -z $gate_sandbox && -z $gate_production ]] || {
            echo "site: NVC_GATE_* values need NVC_GATE=1" >&2
            return 1
        }
    else
        [[ -n $attest_app_id ]] || {
            echo "site: NVC_GATE=1 needs NVC_ATTEST_APP_ID (the app the gate serves)" >&2
            return 1
        }
    fi
    [[ -z $gate_processor || $gate_processor =~ ^[A-Za-z0-9._-]+$ ]] || {
        echo "site: NVC_GATE_PROCESSOR is a plain name" >&2
        return 1
    }
    [[ -z $gate_mailbox || $gate_mailbox =~ ^[0-9a-f]{32}$ ]] || {
        echo "site: NVC_GATE_CLOUD_MAILBOX is 32 lower-case hex digits" >&2
        return 1
    }
    # never a paid class: a sandbox purchase is free
    [[ -z $gate_sandbox || $gate_sandbox =~ ^(beta|review|trial)$ ]] || {
        echo "site: NVC_GATE_SANDBOX_CLASS is beta, review or trial" >&2
        return 1
    }
    [[ -z $gate_production || $gate_production =~ ^(beta|review|trial)$ ]] || {
        echo "site: NVC_GATE_PRODUCTION_CLASS is beta, review or trial" >&2
        return 1
    }
}

# The [gate] section for the values read_site found: nothing without NVC_GATE=1.
gate_section() {
    [[ -n $gate ]] || return 0
    printf '\n[gate]\n'
    [[ -z $gate_processor ]] || printf 'processor = "%s"\n' "$gate_processor"
    [[ -z $gate_sandbox ]] || printf 'sandbox_class = "%s"\n' "$gate_sandbox"
    [[ -z $gate_production ]] || printf 'production_class = "%s"\n' "$gate_production"
    [[ -z $gate_mailbox ]] || printf 'cloud_mailbox = "%s"\n' "$gate_mailbox"
}

main() {
    local sha=${1:?commit} sum=${2:?sha256 of the snapshot} site=${3:-}
    if ! [[ $sha =~ ^[0-9a-f]{40}$ && $sum =~ ^[0-9a-f]{64}$ && $site =~ ^[A-Za-z0-9+/=]*$ ]]; then
        echo "usage: install.sh <commit sha> <snapshot sha256> [<site.env as base64>]" >&2
        exit 2
    fi
    read_site "$site" || exit 2
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    receive_snapshot "$work" "$sum"
    # nothing after this reads the caller's stdin
    install_snapshot "$sha" "$work/src.tar" </dev/null
}

install_snapshot() {
    local sha=$1 tarball=$2
    # NVC_BASE only for the tests
    base=${NVC_BASE:-/srv/nurvoice-connect}

    # left behind by deploys that still went through a fixed /tmp path
    sudo rm -f /tmp/nvc-src.tar

    # service user matching the container's uid
    if ! getent passwd nvconnect >/dev/null; then
        sudo useradd --system --uid 10001 --user-group --no-create-home \
            --home-dir "$base" --shell /usr/sbin/nologin nvconnect
    fi

    sudo install -d -m 0755 -o root -g root "$base" "$base/bin"
    sudo install -d -m 0750 -o 10001 -g 10001 "$base/data" "$base/tls" "$base/apns"

    # fresh source snapshot, owned by root
    sudo rm -rf "$base/src.new"
    sudo install -d -m 0755 "$base/src.new"
    sudo tar -x -f "$tarball" -C "$base/src.new"
    sudo rm -rf "$base/src"
    sudo mv "$base/src.new" "$base/src"
    echo "$sha" | sudo tee "$base/REVISION" >/dev/null

    here=$base/src/deploy/connect/vps
    # The new compose file and configuration wait next to the live ones
    # until the image is built and has checked the configuration: a failed
    # deploy leaves what runs (and what a restart would read) as it was.
    sudo install -m 0644 "$here/compose.yaml" "$base/compose.yaml.new"
    # the host's values: the certificate unit reads site.env as its
    # environment (at once: it may run before this deploy is through),
    # compose reads .env (the subnet) once the new configuration is live
    printf 'NVC_DOMAIN=%s\nNVC_CERT_FILE=%s\nNVC_KEY_FILE=%s\nNVC_SUBNET=%s\nNVC_PROXY=%s\n' \
        "$domain" "$cert_file" "$key_file" "$subnet" "$proxy" >"$work/site.env"
    if [[ -n $apns_file ]]; then
        printf 'NVC_APNS_KEY_FILE=%s\nNVC_APNS_KEY_ID=%s\nNVC_APNS_TEAM_ID=%s\n' \
            "$apns_file" "$apns_key_id" "$apns_team_id" >>"$work/site.env"
    fi
    if [[ -n $apns_topic ]]; then
        printf 'NVC_APNS_TOPIC=%s\n' "$apns_topic" >>"$work/site.env"
    fi
    if [[ -n $attest_app_id ]]; then
        printf 'NVC_ATTEST_APP_ID=%s\n' "$attest_app_id" >>"$work/site.env"
    fi
    if [[ -n $gate ]]; then
        printf 'NVC_GATE=1\n' >>"$work/site.env"
        local v
        for v in "NVC_GATE_PROCESSOR=$gate_processor" "NVC_GATE_CLOUD_MAILBOX=$gate_mailbox" \
            "NVC_GATE_SANDBOX_CLASS=$gate_sandbox" "NVC_GATE_PRODUCTION_CLASS=$gate_production"; do
            [[ $v == *= ]] || printf '%s\n' "$v" >>"$work/site.env"
        done
    fi
    sudo install -m 0644 "$work/site.env" "$base/site.env"
    sudo install -m 0644 "$work/site.env" "$base/.env.new"
    # only the gateway of the container's subnet is a trusted proxy
    sudo sed "s|^trusted_proxies = .*|trusted_proxies = [\"$proxy/32\"]|" "$here/connect.toml" >"$work/connect.toml"
    if [[ -n $apns_topic ]]; then
        # the key signs for every app of its team: only this one is served
        sudo sed -i "s|^topics = \[\]|topics = [\"$apns_topic\"]|" "$work/connect.toml"
    fi
    if [[ -n $attest_app_id ]]; then
        # App Attest in log mode for this app only: proofs are checked and
        # logged, registrations without a valid one are still accepted
        sed -i -e 's|^mode = "off"|mode = "log"|' \
            -e "s|^app_ids = \[\]|app_ids = [\"$attest_app_id\"]|" "$work/connect.toml"
    fi
    if [[ -n $apns_file ]]; then
        # a copy the container's user may read, like the relay's certificate;
        # the key's own place on the host stays as it is
        sudo install -m 0400 -o 10001 -g 10001 "$apns_file" "$base/apns/AuthKey.p8"
        printf '\n[push.apns]\nkey_path = "/run/secrets/apns/AuthKey.p8"\nkey_id = "%s"\nteam_id = "%s"\n' \
            "$apns_key_id" "$apns_team_id" >>"$work/connect.toml"
    fi
    # connect.toml is rebuilt from the repository on every deploy, so the
    # gate lives in site.env; team and bundle id come from [attest]
    gate_section >>"$work/connect.toml"
    sudo install -m 0644 "$work/connect.toml" "$base/connect.toml.new"
    sudo sed "s|@NVC_CERT_FILE@|$cert_file|" "$here/nurvoice-connect-cert.path" >"$work/nurvoice-connect-cert.path"
    sudo install -m 0755 "$here/nurvoice-connect-firewall.sh" "$here/nurvoice-connect-cert.sh" "$base/bin/"
    sudo install -m 0644 "$here/nurvoice-connect-firewall.service" \
        "$here/nurvoice-connect-cert.service" "$work/nurvoice-connect-cert.path" /etc/systemd/system/
    sudo systemctl daemon-reload
    sudo systemctl enable nurvoice-connect-firewall.service nurvoice-connect-cert.path
    sudo systemctl restart nurvoice-connect-firewall.service
    sudo systemctl start nurvoice-connect-cert.path
    sudo env NVC_DOMAIN="$domain" NVC_CERT_FILE="$cert_file" NVC_KEY_FILE="$key_file" "$base/bin/nurvoice-connect-cert.sh"

    cd "$base"
    sudo env NVC_SUBNET="$subnet" docker compose -f compose.yaml.new build
    if ! sudo test -s "$base/tls/fullchain.pem"; then
        echo "no TLS certificate for $domain yet: not starting (the relay needs it)" >&2
        exit 3
    fi
    sudo env NVC_SUBNET="$subnet" docker compose -f compose.yaml.new run --rm -T --no-deps \
        -v "$base/connect.toml.new:/etc/nurvoice-connect/connect.new.toml:ro" \
        connect --config /etc/nurvoice-connect/connect.new.toml --check
    sudo mv -f "$base/compose.yaml.new" "$base/compose.yaml"
    sudo mv -f "$base/connect.toml.new" "$base/connect.toml"
    sudo mv -f "$base/.env.new" "$base/.env"
    sudo docker compose up -d --remove-orphans
    sudo docker image prune -f --filter label=com.docker.compose.project=nurvoice-connect >/dev/null || true
    sudo docker compose ps
}

# NVC_INSTALL_SOURCE_ONLY=1 only defines the functions (for the tests).
if [[ ${NVC_INSTALL_SOURCE_ONLY:-} != 1 ]]; then
    main "$@"
fi
