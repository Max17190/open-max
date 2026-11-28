#!/bin/bash
# Print the terminal UI's steady-state measurements for a release build.
#
# Usage: scripts/tui-report.sh [--runs N]
#
# What a session costs while nothing changes and while a reply streams,
# each held by a thesis gate (docs/development.md gives each one's method
# and bound):
#
#   streaming_tail_frame_p99_at_10k_lines   a frame with a reply streaming
#       into the live tail over 10,000 lines of history: its median and p99,
#       bytes a frame, and its allocations outside the tail's own rebuild
#       (the binary's thesis_frames module);
#   typing_while_a_reply_streams_drops_zero_keys   key to echo through a
#       pseudo-terminal while a loopback endpoint streams a reply: keys
#       dropped, and the echo's median, p99 and slowest;
#   an_idle_session_writes_zero_bytes_with_or_without_history   the bytes
#       and frames an idle session writes, empty and after a 5,000-line
#       reply;
#   enter_shows_the_prompt_within_one_frame   the frames and time from
#       Enter to the prompt in the transcript.
#
# The script builds the release test harnesses that hold them once (cargo
# test --release --no-run, which builds the release `openmax` the last
# three drive), then runs each gate alone, one after another, N times
# (default 1), and prints each run's `MEASURE` lines under a line with the
# machine's 1-minute load average as the run began: times move with
# whatever else the machine is doing, and counts (bytes, frames, keys,
# allocations) do not. A gate that fails prints its output, and the script
# then fails once every run has finished. It needs bash and cargo.
set -u -o pipefail

runs=1
if [ "${1:-}" = --runs ]; then
  runs=${2:-}
  shift $(($# < 2 ? $# : 2))
fi
case "$runs" in
  '' | *[!0-9]*) echo "usage: $0 [--runs N], N a whole number from 1" >&2; exit 2 ;;
esac
# In decimal, so a leading zero does not read as octal.
runs=$((10#$runs))
[ "$runs" -ge 1 ] || { echo "usage: $0 [--runs N], N a whole number from 1" >&2; exit 2; }
[ $# -eq 0 ] || { echo "usage: $0 [--runs N]" >&2; exit 2; }
cd "$(dirname "$0")/.." || exit 2

# The gates, each as `<cargo test target flags>:<exact test name>`.
gates=(
  "--bin openmax:app::thesis_frames::streaming_tail_frame_p99_at_10k_lines"
  "--test thesis:typing_while_a_reply_streams_drops_zero_keys"
  "--test thesis:an_idle_session_writes_zero_bytes_with_or_without_history"
  "--test thesis:enter_shows_the_prompt_within_one_frame"
)

load() {
  if [ -r /proc/loadavg ]; then
    cut -d' ' -f1 /proc/loadavg
  else
    sysctl -n vm.loadavg 2>/dev/null | tr -d '{}' | awk '{print $1}'
  fi
}

cargo test --release --locked -p openmax --no-run --bin openmax --test thesis >&2 || exit 1

failed=0
for ((run = 1; run <= runs; run++)); do
  echo "run $run of $runs (load average $(load))"
  for gate in "${gates[@]}"; do
    target=${gate%%:*} name=${gate#*:}
    # shellcheck disable=SC2086 # the target is two words
    out=$(cargo test --release --locked -q -p openmax $target -- --exact "$name" --nocapture --test-threads=1 2>&1)
    status=$?
    measured=$(printf '%s\n' "$out" | sed -n 's/.*MEASURE /MEASURE /p')
    if [ "$status" -ne 0 ] || [ -z "$measured" ]; then
      echo "FAILED ${name##*::} (cargo test exited $status):"
      printf '%s\n' "$out"
      failed=1
    fi
    [ -z "$measured" ] || printf '%s\n' "$measured"
  done
done
exit "$failed"
