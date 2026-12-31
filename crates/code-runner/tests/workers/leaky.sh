#!/bin/sh
# Copies its input to standard error, as a panic message could.
exec /bin/cat >&2
