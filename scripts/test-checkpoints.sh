#!/bin/sh
# Checkpoints of /data (src/kernel/checkpoint.rs): boots the tested image with /data in a
# scratch file and checkpoints every 10 s, writes to /data over adb, kills zeroemu with
# SIGKILL once a checkpoint has been taken since, and checks that the next boot has what
# was written. Then a clean exit, which must save the file and delete the log, and a
# kill on top of that saved file, whose next boot must take the log's checkpoint over
# the file. Finds the SDK as zeroemu does; IMG picks another image.
set -u
cd "$(dirname "$0")/.."
SDK=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}
ADB=$SDK/platform-tools/adb
IMG=${IMG:-$SDK/system-images/android-36.1/google_apis_playstore/arm64-v8a/system.img}
TMP=$(mktemp -d)
DATA=$TMP/data.img
bad=0
pid=
ok() { echo "ok   $*"; }
fail() { echo "FAIL $*"; bad=$((bad + 1)); }
limit() { perl -e 'alarm shift; exec @ARGV' "$@"; }
stop() { [ -n "$pid" ] && kill -9 "$pid" 2>/dev/null; wait 2>/dev/null; rm -rf "${TMP:?}"; }
trap stop EXIT

boot() { # boot <name>: its log is $TMP/<name>.log
    ZEROEMU_LOG=I ZEROEMU_CHECKPOINT=10 ZEROEMU_BACKGROUND=1 target/release/zeroemu --system "$IMG" --boot --data "$DATA" > "$TMP/$1.log" 2>&1 &
    pid=$!
    serial=
    n=0
    while [ $n -lt 120 ]; do
        port=$(lsof -nP -a -p "$pid" -iTCP -sTCP:LISTEN 2>/dev/null | awk 'NR>1 {split($9, a, ":"); print a[2]}' | sort -n | head -1)
        if [ -n "$port" ] && [ "$($ADB -s "emulator-$port" get-state 2>/dev/null)" = device ]; then
            serial=emulator-$port
            break
        fi
        sleep 1
        n=$((n + 1))
    done
    [ -n "$serial" ] || { echo "FAIL $1: no device after ${n}s"; exit 1; }
    until [ "$(A shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ] || [ $n -gt 300 ]; do sleep 1; n=$((n + 1)); done
    echo "ok   $1: booted after ${n}s"
}
A() { limit 120 "$ADB" -s "$serial" "$@"; }
# Checkpoints taken, written or found the same as the last.
taken() { grep -c 'zeroemu: checkpoint: ' "$TMP/$1.log"; }
# Two checkpoints taken from now: the first may have begun before what came last, and
# the second has it, or found it in the first.
await_checkpoint() {
    for _ in 1 2; do
        had=$(taken "$1")
        n=0
        while [ "$(taken "$1")" -le "$had" ]; do
            [ $n -lt 60 ] || { echo "FAIL $1: no checkpoint written in 60 s"; exit 1; }
            sleep 1
            n=$((n + 1))
        done
    done
}
crash() { kill -9 "$pid"; wait "$pid" 2>/dev/null; pid=; }
quit() {
    kill -TERM "$pid"
    n=0
    while kill -0 "$pid" 2>/dev/null; do
        [ $n -lt 120 ] || { echo "FAIL zeroemu didn't exit in 120 s"; exit 1; }
        sleep 1
        n=$((n + 1))
    done
    wait "$pid" 2>/dev/null
    pid=
}
has() { # has <file> <text>
    got=$(A shell cat "$1" 2>/dev/null | tr -d '\r')
    if [ "$got" = "$2" ]; then ok "$1 is $2"; else fail "$1 is '$got', not $2"; fi
}
said() { grep -q "didn't stop cleanly" "$TMP/$1.log"; }

boot first
sleep 15
A shell 'echo one > /data/local/tmp/one'
A shell settings put global zeroemu_checkpoint_test 42
want=$(A shell 'dd if=/dev/urandom of=/data/local/tmp/big bs=1048576 count=64 2>/dev/null && [ "$(stat -c %s /data/local/tmp/big)" = 67108864 ] && md5sum /data/local/tmp/big' | cut -d' ' -f1)
[ ${#want} -eq 32 ] || { echo "FAIL couldn't write the 64 MB file"; exit 1; }
await_checkpoint first
crash
if [ -e "$DATA" ]; then fail "a data file without a clean exit"; else ok "no data file without a clean exit"; fi
if [ -s "$DATA.log" ]; then ok "a log instead"; else fail "no log"; fi

boot second
if said second; then ok "says it starts from a checkpoint"; else fail "doesn't say it starts from a checkpoint"; fi
has /data/local/tmp/one one
v=$(A shell settings get global zeroemu_checkpoint_test | tr -d '\r')
if [ "$v" = 42 ]; then ok "a setting stays"; else fail "the setting is '$v'"; fi
m=$(A shell md5sum /data/local/tmp/big 2>/dev/null | cut -d' ' -f1)
if [ ${#m} -eq 32 ] && [ "$m" = "$want" ]; then ok "64 MB file intact"; else fail "64 MB file missing or changed"; fi
A shell 'echo two > /data/local/tmp/two'
quit
if [ -s "$DATA" ]; then ok "a clean exit saves the file"; else fail "no data file after a clean exit"; fi
if [ -e "$DATA.log" ]; then fail "the log is left after a clean exit"; else ok "and deletes the log"; fi

boot third
if said third; then fail "says it starts from a checkpoint after a clean exit"; else ok "starts from the saved file"; fi
has /data/local/tmp/two two
A shell 'echo three > /data/local/tmp/three; rm /data/local/tmp/one'
await_checkpoint third
crash

boot fourth
if said fourth; then ok "takes the log's checkpoint over the saved file"; else fail "doesn't say it starts from a checkpoint"; fi
has /data/local/tmp/two two
has /data/local/tmp/three three
case "$(A shell 'ls /data/local/tmp/one 2>&1' | tr -d '\r')" in
*"No such"*) ok "a file deleted before the checkpoint stays deleted" ;;
*) fail "/data/local/tmp/one came back" ;;
esac
m=$(A shell md5sum /data/local/tmp/big 2>/dev/null | cut -d' ' -f1)
if [ ${#m} -eq 32 ] && [ "$m" = "$want" ]; then ok "64 MB file intact"; else fail "64 MB file missing or changed"; fi
quit
if [ -e "$DATA.log" ]; then fail "the log is left after a clean exit"; else ok "a clean exit deletes the log"; fi

stopped=$(cat "$TMP"/*.log | sed -n 's/.*guest code stopped \([0-9.]*\) ms.*/\1/p' | sort -n)
echo "     guest code stopped (ms): $(echo "$stopped" | awk '{a[NR]=$1} END {printf "%d checkpoints, median %s, longest %s", NR, a[int((NR+1)/2)], a[NR]}')"
if grep -h -e 'no checkpoint of /data' -e 'panicked' "$TMP"/*.log; then fail "a checkpoint failed, or zeroemu panicked"; fi
[ $bad -eq 0 ] && echo "all passed" || echo "$bad failed"
exit $bad
