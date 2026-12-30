# Raspberry Pi

## First install

1. Get the firmware and a kernel as in [kernel.md](kernel.md).
2. Create the appliance: `crazy new kitchen --board pi3`.
3. Build the image: `crazy build`.
4. Write it to the SD card: `sudo crazy flash crazy.img /dev/sdX`.
5. Boot the Pi with Ethernet connected and open `http://kitchen/`. The password is the
   output of `crazy token`. The user name is ignored.

After that, `crazy update` installs new versions over the network.

## Serial console

All boot output and service logs go to the UART on GPIO 14 and 15 at 115200 baud. Connect a
3.3 V USB serial adapter and run `picocom -b 115200 /dev/ttyUSB0`. On a Pi 3, Bluetooth
normally owns the main UART. Add `dtoverlay=disable-bt` to `kernel.config_txt` to move it back
to the header pins.

## Pi 3 and Zero 2 W

* These boards have no `tryboot`, so a kernel that fails before init cannot roll back. See
  [updates.md](updates.md).
* The Zero 2 W has 512 MB of RAM. To test with that limit on a Pi 3, add `total_mem=512` to
  `kernel.config_txt`.
* The Zero 2 W has no Ethernet. Wi-Fi is not supported yet.
