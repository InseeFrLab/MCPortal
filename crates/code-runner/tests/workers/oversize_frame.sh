#!/bin/sh
# Announces a frame of 4 GiB, then stays alive.
printf '\377\377\377\377'
exec /bin/sleep 60
