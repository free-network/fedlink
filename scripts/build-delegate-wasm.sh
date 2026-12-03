#!/usr/bin/env bash
# Rebuilds the delegate wasm the portal and the site widget ship. Its hash is
# the delegate's address, under which every site's owner key and every portal
# sign-in is stored: commit the file and rebuild only on purpose. The build it
# replaces goes into fedlink-core's delegate-lineage.txt, so pages carry their
# secrets over from it (Export, then Import).
set -euo pipefail
cd "$(dirname "$0")/.."
wasm=crates/fedlink-delegate/fedlink_delegate.wasm
lineage=crates/fedlink-core/delegate-lineage.txt
# Base58 BLAKE3 of a file: a delegate's code hash.
code_hash() { b3sum --no-names "$1" | python3 -I -c '
import sys
n = int(sys.stdin.read().strip(), 16)
abc = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
s = ""
while n:
    n, r = divmod(n, 58)
    s = abc[r] + s
print(s)'; }
old=$(code_hash "$wasm")
# Its own cargo run: built with fedlink-site, it would gain wasm-bindgen.
cargo build --release --target wasm32-unknown-unknown -p fedlink-delegate
cp target/wasm32-unknown-unknown/release/fedlink_delegate.wasm "$wasm"
new=$(code_hash "$wasm")
if [ "$old" != "$new" ] && ! grep -q "^$old " "$lineage"; then
  # Builds since the lineage began answer Export.
  { grep '^#' "$lineage"; echo "$old export"; grep -v '^#' "$lineage"; } > "$lineage.new"
  mv "$lineage.new" "$lineage"
fi
echo "delegate $new (was $old)"
