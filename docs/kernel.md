# Kernel and firmware

crazyOS does not ship a kernel. Any Linux kernel works if it has these features built in:
`CONFIG_BLK_DEV_INITRD`, `CONFIG_RD_GZIP`, `CONFIG_DEVTMPFS`, `CONFIG_TMPFS`, and the block
driver for the boot disk. Everything else can be a module listed in `kernel.modules`: VFAT and
its code pages for `/boot`, ext4 for `/perm`, network and watchdog drivers. `crazy build`
decompresses `.ko.xz`, `.ko.zst` and `.ko.gz` modules, so the kernel does not need
`CONFIG_MODULE_DECOMPRESS`.

## Raspberry Pi

Use the `boot/` directory of the [Raspberry Pi firmware repository](https://github.com/raspberrypi/firmware/tree/stable/boot):

```sh
git clone --depth 1 --branch stable https://github.com/raspberrypi/firmware
```

Then set `kernel.firmware_dir = "firmware/boot"` and `kernel.image` to `kernel8.img` (Pi 3,
Zero 2 W, Pi 4) or `kernel_2712.img` (Pi 5). The matching modules are in `firmware/modules/`.
Set `kernel.modules_dir` to the release directory there, such as `firmware/modules/6.18.33-v8+`.

The `kernel8.img` kernel has everything a Pi 3B or Zero 2 W needs built in: SD card, VFAT,
ext4, the smsc95xx Ethernet (`eth0`) and the watchdog. Only Wi-Fi (`brcmfmac`) is a module.

### Wi-Fi firmware

The `brcmfmac` driver loads its firmware from `/lib/firmware`. Copy the files for the Pi 3B and
Zero 2 W chips (`43430`, `43436`) from
[firmware-nonfree](https://github.com/RPi-Distro/firmware-nonfree) and set
`kernel.lib_firmware_dir = "lib-firmware"`. The Pi 3B+ and 3A+ need `brcmfmac43455*` instead.

```sh
git clone --depth 1 https://github.com/RPi-Distro/firmware-nonfree
mkdir -p lib-firmware/brcm
cp -L firmware-nonfree/debian/added-firmware/brcm/brcmfmac4343[06]* lib-firmware/brcm/
```

`cp -L` resolves the board-specific links. The files take about 5 MB of the initramfs.

## QEMU

For `qemu-x86-64`, a distribution kernel works. `crazy new` picks the newest readable kernel in
`/usr/lib/modules/*/vmlinuz` with its modules.
