# c2kit

c2kit monitors Linux devices over TLS. The dashboard handles enrollment, diagnostics and firmware updates. RKOS devices also serve a local setup page over USB.

## Build and test on Linux

Run these commands from `package/c2kit`. On Arch Linux, install the build dependencies first.

```sh
sudo pacman -S --needed base-devel rust openssl sqlite
cargo test --locked --workspace
cargo build --release --locked --workspace
```

For the device client alone, use `cargo build --release --locked -p c2kitc`. Only the daemon needs SQLite.

## Local dashboard

```sh
./scripts/setup-test-tls.sh
./target/release/c2kitd c2kitd/c2kitd.toml
```

Open `http://127.0.0.1:8080`. The sample config allows existing verified accounts to sign in. To register or reset passwords, configure the `[email]` section in `c2kitd/c2kitd.toml` and set `RESEND_API_KEY` before starting the daemon.

To link an RKOS device, set the listener bind address and public host to addresses the device can reach. Use a TLS certificate for that host. Connect over USB and choose **Add device → Cloud → Set up**.

## Configuration

The client reads `/etc/c2kitc.toml` and the daemon reads `/etc/c2kitd.toml`. Pass a different TOML path as the first argument. Relative TLS and web asset paths resolve from the config directory. A relative database path resolves from the working directory.

Omit `[device]` to run the dashboard alone. The device listener accepts protocol 2 only.

The daemon creates the current schema on startup. It does not migrate historical schemas or import old firmware jobs. Finish outstanding updates before switching versions. New uploads use the database basename with a `.updates` extension.
