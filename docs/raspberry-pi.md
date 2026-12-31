# Raspberry Pi

## Try the release image

Each [release](https://github.com/jmnser/crazy/releases/latest) has an image for the Pi 3B that
runs the `hello` example service. It has no access token, so you add your own.

1. Write `crazyos_<version>_pi3b.img.xz` to the SD card with Raspberry Pi Imager ("Use custom"),
   or: `xz -dc crazyos_*_pi3b.img.xz | sudo dd of=/dev/sdX bs=4M conv=fsync`.
2. Create an appliance, whose token the card gets: `crazy new kitchen --board pi3 && cd kitchen`.
3. Mount the card's `CRAZYBOOT` partition, write the token to it and eject the card:
   `crazy token > /media/$USER/CRAZYBOOT/token.txt`.
4. Boot the Pi with Ethernet connected. It stores the token's hash and erases `token.txt`.
5. Check it with `crazy status -a crazyos`.
6. Get the firmware and a kernel as in [kernel.md](kernel.md), then replace the example with
   your appliance: `crazy update -a crazyos`.

To reset a forgotten token, write a new `token.txt` the same way. Only images built without a
token read it; an image from `crazy build` erases it unread.

## First install

1. Get the firmware and a kernel as in [kernel.md](kernel.md).
2. Create the appliance: `crazy new kitchen --board pi3`.
3. Build the image: `crazy build`.
4. Write it to the SD card: `sudo crazy flash crazy.img /dev/sdX`.
5. Boot the Pi with Ethernet connected and open `http://kitchen/`. The password is the
   output of `crazy token`. The user name is ignored.

After that, `crazy update` installs new versions over the network.

## First boot checklist

On the serial console (see below), a good first boot shows, in this order:

1. The kernel log, ending with `Run /init as init process`.
2. `INFO crazyOS init`, then `booted slot a` and `hardware watchdog armed`.
3. `eth0: <address>/<prefix>` once DHCP answers, then `started hello`.

Then `crazy status -a <address>` lists the services. If the kernel log never appears, the
firmware did not start the kernel: check that `a/kernel.img` and `a/bcm2710-rpi-3-b.dtb` are on
the card and that `config.txt` names `os_prefix=a/`.

## Serial console

All boot output and service logs go to the UART on GPIO 14 and 15 at 115200 baud. Connect a
3.3 V USB serial adapter and run `picocom -b 115200 /dev/ttyUSB0`. On a Pi 3 this is the mini
UART, which `enable_uart=1` (set by crazyOS) keeps at a stable baud rate. For the full PL011
UART, add `dtoverlay=disable-bt` to `kernel.config_txt`, which turns off Bluetooth.

## Pi 3 and Zero 2 W

* These boards have no `tryboot`, so a kernel that fails before init cannot roll back. See
  [updates.md](updates.md).
* The Zero 2 W has 512 MB of RAM. To test with that limit on a Pi 3, add `total_mem=512` to
  `kernel.config_txt`.
* The Zero 2 W has no Ethernet. Wi-Fi is not supported yet.
