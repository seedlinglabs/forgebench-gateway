#!/usr/bin/env bash
# Join every crate into one workspace and run the checks.
#
#   join.sh                    assemble, then fmt clippy test doc deny asan
#   join.sh assemble clippy    only these steps, in this order
#
# The crates are COPIED to $OUT (default: native/joined), so nothing under crates/ changes.
# To join them for good, run `join.sh assemble`, look at $OUT, and move it into place.
#
# All steps run even if one fails. The exit status is 1 if any failed.
#
#   OUT=dir        where to put the workspace. It must be under the directory that holds native/.
#   ONLY="a b"     take only these crates. Path dependencies must be among them.
#   CONTEXT=name   Docker context (colima-fb-pyfloor)
#   ADVISORIES=1   let the deny step also fetch and check the RustSec database from GitHub
#   CPUS, MEMORY   container limits (2, 3g)
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
native=$(cd "$here/../../.." && pwd)
root=$(dirname "$native")
OUT=${OUT:-$native/joined}
marker=.made-by-join

die() { echo "join.sh: $*" >&2; exit 1; }

case "$OUT" in "$root"/?*) ;; *) die "OUT must be an absolute path under $root" ;; esac
case "$OUT" in */..*) die "OUT must not contain .." ;; esac

assemble() {
    # Delete only what an earlier run made.
    if [ -e "$OUT" ] && [ ! -e "$OUT/$marker" ]; then
        echo "$OUT exists and was not made by this script"; return 1
    fi
    rm -rf "$OUT" && mkdir -p "$OUT/crates" && touch "$OUT/$marker" || return 1
    cp "$here/Cargo.toml" "$here/clippy.toml" "$here/rustfmt.toml" "$here/deny.toml" "$OUT/" || return 1
    local dir name count=0
    for dir in "$native"/crates/*/; do
        name=$(basename "$dir")
        if [ -n "${ONLY:-}" ]; then
            case " $ONLY " in *" $name "*) ;; *) continue ;; esac
        fi
        if [ ! -f "$dir/Cargo.toml" ]; then
            echo "skipped $name: no Cargo.toml"
            continue
        fi
        # One crate without a target would stop cargo for all of them.
        if [ ! -e "$dir/src/lib.rs" ] && [ ! -e "$dir/src/main.rs" ] && [ ! -d "$dir/src/bin" ] &&
            ! grep -Eq '^\[+(lib|bin)\]' "$dir/Cargo.toml"; then
            echo "skipped $name: no source yet"
            continue
        fi
        mkdir "$OUT/crates/$name"
        # Keep a data directory that happens to be called target: only the top one is cargo's.
        tar -C "$dir" --exclude ./target --exclude ./Cargo.lock --exclude .git -cf - . |
            tar -C "$OUT/crates/$name" -xf - || return 1
        # Cargo refuses a nested [workspace] and ignores nested profiles.
        awk '/^[ \t]*\[/ { drop = $0 ~ /^[ \t]*\[+(workspace|profile)[].]/ } !drop' \
            "$dir/Cargo.toml" > "$OUT/crates/$name/Cargo.toml" || return 1
        count=$((count + 1))
    done
    echo "$count crates in $OUT"
    [ "$count" -gt 0 ]
}

# The same mounts and variables as in AGENTS.md. $1 is a shell script.
rust() {
    [ -e "$OUT/$marker" ] || { echo "run the assemble step first"; return 1; }
    docker --context "${CONTEXT:-colima-fb-pyfloor}" run --rm --init --name "nat-join-$$" \
        --cpus "${CPUS:-2}" --memory "${MEMORY:-3g}" \
        -v "$root:/p" -v fb-target-join:/target -v fb-tools-join:/tools \
        -v fb-cargo:/usr/local/cargo/registry \
        -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_BUILD_JOBS="${CPUS:-2}" \
        -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 \
        -e PYTHONPATH=/p/src -e PYTHONDONTWRITEBYTECODE=1 \
        -w "/p/${OUT#"$root"/}" fb-rust sh -euc "$1"
}

run_step() {
    case $1 in
    assemble) assemble ;;
    fmt) rust 'cargo fmt --all --check' ;;
    clippy) rust 'cargo clippy --workspace --all-targets -- -D warnings' ;;
    test) rust 'cargo test --workspace --no-fail-fast' ;;
    doc) rust 'RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps' ;;
    deny)
        local checks="bans licenses sources"
        [ -n "${ADVISORIES:-}" ] && checks="advisories $checks"
        # The first run compiles cargo-deny, which takes several minutes. 0.21.0 is the newest
        # version that builds with Rust 1.93.
        rust "[ -x /tools/bin/cargo-deny ] || CARGO_TARGET_DIR=/tools/target cargo install cargo-deny --version 0.21.0 --locked --root /tools
              /tools/bin/cargo-deny --workspace check $checks"
        ;;
    asan)
        # Stable rustc ships the sanitizer but hides the flag. Leak checks need ptrace, which
        # the container lacks, and startup leaks interned names on purpose. C libraries are not
        # instrumented, but their heap use is checked. Doc tests can't link it.
        rust 'host=$(rustc -vV | sed -n "s/^host: //p")
              RUSTC_BOOTSTRAP=1 RUSTFLAGS="-Zsanitizer=address" ASAN_OPTIONS=detect_leaks=0 \
              cargo test --workspace --no-fail-fast --lib --bins --tests --target "$host" --target-dir /target/asan'
        ;;
    *) die "unknown step: $1" ;;
    esac
}

[ $# -gt 0 ] || set -- assemble fmt clippy test doc deny asan
results=() failed=0
for step in "$@"; do
    echo "== $step"
    if run_step "$step"; then
        results+=("ok      $step")
    else
        results+=("FAILED  $step")
        failed=1
        # Nothing else can work without the workspace.
        [ "$step" = assemble ] && break
    fi
done
echo "== summary"
printf '%s\n' "${results[@]}"
exit $failed
