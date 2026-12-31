#!/bin/sh
# Exits like Monty over its memory limit (OOM_EXIT_CODE), except for the startup check.
[ "$1" = subprocess ] || exit 0
exit 65
