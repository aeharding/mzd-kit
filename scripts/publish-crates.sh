#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Idempotent topological crates.io publisher / dry-run verifier for mzd-kit SDK & boot crates (#16).
#
# Publishes crates in strict dependency order, skipping any crate@version already present in the
# crates.io sparse index so re-runs and partial publishes are safe and idempotent.
#
# Usage:
#   ./scripts/publish-crates.sh --dry-run [--allow-dirty] [--include-vm]
#   ./scripts/publish-crates.sh --execute [--include-vm]   # requires CARGO_REGISTRY_TOKEN

set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
MODE="dry-run"
ALLOW_DIRTY=0
INCLUDE_VM=0
PROPAGATION_WAIT_SECS="${MZD_CRATES_WAIT_SECS:-25}"

usage() {
  cat <<EOF
Usage: $(basename "$0") [--dry-run | --execute] [--allow-dirty] [--include-vm]

Options:
  --dry-run       Verify packaging & dependency resolution via \`cargo publish --dry-run\` (default).
  --execute       Publish missing versions to crates.io in topological order (requires CARGO_REGISTRY_TOKEN).
  --allow-dirty   Pass --allow-dirty to \`cargo publish --dry-run\` (forbidden with --execute).
  --include-vm    Explicitly include \`mzd-vm\` (also auto-included when \`mzd-vm\` pins a crates.io \`mzd-protocol\` version).
  -h, --help      Show this help message.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) MODE="dry-run" ;;
    --execute) MODE="execute" ;;
    --allow-dirty) ALLOW_DIRTY=1 ;;
    --include-vm) INCLUDE_VM=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "ERROR: unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done

if [ "$MODE" = "execute" ] && [ "$ALLOW_DIRTY" -eq 1 ]; then
  echo "ERROR: --allow-dirty is forbidden with --execute" >&2
  exit 2
fi

if [ "$MODE" = "execute" ] && [ -z "${CARGO_REGISTRY_TOKEN:-}" ]; then
  echo "ERROR: CARGO_REGISTRY_TOKEN must be set for --execute" >&2
  exit 2
fi

# Strict topological publish order (10 crates):
#   Tier 0: mzd-boot-layout, mzd-protocol
#   Tier 1: mzd-boot-kexec, mzd-dmabuf-egl, mzd-display
#   Tier 2: mzd-boot-menu
#   Tier 3: mzd-option-a2-ffx00
#   Tier 4: mzd-pack
#   Tier 5: mzd-check, mzd-vm
CRATES=(
  mzd-boot-layout
  mzd-protocol
  mzd-boot-kexec
  mzd-dmabuf-egl
  mzd-display
  mzd-boot-menu
  mzd-option-a2-ffx00
  mzd-pack
  mzd-check
)

ADD_VM=0
if [ "$INCLUDE_VM" -eq 1 ]; then
  ADD_VM=1
elif grep -Eq 'mzd-protocol[[:space:]]*=[[:space:]]*\{[^}]*version[[:space:]]*=' "$REPO_DIR/sdk/crates/mzd-vm/Cargo.toml" 2>/dev/null; then
  ADD_VM=1
fi
if [ "$ADD_VM" -eq 1 ]; then
  case " ${CRATES[*]} " in
    *" mzd-vm "*) ;;
    *) CRATES+=(mzd-vm) ;;
  esac
fi

cd "$REPO_DIR"

crate_version() {
  local pkg="$1"
  cargo metadata --no-deps --format-version 1 \
    | python3 -c 'import json, sys; pkg = sys.argv[1]; m = json.load(sys.stdin); print(next(p["version"] for p in m["packages"] if p["name"] == pkg))' "$pkg"
}

crate_exists_on_crates_io() {
  local pkg="$1" ver="$2"
  local low idx_path tmp_body http_code
  low="$(printf '%s' "$pkg" | tr '[:upper:]' '[:lower:]')"
  case "${#low}" in
    1) idx_path="1/${low}" ;;
    2) idx_path="2/${low}" ;;
    3) idx_path="3/${low%"${low#?}"}/${low}" ;;
    *) idx_path="${low:0:2}/${low:2:2}/${low}" ;;
  esac
  tmp_body="$(mktemp)"
  http_code="$(curl -sS -o "$tmp_body" -w '%{http_code}' "https://index.crates.io/${idx_path}")" || {
    rm -f "$tmp_body"
    echo "ERROR: failed querying crates.io sparse index for ${pkg}" >&2
    return 2
  }
  if [ "$http_code" = "404" ]; then
    rm -f "$tmp_body"
    return 1
  fi
  if [ "$http_code" != "200" ]; then
    rm -f "$tmp_body"
    echo "ERROR: crates.io sparse index returned HTTP ${http_code} for ${pkg}" >&2
    return 2
  fi
  if python3 -c 'import json, sys; target = sys.argv[1]; sys.exit(0 if any(json.loads(line).get("vers") == target for line in open(sys.argv[2], encoding="utf-8") if line.strip()) else 1)' "$ver" "$tmp_body"; then
    rm -f "$tmp_body"
    return 0
  fi
  rm -f "$tmp_body"
  return 1
}

if [ "$MODE" = "dry-run" ]; then
  echo "=== Crates.io Multi-Crate Publish Dry-Run (${#CRATES[@]} crates) ==="
  CMD=(cargo publish --dry-run --locked)
  [ "$ALLOW_DIRTY" -eq 1 ] && CMD+=(--allow-dirty)
  for c in "${CRATES[@]}"; do
    CMD+=(-p "$c")
  done
  "${CMD[@]}"
  echo "PUBLISH_CRATES_DRY_RUN_OK: ${CRATES[*]}"
  exit 0
fi

echo "=== Publishing mzd-kit Crates to crates.io (${#CRATES[@]} crates) ==="
PUBLISHED=0
SKIPPED=0
for c in "${CRATES[@]}"; do
  ver="$(crate_version "$c")"
  rc=0
  crate_exists_on_crates_io "$c" "$ver" || rc=$?
  if [ "$rc" -eq 0 ]; then
    echo "  [SKIP] ${c}@${ver} already published on crates.io"
    SKIPPED=$((SKIPPED + 1))
    continue
  elif [ "$rc" -ne 1 ]; then
    echo "ERROR: aborting publish due to crates.io index lookup failure for ${c}@${ver}" >&2
    exit 1
  fi
  echo "  [PUBLISH] ${c}@${ver} ..."
  cargo publish --locked -p "$c"
  PUBLISHED=$((PUBLISHED + 1))
  if [ "$PROPAGATION_WAIT_SECS" -gt 0 ]; then
    sleep "$PROPAGATION_WAIT_SECS"
  fi
done

echo "PUBLISH_CRATES_OK: published=${PUBLISHED} skipped=${SKIPPED}"
