#!/bin/sh
# End-to-end test of several devices at once from zeroemu.app's list (src/app.rs,
# src/gpu/window_macos/list.rs). Opens target/release/zeroemu.app (scripts/build-app.sh)
# and works its list through ZEROEMU_LIST_FIFO:
#   - two devices started one after the other boot at the same time, with the list still
#     there, and one asked for twice is started once;
#   - their windows and the list's don't cover each other;
#   - each has its own adb serial, its own /data and its own log;
#   - one stopped saves its /data and leaves the other running;
#   - the menu bar of a running device asks the list for a new device, and starts one; with
#     the list closed, New Device opens it;
#   - the list closed leaves a device running, and powering that off opens the list again.
# About a minute, behind your other windows. zeroemu runs with HOME in a scratch folder,
# so your own devices are neither used nor listed; its .android is yours, for adbd to
# know your adb's key. Finds the SDK as zeroemu does, and boots the tested image. It
# needs room for two devices, about 4 GB of memory.
set -u
cd "$(dirname "$0")/.."
SDK=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}
ADB=$SDK/platform-tools/adb
APP=${CARGO_TARGET_DIR:-$PWD/target}/release/zeroemu.app
ZEROEMU=$APP/Contents/MacOS/zeroemu
IMAGE="system-images;android-36.1;google_apis_playstore;arm64-v8a"
TMP=$(mktemp -d)
home=$TMP/home
support="$home/Library/Application Support"
logs=$home/Library/Logs/zeroemu
bad=0
check() { # name, then the command that must succeed
    name=$1; shift
    if "$@"; then echo "ok   $name"; else echo "FAIL $name"; bad=$((bad + 1)); fi
}
limit() { perl -e 'alarm shift; exec @ARGV' "$@"; }
settle() { t=$1; shift; while ! "$@"; do [ "$t" -gt 0 ] || return 1; sleep 1; t=$((t - 1)); done; }
# The zeroemus of this test, by the scratch folder that only their logs are in.
ours() { lsof -a -c zeroemu -t "$logs"/*.log 2>/dev/null | sort -u; }
# Ends one of them, if it is there still.
end() { ours | grep -qx "$1" && kill -TERM "$1"; }
# How many logs there are: one that had nothing to do and left would have one too.
logs_made() { ls "$logs" | wc -l; }
stop_all() {
    for p in $(ours); do kill "$p" 2>/dev/null; done
    # One that stops opens the list again.
    n=0; while [ -n "$(ours)" ] && [ $n -lt 40 ]; do quit_list; sleep 1; n=$((n + 1)); done
    for p in $(ours); do kill -KILL "$p" 2>/dev/null; done
    rm -rf "${TMP:?}"
}
trap stop_all EXIT
trap 'exit 1' HUP INT TERM

[ -x "$ZEROEMU" ] || { echo "FAIL no $APP: scripts/build-app.sh"; exit 1; }
[ -x "$ADB" ] || { echo "FAIL no adb in $SDK/platform-tools"; exit 1; }

mkdir -p "$support/zeroemu/devices" "$logs"
ln -s "$HOME/.android" "$home/.android"
mkfifo "$TMP/list" "$TMP/in"
for d in a b; do
    mkdir "$support/zeroemu/devices/phone-$d"
    printf 'name=Phone %s\nimage=%s\nnetwork=off\n' "$d" "$IMAGE" > "$support/zeroemu/devices/phone-$d/device.ini"
done
list_pid() { cat "$support/zeroemu-list.lock" 2>/dev/null; }
list_shows() { p=$(list_pid); [ -n "$p" ] && kill -0 "$p" 2>/dev/null; }
list_gone() { ! list_shows; }
send() { limit 10 sh -c 'printf "%s\n" "$1" > "$2"' - "$*" "$TMP/list"; }
# Chooses an item of a device's menu bar: of the one running, as all read the same FIFO.
menu() { limit 10 sh -c 'printf "menu %s\n" "$1" > "$2"' - "$*" "$TMP/in"; }
# New Device's form isn't shown behind your windows: its log says that it was asked for.
asked() { [ "$(cat "$logs"/zeroemu.log "$logs"/zeroemu-[0-9].log 2>/dev/null | grep -c 'list: New Device was asked for')" -eq "$1" ]; }
quit_list() { list_shows && p=$(list_pid) && send quit 2>/dev/null && settle 5 gone "$p"; }
gone() { ! kill -0 "$1" 2>/dev/null; }
data() { echo "$support/zeroemu/devices/phone-$1/data.img"; }
runs() { HOME=$home ANDROID_HOME=$SDK "$ZEROEMU" devices 2>&1 | grep "^Phone $1 " | grep -q running; }
pid_of() { cat "$(data "$1").lock" 2>/dev/null; }
serial_of() { sed -n 's/^zeroemu: adb serial \(.*\)$/\1/p' "$(log_of "$1")" | head -1; }
log_of() { grep -lF "$(data "$1")" "$logs"/zeroemu.log "$logs"/zeroemu-[0-9].log 2>/dev/null | head -1; }
A() { s=$1; shift; limit 20 "$ADB" -s "$s" "$@"; }
booted() { s=$(serial_of "$1") && [ -n "$s" ] && [ "$(A "$s" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; }

started=$(date +%s)
open -n -g --env HOME="$home" --env ANDROID_HOME="$SDK" --env ZEROEMU_BACKGROUND=1 --env ZEROEMU_LIST_FIFO="$TMP/list" --env ZEROEMU_INPUT_FIFO="$TMP/in" "$APP"
check "the list shows" settle 20 list_shows
list=$(list_pid)
send start Phone a
send start Phone b
send start Phone a
check "Phone a runs" settle 20 runs a
check "Phone b runs at the same time" settle 20 runs b
check "the list is still there" [ "$(list_pid)" = "$list" ]
check "both boot" settle 150 eval 'booted a && booted b'
echo "     ($(($(date +%s) - started)) s after the list was opened)"
check "a device asked for twice was started once" eval '[ "$(ours | wc -l)" -eq 3 ] && [ "$(logs_made)" -eq 3 ]'
[ -n "$(serial_of a)" ] && [ -n "$(serial_of b)" ] || exit 1
check "each has an adb serial of its own" [ "$(serial_of a)" != "$(serial_of b)" ]
check "each has a log of its own" [ "$(log_of a)" != "$(log_of b)" ]

# The windows on the screen of these processes: none may overlap another.
cat > "$TMP/windows.swift" <<'SWIFT'
import CoreGraphics
import Foundation
let pids = Set(CommandLine.arguments.dropFirst().compactMap { Int($0) })
let all = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
let rects = all.filter { pids.contains($0["kCGWindowOwnerPID"] as! Int) && $0["kCGWindowLayer"] as! Int == 0 }
    .map { CGRect(dictionaryRepresentation: $0["kCGWindowBounds"] as! CFDictionary)! }
for r in rects { print("     window", Int(r.minX), Int(r.minY), Int(r.width), Int(r.height)) }
var apart = rects.count == pids.count
for (i, a) in rects.enumerated() { for b in rects[(i + 1)...] where a.intersects(b) { apart = false } }
exit(apart ? 0 : 1)
SWIFT
check "the two windows and the list's are side by side" swift "$TMP/windows.swift" "$list" "$(pid_of a)" "$(pid_of b)"

MARK=/data/local/tmp/zeroemu-several-test
put() { A "$(serial_of "$1")" shell "echo $1 > $MARK && cat $MARK" | tr -d '\r' | grep -qx "$1"; }
has() { [ "$(A "$(serial_of "$1")" shell cat $MARK 2>/dev/null | tr -d '\r')" = "$1" ]; }
check "a file is written in each /data" eval 'put a && put b'
check "and each has its own" eval 'has a && has b'

a=$(pid_of a) b=$(pid_of b) alog=$(log_of a) blog=$(log_of b)
end "$a"
check "Phone a stops" settle 60 gone "$a"
check "and saved its /data" grep -qF "$(data a): saved" "$alog"
check "Phone b runs on" has b
check "the list shows one running" eval 'runs b && ! runs a'
check "the list is the same one" [ "$(list_pid)" = "$list" ]
menu "File/New Device…"
check "New Device in Phone b's menu bar asks the list" settle 10 asked 1
menu "File/Start Device/Phone a"
send start Phone a
check "Start Device there, and Start in the list, start Phone a again" settle 20 runs a
# Both may have found it stopped: the second zeroemu then leaves it to the first, and has
# no alert to show.
said() { cat "$logs"/*.log | grep -c "$1"; }
sleep 2
check "in one zeroemu beside the other two" settle 15 eval '[ "$(ours | wc -l)" -eq 3 ]'
check "and one too many left quietly" eval '[ "$(said "another zeroemu is using this")" -eq "$(said "that one comes forward")" ]'
a=$(pid_of a)
end "$a"
check "Phone a stops again" settle 60 gone "$a"
send quit
check "the list closes" settle 10 gone "$list"
check "and leaves Phone b running" has b
menu "File/New Device…"
check "with the list closed, New Device opens it" settle 20 list_shows
check "and asks it" settle 10 asked 1
list=$(list_pid)
send quit
check "the list closes again" settle 10 gone "$list"
menu "File/Show Device List"
menu "File/New Device…"
check "New Device asks a list that is opening" settle 20 asked 1
list=$(list_pid)
send quit
check "which closes" settle 10 gone "$list"
A "$(serial_of b)" shell reboot -p >/dev/null 2>&1
check "Phone b, powered off in Android, stops" settle 60 gone "$b"
check "and saved its /data" grep -qF "$(data b): saved" "$blog"
check "the list opens again" settle 20 list_shows
quit_list
check "and closes" settle 10 list_gone

[ "$bad" -eq 0 ] && echo "all checks passed" || { echo "$bad checks failed"; exit 1; }
