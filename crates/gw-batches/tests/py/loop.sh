#!/bin/sh
# Rounds in pieces, so that a stop loses little: loop.sh SCRIPT MODE FIRST_SEED PIECES ROUNDS
i=0
while [ $i -lt "$4" ]; do
  python3 "$(dirname "$0")/$1" "$2" $(($3 + i * $5)) "$5" || exit 1
  i=$((i + 1))
done
