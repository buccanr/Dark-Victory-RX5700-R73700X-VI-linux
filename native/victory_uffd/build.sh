#!/bin/sh
# Builds victory_uffd.so (host gcc); optional argument: directory to install it in.
set -e
cd "$(dirname "$0")"
gcc -O2 -Wall -shared -fPIC -o victory_uffd.so victory_uffd.c
[ -n "$1" ] && cp victory_uffd.so "$1/"
true
