#!/usr/bin/env bash
set -euo pipefail

# Require root for system installation and accept an optional TLS certificate, key, and CA.
if (( EUID != 0 )); then
    echo "Run this installer with sudo." >&2
    exit 1
fi
if (( $# == 1 || $# > 3 )); then
    echo "Usage: sudo ./scripts/install.sh [TLS_CERT TLS_KEY [PROVISION_CA]]" >&2
    exit 2
fi

# Resolve paths from the checkout so the script works from any working directory.
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
config=/etc/c2kitd.toml
tls_dir=/etc/c2kitd/tls
web_root=/usr/local/share/c2kitd/www

# Use the checkout's test certificates on a first install if both exist.
if (( $# == 0 )) && [[ ! -e "$config" && -f "$repo/device-tls.crt" && -f "$repo/device-tls.key" ]]; then
    set -- "$repo/device-tls.crt" "$repo/device-tls.key"
fi

# Validate the TLS files before replacing any installed copies.
if (( $# >= 2 )); then
    certificate_key=$(openssl x509 -in "$1" -noout -pubkey)
    private_key_public=$(openssl pkey -in "$2" -passin pass: -pubout)
    if [[ "$certificate_key" != "$private_key_public" ]]; then
        echo "The TLS certificate and private key do not match." >&2
        exit 1
    fi
fi
if (( $# == 3 )); then
    openssl x509 -in "$3" -noout
fi

# Build only c2kitd as the person who invoked sudo.
install_user=${SUDO_USER:-root}
install_group=$(id -gn "$install_user")
install_home=$(getent passwd "$install_user" | cut -d: -f6)
(
    cd "$repo"
    runuser -u "$install_user" -- env "PATH=$install_home/.cargo/bin:$PATH" \
        cargo build --release --locked -p c2kitd --target-dir "$repo/target"
)

# Serialize changes to the installed files and systemd unit.
exec 9>/run/lock/c2kitd-install.lock
flock 9

# Create the installation directories and grant the service account access to TLS.
install -d -m 0755 /usr/local/bin "$web_root"
install -d -m 0750 -o root -g "$install_group" /etc/c2kitd "$tls_dir"

# Install device TLS files and make the private key readable only by the installer account and root.
if (( $# >= 2 )); then
    install -m 0644 -- "$1" "$tls_dir/device.crt"
    install -m 0600 -- "$2" "$tls_dir/device.key"
    if (( $# == 3 )); then
        install -m 0644 -- "$3" "$tls_dir/provision-ca.crt"
    fi
fi
if [[ -f "$tls_dir/device.key" ]]; then
    chmod 0600 "$tls_dir/device.key"
    chown "$install_user:$install_group" "$tls_dir/device.key"
fi

# Copy the dashboard assets into the system shared-data directory.
umask 022
cp -R --no-preserve=mode,ownership -- "$repo/www/." "$web_root/"

# Write a default config on first install and enable device TLS if a key pair is present.
if [[ ! -e "$config" ]]; then
    cat > "$config" <<EOF
database = "/var/lib/c2kitd/c2kit.sqlite3"

[web]
port = 8080
origin = "http://127.0.0.1:8080"
root = "$web_root"
EOF
    if [[ -f "$tls_dir/device.crt" && -f "$tls_dir/device.key" ]]; then
        cat >> "$config" <<EOF

[device]
bind = "127.0.0.1"
port = 8443
tls_cert = "$tls_dir/device.crt"
tls_key = "$tls_dir/device.key"
EOF
        if [[ -f "$tls_dir/provision-ca.crt" ]]; then
            printf 'provision_ca = "%s/provision-ca.crt"\n' "$tls_dir" >> "$config"
        fi
    fi
fi
chown "root:$install_group" "$config"
chmod 0640 "$config"

# Install the compiled executable.
install -m 0755 "$repo/target/release/c2kitd" /usr/local/bin/c2kitd

# Run c2kitd as the installer account and enable and restart the service.
sed "s/@INSTALL_USER@/$install_user/" "$repo/c2kitd/c2kitd.service.in" > /etc/systemd/system/c2kitd.service
chmod 0644 /etc/systemd/system/c2kitd.service
systemctl daemon-reload
systemctl enable c2kitd.service
systemctl restart c2kitd.service
