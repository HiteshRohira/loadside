#!/bin/bash
# Run the SwiftUI app in dev mode with the active macOS SDK stamped properly.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
source "$ROOT/scripts/swift-flags.sh"

exec swift run --package-path "$ROOT/app" "${SWIFT_LINKER_FLAGS[@]}" "$@"
