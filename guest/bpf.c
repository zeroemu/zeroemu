// Freestanding arm64 test of zeroemu's bpf(2): hash, array, per-CPU and
// LPM-trie maps; update flags; key iteration; batch lookups; ring buffers
// mapped into memory; program loading and info; pinning in bpffs and getting
// the object back; ids. And what netd's socket option programs do in their
// place, programs never running.

typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

#define NR_mkdirat 34
#define NR_openat 56
#define NR_mount 40
#define NR_close 57
#define NR_write 64
#define NR_exit_group 94
#define NR_bpf 280
#define NR_getpid 172
#define NR_socket 198
#define NR_bind 200
#define NR_listen 201
#define NR_accept 202
#define NR_connect 203
#define NR_getsockname 204
#define NR_setsockopt 208
#define NR_getsockopt 209
#define NR_mmap 222

#define EPERM 1
#define ENOENT 2
#define E2BIG 7
#define EFAULT 14
#define EEXIST 17
#define EINVAL 22
#define ENOPROTOOPT 92
#define EISCONN 106
#define ENOTSUPP 524

static i64 sys6(i64 n, i64 a, i64 b, i64 c, i64 d, i64 e, i64 f) {
    register i64 x8 __asm__("x8") = n;
    register i64 x0 __asm__("x0") = a;
    register i64 x1 __asm__("x1") = b;
    register i64 x2 __asm__("x2") = c;
    register i64 x3 __asm__("x3") = d;
    register i64 x4 __asm__("x4") = e;
    register i64 x5 __asm__("x5") = f;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5) : "memory");
    return x0;
}
#define sys(...) sys6_(__VA_ARGS__, 0, 0, 0, 0, 0, 0)
#define sys6_(n, a, b, c, d, e, f, ...) sys6(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), (i64)(e), (i64)(f))

void *memset(void *d, int c, u64 n) { char *p = d; while (n--) *p++ = (char)c; return d; }
void *memcpy(void *d, const void *s, u64 n) { char *p = d; const char *q = s; while (n--) *p++ = *q++; return d; }
static u64 slen(const char *s) { u64 n = 0; while (s[n]) n++; return n; }
static void puts_(const char *s) { sys(NR_write, 1, s, slen(s)); }

static int failures;
static void check(int cond, const char *name) {
    puts_(cond ? "ok   " : "FAIL ");
    puts_(name);
    puts_("\n");
    if (!cond) failures++;
}

static u64 attr[18];
static i64 bpf(int cmd) { return sys(NR_bpf, cmd, attr, sizeof attr); }
static void clear(void) { memset(attr, 0, sizeof attr); }

static int map_create(u32 type, u32 key, u32 value, u32 max) {
    clear();
    u32 *a = (u32 *)attr;
    a[0] = type, a[1] = key, a[2] = value, a[3] = max;
    return (int)bpf(0);
}
static i64 elem(int cmd, int fd, void *key, void *value, u64 flags) {
    clear();
    attr[0] = (u32)fd, attr[1] = (u64)key, attr[2] = (u64)value, attr[3] = flags;
    return bpf(cmd);
}

// BPF_MAP_LOOKUP_BATCH (24) or _AND_DELETE_BATCH (25): count in, how many read out.
static i64 batch(int cmd, int fd, void *in, void *out, void *keys, void *values, u32 *count) {
    clear();
    attr[0] = (u64)in, attr[1] = (u64)out, attr[2] = (u64)keys, attr[3] = (u64)values;
    u32 *a = (u32 *)attr;
    a[8] = *count, a[9] = (u32)fd;
    i64 r = bpf(cmd);
    *count = a[8];
    return r;
}

static int failed_map(void *p) { return (u64)p >= (u64)-4095; }

int cmain(void) {
    int h = map_create(1 /* HASH */, 4, 8, 2);
    check(h >= 0, "create a hash map");
    u32 k1 = 1, k2 = 2, k3 = 3, next = 0;
    u64 v = 11, out = 0;
    check(elem(2, h, &k1, &v, 0) == 0 && elem(1, h, &k1, &out, 0) == 0 && out == 11, "update and lookup");
    check(elem(2, h, &k1, &v, 1 /* NOEXIST */) == -EEXIST && elem(2, h, &k2, &v, 2 /* EXIST */) == -ENOENT, "NOEXIST and EXIST");
    v = 22;
    check(elem(2, h, &k2, &v, 0) == 0 && elem(2, h, &k3, &v, 0) == -E2BIG, "a full hash map: E2BIG");
    check(elem(4, h, 0, &next, 0) == 0 && next == 1 && elem(4, h, &next, &next, 0) == 0 && next == 2 && elem(4, h, &next, &next, 0) == -ENOENT, "iterate keys");
    check(elem(3, h, &k1, 0, 0) == 0 && elem(1, h, &k1, &out, 0) == -ENOENT, "delete");

    int a = map_create(2 /* ARRAY */, 4, 4, 4);
    u32 i = 3, val = 0, big = 4;
    check(a >= 0 && elem(1, a, &i, &val, 0) == 0 && val == 0, "array elements start zeroed");
    check(elem(3, a, &i, 0, 0) == -EINVAL && elem(2, a, &big, &val, 0) == -E2BIG, "array: no delete, bounded index");

    int p = map_create(6 /* PERCPU_ARRAY */, 4, 4, 1);
    static u64 slots[64];
    i = 0;
    check(p >= 0 && elem(1, p, &i, slots, 0) == 0, "per-CPU array lookup fills one slot per CPU");

    int t = map_create(11 /* LPM_TRIE */, 8, 4, 8);
    u32 pfx16[2] = { 16, 0x0000a8c0 }, host[2] = { 32, 0x0501a8c0 }, got = 0, tag = 7;
    check(t >= 0 && elem(2, t, pfx16, &tag, 0) == 0 && elem(1, t, host, &got, 0) == 0 && got == 7, "LPM trie: longest prefix match");

    static u64 insns[2] = { 0x00000000000000b7ul /* r0 = 0 */, 0x0000000000000095ul /* exit */ };
    clear();
    u32 *pa = (u32 *)attr;
    pa[0] = 1 /* SOCKET_FILTER */, pa[1] = 2;
    attr[1] = (u64)insns;
    attr[2] = (u64)"GPL";
    int prog = (int)bpf(5);
    check(prog >= 0, "load a program");
    static u32 info[58];
    clear();
    attr[0] = (u32)prog | (u64)sizeof info << 32;
    attr[1] = (u64)info;
    check(bpf(15) == 0 && info[0] == 1 && info[4] == 16, "program info: type and jited length");

    sys(NR_mkdirat, -100, "/tmp/bpf", 0755);
    check(sys(NR_mount, "bpf", "/tmp/bpf", "bpf", 0, 0) == 0, "mount bpffs");
    clear();
    attr[0] = (u64)"/tmp/bpf/map_h";
    attr[1] = (u32)h;
    check(bpf(6) == 0, "pin a map");
    sys(NR_close, h);
    clear();
    attr[0] = (u64)"/tmp/bpf/map_h";
    int h2 = (int)bpf(7);
    check(h2 >= 0 && elem(1, h2, &k2, &out, 0) == 0 && out == 22, "get the pinned map back, contents intact");
    clear();
    attr[0] = (u64)"/tmp/not_bpf";
    attr[1] = (u32)h2;
    check(bpf(6) < 0, "pinning outside bpffs fails");

    clear();
    u32 *ia = (u32 *)attr;
    int seen = 0;
    while (bpf(12 /* MAP_GET_NEXT_ID */) == 0) { seen++; ia[0] = ia[1]; }
    check(seen == 4, "map ids iterate over the four live maps");

    int bh = map_create(1 /* HASH */, 4, 8, 8);
    for (u32 k = 1; k <= 3; k++) {
        u64 val = k * 10;
        elem(2, bh, &k, &val, 0);
    }
    static u32 bkeys[8];
    static u64 bvals[8];
    u32 at = 0, n = 2;
    check(batch(24, bh, 0, &at, bkeys, bvals, &n) == 0 && n == 2 && bkeys[0] == 1 && bkeys[1] == 2 && bvals[1] == 20, "lookup batch: the first two");
    n = 2;
    check(batch(24, bh, &at, &at, bkeys, bvals, &n) == -ENOENT && n == 1 && bkeys[0] == 3 && bvals[0] == 30, "... then the last, and ENOENT for the end");
    n = 8;
    check(batch(25, bh, 0, &at, bkeys, bvals, &n) == -ENOENT && n == 3 && elem(4 /* MAP_GET_NEXT_KEY */, bh, 0, &out, 0) == -ENOENT, "lookup and delete batch empties the map");
    n = 0;
    check(batch(24, bh, 0, &at, bkeys, bvals, &n) == 0, "a batch of none");
    int ba = map_create(2 /* ARRAY */, 4, 4, 4);
    u32 one = 1, seven = 7, akey = 0;
    static u32 avals[8];
    elem(2, ba, &one, &seven, 0);
    n = 3;
    check(batch(24, ba, 0, &akey, bkeys, avals, &n) == 0 && n == 3 && bkeys[2] == 2 && avals[1] == 7 && akey == 2, "an array's batch goes by key");
    n = 3;
    check(batch(24, ba, &akey, &akey, bkeys, avals, &n) == -ENOENT && n == 1 && bkeys[0] == 3, "... to its last");
    n = 3;
    check(batch(25, ba, 0, &akey, bkeys, avals, &n) == -ENOTSUPP, "arrays can't delete");
    n = 4;
    check(batch(24, ba, 0, &akey, bkeys, avals, &n) == 0 && n == 4 && akey == 3, "a batch that takes all four says nothing of the end");
    n = 4;
    check(batch(24, ba, &akey, &akey, bkeys, avals, &n) == -ENOENT && n == 0, "... the next does, with none");
    n = 4;
    check(batch(24, ba, 0, &akey, bkeys, (void *)8, &n) == -EFAULT && n == 0, "nowhere to put the values: EFAULT, and none counted");

    int rb = map_create(27 /* RINGBUF */, 0, 0, 1 << 16);
    check(rb >= 0 && map_create(27, 0, 0, 3 << 14) == -EINVAL, "a ring buffer, sized as a power of two");
    // The consumer's position, on its first page, is the only part that may be written.
    u64 *cons = (u64 *)sys(NR_mmap, 0, 4096, 3 /* PROT_READ|PROT_WRITE */, 1 /* MAP_SHARED */, rb, 0);
    u64 *cons2 = (u64 *)sys(NR_mmap, 0, 4096, 1, 1, rb, 0);
    int shared = !failed_map(cons) && !failed_map(cons2) && (*cons = 5, *cons2 == 5);
    check(shared, "the consumer page maps writable, the same page for every mapping");
    // 16 KiB is past the first page whichever page size: in the producer's or the data.
    u64 *prod = (u64 *)sys(NR_mmap, 0, 4096, 1, 1, rb, 16384);
    check(!failed_map(prod) && *prod == 0, "the rest maps read-only, and nothing was produced");
    check(sys(NR_mmap, 0, 4096, 3, 1, rb, 16384) == -EPERM && sys(NR_mmap, 0, 4096, 1, 2 /* MAP_PRIVATE */, rb, 0) == -EINVAL,
          "... not writable, and never private");
    check(sys(NR_mmap, 0, 4096, 1, 1, bh, 0) < 0, "a hash map doesn't map");

    // netd aborts unless a query finds the programs attached to the root cgroup.
    int cg = (int)sys(NR_openat, -100, "/tmp", 0x4000 /* O_DIRECTORY */, 0);
    static u32 ids[4];
    clear();
    pa[0] = (u32)cg, pa[1] = (u32)prog, pa[2] = 1 /* CGROUP_INET_EGRESS */;
    check(bpf(8 /* PROG_ATTACH */) == 0, "attach a program to a cgroup");
    clear();
    pa[0] = (u32)cg, pa[1] = 1, pa[6] = 4;
    attr[2] = (u64)ids;
    check(bpf(16 /* PROG_QUERY */) == 0 && pa[6] == 1 && ids[0] == info[1], "query lists the attached program");
    clear();
    pa[0] = (u32)cg, pa[1] = 0 /* CGROUP_INET_INGRESS */;
    check(bpf(16) == 0 && pa[6] == 0, "other attach types are empty");
    clear();
    pa[0] = (u32)cg, pa[1] = (u32)prog, pa[2] = 1;
    int detached = bpf(9 /* PROG_DETACH */) == 0;
    clear();
    pa[0] = (u32)cg, pa[1] = 1;
    check(detached && bpf(16) == 0 && pa[6] == 0, "detach removes it");

    // Android 17's netd: a TCP socket's flag in its BPF storage, which netd's programs
    // answer as an option, to root in the process whose pid netd keeps in a map.
    sys(NR_mkdirat, -100, "/sys", 0755);
    sys(NR_mkdirat, -100, "/sys/fs", 0755);
    sys(NR_mkdirat, -100, "/sys/fs/bpf", 0755);
    sys(NR_mount, "bpf", "/sys/fs/bpf", "bpf", 0, 0);
    sys(NR_mkdirat, -100, "/sys/fs/bpf/netd_shared", 0755);
    int pm = map_create(2 /* ARRAY */, 4, 4, 1);
    u32 zero = 0, me = (u32)sys(NR_getpid);
    elem(2, pm, &zero, &me, 0);
    clear();
    attr[0] = (u64)"/sys/fs/bpf/netd_shared/map_netd_netd_pid_map";
    attr[1] = (u32)pm;
    check(bpf(6) == 0, "pin netd's pid map");
    for (u32 type = 21; type <= 22; type++) { // CGROUP_GETSOCKOPT, CGROUP_SETSOCKOPT
        clear();
        pa[0] = (u32)cg, pa[1] = (u32)prog, pa[2] = type;
        bpf(8);
    }
    const u64 NETD = 0xad01d01;
    unsigned char flag = 9, off = 0, on = 1;
    u32 len = 1;
    int s = (int)sys(NR_socket, 2 /* AF_INET */, 1 /* SOCK_STREAM */, 0);
    check(sys(NR_getsockopt, s, 6, NETD, &flag, &len) == 0 && flag == 1 && len == 1, "a TCP socket starts with netd's flag");
    check(sys(NR_setsockopt, s, 6, NETD, &off, 1) == 0 && sys(NR_getsockopt, s, 6, NETD, &flag, &len) == 0 && flag == 0, "netd clears it");
    len = 0;
    check(sys(NR_getsockopt, s, 6, NETD, &flag, &len) == -EINVAL, "no room for it: EINVAL");
    // A listener's, set again, goes to the sockets it accepts (the map's BPF_F_CLONE).
    struct { unsigned short family, port; u32 addr; u64 zero; } sin = { 2, 0, 0x0100007f, 0 };
    u32 slen_ = sizeof sin;
    int lis = (int)sys(NR_socket, 2, 1, 0), c = (int)sys(NR_socket, 2, 1, 0);
    int listening = sys(NR_bind, lis, &sin, sizeof sin) == 0 && sys(NR_listen, lis, 1) == 0 && sys(NR_getsockname, lis, &sin, &slen_) == 0;
    check(listening && sys(NR_setsockopt, lis, 6, NETD, &off, 1) == 0, "clear it on a listener");
    int c0 = (int)sys(NR_socket, 2, 1, 0);
    int acc0 = sys(NR_connect, c0, &sin, sizeof sin) == 0 ? (int)sys(NR_accept, lis, 0, 0) : -1;
    len = 1;
    check(acc0 >= 0 && sys(NR_getsockopt, acc0, 6, NETD, &flag, &len) == 0 && flag == 0, "a socket it accepts has it clear too");
    check(sys(NR_setsockopt, lis, 6, NETD, &on, 1) == 0, "set again on the listener");
    sys(NR_setsockopt, c, 6, NETD, &off, 1);
    int acc = sys(NR_connect, c, &sin, sizeof sin) == 0 ? (int)sys(NR_accept, lis, 0, 0) : -1;
    len = 1;
    check(acc >= 0 && sys(NR_getsockopt, acc, 6, NETD, &flag, &len) == 0 && flag == 1, "an accepted socket has its listener's");
    check(sys(NR_setsockopt, c, 6, NETD, &on, 1) == -EISCONN, "setting it once connected: EISCONN");
    check(sys(NR_setsockopt, acc, 6, NETD, &off, 1) == 0, "... clearing it is fine");
    int u = (int)sys(NR_socket, 2, 2 /* SOCK_DGRAM */, 0);
    check(sys(NR_getsockopt, u, 6, NETD, &flag, &len) == -ENOPROTOOPT, "not TCP: no such option");
    // At SOL_SOCKET, a u64 the programs count up and read back cleared, needing room for it.
    u64 counted = 9;
    len = 8;
    check(sys(NR_getsockopt, u, 1, NETD, &counted, &len) == 0 && counted == 0 && len == 8, "SOL_SOCKET: a u64, 0");
    len = 7;
    check(sys(NR_getsockopt, u, 1, NETD, &counted, &len) == -EINVAL, "... and EINVAL with less room");
    u32 other = me + 1;
    elem(2, pm, &zero, &other, 0);
    len = 1;
    check(sys(NR_getsockopt, s, 6, NETD, &flag, &len) == -EPERM, "only netd's own process may ask");

    if (failures) {
        puts_("SOME CHECKS FAILED\n");
        return failures;
    }
    puts_("all checks passed\n");
    return 0;
}

void __attribute__((noreturn)) cstart(void) {
    sys(NR_exit_group, cmain());
    __builtin_unreachable();
}

__asm__(".global _start\n_start:\n bl cstart\n");
