#!/usr/bin/env bash
# Rebuilds the meta contract wasm the bridge embeds. Its code hash is the meta
# contract's address: commit the file and rebuild only on purpose. The bridge
# then publishes the new code under a higher pointer version and carries the
# registrations over.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --target wasm32-unknown-unknown -p fedlink-meta-contract
cp target/wasm32-unknown-unknown/release/fedlink_meta_contract.wasm crates/fedlink-meta-contract/
ls -la crates/fedlink-meta-contract/fedlink_meta_contract.wasm
