#!/bin/sh
# Announces a frame of 1 MiB + 1 byte, then stays alive.
printf '\001\000\020\000'
exec /bin/sleep 60
