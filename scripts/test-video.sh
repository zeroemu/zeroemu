#!/bin/sh
# End-to-end test of video: boots behind your other windows, with /data in a scratch
# file, plays a clip in each of three formats in Google Photos, and reads which frame is
# on show. scripts/video's clips are 9 s at 30 frames a second, each frame with its
# number as nine black or white blocks, lowest bit first, and a red tenth one. The
# number is read off zeroemu's own shots (the buffer its window shows, not the window),
# then off shots and Android's screencap in turn: a screencap makes Android draw the video as a texture (src/gpu/reattach.rs).
# Both must only ever go up. Opened by content:// address, as another app would: Photos,
# on Google's emulator too, often never starts a file:// one it's launched with. Finds
# the SDK as zeroemu does, and boots the image in IMG, by default the tested one, which
# must have Photos (the Google Play ones do).
set -u
cd "$(dirname "$0")/.."
SDK=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}
ADB=$SDK/platform-tools/adb
IMG=${IMG:-$SDK/system-images/android-36.1/google_apis_playstore/arm64-v8a/system.img}
TMP=$(mktemp -d)
mkfifo "$TMP/in"
ZEROEMU_BACKGROUND=1 ZEROEMU_INPUT_FIFO="$TMP/in" \
    target/release/zeroemu --system "$IMG" --boot --no-net --data "$TMP/data.img" > "$TMP/boot.log" 2>&1 &
pid=$!
stop() { # one that doesn't stop when asked is killed
    kill "$pid" 2>/dev/null
    t=0; while kill -0 "$pid" 2>/dev/null && [ $t -lt 60 ]; do sleep 1; t=$((t + 1)); done
    kill -9 "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
    rm -rf "${TMP:?}"
}
trap stop EXIT
trap 'exit 1' HUP INT TERM
limit() { perl -e 'alarm shift; exec @ARGV' "$@"; }

serial=
n=0
while [ $n -lt 240 ] && kill -0 "$pid" 2>/dev/null; do
    port=$(lsof -nP -a -p "$pid" -iTCP -sTCP:LISTEN 2>/dev/null | awk 'NR>1 {split($9, a, ":"); print a[2]}' | sort -n | head -1)
    [ -n "$port" ] && serial=emulator-$port
    [ -n "$serial" ] && [ "$(limit 10 "$ADB" -s "$serial" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ] && break
    serial=
    sleep 1
    n=$((n + 1))
done
[ -n "$serial" ] || { echo "FAIL no device after ${n}s"; tail -5 "$TMP/boot.log"; exit 1; }
echo "ok   booted after ${n}s"
A() { limit 60 "$ADB" -s "$serial" "$@"; }
n=0
until A shell mkdir -p /sdcard/Movies 2>/dev/null || [ $n -gt 60 ]; do sleep 1; n=$((n + 1)); done
A push scripts/video/h264.mp4 scripts/video/hevc.mp4 scripts/video/vp9.webm /sdcard/Movies/ >/dev/null 2>&1 || { echo "FAIL push"; exit 1; }

python3 -I - "$ADB" "$serial" "$TMP" <<'PY'
import os, subprocess, sys, time
adb, serial, tmp = sys.argv[1:4]
PHOTOS = 'com.google.android.apps.photos'

def a(*c):
    try:
        return subprocess.run([adb, '-s', serial, *c], capture_output=True, timeout=30).stdout
    except subprocess.TimeoutExpired:
        return b''

def number(w, h, px):  # px gives a pixel's red, green and blue
    at = lambda i: px(int((i + .5) * w / 10), h // 2)
    r, g, b = at(9)
    if not (r > 150 and g < 90 and b < 90):
        return None
    return sum((at(i)[0] > 128) << i for i in range(9))

def screencap():
    b = a('exec-out', 'screencap')
    if len(b) < 1000:
        return None
    w, h = int.from_bytes(b[:4], 'little'), int.from_bytes(b[4:8], 'little')
    off = len(b) - w * h * 4
    return number(w, h, lambda x, y: b[off + (y * w + x) * 4:][:3])

def shot(path):  # a 32-bit BMP
    b = open(path, 'rb').read()
    w, h = int.from_bytes(b[18:22], 'little'), abs(int.from_bytes(b[22:26], 'little', signed=True))
    return number(w, h, lambda x, y: b[54 + (y * w + x) * 4:][:3][::-1])

def send(line):  # opening the FIFO would wait for ever once zeroemu has gone
    began = time.time()
    while True:
        try:
            fd = os.open(tmp + '/in', os.O_WRONLY | os.O_NONBLOCK)
            break
        except OSError:
            if time.time() - began > 10:
                sys.exit("FAIL zeroemu doesn't read its FIFO")
            time.sleep(.02)
    os.write(fd, (line + '\n').encode())
    os.close(fd)

def play(clip, kind, capture):
    # The clip played before stays on show for a moment after Photos is stopped.
    a('shell', f'am force-stop {PHOTOS}')
    path = f'{tmp}/before.bmp'
    for _ in range(50):
        subprocess.run(['rm', '-f', path])
        send(f'shot {path}')
        time.sleep(.2)
        try:
            if shot(path) is None:
                break
        except (OSError, IndexError, ValueError):  # not there yet, or not all of it
            pass
    else:
        sys.exit('FAIL the clip before is still on show 10 s after Photos was stopped')
    a('shell', f'am start -W -a android.intent.action.VIEW -d content://media/external/video/media/{ids[clip]} -t {kind} {PHOTOS}')
    began, shots, caps = time.time(), [], []
    while time.time() - began < 9:
        path = f'{tmp}/{len(shots)}.bmp'
        send(f'shot {path}')
        shots.append(path)
        if capture:
            caps.append(screencap())
        else:
            time.sleep(.4)
    time.sleep(1)
    out = []
    for path in shots:
        try:
            out.append(shot(path))
        except (OSError, IndexError):
            out.append(None)
    subprocess.run(['rm', '-f', *shots])
    return [n for n in out if n is not None], [n for n in caps if n is not None]

ids, began = {}, time.time()
while len(ids) < 3 and time.time() - began < 90:
    for line in a('shell', 'content query --uri content://media/external/video/media --projection _id:_display_name').decode().splitlines():
        if '_id=' in line and '_display_name=' in line:
            ids[line.split('_display_name=')[1].strip()] = line.split('_id=')[1].split(',')[0]
    time.sleep(1)
if len(ids) < 3:
    sys.exit(f'FAIL Android found only {sorted(ids)}')

# While Android does its first-boot work, Photos can take longer than a clip to start,
# or sit on the first frame for seconds. The checks begin once a clip has played.
for _ in range(6):
    if max(play('h264.mp4', 'video/mp4', False)[0], default=0) > 100:
        break

# Whether the frames read say the clip played, and to near its end. None if they can't
# tell: a busy Mac may read only a few frames in a whole clip, or start it late.
def played(numbers):
    if numbers != sorted(numbers):
        return False
    return True if len(numbers) >= 4 and numbers[0] < 120 and numbers[-1] > 180 else None

bad = 0
def check(what, numbers):
    global bad
    good = played(numbers)
    print('ok  ' if good else 'FAIL', what, *([] if good else ['(frames %s)' % numbers]), flush=True)
    bad += not good

def play_enough(clip, kind, capture):  # up to three times, while they can't tell
    for _ in range(3):
        shown, captured = play(clip, kind, capture)
        if None not in (played(shown), played(captured) if capture else True):
            break
    return shown, captured

for clip, kind in (('h264.mp4', 'video/mp4'), ('hevc.mp4', 'video/mp4'), ('vp9.webm', 'video/webm')):
    check(f'{clip} plays', play_enough(clip, kind, False)[0])
    shown, captured = play_enough(clip, kind, True)
    check(f'{clip} while Android captures it, on the display', shown)
    check(f'{clip} in the captures', captured)
sys.exit(1 if bad else 0)
PY
bad=$?
errors=$(grep -E "panicked|^\[zeroemu\] internal error|^zeroemu: this renderer isn't" "$TMP/boot.log" | head -5)
[ -z "$errors" ] || { echo "$errors" | sed 's/^/FAIL zeroemu: /'; bad=1; }
[ "$bad" -eq 0 ] && echo "all video checks passed" || { echo "video checks failed"; exit 1; }
