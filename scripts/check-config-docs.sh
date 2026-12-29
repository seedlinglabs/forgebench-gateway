#!/bin/sh
# Every setting the code reads is in docs/configuration.md, and every setting there is in the code.
set -eu
cd "$(dirname "$0")/.."
doc=docs/configuration.md
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

sources=$(find crates -path '*/src/*.rs' ! -path '*/gw-golden/*')
grep -hoE '"(FORGEBENCH|VOICE|BATCH|GATEWAY)_[A-Z0-9_]*[A-Z0-9]"' $sources | tr -d '"' | grep -v '^FORGEBENCH_BUILD$' | sort -u > "$work/code"
sed -n '/^const FIELDS/,/^];/p' crates/gw-policy-config/src/policy.rs | grep -oE '"[a-z_]+"' | tr -d '"' | sort -u >> "$work/code"
grep -oE '^\| `[A-Za-z0-9_`, ]+` \|' "$doc" | grep -oE '`[A-Za-z0-9_]+`' | tr -d '`' | sort -u > "$work/doc"

status=0
for name in $(cat "$work/code"); do
    grep -q "\`$name\`" "$doc" || { echo "not in $doc: $name"; status=1; }
done
for name in $(grep -E '^(FORGEBENCH|VOICE|BATCH|GATEWAY)_|^[a-z_]+$' "$work/doc"); do
    grep -qF "\"$name\"" $sources || { echo "not in the code: $name"; status=1; }
done
exit $status
