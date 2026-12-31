#!/bin/bash
# Put the binaries of out/ into container images: out/image-arm64.oci.tar and out/image-amd64.oci.tar. Nothing is pushed without PUSH.
# LOAD=1 also loads the image of this machine into Docker, as forgebench-gateway:candidate.
# PUSH=NAME:TAG also pushes both as one image, for example ghcr.io/OWNER/forgebench-gateway:0.1.0. Sign in to the registry first.
set -euo pipefail; cd "$(dirname "$0")"; OUT=${OUT:-$PWD/out}; D=${DOCKER:-docker}
export SOURCE_DATE_EPOCH=$(git -C .. show -s --format=%ct "$(sed -n 's/^commit //p' "$OUT/BUILD.txt")")
c=$(mktemp -d); trap 'rm -rf "$c"' EXIT; cp Dockerfile "$c/"; mkdir -p "$c/stage/arm64" "$c/stage/amd64"
cp "$OUT/forgebench-gateway-linux-arm64" "$c/stage/arm64/forgebench-gateway"; cp "$OUT/forgebench-gateway-linux-x86_64" "$c/stage/amd64/forgebench-gateway"; cp "$OUT/THIRD_PARTY_NOTICES.txt" "$c/stage/"
for a in arm64 amd64; do
  $D buildx build -q --platform linux/$a --provenance=false --sbom=false --no-cache --output "type=oci,dest=$OUT/image-$a.oci.tar,rewrite-timestamp=true" "$c" >/dev/null
  echo "linux/$a $(tar -xOf "$OUT/image-$a.oci.tar" index.json | python3 -c 'import json,sys; print(json.load(sys.stdin)["manifests"][0]["digest"])') $(stat -f %z "$OUT/image-$a.oci.tar" 2>/dev/null || stat -c %s "$OUT/image-$a.oci.tar") bytes"
done | tee "$OUT/IMAGES.txt"
[ -z "${LOAD:-}" ] || $D buildx build -q --load --provenance=false -t forgebench-gateway:candidate "$c"
[ -z "${PUSH:-}" ] || $D buildx build -q --platform linux/arm64,linux/amd64 --provenance=false --sbom=false --no-cache --output "type=image,name=$PUSH,push=true,oci-mediatypes=true,unpack=false,rewrite-timestamp=true" "$c"
