#!/bin/sh
# Starts a process in a session of its own, which starts another one, then sends every frame back.
[ "$1" = subprocess ] || exit 0
setsid /bin/sh -c 'setsid /bin/sleep 60 & exec /bin/sleep 60' &
exec /bin/cat
