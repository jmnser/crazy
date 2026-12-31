# Raspberry Pi

## Try the release image

Each [release](https://github.com/jmnser/crazy/releases/latest) has an image for the Pi 3B that
runs the `hello` example service. It has no access token, so you add your own.

1. Write `crazyos_<version>_pi3b.img.xz` to the SD card with Raspberry Pi Imager ("Use custom"),
   or: `xz -dc crazyos_*_pi3b.img.xz | sudo dd of=/dev/sdX bs=4M conv=fsync`.
2. Create an appliance, whose token the card gets: `crazy new kitchen --board pi3 && cd kitchen`.
3. Boot the Pi with Ethernet connected. Until it has a token, it prints a pairing code on the
   serial console and the screen every minute: `pairing code K7QM-3XPA, pair with: ...`.
4. Pair it: `crazy pair -a crazyos K7QM-3XPA`. The device stores the hash of the appliance's
   token, and the code is void.
5. Check it with `crazy status -a crazyos`.
6. Get the firmware and a kernel as in [kernel.md](kernel.md), then replace the example with
   your appliance: `crazy update -a crazyos`.

Without a console, write the token to the card instead of step 3 and 4: mount its `CRAZYBOOT`
partition, run `crazy token > /media/$USER/CRAZYBOOT/token.txt`, eject the card and boot. The
device stores the token's hash and erases the file. A new `token.txt` also resets a forgotten
token. Only images built without a token read it; an image from `crazy build` erases it unread.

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

`FAT-fs (mmcblk0p1): Volume was not properly unmounted` on every boot means that an unclean
stop, such as a power cut, once left the boot partition dirty. Linux never clears that flag
itself. Check and clear it on another computer with `sudo fsck.fat -a /dev/sdX1`.

## Serial console

All boot output and service logs go to the UART on GPIO 14 and 15 at 115200 baud. Connect a
3.3 V USB serial adapter and run `picocom -b 115200 /dev/ttyUSB0`. On a Pi 3 this is the mini
UART, whose baud rate follows the core clock. crazyOS sets `enable_uart=1` and pins the clock
with `core_freq=250`, so the console stays readable while the CPU is busy. Pi 4 images keep the
firmware's clock settings, since `core_freq=250` would halve the Pi 4 core clock. If a Pi 4
console is garbled under load, add `core_freq_min=500` to `kernel.config_txt`, which keeps the
core clock at its default, or `core_freq_fixed=1`. For the full PL011 UART, add
`dtoverlay=disable-bt` to `kernel.config_txt`, which turns off Bluetooth.

## Pi 3 and Zero 2 W

* These boards have no `tryboot`, so a kernel that fails before init cannot roll back. See
  [updates.md](updates.md).
* The Zero 2 W has 512 MB of RAM. To test with that limit on a Pi 3, add `total_mem=512` to
  `kernel.config_txt`.
* The Zero 2 W has no Ethernet. Use Wi-Fi, see below.

## Wi-Fi

Init joins WPA2-Personal networks with CCMP (AES), which includes WPA2/WPA3 transition mode.
WPA3-only and enterprise networks are not supported.

1. Get the firmware as in [kernel.md](kernel.md#wi-fi-firmware).
2. Add Wi-Fi to `crazy.toml`:

   ```toml
   [kernel]
   modules = ["brcmfmac", "brcmfmac-cyw", "brcmfmac-wcc"]
   modules_dir = "firmware/modules/6.18.33-v8+"
   lib_firmware_dir = "lib-firmware"

   [network]
   dhcp = ["wlan0"]

   [network.wifi]
   ssid = "home"
   ```

3. Store the passphrase outside `crazy.toml`:

   ```sh
   mkdir -p .crazy && printf '%s\n' 'the passphrase' > .crazy/wifi-passphrase
   ```

4. Build and flash as above. The console shows `wlan0: joined "home"`, then the DHCP address.

`brcmfmac` loads a vendor module with `modprobe`, which crazyOS does not have, so both vendor
modules, `brcmfmac-cyw` and `brcmfmac-wcc`, are listed. Which one a chip needs differs between
kernel versions, and the unused one is harmless.
