#!/bin/sh
# End-to-end test of host adb against a booted device: boots (ephemeral), then uses the
# real adb tool. The device appears in the running adb server as emulator-NNNN for
# the length of the test. Finds the SDK as zeroemu does (ANDROID_HOME, ANDROID_SDK_ROOT,
# then its usual place), and boots the image in IMG, by default the tested one. A
# private adb server, on its own port and with its own key, checks that a key adbd
# doesn't know is refused.
set -u
cd "$(dirname "$0")/.."
SDK=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}
ADB=$SDK/platform-tools/adb
IMG=${IMG:-$SDK/system-images/android-36.1/google_apis_playstore/arm64-v8a/system.img}
TMP=$(mktemp -d)
bad=0
check() { # name, then the command that must succeed
    name=$1; shift
    if "$@"; then echo "ok   $name"; else echo "FAIL $name"; bad=$((bad + 1)); fi
}
limit() { perl -e 'alarm shift; exec @ARGV' "$@"; }

ZEROEMU_BACKGROUND=1 target/release/zeroemu --system "$IMG" --boot --ephemeral > "$TMP/boot.log" 2>&1 &
pid=$!
stop() { kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; rm -rf "${TMP:?}"; }
trap stop EXIT

# This boot's device: the first emulator port in the log's listener, as adb lists it.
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
[ -n "$serial" ] || { echo "FAIL no device after ${n}s"; exit 1; }
echo "ok   $serial is a device after ${n}s"
A() { limit 120 "$ADB" -s "$serial" "$@"; }
until [ "$(A shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ] || [ $n -gt 240 ]; do sleep 1; n=$((n + 1)); done
echo "ok   booted after ${n}s"

shell_is_shell() { A shell id | grep -q 'uid=2000(shell)'; }
check "adb shell runs as shell" shell_is_shell
props() { [ "$(A shell getprop service.adb.listen_addrs | tr -d '\r')" = vsock:5555 ]; }
check "adbd listens on vsock only" props
logs() { A logcat -d -t 1 | grep -q .; }
check "logcat" logs

head -c 104857600 /dev/urandom > "$TMP/big"
want=$(shasum -a 256 "$TMP/big" | cut -d' ' -f1)
pushes() { A push "$TMP/big" /data/local/tmp/big >/dev/null && [ "$(A shell sha256sum /data/local/tmp/big | cut -d' ' -f1)" = "$want" ]; }
check "100 MB push arrives intact" pushes
pulls() { A pull /data/local/tmp/big "$TMP/back" >/dev/null && [ "$(shasum -a 256 "$TMP/back" | cut -d' ' -f1)" = "$want" ]; }
check "100 MB pull comes back intact" pulls
A shell rm /data/local/tmp/big

# Shared storage: vold mounts the emulated volume on /dev/fuse, which zeroemu serves
# from /data/media, and MediaProvider makes the standard directories on it.
until A shell ls /sdcard/Download >/dev/null 2>&1 || [ $n -gt 300 ]; do sleep 1; n=$((n + 1)); done
mounted() { A shell sm list-volumes | grep -q "emulated;0 mounted"; }
check "vold mounts the emulated volume" mounted
standard() { out=$(A shell ls -la /sdcard/); for d in Android DCIM Download Music Pictures; do echo "$out" | grep -q " $d" || return 1; done; }
check "ls -la /sdcard/ lists the standard directories" standard
echoes() { [ "$(A shell 'echo hi > /sdcard/Download/t.txt && cat /sdcard/Download/t.txt' | tr -d '\r')" = hi ]; }
check "write and read a file in /sdcard/Download" echoes
round_trip() { # MB
    head -c $(($1 << 20)) /dev/urandom > "$TMP/sd$1"
    A push "$TMP/sd$1" /sdcard/Download/ >/dev/null && A pull /sdcard/Download/sd$1 "$TMP/sdback$1" >/dev/null && cmp -s "$TMP/sd$1" "$TMP/sdback$1"
}
check "1 MB push and pull through /sdcard" round_trip 1
check "50 MB push and pull through /sdcard" round_trip 50
A shell rm /sdcard/Download/sd1 /sdcard/Download/sd50 /sdcard/Download/t.txt

# An app's external files directory: scripts/sdtest writes one file there on start, as
# its own uid, through vold's setupAppDir. Built here when the SDK's build tools and a
# JDK are installed.
BT=$(ls -d "$SDK"/build-tools/* 2>/dev/null | tail -1)
PLAT=$(ls -d "$SDK"/platforms/android-* 2>/dev/null | head -1)/android.jar
build_sdtest() {
    S=scripts/sdtest O=$TMP/sdtest
    mkdir -p "$O/classes" "$O/dex" &&
    javac --release 8 -nowarn -cp "$PLAT" -d "$O/classes" "$S"/src/dev/zeroemu/sdtest/*.java &&
    "$BT/d8" --min-api 30 --lib "$PLAT" --output "$O/dex" "$O"/classes/dev/zeroemu/sdtest/*.class &&
    keytool -genkeypair -keystore "$O/key" -storepass android -keypass android -alias k -keyalg RSA -keysize 2048 -validity 1 -dname CN=zeroemu &&
    package_sdtest "$S/AndroidManifest.xml" "$TMP/sdtest.apk" &&
    # The same app under another name, with the INTERNET permission.
    sed -e 's/package="dev.zeroemu.sdtest"/package="dev.zeroemu.nettest"/' \
        -e 's|<application|<uses-permission android:name="android.permission.INTERNET" />&|' "$S/AndroidManifest.xml" > "$O/AndroidManifest.xml" &&
    package_sdtest "$O/AndroidManifest.xml" "$TMP/nettest.apk"
}
package_sdtest() { # manifest, apk to write
    rm -f "$O/base.apk" "$O/aligned.apk"
    "$BT/aapt2" link -o "$O/base.apk" -I "$PLAT" --manifest "$1" &&
    (cd "$O/dex" && zip -q ../base.apk classes.dex) &&
    "$BT/zipalign" -f 4 "$O/base.apk" "$O/aligned.apk" &&
    "$BT/apksigner" sign --ks "$O/key" --ks-pass pass:android --out "$2" "$O/aligned.apk"
}
external_files() {
    A install -r "$TMP/sdtest.apk" | grep -q Success && A shell am start -W -n dev.zeroemu.sdtest/.Main >/dev/null || return 1
    uid=$(A shell pm list packages -U dev.zeroemu.sdtest | sed -n 's/.*uid://p' | tr -d '\r')
    f=/sdcard/Android/data/dev.zeroemu.sdtest/files/hello.txt
    m=0
    until A shell ls -ln $f 2>/dev/null | grep -q " $uid "; do sleep 1; m=$((m + 1)); [ $m -gt 20 ] && return 1; done
    return 0 # the loop's own result is its last [ ]'s
}
# run-as gets CAP_SETUID and CAP_SETGID from its file capabilities, becomes the app
# and starts in its data directory; it refuses an app that isn't debuggable.
run_as() {
    [ "$(A shell run-as dev.zeroemu.sdtest id -u | tr -d '\r')" = "$uid" ] &&
    [ "$(A shell 'run-as dev.zeroemu.sdtest sh -c "echo hi > run-as-test && cat run-as-test && stat -c %u run-as-test"' | tr -d '\r' | tr '\n' ' ')" = "hi $uid " ]
}
# The INTERNET permission, which netd's BPF program sees to on a device. Asked by a native
# program as the app's uid: in an app's own process, Android's libraries refuse first
# (NetdClient's setAllowNetworkingForProcess), so an app's Java code can't tell. Android 17
# QPR2 lets out an app that has none of the permissions its map is for, on Google's emulator
# too, so this one has ACCESS_LOCAL_NETWORK, which older versions don't know.
nc_as() { A shell run-as "$1" nc -w 3 127.0.0.1 9 2>&1; } # nothing listens there: refused
# Android tells netd of a new app or permission a second or so later, and until then the
# app gets its socket, on Google's emulator too.
no_internet() {
    A shell pm grant dev.zeroemu.sdtest android.permission.ACCESS_LOCAL_NETWORK >/dev/null 2>&1
    m=0
    until out=$(nc_as dev.zeroemu.sdtest); echo "$out" | grep -q 'not permitted'; do sleep 1; m=$((m + 1)); [ $m -gt 20 ] && { echo "$out"; return 1; }; done
    return 0
}
internet() {
    A install -r "$TMP/nettest.apk" | grep -q Success || return 1
    sleep 3 # as above: refused by now, if it's going to be
    out=$(nc_as dev.zeroemu.nettest)
    echo "$out" | grep -q 'refused' || { echo "$out"; return 1; }
}
# What the app's isolated service logged: on a device SELinux keeps it off the network.
isolated() {
    m=0
    until A logcat -d -s sdtest-net:I | grep -q "isolated uid [0-9]* tcp EACCES udp6 EACCES"; do sleep 1; m=$((m + 1)); [ $m -gt 20 ] && { A logcat -d -s sdtest-net:I; return 1; }; done
    return 0
}
run_as_refuses() { ! A shell run-as com.android.settings id >/dev/null 2>&1; }
if [ -n "$BT" ] && [ -f "$PLAT" ] && command -v javac >/dev/null; then
    built() { build_sdtest > "$TMP/build.log" 2>&1 || { cat "$TMP/build.log"; false; }; }
    check "build the test apps" built
    A logcat -G 8M # so that what the app logs is still there when it's looked for
    check "an app writes its external files directory as its own uid" external_files
    check "run-as runs a command as a debuggable app" run_as
    check "run-as refuses an app that isn't debuggable" run_as_refuses
    check "an app without the INTERNET permission can't make a network socket" no_internet
    check "an app with it can" internet
    check "an app's isolated service can't make a network socket" isolated
else
    echo "skip an app's external files directory: no build tools, platform or JDK"
fi

screenshot() { A exec-out screencap -p > "$TMP/shot.png" && [ "$(head -c 4 "$TMP/shot.png" | tail -c 3)" = PNG ]; }
check "screencap" screenshot
key() { A shell input keyevent 3; }
check "input" key
apk=$(A shell 'ls -S /system/app/*/*.apk 2>/dev/null | tail -1' | tr -d '\r')
A pull "$apk" "$TMP/t.apk" >/dev/null
installs() { A install -r "$TMP/t.apk" | grep -q Success; }
check "install" installs
again() { A reconnect >/dev/null; sleep 4; A shell true; }
check "reconnect" again

# A key it doesn't know: the same device, as another user's adb server would see it.
mkdir -p "$TMP/home/.android"
refused() {
    out=$(HOME=$TMP/home ANDROID_ADB_SERVER_PORT=5099 ANDROID_USER_HOME=$TMP/home/.android limit 30 "$ADB" devices 2>/dev/null)
    sleep 3
    out=$(HOME=$TMP/home ANDROID_ADB_SERVER_PORT=5099 ANDROID_USER_HOME=$TMP/home/.android limit 30 "$ADB" devices 2>/dev/null)
    HOME=$TMP/home ANDROID_ADB_SERVER_PORT=5099 "$ADB" kill-server 2>/dev/null
    echo "$out" | grep -q "$serial.*unauthorized"
}
check "a key adbd doesn't know is refused" refused

[ "$bad" -eq 0 ] && echo "all adb checks passed" || { echo "$bad adb checks failed"; exit 1; }
