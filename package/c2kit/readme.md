# c2kit

c2kit monitors Linux devices. Devices report their system information and check in over TLS. The dashboard shows when each enrolled device was last seen.


## Build on Linux

Use a current stable Rust toolchain, a C linker, and `pkg-config`. On Arch Linux, install the development libraries and build the workspace.

```sh
sudo pacman -S --needed base-devel rust openssl sqlite
cargo build --release --locked --workspace
```

To build only the device client, run `cargo build --release --locked -p c2kitc`. The client build needs OpenSSL. SQLite is a dependency of the daemon package.

## Local test environment

```sh
./scripts/setup-test-tls.sh
./target/release/c2kitd c2kitd/c2kitd.toml
```

Open `http://127.0.0.1:8080`, create an account, and add a device. Set `device_key` in `c2kitc/c2kitc.toml` to the dashboard's enrollment key and run the client.

```sh
./target/release/c2kitc c2kitc/c2kitc.toml
```

## Configuration

The daemon's TOML config has a `[web]` section for the dashboard and a `[device]` section for the TLS listener. Omit `[device]` to run the dashboard alone. The client config uses top-level settings.

The binaries default to `/etc/c2kitd.toml` and `/etc/c2kitc.toml`. Existing `.conf` files still work when passed directly or installed at the previous `/etc` paths if the default TOML files are absent.

Relative TLS and web asset paths resolve from the config file directory. A relative `database` path resolves from the daemon's working directory. Both config formats can use an existing SQLite database.
