# rkos

Buildroot-based Linux image for the Rootkit Labs hardware.

From the repository root, initialize Buildroot and build the board you want.

```sh
git submodule update --init
make 4reel       # build/4reel/
make rk-sentinel # build/rk-sentinel/
```

Run `make` to list the boards in `configs/`. Each board keeps its own
`.config`, toolchain, packages, and images in `build/<board>/`. The boards
share downloaded sources in `buildroot/dl/`.

`make <board>` reuses the existing configuration unless
`configs/<board>_defconfig` is newer.

To load a defconfig without building, or reset a board to its defaults, run
`make <board>_defconfig`. You can then run Buildroot targets in that directory.

```sh
make 4reel_defconfig
make -C build/4reel menuconfig
make -C build/4reel
```

## Networking
Assuming the network you plug `eth0` into is DHCPing addresses on the `192.168.1.x` subnet.


| Interface | IP address |
|---|---|
| `eth0` | `192.168.1.x` (dhcp)  |
| `usb0` | `192.168.77.1` (fixed) |
| Target machine | `192.168.77.10`–`192.168.77.20` |

With USB-C alone, `eth0` has no IP. All traffic from your target machine is NAT'd through to ethernet, so the adapter will effectivly work as an adapter.

## OTA Update

The two images are written to `build/<board>/images/`.
1. `norflash.img` contains SPL and u-boot. It is flashed to NOR flash (and packaged inside `sdcard.img`).
2. `sdcard.img` container `norflash.img` at the begining, the kernel, dtb, and rootfs. It is flashed to the SD card initially and also used for OTA updates.

To update the firmware, you want to flash the SD card image to your sd card.
``` bash
sudo dd if=sdcard.img of=/dev/sdX # Where "X" is replaced with your device
```

On this first successful boot, this will write the `norflash.img` image to the nor flash.

```text
SPI NOR (16/32 MiB)
   0 MiB  +--------------------------------------------------+
          | Boot region (SPL and U-Boot)                     |
          |   64 KiB  SPL / DDR loader                       |
          |  384 KiB  U-Boot                                 |
   1 MiB  +--------------------------------------------------+
          | JFFS2 settings, mounted at /config               |
          |   c2kitc.toml                                    |
          |   4reel-web.calibration                          |
          |   root-password (hash)                           |
  16 MiB  +--------------------------------------------------+

SD card (after flashing sdcard.img)
   0 MiB  +--------------------------------------------------+
          | MBR                                              |
  32 KiB  +--------------------------------------------------+
          | Boot region (SPL and U-Boot)                     |
  48 MiB  +--------------------------------------------------+
          | ext4 root (/dev/mmcblk0p1), mounted at /         |
          |   /boot/zImage        Linux kernel               |
          |   /boot/*.dtb         device tree                |
          |   /boot/norflash.img  bundled NOR image          |
          |   /etc, /usr, ...     Linux root filesystem      |
 560 MiB  +--------------------------------------------------+
          | Unpartitioned space                              |
          |   OTA stages the raw sdcard.img near the end     |
          +--------------------------------------------------+
          | Last 512-byte sector: OTA marker                 |
          +--------------------------------------------------+
```

Initially the NOR is blank, the SD bootloader starts Linux. On first boot `norflash.img` it written, to NOR, and removes the file. Later boots use NOR U-Boot to load Linux from the SD card.

Linux stages the image at the end of the card. On reboot, U-Boot copies it to the start of the card, verifies the write, and clears the OTA marker. The settings in `/config` survive the SD image replacement.
