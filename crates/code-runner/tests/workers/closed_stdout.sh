#!/bin/sh
# Closes its output but stays alive.
exec 1>&-
exec /bin/sleep 60
