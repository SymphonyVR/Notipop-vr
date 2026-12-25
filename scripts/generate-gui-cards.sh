#!/usr/bin/env bash
set -euo pipefail

OUT_DIR="${OUT_DIR:-docs/assets/gui-cards}"
PROFILE="${PROFILE:-release}"
UPSCALE="${UPSCALE:-1}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

CARGO_ARGS=(run --example render_showcase)
case "$PROFILE" in
  release) CARGO_ARGS+=(--release) ;;
  debug) ;;
  *)
    echo "error: invalid PROFILE='$PROFILE' (expected 'release' or 'debug')" >&2
    exit 1
    ;;
esac
CARGO_ARGS+=(-- --out-dir "$OUT_DIR" --upscale "$UPSCALE" --write-manifest "$@")

echo "Running: cargo ${CARGO_ARGS[*]}"
cargo "${CARGO_ARGS[@]}"
