#!/bin/zsh
# Build RemoteMac.app into ./build.
#   scripts/build.sh          ad-hoc signed (no virtual camera)
#   scripts/build.sh team     signed by the team in Config/Base.xcconfig (enables the virtual camera)
set -euo pipefail
cd "$(dirname "$0")/.."
mode="${1:-local}"
command -v xcodegen >/dev/null || { echo "xcodegen is required: brew install xcodegen" >&2; exit 1; }
xcodegen generate --quiet
args=(-project RemoteMac.xcodeproj -scheme RemoteMac -configuration Release -derivedDataPath build/DerivedData "RM_SIGNING=$mode")
[[ "$mode" == team ]] && args+=(-allowProvisioningUpdates)
xcodebuild "${args[@]}" build | grep -E "error|warning: unre|BUILD|^/.*(error|warning):" || true
app="build/DerivedData/Build/Products/Release/RemoteMac.app"
[[ -d "$app" ]] || { echo "build failed" >&2; exit 1; }
rm -rf build/RemoteMac.app
cp -R "$app" build/RemoteMac.app
echo "Built build/RemoteMac.app ($mode signing)"
