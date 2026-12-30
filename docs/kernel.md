# Kernel and firmware

crazyOS does not ship a kernel. Any Linux kernel works if it has these features built in:
`CONFIG_BLK_DEV_INITRD`, `CONFIG_RD_GZIP`, `CONFIG_DEVTMPFS`, `CONFIG_TMPFS`, and the block
driver for the boot disk. Everything else can be a module listed in `kernel.modules`: VFAT and
the `cp437` and `iso8859-1` code pages for `/boot`, ext4 for `/perm`, network and watchdog
drivers. Compressed modules (`.ko.zst`, `.ko.xz`) need `CONFIG_MODULE_DECOMPRESS`.

## Raspberry Pi

Use the `boot/` directory of the [Raspberry Pi firmware repository](https://github.com/raspberrypi/firmware/tree/stable/boot):

```sh
git clone --depth 1 --branch stable https://github.com/raspberrypi/firmware
```

Then set `kernel.firmware_dir = "firmware/boot"` and `kernel.image` to `kernel8.img` (Pi 3,
Zero 2 W, Pi 4) or `kernel_2712.img` (Pi 5). The matching modules are in `firmware/modules/`.
Set `kernel.modules_dir` to the release directory there.

## QEMU

For `qemu-x86-64`, a distribution kernel works. `crazy new` picks the newest readable kernel in
`/usr/lib/modules/*/vmlinuz` with its modules.
