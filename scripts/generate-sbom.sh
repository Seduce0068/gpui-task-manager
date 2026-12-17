#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Generate CycloneDX SBOMs for the native and web Cargo workspaces.
# Requires: cargo-cyclonedx (`cargo install cargo-cyclonedx`).
#
# Usage: bash scripts/generate-sbom.sh [output-dir]
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "${repo_root}"

if ! command -v cargo-cyclonedx >/dev/null 2>&1; then
  echo 'cargo-cyclonedx is not installed; skipping SBOM generation.'
  echo 'Install with: cargo install cargo-cyclonedx'
  exit 0
fi

out_arg="${1:-${repo_root}/target/sbom}"
mkdir -p -- "${out_arg}"
out_dir="$(cd -- "${out_arg}" && pwd -P)"

case "${out_dir}" in
"${repo_root}"/*) out_rel="${out_dir#"${repo_root}/"}" ;;
*) out_rel="" ;;
esac
if [ -n "${out_rel}" ]; then
  prune=(-path "./${out_rel}" -prune -o)
else
  prune=()
fi

stage_dir="$(mktemp -d)"
cleanup() {
  rm -rf -- "${stage_dir}"
  find . "${prune[@]}" -type f \( -name 'sbom-root*.json' -o -name 'sbom-web*.json' \) \
    -exec rm -f -- {} +
}
trap cleanup EXIT

# Remove only stale per-member scratch originals before generating; keep out_dir intact until staging succeeds.
find . "${prune[@]}" -type f \( -name 'sbom-root*.json' -o -name 'sbom-web*.json' \) \
  -exec rm -f -- {} +

echo "==> generating SBOMs in ${out_dir}"

# Native workspace (root Cargo.toml)
cargo cyclonedx --format json --all --override-filename sbom-root

# Web workspace (separate Cargo.toml)
if [ -f web/Cargo.toml ]; then
  (
    cd web
    cargo cyclonedx --format json --all --override-filename sbom-web
  )
fi

declare -a sbom_files=()
while IFS= read -r -d '' file; do
  sbom_files+=("${file}")
done < <(
  find . "${prune[@]}" -type f \
    \( -name 'sbom-root*.json' -o -name 'sbom-web*.json' \) \
    -print0 | sort -z
)

if [ "${#sbom_files[@]}" -eq 0 ]; then
  echo 'No SBOM files were generated.' >&2
  exit 1
fi

for file in "${sbom_files[@]}"; do
  rel="${file#./}"
  name="${rel//\//__}"
  dest="${stage_dir}/${name}"
  if [ -e "${dest}" ]; then
    echo "SBOM name collision: ${dest}" >&2
    exit 1
  fi
  cp -- "${file}" "${dest}"
done

# Replace previous SBOM outputs only after all new files are validated and staged.
find "${out_dir}" -maxdepth 1 -type f \
  \( -name 'sbom-root*.json' -o -name '*__sbom-root*.json' \
  -o -name 'sbom-web*.json' -o -name '*__sbom-web*.json' \
  -o -name 'bom.json' -o -name '*__bom.json' \) -exec rm -f -- {} +
cp -- "${stage_dir}"/* "${out_dir}/"

echo "SBOM generation complete: ${#sbom_files[@]} file(s)."
ls -lh "${out_dir}"
