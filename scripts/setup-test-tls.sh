#!/usr/bin/env bash
set -eu
cd -- "$(dirname -- "$0")/.."

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 365 \
    -subj /CN=c2kitd -addext 'subjectAltName=DNS:c2kitd,DNS:localhost,IP:127.0.0.1' \
    -keyout device-tls.key -out device-tls.crt

server_config=c2kitd/c2kitd.conf
client_config=c2kitc/c2kitc.conf

server=$(sed -E '/^[[:space:]]*(tls_cert|tls_key)[[:space:]]*=/d' "$server_config")
client=$(sed -E '/^[[:space:]]*ca_file[[:space:]]*=/d' "$client_config")

printf '%s\ntls_cert=../device-tls.crt\ntls_key=../device-tls.key\n' "$server" > "$server_config"
printf '%s\nca_file=../device-tls.crt\n' "$client" > "$client_config"

echo "Test certificates generated, do not use them for production!"
