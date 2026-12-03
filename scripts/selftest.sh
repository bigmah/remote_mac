#!/bin/zsh
# Run the in-app loopback self-test (host + viewer in one process) with a watchdog.
#   scripts/selftest.sh [seconds]      extra environment (REMOTEMAC_QUALITY, REMOTEMAC_444, …) is passed through
cd "$(dirname "$0")/.."
secs="${1:-8}"
bin="build/RemoteMac.app/Contents/MacOS/RemoteMac"
[[ -x "$bin" ]] || { echo "build first: scripts/build.sh" >&2; exit 1; }
"$bin" "--selftest=$secs" 2>&1 &
pid=$!
( sleep $((secs + 12)); if kill -0 $pid 2>/dev/null; then echo "selftest: WATCHDOG — still running, sampling and killing"; sample $pid 1 2>/dev/null | head -150; kill -9 $pid; fi ) &
watchdog=$!
wait $pid
code=$?
kill $watchdog 2>/dev/null
exit $code
