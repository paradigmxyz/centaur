#!/usr/bin/env bash
set -euo pipefail

home="${HOME:-/home/agent}"
state="$home/.centaur"
mkdir -p "$state" "$home/workspace"

# A hand runs as uid 1001, so it cannot update the system trust store. Compose a
# writable bundle from the image's roots plus the certificate-only mount and
# point every client that honors one of these variables at it.
ca_mount="/etc/centaur-hand/ca.crt"
if [ -s "$ca_mount" ]; then
    # Always start from the image roots: hands may egress directly, not only
    # through the proxy, so public CAs must stay trusted.
    combined="$state/ca-certificates.crt"
    cat /etc/ssl/certs/ca-certificates.crt "$ca_mount" > "$combined"
    export SSL_CERT_FILE="$combined"
    export REQUESTS_CA_BUNDLE="$combined"
    export NODE_EXTRA_CA_CERTS="$combined"
    export GIT_SSL_CAINFO="$combined"
    export CURL_CA_BUNDLE="$combined"
fi

exec /usr/local/bin/centaur-hand "$@"
