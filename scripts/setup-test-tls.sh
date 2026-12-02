#!/usr/bin/env bash
set -eu
cd -- "$(dirname -- "$0")/.."

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 365 \
    -subj /CN=c2kitd -addext 'subjectAltName=DNS:c2kitd,DNS:localhost,IP:127.0.0.1' \
    -keyout device-tls.key -out device-tls.crt

echo "Test certificates generated, do not use them for production!"
