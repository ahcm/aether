#!/bin/sh
./target/release/aether-session --runtime-dir /run/user/1000/aether --kms /dev/dri/card0 --evdev-auto --gpu --exec foot
