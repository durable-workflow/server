#!/usr/bin/env bash
# Smoke-test a release Server with the Waterline UI embedded (server#1691).
# Usage: waterline-ui-smoke.sh <directory with server and server-without-ui>
#
# - The build without a UI refuses DW_WATERLINE_ENABLED=true before it opens
#   storage.
# - The build with the UI serves it under /ops/waterline: the page for any
#   client-side route with its base rewritten and no caching, every asset the
#   page names with its type and immutable caching, 404 for a missing asset,
#   and the security headers on each answer. A viewer signs in and reads a
#   list through the cookie-authenticated API.
set -euo pipefail
[[ "$#" = 1 ]] || { echo "usage: $0 <directory>" >&2; exit 2; }
binaries=$(realpath "$1")
base=/ops/waterline
port=18080
origin="http://127.0.0.1:$port"
token=waterline-smoke-admin-token
viewer=waterline-smoke-viewer-token
csp="default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
state=$(mktemp -d)
server_pid=
cleanup() {
  [[ -n "$server_pid" ]] && kill "$server_pid" 2>/dev/null || true
  rm -rf -- "$state"
}
trap cleanup EXIT

serve_env=(env -i DW_RUST_EXPERIMENTAL=1 DW_AUTH_TOKEN=$token DW_VIEWER_TOKEN=$viewer
  DW_WATERLINE_ENABLED=true DW_WATERLINE_PATH=$base DW_WATERLINE_COOKIE_SECURE=false
  DW_BIND_ADDRESS=127.0.0.1:$port DB_CONNECTION=sqlite)

# Without a UI, enabling Waterline is refused before storage opens.
status=0
refusal=$("${serve_env[@]}" DB_DATABASE="$state/refused.sqlite" "$binaries/server-without-ui" 2>&1) || status=$?
[[ "$status" != 0 ]]
grep -q 'this Server build has no Waterline UI' <<<"$refusal"
[[ ! -e "$state/refused.sqlite" ]]
echo "A build without the UI refuses DW_WATERLINE_ENABLED=true."

"${serve_env[@]}" DB_DATABASE="$state/waterline.sqlite" "$binaries/server" > "$state/server.log" 2>&1 &
server_pid=$!
for _ in $(seq 1 60); do
  curl -fsS "$origin/api/ready" >/dev/null 2>&1 && break
  sleep 1
done
curl -fsS "$origin/api/ready" >/dev/null || { cat "$state/server.log" >&2; exit 1; }
grep -q "Waterline UI at $base/" "$state/server.log" || { cat "$state/server.log" >&2; exit 1; }

# fetch <path> [curl options...]: headers to $state/headers, body to $state/body;
# prints the status.
fetch() {
  local path=$1
  shift
  curl -sS -o "$state/body" -D "$state/headers" -w '%{http_code}' "$@" "$origin$path"
}
# header <name>: that response header's value.
header() {
  grep -i "^$1:" "$state/headers" | head -n 1 | cut -d: -f2- | sed 's/^ *//; s/\r$//'
}
secured() {
  [[ "$(header content-security-policy)" == "$csp" ]] || { echo "CSP on $1: $(header content-security-policy)" >&2; exit 1; }
  [[ "$(header x-content-type-options)" == nosniff ]]
  [[ "$(header referrer-policy)" == no-referrer ]]
  [[ "$(header cross-origin-opener-policy)" == same-origin ]]
}

for path in "$base/" "$base/workflows" "$base/flows/instances/order.1/runs/01J0RUN"; do
  [[ "$(fetch "$path")" == 200 ]]
  [[ "$(header content-type)" == "text/html; charset=utf-8" ]]
  [[ "$(header cache-control)" == no-store ]]
  secured "$path"
  grep -q "<meta name=\"dw-waterline-base\" content=\"$base/\"" "$state/body"
  if grep -q '="\./' "$state/body"; then echo "$path still has relative references" >&2; exit 1; fi
done
# The assets the page names, before the next fetch replaces it.
assets=$(grep -o "=\"$base/assets/[^\"]*\"" "$state/body" | sed "s|^=\"$base/||; s|\"$||" | sort -u)
[[ "$(fetch "$base")" == 308 ]]
[[ "$(header location)" == "$base/" ]]
grep -q '\.js$' <<<"$assets"
for asset in $assets; do
  [[ "$(fetch "$base/$asset" -H 'Accept-Encoding: gzip')" == 200 ]]
  [[ "$(header cache-control)" == "public, max-age=31536000, immutable" ]]
  case "$asset" in
    *.js) [[ "$(header content-type)" == "text/javascript; charset=utf-8" ]] ;;
    *.css) [[ "$(header content-type)" == "text/css; charset=utf-8" ]] ;;
  esac
  secured "$asset"
  echo "$asset: $(header content-type), $(header content-encoding || true)"
done
[[ "$(fetch "$base/assets/index-missing.js")" == 404 ]]
secured missing
if grep -q '<html' "$state/body"; then echo 'a missing asset was answered with the page' >&2; exit 1; fi

# A viewer signs in and reads through the cookie mount.
[[ "$(fetch "$base/session" -X POST -H 'Content-Type: application/json' --data "{\"token\":\"$viewer\"}")" == 201 ]]
secured session
cookie=$(header set-cookie | cut -d';' -f1)
[[ "$cookie" == dw_waterline_session=* ]]
[[ "$(fetch "$base/api/workflows?count=bounded" -H "Cookie: $cookie" -H 'X-Durable-Workflow-Control-Plane-Version: 2')" == 200 ]]
secured api
echo "Waterline serves its UI, assets and API under $base."
