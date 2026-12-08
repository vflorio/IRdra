# IRdra

An ESP32-POE-ISO emits the modulated IR pulse on GPIO4 and picks the channel with four select bits.
A CD74HC4067 mux routes the pulse to one of 16 outputs; two ULN2803A sink the current of the IR LED on that channel.
Two receivers capture codes from the original remotes.

The board is driven over the network: a client sends it a pulse train and a channel number over HTTP, and the board replies once transmission is done.

[![Schematic](schema/schematic.png)](schema/schematic.png)

## Firmware

Rust, bare metal on [esp-hal](https://github.com/esp-rs/esp-hal), in [firmware/](firmware/).
For now it only selects the mux channel: type a number from 0 to 15 on the serial console and it sets S0–S3, keeping SIG low.

### Setup

The ESP32 is an Xtensa chip and needs the `esp` Rust toolchain, installed by espup through rustup.

```sh
cargo install espup espflash --locked
export PATH="$HOME/.cargo/bin:$PATH"   # add it to your shell profile too
espup install
```

### Flash

Connect the board over USB, then from `firmware/`:

```sh
./flash.sh                  # build in release mode and flash
./flash.sh -m               # flash, then open the serial monitor
./flash.sh -p /dev/ttyUSB0  # pick the port explicitly
```

The script sources `~/export-esp.sh` on its own.

### Console

```sh
./console.sh                     # interactive monitor (resets the board), Ctrl+C to quit
./console.sh 5                   # select channel 5 and print the reply
./console.sh -d 2 $(seq 0 15)    # step through all channels, 2 s each
./console.sh -p /dev/ttyUSB0 7   # pick the port explicitly
```

Without `-p`, `console.sh` uses the only `/dev/ttyUSB*` or `/dev/ttyACM*` it finds, and `flash.sh` lets espflash pick the board it recognizes.
