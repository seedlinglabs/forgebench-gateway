#!/bin/sh
# gw-batches' own Python tests, with this crate's client and adapter in place of their loopback.
# Run inside the fb-rust image: conformance/batches.sh SCRIPT.py [ARGS], for example
#   conformance/batches.sh cases.py
#   conformance/batches.sh routes.py shared 1 10
set -e
own=/p/native/crates; work=/tmp/drive; mkdir -p $work/src
python3 - <<'P'
own = "/p/native/crates"
drive = open(own + "/gw-batches/examples/drive.rs").read()
start, end = drive.index("/// The fake provider on this host"), drive.index("struct Body(Bytes);")
shim = open(own + "/gw-http-client/conformance/batches_http.rs").read()
drive = drive[:start] + shim + drive[end:]
drive = drive.replace("use bytes::{Bytes, BytesMut};", "use bytes::Bytes;")
open("/tmp/drive/src/main.rs", "w").write(drive)
P
cat > $work/Cargo.toml <<T
[package]
name = "p04-drive"
version = "0.1.0"
edition = "2024"
[dependencies]
base64 = "0.22"
bytes = "1"
gw-batches = { path = "$own/gw-batches", features = ["oracle"] }
gw-http-client = { path = "$own/gw-http-client" }
gw-store-sqlite = { path = "$own/gw-store-sqlite" }
gw-stored-responses = { path = "$own/gw-stored-responses" }
gw-types = { path = "$own/gw-types" }
rcgen = { version = "0.14", default-features = false, features = ["aws_lc_rs", "pem"] }
socket2 = "0.6"
tokio = { version = "1", features = ["io-util", "macros", "net", "rt-multi-thread"] }
tokio-rustls = { version = "0.26", default-features = false, features = ["aws_lc_rs", "tls12"] }
[workspace]
T
cargo build -q --manifest-path $work/Cargo.toml
export DRIVE=/target/debug/p04-drive PYTHONDONTWRITEBYTECODE=1
export PYTHONPATH=$own/gw-batches/tests/py/shim:/p/wt-rc5
script=$1; shift
exec python3 $own/gw-batches/tests/py/$script "$@"
