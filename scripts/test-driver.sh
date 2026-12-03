#!/bin/zsh
# Verify the virtual-microphone driver without installing it: load the built bundle and run the harness.
set -euo pipefail
cd "$(dirname "$0")/.."
driver="build/RemoteMac.app/Contents/Resources/RemoteMacAudio.driver/Contents/MacOS/RemoteMacAudio"
[[ -f "$driver" ]] || { echo "build first: scripts/build.sh" >&2; exit 1; }
mkdir -p build
clang -O1 -g -fsanitize=address,undefined -Wall -Wextra -Wno-unused-parameter Tests/AudioDriver/driver_harness.c \
  -framework CoreAudio -framework CoreFoundation -o build/driver_harness
build/driver_harness "$driver"
