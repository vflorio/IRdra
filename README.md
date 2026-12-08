# IRdra

An ESP32-POE-ISO emits the modulated IR pulse on GPIO4 and picks the channel with four select bits.
A CD74HC4067 mux routes the pulse to one of 16 outputs; two ULN2803A sink the current of the IR LED on that channel.
Two receivers capture codes from the original remotes.

The board is driven over the network: a client sends it a pulse train and a channel number over HTTP, and the board replies once transmission is done.

[![Schematic](schema/schematic.png)](schema/schematic.png)
