# Shared macOS deployment target and SDK linker flags for SwiftPM builds.
# Sourced by scripts/build-app.sh and scripts/dev/run.sh (expects ROOT to be set).

MIN_MACOS="$(sed -nE 's/.*\.macOS\(\.v([0-9]+)\).*/\1.0/p; s/.*\.macOS\("([0-9]+(\.[0-9]+)?)"\).*/\1/p' "$ROOT/app/Package.swift" | head -1)"
if [ -z "$MIN_MACOS" ]; then
    echo "error: could not read macOS deployment target from app/Package.swift" >&2
    exit 1
fi
case "$MIN_MACOS" in
    *.*) ;;
    *) MIN_MACOS="${MIN_MACOS}.0" ;;
esac

SDK_VERSION="$(xcrun --sdk macosx --show-sdk-version)"
if [ -z "$SDK_VERSION" ]; then
    echo "error: could not determine macOS SDK version via xcrun" >&2
    exit 1
fi

# SwiftPM's SwiftBuild backend stamps LC_BUILD_VERSION's sdk field with the
# deployment target instead of the installed macOS SDK, which forces macOS 26+
# into compatibility mode and breaks MenuBarExtra resizing and Liquid Glass.
SWIFT_LINKER_FLAGS=(-Xlinker -platform_version -Xlinker macos -Xlinker "$MIN_MACOS" -Xlinker "$SDK_VERSION")

verify_swift_binary() {
    local bin="$1"
    local build_ver minos sdk
    build_ver="$(otool -l "$bin" | awk '/cmd LC_BUILD_VERSION/{f=1} f{print} /ntools/{exit}')"
    minos="$(printf '%s\n' "$build_ver" | awk '$1=="minos"{print $2}')"
    sdk="$(printf '%s\n' "$build_ver" | awk '$1=="sdk"{print $2}')"
    if [ "$minos" != "$MIN_MACOS" ] || [ "$sdk" != "$SDK_VERSION" ]; then
        echo "error: unexpected LC_BUILD_VERSION in $bin (got minos=${minos:-?} sdk=${sdk:-?}, expected minos=$MIN_MACOS sdk=$SDK_VERSION)" >&2
        exit 1
    fi
}
