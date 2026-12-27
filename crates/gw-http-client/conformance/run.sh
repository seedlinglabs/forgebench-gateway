#!/bin/sh
# Conformance groups against the prototype gateway with this crate as its provider client.
# Run inside the fb-rust image, with valkey-server: conformance/run.sh [tls|plain] [conform.py options]
set -e
mode=$1; shift
work=/tmp/gate; mkdir -p $work
cp -r /p/blood/rust/src /p/blood/rust/Cargo.toml $work/
cp /p/native/crates/gw-http-client/conformance/upstream.rs $work/src/upstream.rs
sed -i 's#^\[dependencies\]#[dependencies]\ngw-http-client = { path = "/p/native/crates/gw-http-client" }\ngw-types = { path = "/p/native/crates/gw-types" }#; s/^lto.*/lto = false/; s/^opt-level.*/opt-level = 1/; s/^codegen-units.*//' $work/Cargo.toml
cargo build -q --release --manifest-path $work/Cargo.toml
if [ "$mode" = tls ]; then
  cd $work
  openssl ecparam -name prime256v1 -genkey -noout -out ca.key
  openssl req -x509 -new -key ca.key -subj "/CN=conform" -days 30 -out ca.pem
  openssl ecparam -name prime256v1 -genkey -noout -out key.pem
  openssl req -new -key key.pem -subj "/CN=mock" -out mock.csr
  echo "subjectAltName=IP:127.0.0.1" > ext
  openssl x509 -req -in mock.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 30 -extfile ext -out cert.pem 2>/dev/null
  export CONFORM_CA=$work/ca.pem CONFORM_CERT=$work/cert.pem CONFORM_KEY=$work/key.pem
fi
exec python /p/native/crates/gw-http-client/conformance/tls_driver.py --cmd "/target/release/gate {config}" "$@"
