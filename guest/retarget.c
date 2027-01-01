// Freestanding test of a signal sent to a process whose chosen thread can't take it after
// all: it blocks the signal or exits just as the signal comes. Another thread lets the
// signal in, and must run its handler at once (Linux's retarget_shared_pending,
// kernel/signal.c).
//
// Each round starts two threads: first the one zeroemu chooses, which is the first that
// lets the signal in, then the heir. The heir waits in a futex, where it looks at its
// signals only when woken. From round to round the signal comes at another moment.

typedef unsigned long u64;
typedef long i64;

#define NR_pipe2 59
#define NR_read 63
#define NR_write 64
#define NR_ppoll 73
#define NR_exit_group 94
#define NR_futex 98
#define NR_clock_gettime 113
#define NR_kill 129
#define NR_rt_sigaction 134
#define NR_rt_sigprocmask 135
#define NR_rt_sigtimedwait 137
#define NR_getpid 172
#define NR_clone 220
#define NR_mmap 222
#define NR_wait4 260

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
static void spin(int n) { for (volatile int i = 0; i < n; i++) {} }

static void set(int *word) {
    __atomic_store_n(word, 1, __ATOMIC_RELEASE);
    sys(NR_futex, word, 1 /* WAKE */, 1000);
}
// Until `word` isn't `was`, or `ms` have passed if that isn't 0.
static void wait_while(int *word, int was, i64 ms) {
    i64 end = now_ms() + ms;
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) == was) {
        i64 left = end - now_ms();
        if (ms && left <= 0) return;
        i64 ts[2] = {left / 1000, left % 1000 * 1000000};
        sys(NR_futex, word, 0 /* WAIT */, was, ms ? ts : 0);
    }
}

enum how { BLOCKS, HANDLER_BLOCKS, PPOLL_BLOCKS, EXITS, HOWS };
static const char *const names[HOWS] = {
    "a signal goes to another thread if the one chosen blocks it",
    "... or runs a handler that blocks it",
    "... or blocked it again at the end of a ppoll that let it in",
    "... or exits",
};

static enum how how;
static int go, done, noticed, chosen_up, heir_up, delay, pipe_[2];

static void on_signal(int sig) {
    // This one blocks SIGUSR2, the signal under test, for as long as it runs.
    if (how == HANDLER_BLOCKS && sig == SIGUSR1) {
        wait_while(&done, 0, 0);
        return;
    }
    set(&noticed);
}

static void chosen(void *arg) {
    (void)arg;
    u64 none = 0;
    struct { int fd; short events, revents; } p = {pipe_[0], 1 /* POLLIN */, 0};
    if (how != PPOLL_BLOCKS) set_mask(0);
    set(&chosen_up);
    if (how == PPOLL_BLOCKS) {
        sys(NR_ppoll, &p, 1, 0, &none, 8);
    } else {
        while (!__atomic_load_n(&go, __ATOMIC_ACQUIRE)) {}
        spin(delay);
        if (how == EXITS) return;
        if (how == BLOCKS) set_mask(bit(SIGUSR1));
    }
    wait_while(&done, 0, 0);
}

static void heir(void *arg) {
    (void)arg;
    set_mask(0);
    set(&heir_up);
    wait_while(&done, 0, 0);
}

static char stacks[2][65536] __attribute__((aligned(16)));
static int words[2];
#define THREAD (0x100 | 0x200 | 0x400 | 0x800 | 0x10000 | 0x40000 | 0x200000)
static void start(int i, void (*fn)(void *)) {
    words[i] = 1;
    if (start_thread(THREAD, stacks[i] + sizeof stacks[i], fn, 0, &words[i]) > 0) return;
    // The other may be running, on a stack the next round would use.
    check(0, "a thread to send signals to");
    sys(NR_exit_group, 1);
}

// Counted from when the signal is sent: not noticed by then, nobody passed it on. The heir
// looks again by itself only long after, and a busy host seldom keeps a thread waiting for
// as long.
#define LATE_MS 5000
#define ROUNDS 3000

// Whether every signal was noticed in time: it stops at the first that wasn't.
static int prompt(enum how h, int pid) {
    how = h;
    for (int i = 0; i < ROUNDS; i++) {
        go = done = noticed = chosen_up = heir_up = 0;
        // Every delay up to the last once, in an order that covers them evenly all along.
        delay = (int)((i64)i * 1237 % ROUNDS) * 4;
        start(0, chosen);
        wait_while(&chosen_up, 0, 0);
        start(1, heir);
        wait_while(&heir_up, 0, 0);
        __atomic_store_n(&go, 1, __ATOMIC_RELEASE);
        if (h == HANDLER_BLOCKS) {
            sys(NR_kill, pid, SIGUSR1);
            spin(delay);
            sys(NR_kill, pid, SIGUSR2);
        } else {
            if (h == PPOLL_BLOCKS) {
                sys(NR_write, pipe_[1], "x", 1);
                spin(delay);
            }
            sys(NR_kill, pid, SIGUSR1);
        }
        wait_while(&noticed, 0, LATE_MS);
        int in_time = __atomic_load_n(&noticed, __ATOMIC_ACQUIRE);
        set(&done);
        for (int t = 0; t < 2; t++) wait_while(&words[t], 1, 0);
        char c;
        if (h == PPOLL_BLOCKS) sys(NR_read, pipe_[0], &c, 1);
        if (!in_time) {
            // Nobody took it: not left for the next kind's threads.
            u64 both = bit(SIGUSR1) | bit(SIGUSR2);
            i64 no_time[2] = {0, 0};
            while (sys(NR_rt_sigtimedwait, &both, 0, no_time, 8) > 0) {}
            puts_("     missed in round ");
            putn(i);
            puts_("\n");
            return 0;
        }
    }
    return 1;
}

// A handler for one signal only (SA_RESETHAND), in a process of two threads that is sent
// two: the second may end the process, but never runs the handler again, though a second
// thread takes it as the first is on its way into the handler.
static int *runs; // how often it ran, in memory shared with the process
static void once(int sig) {
    (void)sig;
    __atomic_fetch_add(runs, 1, __ATOMIC_SEQ_CST);
}
static void idle(void *arg) {
    (void)arg;
    set_mask(0);
    __atomic_store_n(runs + 1, 1, __ATOMIC_RELEASE);
    for (;;) {}
}

#define PROCESSES 1500
static int one_shot(void) {
    runs = (int *)sys(NR_mmap, 0, 4096, 3, 0x21 /* MAP_SHARED|MAP_ANONYMOUS */, -1, 0);
    for (int i = 0; i < PROCESSES; i++) {
        runs[0] = runs[1] = 0;
        i64 pid = sys(NR_clone, 17 /* SIGCHLD */, 0, 0, 0, 0);
        if (pid < 0) return 0;
        if (pid == 0) {
            struct { void (*handler)(int); u64 flags; void *restorer; u64 mask; } act = {once, 0x80000000 /* SA_RESETHAND */, 0, 0};
            sys(NR_rt_sigaction, SIGUSR1, &act, 0, 8);
            set_mask(0);
            start(0, idle);
            for (;;) {}
        }
        while (!__atomic_load_n(runs + 1, __ATOMIC_ACQUIRE)) {}
        sys(NR_kill, pid, SIGUSR1);
        spin(i * 7 % 3000);
        sys(NR_kill, pid, SIGUSR1);
        // The second can end the process before the handler for the first has run.
        int gone = 0;
        while (!gone && !__atomic_load_n(runs, __ATOMIC_ACQUIRE)) gone = sys(NR_wait4, pid, 0, 1 /* WNOHANG */, 0) == pid;
        spin(20000);
        if (!gone) {
            sys(NR_kill, pid, 9 /* SIGKILL */);
            sys(NR_wait4, pid, 0, 0, 0);
        }
        if (*runs > 1) {
            puts_("     ran again in round ");
            putn(i);
            puts_("\n");
            return 0;
        }
    }
    return 1;
}

int cstart(void) {
    struct { void (*handler)(int); u64 flags; void *restorer; u64 mask; } act = {on_signal, 0, 0, bit(SIGUSR2)};
    sys(NR_rt_sigaction, SIGUSR1, &act, 0, 8);
    sys(NR_rt_sigaction, SIGUSR2, &act, 0, 8);
    // This thread takes neither, and nor do the others until they say so.
    set_mask(bit(SIGUSR1) | bit(SIGUSR2));
    int pid = (int)sys(NR_getpid);
    sys(NR_pipe2, pipe_, 0);
    for (int h = 0; h < HOWS; h++) check(prompt(h, pid), names[h]);
    check(one_shot(), "a handler for one signal only doesn't run for a second");
    if (!failures) puts_("all checks passed\n");
    sys(NR_exit_group, failures);
    return 0;
}
