#!/usr/bin/env bash
# Federation on one machine, no TLS, no root: a throwaway Freenet node, a
# GoToSocial on http://localhost:$GTS_PORT and a bridge in debug mode on
# http://localhost:$BRIDGE_PORT. A persona registers a device through a
# client app's meta contract (`client_apps`, as Radica does; the persona key
# certifies it), claims its author account, follows alice on GoToSocial,
# gets her post in its inbox, likes it, replies to it and unlikes it.
#
#   nix develop -c scripts/local-federation.sh [scratch dir]
#
# Needs cargo-built fedlink-bridge and fedlink (target/debug), `freenet`,
# and nixpkgs' gotosocial (fetched with `nix build` when not on PATH).
# Everything lives in the scratch dir; the processes stop on exit. Never
# uses port 7509 (a real node).
set -euo pipefail

NODE_PORT=${NODE_PORT:-7611}
BRIDGE_PORT=${BRIDGE_PORT:-8180}
ADMIN_PORT=${ADMIN_PORT:-8181}
GTS_PORT=${GTS_PORT:-8280}
for p in "$NODE_PORT" "$BRIDGE_PORT" "$ADMIN_PORT" "$GTS_PORT"; do
  case $p in 7509|7510) echo "port $p is a real node's; pick another" >&2; exit 1 ;; esac
  if ss -ltn | grep -q ":$p "; then echo "port $p is in use" >&2; exit 1; fi
done

repo=$(cd "$(dirname "$0")/.." && pwd)
bin=${FEDLINK_BIN:-$repo/target/debug}
D=${1:-$(mktemp -d -t fedlink-local-XXXXXX)}
mkdir -p "$D"
D=$(cd "$D" && pwd)
echo "scratch dir: $D"

gts=$(command -v gotosocial || true)
if [ -z "$gts" ]; then
  gts=$(nix build --no-link --print-out-paths nixpkgs#gotosocial)/bin/gotosocial
fi
gts_share=$(dirname "$(dirname "$(readlink -f "$gts")")")/share/gotosocial

pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
}
trap cleanup EXIT

wait_for() { # what, command...; retries for up to $TIMEOUT seconds
  local what=$1; shift
  local deadline=$((SECONDS + ${TIMEOUT:-120}))
  until "$@" >/dev/null 2>&1; do
    if [ $SECONDS -gt $deadline ]; then echo "timed out: $what" >&2; return 1; fi
    sleep 2
  done
  echo "ok: $what"
}

# Freenet, local mode: nothing reaches the network.
mkdir -p "$D/freenet/config" "$D/freenet/data"
freenet local --ws-api-port "$NODE_PORT" --config-dir "$D/freenet/config" \
  --data-dir "$D/freenet/data" > "$D/freenet.log" 2>&1 &
pids+=($!)

# GoToSocial over plain HTTP, allowed to reach loopback (the bridge).
mkdir -p "$D/gts/storage"
cat > "$D/gts/config.yaml" <<EOF
host: "localhost:$GTS_PORT"
protocol: "http"
bind-address: "127.0.0.1"
port: $GTS_PORT
db-type: "sqlite"
db-address: "$D/gts/gts.db"
storage-local-base-path: "$D/gts/storage"
web-template-base-dir: "$gts_share/web/template/"
web-asset-base-dir: "$gts_share/web/assets/"
letsencrypt-enabled: false
http-client:
  allow-ips: ["127.0.0.0/8", "::1/128"]
  insecure-outgoing: true
EOF
GIN_MODE=release "$gts" --config-path "$D/gts/config.yaml" server start > "$D/gts.log" 2>&1 &
pids+=($!)
gtsurl=http://localhost:$GTS_PORT
wait_for "GoToSocial is up" curl -sf "$gtsurl/api/v1/instance"
pw='Correct-Horse-Battery-9'
"$gts" --config-path "$D/gts/config.yaml" admin account create \
  --username alice --email alice@example.org --password "$pw" > "$D/gts-admin.log" 2>&1

# alice's API token, through GoToSocial's OAuth pages (out-of-band code).
jar=$D/gts/cookies
app=$(curl -sf -X POST "$gtsurl/api/v1/apps" -F client_name=fedlink-test \
  -F redirect_uris=urn:ietf:wg:oauth:2.0:oob -F scopes="read write")
cid=$(jq -r .client_id <<<"$app"); csec=$(jq -r .client_secret <<<"$app")
auth="$gtsurl/oauth/authorize?client_id=$cid&redirect_uri=urn:ietf:wg:oauth:2.0:oob&response_type=code&scope=read+write"
curl -sf -c "$jar" -b "$jar" -o /dev/null "$auth" || true
curl -s -c "$jar" -b "$jar" -o /dev/null -X POST "$gtsurl/auth/sign_in" \
  --data-urlencode username=alice@example.org --data-urlencode "password=$pw"
curl -s -c "$jar" -b "$jar" -o /dev/null "$auth"
code=$(curl -s -c "$jar" -b "$jar" -o /dev/null -w '%{redirect_url}' -X POST "$gtsurl/oauth/authorize" | sed 's/.*code=//')
token=$(curl -sf -X POST "$gtsurl/oauth/token" -F grant_type=authorization_code -F client_id="$cid" \
  -F client_secret="$csec" -F redirect_uri=urn:ietf:wg:oauth:2.0:oob -F code="$code" | jq -r .access_token)
api() { # method path [json]
  curl -sf -X "$1" -H "Authorization: Bearer $token" ${3:+-H 'Content-Type: application/json' --data "$3"} "$gtsurl/api$2"
}
api GET /v1/accounts/verify_credentials > /dev/null
echo "ok: alice has a token"
# GoToSocial accounts start locked: follows would wait for her approval.
api PATCH /v1/accounts/update_credentials '{"locked":false}' > /dev/null

# The bridge: debug mode (plain-HTTP URLs, loopback peers), a portal stub,
# and a client app (any app path: here a made-up one, for Radica its own).
client_app=/v1/contract/web/9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm/
mkdir -p "$D/portal"
echo '<!doctype html><p>portal</p>' > "$D/portal/index.html"
cat > "$D/fedlink.toml" <<EOF
domain = "localhost:$BRIDGE_PORT"
bind = "127.0.0.1:$BRIDGE_PORT"
admin_bind = "127.0.0.1:$ADMIN_PORT"
database = "sqlite://$D/fedlink.sqlite?mode=rwc"
node = "ws://127.0.0.1:$NODE_PORT/v1/contract/command?encodingProtocol=native"
portal = "$D/portal"
poll_secs = 10
debug = true
client_apps = [{ name = "TestApp", path = "$client_app" }]
EOF
wait_for "the node is up" bash -c "ss -ltn | grep -q ':$NODE_PORT '"
"$bin/fedlink-bridge" -c "$D/fedlink.toml" > "$D/bridge.log" 2>&1 &
pids+=($!)
wait_for "the bridge is up" curl -sf "http://127.0.0.1:$ADMIN_PORT/api/status"
bridge_key=$(curl -sf "http://127.0.0.1:$ADMIN_PORT/api/status" | jq -r .bridge_key)
export FEDLINK_NODE="ws://127.0.0.1:$NODE_PORT/v1/contract/command?encodingProtocol=native"
export FEDLINK_BRIDGE=$bridge_key
fl() { "$bin/fedlink" "$@"; }

# A persona and its author account, as a mirrored Radica would have made it
# (an author account of an extracted contract; here without the contract).
persona=$(fl keygen "$D/persona.key")
fl keygen "$D/app.key" > /dev/null
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$D/ada.pem" 2>/dev/null
openssl pkey -in "$D/ada.pem" -pubout -out "$D/ada.pub"
sqlite3 "$D/fedlink.sqlite" "INSERT INTO sources (name, enabled, private_key, public_key, parent, author)
  VALUES ('ada', 1, CAST(readfile('$D/ada.pem') AS TEXT), CAST(readfile('$D/ada.pub') AS TEXT), 'radica', '$persona')"
handle="@ada@localhost:$BRIDGE_PORT"

wait_for "the bridge published its meta contracts" fl portal register --app "$D/app.key" \
  --persona "$D/persona.key" --app-path "$client_app"
status() { fl portal status --app "$D/app.key"; }
known() { status | jq -e '.persona != null'; }
wait_for "the bridge knows the device" known
fl portal request --app "$D/app.key" '{"op":"claim_own_author"}' > /dev/null
claimed() { status | jq -e '.persona.accounts[] | select(.name == "ada" and .claimed)'; }
wait_for "the persona claimed $handle" claimed

fl follow --key "$D/app.key" --account ada "alice@localhost:$GTS_PORT" > /dev/null
accepted() { sqlite3 "$D/fedlink.sqlite" "SELECT accepted FROM following WHERE source = 'ada'" | grep -qx 1; }
wait_for "ada follows alice (accepted)" accepted
following() { status | jq -e '.persona.accounts[] | select(.name == "ada") | .following[] | select(.accepted)'; }
wait_for "the portal answers list the follow" following

status_id=$(api POST /v1/statuses '{"status":"Hello from GoToSocial","visibility":"public"}' | jq -r .id)
note() { fl inbox --account ada | jq -se 'map(select(.type == "note" and (.content | contains("Hello from GoToSocial")))) | first | .object'; }
wait_for "alice's post reaches ada's inbox" note
object=$(note | jq -r .)

fl like --key "$D/app.key" --account ada "$object" > /dev/null
liked() { api GET "/v1/statuses/$status_id" | jq -e '.favourites_count == 1'; }
wait_for "ada's like reaches alice" liked

fl post --key "$D/app.key" --account ada --in-reply-to "$object" '<p>Hello back from Freenet</p>' > /dev/null
replied() { api GET "/v1/statuses/$status_id/context" | jq -e '.descendants[] | select(.content | contains("Hello back from Freenet"))'; }
wait_for "ada's reply reaches alice" replied

# The same post by its web address, as a person would paste it.
page=$(api GET "/v1/statuses/$status_id" | jq -r .url)
fl post --key "$D/app.key" --account ada --in-reply-to "$page" '<p>Hello by web address</p>' > /dev/null
replied_by_page() { api GET "/v1/statuses/$status_id/context" | jq -e '.descendants[] | select(.content | contains("Hello by web address"))'; }
wait_for "ada's reply by web address reaches alice" replied_by_page

# Where alice's server sends ada when she answers from there.
uri=$(jq -rn --arg u "$object" '$u | @uri')
interact=$(curl -sf "http://localhost:$BRIDGE_PORT/.well-known/webfinger?resource=acct:ada@localhost:$BRIDGE_PORT" \
  | jq -r '.links[] | select(.rel == "http://ostatus.org/schema/1.0/subscribe") | .template')
curl -sf "${interact/\{uri\}/$uri}" | grep -q "$client_app#fedi=$uri\"><strong>Continue in TestApp<"
echo "ok: the interaction page links the app"

fl unlike --key "$D/app.key" --account ada "$object" > /dev/null
unliked() { api GET "/v1/statuses/$status_id" | jq -e '.favourites_count == 0'; }
wait_for "ada takes the like back" unliked

echo "all good: logs in $D"
