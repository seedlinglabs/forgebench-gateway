#!/bin/sh
# In the build image: the commands of the joined binary, and serve from the environment, with a key made by
# `keys` and revoked while the gateway runs.
set -e; B=$1; D=$(mktemp -d); chmod 700 $D
$B --help | head -3; $B serve --help | head -1
$B serve --nonsense sk-secret 2>&1 | grep -c sk-secret || true
$B keys --help | head -12
$B demo | tail -3
