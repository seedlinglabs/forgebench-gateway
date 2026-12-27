#!/bin/sh
# One long comparison in the background: ./sweep.sh NAME COMMAND... The result is in work/NAME.log.
mkdir -p "$(dirname "$0")/work"
name=$1; shift
nohup "$(dirname "$0")/run.sh" "$@" > "$(dirname "$0")/work/$name.log" 2>&1 &
