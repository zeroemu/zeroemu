# The phone the device looks like in zeroemu's window (src/gpu/frames.rs), for Android:
# the shape of its screen, the camera's hole in it, which the status bar and apps keep clear
# of, and its round corners. Android has the last two from its resources. The overlays made here go
# over those, as the emulator's own do for its skins. Android drops them whenever
# system_server starts, so init runs this each time zygote does, and whenever zeroemu
# changes the property (service zeroemu_cutout, src/kernel/mod.rs).
#
# vendor.zeroemu.cutout is "X Y R KEEP BAND BAR CORNER W H", in whole pixels of the panel:
# the hole's centre, X from the middle of its top edge and Y down from it, and its radius (0:
# no hole); how far down apps keep clear for the hole; the status bar's height, which is the
# same but where Android uses a part of the panel, and makes the hole smaller for it; that
# height where no hole is in it, as on the turned device; the corners' radius; and the size
# of the part of the panel to use, in its middle, 0 for all of it. All 0: the screen as
# Android has it.
#
# Every change to an overlay that's on makes Android start its open activities again. So
# each is named after its values and made once, and a change only turns some on or off.
# init kills this script and starts it again if the property changes while it runs, so any
# line may be its last.
set -- $(getprop vendor.zeroemu.cutout)
[ $# = 9 ] || exit 0
case "$*" in *[!0-9\ -]*) exit 1 ;; esac # only numbers go into $((...))
x=$1 y=$2 r=$3 keep=$4 band=$5 bar=$6 corner=$7 size=
[ "$8" -gt 0 ] && size=${8}x$9
umask 022 # init's is 077, and system_server reads the files

# The part of the panel. Android keeps what `wm size` says in /data, so it is taken back
# when all of the panel is used again, but only if it was said here: `wm size` is also the
# user's. SIZES has all that were since. Android may not be ready for either yet, and says
# nothing of it, so it is asked for until it is so.
SIZES=/data/local/zeroemu.sizes
size_now() { cmd -w window size </dev/null | sed -n "s/^$1 size: //p"; }
if [ -n "$size" ]; then
    grep -qx "$size" $SIZES 2>/dev/null || echo "$size" >>$SIZES
    n=0
    while [ "$(size_now Override)" != "$size" ] && [ $n -lt 100 ]; do
        cmd -w window size "$size" </dev/null
        n=$((n + 1))
        [ $n -gt 1 ] && sleep 0.2
    done
elif [ -e $SIZES ]; then
    # The panel's own size is 0x0 until Android has made its display.
    n=0
    while panel=$(size_now Physical); [ -z "$panel" ] || [ "$panel" = 0x0 ]; do
        n=$((n + 1))
        [ $n -lt 100 ] || break
        sleep 0.2
    done
    if [ $n -lt 100 ]; then
        # Android doesn't say that it has a size if that is as large as this panel, but
        # would use it on a larger one.
        now=$(size_now Override)
        if [ -z "$now" ] || grep -qx "$now" $SIZES; then
            cmd -w window size reset </dev/null
            now=$(size_now Override)
        fi
        # Kept if that didn't do it, for the next time.
        { [ -n "$now" ] && grep -qx "$now" $SIZES; } || rm -f $SIZES
    fi
fi

# Before Android 14 the command below takes no strings and no pictures. The rest without
# the hole would leave a status bar that is too low for it, so there is nothing at all.
[ "$(getprop ro.build.version.sdk)" -ge 34 ] || exit 0
# Files of this run's own: Android may still be reading a killed one's.
rm -f /dev/.zeroemu/cutout.*
tmp=/dev/.zeroemu/cutout.$$

overlay() { cmd -w overlay "$@" </dev/null; }
# This script's overlays, each after "[x]" if it's on, or "[ ]".
ours() { overlay list --user 0 | grep -o '\[.\] com.android.shell:zeroemu_.*'; }
all=$(ours)
made() { echo "$all" | grep -q "] com.android.shell:$1\$"; }
want=
use() {
    want="$want $1 "
    echo "$all" | grep -q "^\[x\] com.android.shell:$1\$" || overlay enable --user 0 "com.android.shell:$1"
}

# Overlay $1 for package $2, of these items, each "TYPE/NAME" and its value.
items() {
    made "$1" && return
    name=$1 target=$2
    shift 2
    {
        echo "<overlay>"
        while [ $# -gt 1 ]; do echo "<item target=\"$1\" value=\"$2\"/>"; shift 2; done
        echo "</overlay>"
    } >$tmp.xml
    overlay fabricate --target "$target" --name "$name" --file $tmp.xml
}

# An overlay for package $1's dimen/$2, $3 pixels, or dp with "dp" after it. The command
# makes one of a whole number (type 0x10) but not of a dimension (0x05) since Android 14, so
# the type is changed in the overlay's file before the overlay is first used, and then the
# checksum in its header, by which Android sees that the file changed (idmap2's
# FabricatedOverlay.cpp). Android's services crash on a dimension that is a whole number. So
# an overlay is only used if it has the checksum, which is written last, and one left
# without it is never finished by another run, but made again under a new name ($$).
dimension() {
    for name in $(echo "$all" | grep -o "zeroemu_$2_$3_[0-9]*\$"); do
        file=$(echo /data/resource-cache/com.android.shell-"$name"-*.frro)
        [ "$(dd if="$file" bs=1 skip=8 count=4 2>/dev/null)" = zemu ] && { use "$name"; return; }
    done
    name=zeroemu_$2_$3_$$
    # A dimension is the number shifted left by 8, and its unit: 0 for pixels, 1 for dp.
    case $3 in *dp) unit=1 ;; *) unit=0 ;; esac
    overlay fabricate --target "$1" --name "$name" "$1:dimen/$2" 0x10 $((${3%dp} * 256 + unit)) || return
    file=$(echo /data/resource-cache/com.android.shell-"$name"-*.frro)
    # The resource's name, the value's length, and the type: fields of a protocol buffer.
    at=$(grep -oba "$2$(printf '\022.\010\020\020')" "$file")
    at=${at%%:*}
    [ -n "$at" ] || { echo "zeroemu: no type to change in $file"; return 1; }
    printf '\005' | dd of="$file" bs=1 seek=$((at + ${#2} + 4 - 1)) conv=notrunc 2>/dev/null &&
        printf zemu | dd of="$file" bs=1 seek=8 conv=notrunc 2>/dev/null &&
        use "$name"
}

# SystemUI paints a screen's round corners black, with pictures much smaller than any of
# the phones' corners, which only a screenshot would show, or the window without a frame,
# as it goes on painting them. A picture of one clear pixel instead, from before SystemUI
# starts, and for good.
if [ "$corner" -gt 0 ]; then
    printf '%b' \
        '\0211\0120\0116\0107\0015\0012\0032\0012\0000\0000\0000\0015\0111\0110\0104\0122\0000\0000\0000\0001\0000\0000' \
        '\0000\0001\0010\0004\0000\0000\0000\0265\0034\0014\0002\0000\0000\0000\0013\0111\0104\0101\0124\0170\0332\0143' \
        '\0140\0140\0000\0000\0000\0003\0000\0001\0053\0011\0115\0204\0000\0000\0000\0000\0111\0105\0116\0104\0256\0102' \
        '\0140\0202' >$tmp.png
    items zeroemu_plain com.android.systemui drawable/rounded_corner_top $tmp.png drawable/rounded_corner_bottom $tmp.png
    use zeroemu_plain
fi

if [ "$r" -gt 0 ]; then
    name=$(echo "zeroemu_cutout_${x}_${y}_${r}_$keep" | tr - m)
    d=$((2 * r)) side=$((r + r / 3))
    items "$name" android \
        string/config_mainBuiltInDisplayCutout "M $((x + r)),$y a $r,$r 0 1 0 -$d,0 a $r,$r 0 1 0 $d,0 Z" \
        string/config_mainBuiltInDisplayCutoutRectApproximation "M $((x - side)),0 h $((2 * side)) v $keep h -$((2 * side)) Z"
    use "$name"
fi
# Android takes the status bar's height from the hole and the default one, apps the other two.
if [ "$band" -gt 0 ]; then
    dimension android status_bar_height_portrait "$band"
    dimension android status_bar_height_landscape "$bar"
    dimension android status_bar_height_default "$bar"
fi
# On the turned device the clock would be under a round corner, so it starts further in, by
# as much as on Google's Pixels.
if [ "$corner" -gt 0 ]; then
    dimension android rounded_corner_radius "$corner"
    dimension com.android.systemui status_bar_padding_start 16dp
fi

# What else is on: by now, as a killed run's last command may have been under way before.
for name in $(ours | sed -n 's/^\[x\] com.android.shell://p' | grep -v plain); do
    case "$want" in *" $name "*) ;; *) overlay disable --user 0 "com.android.shell:$name" ;; esac
done
rm -f $tmp.*
