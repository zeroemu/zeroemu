// Freestanding test of zeroemu's pseudo-terminals (no libc): what
// bionic's posix_openpt/grantpt/unlockpt/ptsname and logwrap do with
// /dev/ptmx, the slave's output processing, termios and window size, and
// the hangup a master sees once its slaves close.

typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

#define NR_ioctl 29
#define NR_openat 56
#define NR_close 57
#define NR_read 63
#define NR_write 64
#define NR_ppoll 73
#define NR_newfstatat 79
#define NR_exit_group 94
#define NR_futex 98
#define NR_nanosleep 101
#define NR_getrusage 165

#define EIO 5
#define EAGAIN 11
#define ENOTTY 25
#define O_RDWR 2
#define O_NONBLOCK 04000
#define O_CLOEXEC 02000000

#include "arch.h"
#define sys(...) sys6_(__VA_ARGS__, 0, 0, 0, 0, 0, 0)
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

static void utoa(u32 v, char *out) {
    char t[12];
    int n = 0;
    do { t[n++] = (char)('0' + v % 10); v /= 10; } while (v);
    while (n) *out++ = t[--n];
    *out = 0;
}

static void nap_ms(i64 ms) {
    i64 ts[2] = {ms / 1000, ms % 1000 * 1000000};
    sys(NR_nanosleep, ts, 0);
}
// The CPU time this process has used, its own and the kernel's for it.
static i64 cpu_ms(void) {
    i64 ru[18] = {0};
    sys(NR_getrusage, 0, ru);
    return (ru[0] + ru[2]) * 1000 + (ru[1] + ru[3]) / 1000;
}

#define MUCH 8192
static struct writer { int fd, word; i64 wrote; } writers[2];
static char stacks[2][16384] __attribute__((aligned(16))), much[MUCH];
static void write_much(void *arg) {
    struct writer *w = arg;
    w->wrote = 0;
    while (w->wrote < MUCH) {
        i64 n = sys(NR_write, w->fd, much + w->wrote, MUCH - w->wrote);
        if (n <= 0) return;
        w->wrote += n;
    }
}

// A writer on each side, with nobody reading: full, both sleep. The slave is raw, or its
// line would only hold so much.
static void both_full(int m, int s) {
    u32 tio[9];
    sys(NR_ioctl, s, 0x5401 /* TCGETS */, tio);
    u32 was[9];
    memcpy(was, tio, sizeof tio);
    tio[3] &= ~(2u | 8u); // ICANON, ECHO
    sys(NR_ioctl, s, 0x5402 /* TCSETS */, tio);
    memset(much, 'x', sizeof much);
    for (int i = 0; i < 2; i++) {
        writers[i].fd = i ? s : m;
        writers[i].word = 1;
        start_thread(0x250f00 /* as pthread_create, without a TLS */, stacks[i] + sizeof stacks[i], write_much, &writers[i], &writers[i].word);
    }
    nap_ms(100);
    i64 cpu = cpu_ms();
    nap_ms(500);
    check(cpu_ms() - cpu < 50, "a blocked writer on each side sleeps");
    char b[1024];
    i64 got[2] = {0, 0};
    while (got[0] < MUCH || got[1] < MUCH)
        for (int i = 0; i < 2; i++) {
            i64 n = got[i] < MUCH ? sys(NR_read, i ? m : s, b, sizeof b) : 0;
            if (n < 0) break;
            got[i] += n;
        }
    for (int i = 0; i < 2; i++)
        while (__atomic_load_n(&writers[i].word, __ATOMIC_ACQUIRE)) sys(NR_futex, &writers[i].word, 0 /* WAIT */, 1, 0);
    check(writers[0].wrote == MUCH && writers[1].wrote == MUCH, "and both finish once they are read");
    sys(NR_ioctl, s, 0x5402, was);
}

int cmain(void) {
    int m = (int)sys(NR_openat, -100, "/dev/ptmx", O_RDWR | O_CLOEXEC, 0);
    check(m >= 0, "open /dev/ptmx");
    u32 n = 99;
    check(sys(NR_ioctl, m, 0x80045430 /* TIOCGPTN */, &n) == 0 && n < 4096, "TIOCGPTN");
    char path[32] = "/dev/pts/";
    utoa(n, path + 9);
    u64 st[16];
    check(sys(NR_newfstatat, -100, path, st, 0) == 0 && (st[2] & 0170000) == 020000, "the slave node exists");
    check(sys(NR_openat, -100, path, O_RDWR, 0) == -EIO, "the slave is locked until unlockpt");
    u32 zero = 0;
    check(sys(NR_ioctl, m, 0x40045431 /* TIOCSPTLCK */, &zero) == 0, "unlockpt");
    int s = (int)sys(NR_openat, -100, path, O_RDWR, 0);
    check(s >= 0, "open the slave");

    u32 tio[9];
    check(sys(NR_ioctl, s, 0x5401 /* TCGETS */, tio) == 0 && (tio[1] & 5) == 5 && (tio[3] & 2), "the slave's termios: OPOST|ONLCR, ICANON");
    check(sys(NR_ioctl, m, 0x5401, tio) == 0, "TCGETS on the master");

    char b[64];
    sys(NR_write, s, "out\n", 4);
    check(sys(NR_read, m, b, sizeof b) == 5 && seq(b, "out\r\n", 5), "slave output: \\n becomes \\r\\n");
    sys(NR_write, m, "in\n", 3);
    check(sys(NR_read, s, b, sizeof b) == 3 && seq(b, "in\n", 3), "master writes reach the slave");

    u32 ws[2] = { 24 | 80u << 16, 0 }, got[2] = { 0, 0 };
    check(sys(NR_ioctl, m, 0x5414 /* TIOCSWINSZ */, ws) == 0 && sys(NR_ioctl, s, 0x5413, got) == 0 && got[0] == ws[0], "window size");

    both_full(m, s);

    int p = (int)sys(NR_ioctl, m, 0x5441 /* TIOCGPTPEER */, O_RDWR | O_NONBLOCK);
    check(p >= 0 && sys(NR_read, p, b, 1) == -EAGAIN, "TIOCGPTPEER opens a (nonblocking) slave");
    check(sys(NR_ioctl, 0x7fff, 0x5401, tio) < 0 && sys(NR_ioctl, m, 0x40045431, 0) != -ENOTTY, "bad fds fail; pty ioctls are known");

    sys(NR_close, p);
    sys(NR_close, s);
    struct { int fd; short ev, rev; } pfd = { m, 1, 0 };
    u64 ts[2] = { 0, 0 };
    check(sys(NR_ppoll, &pfd, 1, ts, 0, 8) == 1 && (pfd.rev & 0x10), "POLLHUP once every slave is closed");
    check(sys(NR_read, m, b, sizeof b) == -EIO, "then a master read is EIO");
    sys(NR_close, m);
    check(sys(NR_newfstatat, -100, path, st, 0) < 0, "closing the master removes /dev/pts/<n>");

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
