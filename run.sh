#!/bin/sh
./target/release/aether-session --kms /dev/dri/card0 --evdev-auto --kb-layout de --kb-variant nodeadkeys --natural-scroll --exec aether-term --super-only
