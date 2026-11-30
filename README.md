# c2kit

c2kit is a open source platform for deploying c2 (command/control) servers. It's also nativly integrated with Rootkit Labs hardware devices to provide fleet management.


## Getting Started - Test Enviornment
I developed this using Arch linux, there's no reason why it shouldn't work on Debian, Ubuntu etc. Just install the correct dependencies.

```sh
sudo pacman -S --needed base-devel cmake curl libevent libsodium nlohmann-json openssl sqlite
cmake -S . -B build
cmake --build build -j
```

``` sh
./scripts/setup-test-tls.sh # Generate your TLS certs
./build/c2kitd c2kitd/c2kitd.conf

```

## Getting Started - Deployment
