#!/bin/sh
# Stops reading but stays alive.
exec 0<&-
exec /bin/sleep 60
