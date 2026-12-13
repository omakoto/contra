#!/usr/bin/env bash
# Build (if needed) and launch the release contra binary, forwarding all arguments while preserving the caller's working directory.

set -euo pipefail

script_path="${BASH_SOURCE[0]}"
while [[ -L "${script_path}" ]]; do
    link_dir="$(CDPATH='' cd -- "$(dirname -- "${script_path}")" && pwd -P)"
    script_path="$(readlink -- "${script_path}")"
    [[ "${script_path}" == /* ]] || script_path="${link_dir}/${script_path}"
done
script_dir="$(CDPATH='' cd -- "$(dirname -- "${script_path}")" && pwd -P)"

exec cargo run --manifest-path "${script_dir}/Cargo.toml" --release -- "$@"
