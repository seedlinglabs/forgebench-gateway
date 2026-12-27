#!/bin/sh
# Runs inside the build image. Copies the sources, hashes the copy, and works only on the copy, so an
# edit in another crate during a build can't get into a binary. Everything comes from the last commit,
# except gw-server, which comes from the working tree. Every gw- crate is compiled
# again: a file that was changed and put back can be older than what was built from it.
# snapshot.sh COMMAND...   Provenance goes to /snap/BUILD.txt.
set -e
rm -rf /snap; mkdir -p /snap
git config --global --add safe.directory /p/native
commit=$(git -C /p/native rev-parse HEAD)
git -C /p/native archive "$commit" crates | tar -xf - -C /snap
for n in gw-server; do rm -rf "/snap/crates/$n"; mkdir "/snap/crates/$n"
  (cd "/p/native/crates/$n" && tar --exclude=./dist --exclude=./work --exclude=./out -cf - .) | tar -xf - -C "/snap/crates/$n"; done
tree() { (cd "$1" && find src Cargo.toml -type f | LC_ALL=C sort | xargs sha256sum | sha256sum | cut -d' ' -f1); }
{ echo "commit $commit"; echo "from the working tree: gw-server (all others from the commit)"
  rustc --version; echo "SHA-256 of (sha256sum of src and Cargo.toml, sorted by path), per crate:"
  cd /snap/crates; for n in gw-*; do echo "$(tree "$n")  $n"; done; } > /snap/BUILD.txt
find /snap/crates -name '*.rs' -exec touch {} +
cd /snap/crates/gw-server; exec "$@"
