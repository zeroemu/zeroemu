// Freestanding arm64 test of zeroemu's binder driver (no libc), speaking the
// raw protocol: a context manager and a client in separate processes, with
// object and fd translation, a one-way call, refcount notifications, freeze
// notifications, and a death notification. Exits with the failure count.

typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

#define NR_ioctl 29
#define NR_mkdirat 34
#define NR_mount 40
#define NR_openat 56
#define NR_close 57
#define NR_pipe2 59
#define NR_read 63
#define NR_write 64
#define NR_ppoll 73
#define NR_exit_group 94
#define NR_clone 220
#define NR_mmap 222
#define EFAULT 14
#define NR_wait4 260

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
#define sys(n, ...) sys6_(n, __VA_ARGS__, 0, 0, 0, 0, 0, 0)
#define sys6_(n, a, b, c, d, e, f, ...) sys6(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), (i64)(e), (i64)(f))

void *memset(void *d, int c, u64 n) { char *p = d; while (n--) *p++ = (char)c; return d; }
void *memcpy(void *d, const void *s, u64 n) { char *p = d; const char *q = s; while (n--) *p++ = *q++; return d; }
static u64 slen(const char *s) { u64 n = 0; while (s[n]) n++; return n; }
static int seq(const char *a, const char *b, u64 n) { while (n--) if (*a++ != *b++) return 0; return 1; }
static void puts_(const char *s) { sys(NR_write, 1, s, slen(s)); }

static int failures;
static void check(int cond, const char *name) {
    puts_(cond ? "ok   " : "FAIL ");
    puts_(name);
    puts_("\n");
    if (!cond) failures++;
}

#define BINDER_WRITE_READ 0xc0306201
#define BINDER_SET_CONTEXT_MGR 0x40046207
#define BINDER_VERSION 0xc0046209
#define BC_TRANSACTION 0x40406300
#define BC_REPLY 0x40406301
#define BC_FREE_BUFFER 0x40086303
#define BC_ACQUIRE 0x40046305
#define BC_ENTER_LOOPER 0x630c
#define BC_REQUEST_DEATH_NOTIFICATION 0x400c630e
#define BC_REQUEST_FREEZE_NOTIFICATION 0x400c6313
#define BC_CLEAR_FREEZE_NOTIFICATION 0x400c6314
#define BC_FREEZE_NOTIFICATION_DONE 0x40086315
#define BR_FROZEN_BINDER 0x80107215
#define BR_CLEAR_FREEZE_NOTIFICATION_DONE 0x80087216
#define EINVAL 22
#define BR_TRANSACTION 0x80407202
#define BR_REPLY 0x80407203
#define BR_TRANSACTION_COMPLETE 0x7206
#define BR_INCREFS 0x80107207
#define BR_ACQUIRE 0x80107208
#define BR_NOOP 0x720c
#define BR_DEAD_BINDER 0x8008720f
#define TYPE_BINDER 0x73622a85
#define TYPE_HANDLE 0x73682a85
#define TYPE_FD 0x66642a85
#define TF_ONE_WAY 1

struct bwr { u64 wsize, wcons, wbuf, rsize, rcons, rbuf; };
struct txn {
    u64 target, cookie;
    u32 code, flags;
    int sender_pid;
    u32 sender_euid;
    u64 data_size, offsets_size, buffer, offsets;
};
struct flat { u32 type, flags; u64 binder_or_handle, cookie; };

static int open_binder(void) {
    int fd = (int)sys(NR_openat, -100, "/dev/binder", 02000002 /* O_RDWR|O_CLOEXEC */, 0);
    if (fd >= 0) sys(NR_mmap, 0, 128 * 1024, 1 /* PROT_READ */, 2 /* MAP_PRIVATE */, fd, 0);
    return fd;
}

static i64 bw(int fd, void *w, u64 wn, void *r, u64 rn, u64 *got) {
    struct bwr b = { wn, 0, (u64)w, rn, 0, (u64)r };
    i64 ret = sys(NR_ioctl, fd, BINDER_WRITE_READ, &b);
    if (got) *got = b.rcons;
    return ret;
}

// Reads until a command of interest arrives; returns a pointer to its payload.
static u32 rbuf[1024];
static u32 *expect(int fd, u32 want, int *seen_acquire) {
    for (int tries = 0; tries < 50; tries++) {
        u64 got = 0;
        if (bw(fd, 0, 0, rbuf, sizeof rbuf, &got) < 0) return 0;
        char *p = (char *)rbuf, *end = p + got;
        u32 *found = 0;
        // Scan the whole batch: later commands (e.g. BR_ACQUIRE) count too.
        while (p < end) {
            u32 cmd = *(u32 *)p;
            p += 4;
            if (cmd == want && !found) found = (u32 *)p;
            if ((cmd == BR_ACQUIRE || cmd == BR_INCREFS) && seen_acquire) *seen_acquire = 1;
            p += (cmd >> 16) & 0x3fff;
        }
        if (found) return found;
    }
    return 0;
}

static void send_txn(int fd, u32 cmd, u32 target, u32 code, u32 flags, void *data, u64 dsize, u64 *offs, u64 osize) {
    struct { u32 cmd; struct txn t; } __attribute__((packed)) w;
    memset(&w, 0, sizeof w);
    w.cmd = cmd;
    w.t.target = target;
    w.t.code = code;
    w.t.flags = flags;
    w.t.data_size = dsize;
    w.t.offsets_size = osize;
    w.t.buffer = (u64)data;
    w.t.offsets = (u64)offs;
    bw(fd, &w, sizeof w, 0, 0, 0);
}

int cmain(void) {
    int mgr = open_binder();
    int ver = 0;
    check(mgr >= 0 && sys(NR_ioctl, mgr, BINDER_VERSION, &ver) == 0 && ver == 8, "open /dev/binder, protocol 8");
    check(sys(NR_ioctl, mgr, BINDER_SET_CONTEXT_MGR, 0) == 0, "become context manager");
    u32 enter = BC_ENTER_LOOPER;
    bw(mgr, &enter, 4, 0, 0, 0);

    int pp[2], hold[2];
    sys(NR_pipe2, pp, 0);
    // The child waits on this before it exits, so that its object is alive for the
    // freeze notifications.
    sys(NR_pipe2, hold, 0);
    u32 handle = 0; // the child's object
    i64 pid = sys(NR_clone, 17, 0, 0, 0, 0);
    if (pid == 0) {
        int fd = open_binder();
        struct { char msg[8]; struct flat obj; struct flat fdo; } __attribute__((packed)) d;
        memcpy(d.msg, "ping\0\0\0\0", 8);
        d.obj = (struct flat){ TYPE_BINDER, 0, 0x1234, 0x5678 };
        d.fdo = (struct flat){ TYPE_FD, 0, (u64)pp[1], 0 };
        u64 offs[2] = { 8, 32 };
        // As libbinder makes a call: sent, and its answer read, in one BINDER_WRITE_READ.
        struct { u32 cmd; struct txn t; } __attribute__((packed)) w;
        memset(&w, 0, sizeof w);
        w.cmd = BC_TRANSACTION;
        w.t.code = 7;
        w.t.flags = 0x10; // TF_ACCEPT_FDS
        w.t.data_size = sizeof d;
        w.t.offsets_size = sizeof offs;
        w.t.buffer = (u64)&d;
        w.t.offsets = (u64)offs;
        u64 got = 0;
        bw(fd, &w, sizeof w, rbuf, sizeof rbuf, &got);
        // As on Linux, BR_TRANSACTION_COMPLETE waits for the reply and comes with it in
        // that read, so a call takes one ioctl.
        int bad = 0, acquired = 0;
        struct txn *r = 0;
        u32 last = 0;
        for (char *p = (char *)rbuf, *end = p + got; p < end;) {
            u32 cmd = *(u32 *)p;
            if (cmd == BR_ACQUIRE) acquired = 1;
            if (cmd == BR_REPLY && last == BR_TRANSACTION_COMPLETE) r = (struct txn *)(p + 4);
            last = cmd;
            p += 4 + ((cmd >> 16) & 0x3fff);
        }
        if (!r) {
            bad |= 4;
            r = (struct txn *)expect(fd, BR_REPLY, &acquired);
        }
        if (!(r && r->data_size == 4 && seq((char *)r->buffer, "pong", 4))) bad |= 1;
        // Two one-way calls in one write: no reply comes back, only TRANSACTION_COMPLETE,
        // at once. The driver reads the first call's data before it takes its lock and
        // the second's in its turn, so both ways are tried.
        struct { u32 c1; struct txn t1; u32 c2; struct txn t2; } __attribute__((packed)) two;
        memset(&two, 0, sizeof two);
        two.c1 = two.c2 = BC_TRANSACTION;
        two.t1.code = 9;
        two.t1.flags = TF_ONE_WAY;
        two.t1.data_size = 5;
        two.t1.buffer = (u64)"async";
        two.t2.code = 10;
        two.t2.flags = TF_ONE_WAY;
        two.t2.data_size = 5;
        two.t2.buffer = (u64)"again";
        bw(fd, &two, sizeof two, 0, 0, 0);
        if (!expect(fd, BR_TRANSACTION_COMPLETE, &acquired)) bad |= 1;
        if (!acquired) expect(fd, BR_ACQUIRE, &acquired); // the manager now holds our object
        if (!acquired) bad |= 2;
        char c;
        sys(NR_read, hold[0], &c, 1);
        sys(NR_exit_group, bad);
    }
    sys(NR_close, pp[1]);

    struct txn *t = (struct txn *)expect(mgr, BR_TRANSACTION, 0);
    int ok = t && t->code == 7 && t->sender_pid == (int)pid && t->data_size == 56 && t->offsets_size == 16;
    check(ok, "BR_TRANSACTION with code, sender pid, sizes");
    if (ok) {
        char *data = (char *)t->buffer;
        u64 *offs = (u64 *)t->offsets;
        struct flat *obj = (struct flat *)(data + offs[0]);
        struct flat *fdo = (struct flat *)(data + offs[1]);
        check(seq(data, "ping", 4), "transaction data copied");
        check(obj->type == TYPE_HANDLE && obj->binder_or_handle != 0, "child's binder arrives as a handle");
        int passed = (int)fdo->binder_or_handle;
        check(fdo->type == TYPE_FD && sys(NR_write, passed, "via binder fd", 13) == 13, "fd translated into the receiver");
        sys(NR_close, passed);
        handle = (u32)obj->binder_or_handle;

        // Keep the handle: freeing the buffer drops the reference it holds.
        struct { u32 cmd; u32 handle; } __attribute__((packed)) acq = { BC_ACQUIRE, handle };
        bw(mgr, &acq, sizeof acq, 0, 0, 0);

        // Reply, then free the buffer.
        send_txn(mgr, BC_REPLY, 0, 0, 0, "pong", 4, 0, 0);
        struct { u32 cmd; u64 ptr; } __attribute__((packed)) fb = { BC_FREE_BUFFER, t->buffer };
        bw(mgr, &fb, sizeof fb, 0, 0, 0);

        struct txn *a = (struct txn *)expect(mgr, BR_TRANSACTION, 0);
        check(a && a->code == 9 && (a->flags & TF_ONE_WAY) && seq((char *)a->buffer, "async", 5), "one-way transaction delivered");
        // One one-way call per object at a time: freeing the first starts the second.
        if (a) {
            struct { u32 cmd; u64 ptr; } __attribute__((packed)) fb2 = { BC_FREE_BUFFER, a->buffer };
            bw(mgr, &fb2, sizeof fb2, 0, 0, 0);
            a = (struct txn *)expect(mgr, BR_TRANSACTION, 0);
            check(a && a->code == 10 && (a->flags & TF_ONE_WAY) && seq((char *)a->buffer, "again", 5), "second call of a write delivered");
        }
        if (a) {
            struct { u32 cmd; u64 ptr; } __attribute__((packed)) fb3 = { BC_FREE_BUFFER, a->buffer };
            bw(mgr, &fb3, sizeof fb3, 0, 0, 0);
        }

        // A freeze notification says at once that the child isn't frozen. Asked now,
        // when this thread is in no call: those go to the process, and a thread in
        // one doesn't take them.
        struct { u32 cmd; u32 handle; u64 cookie; } __attribute__((packed)) fz = { BC_REQUEST_FREEZE_NOTIFICATION, handle, 0xf00 };
        u32 *fr = bw(mgr, &fz, sizeof fz, 0, 0, 0) == 0 ? expect(mgr, BR_FROZEN_BINDER, 0) : 0;
        check(fr && *(u64 *)fr == 0xf00 && fr[2] == 0, "freeze notification: the child isn't frozen");
        check(bw(mgr, &fz, sizeof fz, 0, 0, 0) == -EINVAL, "a second one on the handle: EINVAL");
        // Cleared before it is acknowledged, its DONE waits for the acknowledgement.
        struct { u32 cmd; u32 handle; u64 cookie; } __attribute__((packed)) cl = { BC_CLEAR_FREEZE_NOTIFICATION, handle, 0xf00 };
        struct { int fd; short events, revents; } pfd = { mgr, 1 /* POLLIN */, 0 };
        u64 now[2] = { 0, 0 };
        check(bw(mgr, &cl, sizeof cl, 0, 0, 0) == 0 && sys(NR_ppoll, &pfd, 1, now, 0, 8) == 0, "cleared but not acknowledged: nothing to read yet");
        struct { u32 cmd; u64 cookie; } __attribute__((packed)) dd = { BC_FREEZE_NOTIFICATION_DONE, 0xf00 };
        u64 *cd = bw(mgr, &dd, sizeof dd, 0, 0, 0) == 0 ? (u64 *)expect(mgr, BR_CLEAR_FREEZE_NOTIFICATION_DONE, 0) : 0;
        check(cd && *cd == 0xf00, "cleared and acknowledged: BR_CLEAR_FREEZE_NOTIFICATION_DONE");
        check(bw(mgr, &dd, sizeof dd, 0, 0, 0) == -EINVAL, "acknowledging one never sent: EINVAL");

        // Watch the child's object die with it. Asked only now, so that its obituary
        // can't come before the second call; if it is dead already, it comes at once.
        struct { u32 cmd; u32 handle; u64 cookie; } __attribute__((packed)) dn = { BC_REQUEST_DEATH_NOTIFICATION, handle, 0xdead };
        bw(mgr, &dn, sizeof dn, 0, 0, 0);
    }
    sys(NR_write, hold[1], "x", 1);
    char buf[32];
    check(sys(NR_read, pp[0], buf, 32) == 13 && seq(buf, "via binder fd", 13), "child's pipe received the write");
    int st = -1;
    sys(NR_wait4, pid, &st, 0, 0);
    int code = st == -1 || (st & 0x7f) ? 255 : (st >> 8) & 0xff;
    check((code & ~4) == 0, "child got BR_REPLY, one-way completion, and BR_ACQUIRE");
    check((code & 4) == 0, "a sync call's BR_TRANSACTION_COMPLETE comes with its reply, in the read that sent it");
    u64 *cookie = (u64 *)expect(mgr, BR_DEAD_BINDER, 0);
    check(cookie && *cookie == 0xdead, "death notification when the child exits");

    struct { u32 cmd; u32 handle; u64 cookie; } __attribute__((packed)) gone = { BC_REQUEST_FREEZE_NOTIFICATION, handle, 0xf01 };
    check(bw(mgr, &gone, sizeof gone, 0, 0, 0) == -EINVAL, "a freeze notification for a dead object: EINVAL");

    // The commands before one that fails were carried out, and the driver says so.
    u32 two[2] = { BC_ENTER_LOOPER, 0x63ff /* no such command */ };
    struct bwr half = { sizeof two, 0, (u64)two, sizeof rbuf, 0, (u64)rbuf };
    check(sys(NR_ioctl, mgr, BINDER_WRITE_READ, &half) == -EINVAL && half.wcons == 4 && half.rcons == 0,
          "an unknown command after a good one: EINVAL, with the good one consumed");
    // All of the argument is copied back, so one whose end can't be written is EFAULT.
    char *pair = (char *)sys(NR_mmap, 0, 0x8000, 3, 0x22 /* MAP_PRIVATE|MAP_ANONYMOUS */, -1, 0);
    struct bwr *split = (struct bwr *)(pair + 0x4000 - 40);
    *split = half;
    split->wcons = 0;
    sys(226 /* mprotect */, pair + 0x4000, 0x4000, 1);
    check(sys(NR_ioctl, mgr, BINDER_WRITE_READ, split) == -EFAULT, "... and an argument with a read-only end: EFAULT");

    // binderfs says what the driver can do; libbinder won't ask for freeze
    // notifications unless it says so.
    sys(NR_mkdirat, -100, "/tmp/binderfs", 0755);
    int ff = sys(NR_mount, "binder", "/tmp/binderfs", "binder", 0, 0) == 0
                 ? (int)sys(NR_openat, -100, "/tmp/binderfs/features/freeze_notification", 0, 0) : -1;
    check(ff >= 0 && sys(NR_read, ff, buf, 32) == 2 && seq(buf, "1\n", 2), "binderfs features/freeze_notification says 1");

    puts_(failures ? "SOME CHECKS FAILED\n" : "all checks passed\n");
    return failures;
}

void __attribute__((noreturn)) cstart(void) {
    sys(NR_exit_group, cmain());
    __builtin_unreachable();
}

__asm__(".global _start\n_start:\n bl cstart\n");
