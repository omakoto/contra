#!/usr/bin/env bash
# Build and install the contra binary into Cargo's bin directory (~/.cargo/bin).

set -euo pipefail

CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
exec cargo install --path . --locked
