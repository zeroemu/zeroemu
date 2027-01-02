#!/bin/sh
# Builds the static Linux test guests in guest/ for arm64 and x86_64 using the
# host clang plus the rust-lld that ships with rustup (no Linux toolchain needed).
set -e
cd "$(dirname "$0")/.."
LLD="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/rust-lld"
OUT=target/guest
mkdir -p "$OUT"

build() { # arch, source, its extension, output
    clang -target "$1-linux-gnu" -O2 -ffreestanding -fno-stack-protector -fno-pic \
        -fno-builtin -nostdlib -I "$OUT" -c "guest/$2.$3" -o "$OUT/$4.o"
    "$LLD" -flavor gnu -static -o "$OUT/$4" "$OUT/$4.o"
}

# At the same time, some at once: `each` starts one, `all` waits for the rest.
jobs=""
all() { for j in $jobs; do wait "$j"; done; jobs=""; }
each() {
    build "$@" &
    jobs="$jobs $!"
    case "$jobs" in *\ *\ *\ *\ *\ *\ *\ *) all ;; esac
}

for arch in aarch64 x86_64; do
    build "$arch" "hello_$arch" S "hello_$arch"
    for t in smoke m2 xattr m3 shm binder mounts creds sock selinux pty threads bpf drm locks ashmem heap memfd inotify tun binder_nested openrace clonefiles misc_syscalls cow timers binder_refs binder_unwind uffd inet loop vsock ifcfg tcp mapfile regress perm fuse whoami retarget sigmasks; do
        each "$arch" "$t" c "${t}_$arch"
    done
    all
    # execcreds runs whoami through execve, so it carries whoami's bytes: written out as a
    # C array for it to include.
    {
        echo 'static const unsigned char whoami[] = {'
        od -An -v -tx1 "$OUT/whoami_$arch" | sed -e 's/ *\([0-9a-f][0-9a-f]\)/0x\1,/g'
        echo '};'
    } > "$OUT/whoami.h"
    build "$arch" execcreds c "execcreds_$arch"
done

# x86_64 only: its own registers and signal frame.
build x86_64 x86 c x86_x86_64
# arm64 only: both read the counter, and clocks the vDSO, which x86_64 guests aren't given.
for t in clocks wakes; do
    build aarch64 "$t" c "${t}_aarch64"
done
for t in fault bench; do
    build aarch64 "${t}_aarch64" S "${t}_aarch64"
done
ls -l "$OUT" | grep -v '\.o$'
