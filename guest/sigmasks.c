// Freestanding test of the signal masks that a call sets for its own length, and of a
// signalfd polled just as its signal is blocked:
//   - pselect6 puts the old mask back when it fails (do_pselect, fs/select.c);
//   - a handler that ends a sigsuspend or a ppoll runs with that call's mask, and the old
//     one comes back when it returns (signal_delivered, kernel/signal.c);
//   - a signal to a process is noticed by a poll of a signalfd, though the signal was
//     blocked only as it was sent (signalfd_notify, __send_signal_locked).

typedef unsigned long u64;
typedef long i64;

#define NR_write 64
#define NR_pselect6 72
#define NR_ppoll 73
#define NR_signalfd4 74
#define NR_exit_group 94
#define NR_futex 98
#define NR_clock_gettime 113
#define NR_kill 129
#define NR_tkill 130
#define NR_rt_sigsuspend 133
#define NR_rt_sigaction 134
#define NR_rt_sigprocmask 135
#define NR_getpid 172
#define NR_clone 220
#define NR_mmap 222
#define NR_wait4 260

#define EINTR 4
#define EBADF 9
#define EFAULT 14
#define SIGUSR1 10
#define SIGUSR2 12

#include "arch.h"
#define sys(...) sys6_(__VA_ARGS__, 0, 0, 0, 0, 0, 0, 0)
#define sys6_(n, a, b, c, d, e, f, ...) sys6(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), (i64)(e), (i64)(f))

void *memset(void *d, int c, u64 n) { char *p = d; while (n--) *p++ = (char)c; return d; }
static u64 slen(const char *s) { u64 n = 0; while (s[n]) n++; return n; }
static void puts_(const char *s) { sys(NR_write, 1, s, slen(s)); }
static void putn(i64 v) {
    char b[24], *p = b + sizeof b;
    *--p = 0;
    do *--p = '0' + v % 10; while (v /= 10);
    puts_(p);
}

static int failures;
static void check(int cond, const char *name) {
    puts_(cond ? "ok   " : "FAIL ");
    puts_(name);
    puts_("\n");
    if (!cond) failures++;
}

static i64 now_ms(void) {
    i64 ts[2] = {0, 0};
    sys(NR_clock_gettime, 1, ts);
    return ts[0] * 1000 + ts[1] / 1000000;
}

static u64 bit(int sig) { return 1ul << (sig - 1); }
static void set_mask(u64 mask) { sys(NR_rt_sigprocmask, 2 /* SIG_SETMASK */, &mask, 0, 8); }
static u64 get_mask(void) {
    u64 m = 0;
    sys(NR_rt_sigprocmask, 0, 0, &m, 8);
    return m;
}
static void spin(int n) { for (volatile int i = 0; i < n; i++) {} }
static void handle(int sig, void (*fn)(int)) {
    struct { void (*handler)(int); u64 flags; void *restorer; u64 mask; } act = {fn, 0, 0, 0};
    sys(NR_rt_sigaction, sig, &act, 0, 8);
}

static void pselect_failures(void) {
    u64 none[2] = {0, 0}, block = bit(SIGUSR1);
    struct { u64 *set; u64 size; } arg = {&block, 8};
    set_mask(0);
    u64 set = 1ul << 50; // not open
    check(sys(NR_pselect6, 51, &set, 0, 0, none, &arg) == -EBADF && get_mask() == 0, "pselect6 on a closed descriptor puts the mask back");
    set_mask(0);
    // Read at the start, and no longer there to be written at the end.
    u64 *gone = (u64 *)sys(NR_mmap, 0, 4096, 1 /* PROT_READ */, 0x22 /* MAP_PRIVATE|MAP_ANONYMOUS */, -1, 0);
    check(sys(NR_pselect6, 1, gone, 0, 0, none, &arg) == -EFAULT && get_mask() == 0, "and when its sets can't be written");
    set_mask(0);
}

static int me, inside, nested, second;
static u64 during;
static void on_usr1(int sig) {
    (void)sig;
    inside = 1;
    during = get_mask();
    sys(NR_tkill, me, SIGUSR2);
    inside = 0;
}
static void on_usr2(int sig) {
    (void)sig;
    nested |= inside;
    second++;
}

// SIGUSR1 ends the wait, which blocks only SIGUSR2; its handler sends SIGUSR2.
static void handler_masks(void) {
    me = (int)sys(NR_getpid);
    handle(SIGUSR1, on_usr1);
    handle(SIGUSR2, on_usr2);
    u64 wait = bit(SIGUSR2);
    for (int how = 0; how < 2; how++) {
        nested = second = 0;
        during = 0;
        set_mask(bit(SIGUSR1));
        sys(NR_tkill, me, SIGUSR1);
        i64 r = how ? sys(NR_ppoll, 0, 0, 0, &wait, 8) : sys(NR_rt_sigsuspend, &wait, 8);
        int ok = r == -EINTR && !nested && second == 1 && during == (bit(SIGUSR1) | bit(SIGUSR2)) && get_mask() == bit(SIGUSR1);
        check(ok, how ? "and of a ppoll" : "the handler that ends a sigsuspend runs with the sigsuspend's mask");
    }
    set_mask(0);
}

// One process sends, another with one thread blocks the signal at about that moment and
// polls: it has the signal in its handler or from the signalfd, at once.
#define ROUNDS 20000
#define LATE_MS 3000
static struct { int round, ready, handled, delay; } *shared;
static void on_early(int sig) {
    (void)sig;
    __atomic_store_n(&shared->handled, 1, __ATOMIC_SEQ_CST);
}

static void poller(void) {
    handle(SIGUSR1, on_early);
    u64 set = bit(SIGUSR1);
    int fd = (int)sys(NR_signalfd4, -1, &set, 8, 04000 /* SFD_NONBLOCK */);
    for (int i = 1; i <= ROUNDS; i++) {
        set_mask(0);
        shared->handled = 0;
        __atomic_store_n(&shared->ready, i, __ATOMIC_SEQ_CST);
        while (__atomic_load_n(&shared->round, __ATOMIC_SEQ_CST) != i) {}
        spin(shared->delay);
        set_mask(set);
        if (__atomic_load_n(&shared->handled, __ATOMIC_SEQ_CST)) continue;
        struct { int fd; short events, revents; } p = {fd, 1 /* POLLIN */, 0};
        i64 ts[2] = {LATE_MS / 1000, 0}, since = now_ms();
        sys(NR_ppoll, &p, 1, ts, 0, 8);
        char info[128];
        // A wait that only the timeout ended finds it there too: the time tells.
        if (now_ms() - since >= LATE_MS || sys(63 /* read */, fd, info, sizeof info) != sizeof info) {
            puts_("     missed in round ");
            putn(i);
            puts_("\n");
            sys(NR_exit_group, 1);
        }
    }
    sys(NR_exit_group, 0);
}

static void signalfd_race(void) {
    shared = (void *)sys(NR_mmap, 0, 4096, 3, 0x21 /* MAP_SHARED|MAP_ANONYMOUS */, -1, 0);
    i64 pid = sys(NR_clone, 17 /* SIGCHLD */, 0, 0, 0, 0);
    if (pid == 0) poller();
    int st = -1, gone = 0;
    for (int i = 1; i <= ROUNDS && !gone; i++) {
        while (!gone && __atomic_load_n(&shared->ready, __ATOMIC_SEQ_CST) != i) gone = sys(NR_wait4, pid, &st, 1 /* WNOHANG */, 0) == pid;
        if (gone) break;
        // Either may be the later one.
        int d = i * 37 % 2000;
        shared->delay = d;
        __atomic_store_n(&shared->round, i, __ATOMIC_SEQ_CST);
        spin(1000);
        sys(NR_kill, pid, SIGUSR1);
    }
    if (!gone) sys(NR_wait4, pid, &st, 0, 0);
    check(st == 0, "a poll of a signalfd notices a signal blocked just as it was sent");
}

int cstart(void) {
    pselect_failures();
    handler_masks();
    signalfd_race();
    if (!failures) puts_("all checks passed\n");
    sys(NR_exit_group, failures);
    return 0;
}
