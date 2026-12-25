#!/usr/bin/env bash
# Puts the website online, to be run with `nix develop .#site -c packaging/site.sh`.
# Needs CLOUDFLARE_API_TOKEN and CLOUDFLARE_ACCOUNT_ID.
set -euo pipefail
cd "$(dirname "$0")/.."
wrangler deploy "$@"
