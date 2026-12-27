#!/bin/sh
# Longer differential run: tests/all.sh SEED SECONDS (inside the container)
for g in text scan sizes caps routes audio media; do python3 tests/differential.py "$1" "$2" $g || exit 1; done
