#!/bin/sh
# Abandons a process at once, without waiting for the end of the session, then sends every frame back.
[ "$1" = subprocess ] || exit 0
(setsid /bin/sleep 60 &)
exec /bin/cat
