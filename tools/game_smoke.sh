#!/bin/bash
# tools/game_smoke.sh GAME_DIR [STEPS] [SEED] — play a real game for a while
# with random menu choices, headless, and report script errors or crashes.
#
# The game is never touched: it runs in a temporary copy (scripts and CSV
# copied, pictures and sound linked) with its own settings, under a 4 GB
# memory cap (VERBOSE=1 shows the last screen, ANSWERS=FILE keeps the answers). Each step answers with one of the buttons on screen
# (EMUERA_LIST_BUTTONS), or Enter / 0 / 1. Exit status 1 on a script error
# or a crash.
# Run at most two at once on a small machine.
set -e
game=$(cd "${1:?usage: $0 GAME_DIR [STEPS] [SEED]}" && pwd)
steps=${2:-300}
seed=${3:-1}
root=$(cd "$(dirname "$0")/.." && pwd)
bin=${EMUERA_TTY:-$root/target/release/emuera-tty}
# CARGO_TARGET_DIR or a .cargo/config may put the build elsewhere: ask cargo
if [ -z "$EMUERA_TTY" ] && [ ! -x "$bin" ]; then
  tdir=$(cd "$root" && cargo metadata --format-version 1 --no-deps 2>/dev/null | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
  [ -n "$tdir" ] && bin=$tdir/release/emuera-tty
fi
if [ ! -x "$bin" ]; then
  echo "FAIL: no emuera-tty at $bin (cargo build --release, or set EMUERA_TTY)" >&2
  exit 1
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/game"
for d in "$game"/*; do
  case "$(basename "$d" | tr a-z A-Z)" in
    ERB|CSV) cp -r "$d" "$tmp/game/" ;;
    SAV|DAT) ;;                                   # a fresh game: no saves
    *) ln -s "$d" "$tmp/game/$(basename "$d")" ;;
  esac
done
# answers decided as the game asks: a FIFO fed by this script
mkfifo "$tmp/in"
( ulimit -v 4000000; EMUERA_SEED=$seed EMUERA_LIST_BUTTONS=1 XDG_CONFIG_HOME="$tmp/cfg" XDG_DATA_HOME="$tmp/data" \
    "$bin" "$tmp/game" --headless < "$tmp/in" > "$tmp/out" 2>&1 ) &
pid=$!
exec 3> "$tmp/in"
RANDOM=$seed
for ((i = 0; i < steps; i++)); do
  sleep 0.05
  kill -0 $pid 2>/dev/null || break
  # values are ", "-separated, a comma inside one written "\," (string buttons
  # like "SORT,LEVEL"); spaces inside values are kept
  btns=$(grep -a '^\[buttons: ' "$tmp/out" | tail -1 | sed 's/^\[buttons: //; s/\]$//')
  mapfile -t arr < <([ -n "$btns" ] && printf '%s\n' "$btns" | sed 's/\\,/\x01/g; s/, /\n/g' | sed 's/\x01/,/g')
  if ((${#arr[@]} > 0 && RANDOM % 10 < 9)); then
    ans=${arr[RANDOM % ${#arr[@]}]}
  else
    case $((RANDOM % 3)) in 0) ans= ;; 1) ans=0 ;; *) ans=1 ;; esac
  fi
  echo "$ans" >&3
  # ANSWERS=FILE keeps them, to replay the session with --headless < FILE
  [ -n "$ANSWERS" ] && echo "$ans" >> "$ANSWERS"
done
exec 3>&-
st=0
wait $pid || st=$?
# killed by a signal (an abort, e.g. out of memory under the cap): 128 + its number
if ((st >= 128)); then
  echo "FAIL $(basename "$game") seed $seed: killed by signal $((st - 128)) after $i steps"
  tail -5 "$tmp/out"
  exit 1
fi
# the game ended before the first answer: it never ran, or failed to load
if ((i == 0)); then
  echo "FAIL $(basename "$game") seed $seed: the game stopped before any step (exit status $st)"
  tail -5 "$tmp/out"
  exit 1
fi
if grep -aq "script error\|panicked" "$tmp/out"; then
  echo "FAIL $(basename "$game") seed $seed:"
  grep -a -A8 "script error\|panicked" "$tmp/out" | head -20
  exit 1
fi
[ -n "$VERBOSE" ] && { echo "--- last screen:"; tail -25 "$tmp/out"; }
echo "ok $(basename "$game"): $i steps, seed $seed, no script errors"
