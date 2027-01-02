// Freestanding test of zeroemu's advisory file locks: open file
// description (OFD) record locks, which netd's BPF map locking relies on,
// POSIX record locks (owned by the process), and flock.

typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

#define NR_fcntl 25
#define NR_flock 32
#define NR_openat 56
#define NR_close 57
#define NR_read 63
#define NR_write 64
#define NR_exit_group 94
#define NR_futex 98
#define NR_nanosleep 101
#define NR_clock_gettime 113
#define NR_getrusage 165
#define NR_gettid 178
#define NR_dup 23
#define NR_tkill 130
#define NR_rt_sigaction 134

#define EINTR 4
#define EBADF 9
#define EAGAIN 11
#define EINVAL 22
#define F_SETLK 6
#define F_OFD_GETLK 36
#define F_OFD_SETLK 37
#define F_RDLCK 0
#define F_WRLCK 1
#define F_UNLCK 2
#define LOCK_SH 1
#define LOCK_EX 2
#define LOCK_NB 4
#define LOCK_UN 8

#include "arch.h"
#define sys(...) sys6_(__VA_ARGS__, 0, 0, 0, 0, 0, 0)
#define sys6_(n, a, b, c, d, e, f, ...) sys6(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), (i64)(e), (i64)(f))

void *memset(void *d, int c, u64 n) { char *p = d; while (n--) *p++ = (char)c; return d; }
static u64 slen(const char *s) { u64 n = 0; while (s[n]) n++; return n; }
static void puts_(const char *s) { sys(NR_write, 1, s, slen(s)); }

static int failures;
static void check(int cond, const char *name) {
    puts_(cond ? "ok   " : "FAIL ");
    puts_(name);
    puts_("\n");
    if (!cond) failures++;
}

struct flock {
    short l_type, l_whence;
    i64 l_start, l_len;
    int l_pid;
};

static i64 lock(int fd, int cmd, short type, i64 start, i64 len, struct flock *out) {
    struct flock fl;
    memset(&fl, 0, sizeof fl);
    fl.l_type = type;
    fl.l_start = start;
    fl.l_len = len;
    i64 r = sys(NR_fcntl, fd, cmd, &fl);
    if (out) *out = fl;
    return r;
}

static i64 now_ms(void) {
    i64 ts[2] = {0, 0};
    sys(NR_clock_gettime, 1, ts);
    return ts[0] * 1000 + ts[1] / 1000000;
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

// Threads that wait in flock, each through its own description, and drop the lock as soon
// as they have it.
static struct waiter {
    int fd, op, tid, word, keep;
    i64 asked, result, got; // when it asked, what flock said, and when
} waiters[2];
static char stacks[2][65536] __attribute__((aligned(16)));

static void wait_for_lock(void *arg) {
    struct waiter *w = arg;
    w->asked = now_ms();
    __atomic_store_n(&w->tid, (int)sys(NR_gettid), __ATOMIC_RELEASE);
    w->result = sys(NR_flock, w->fd, w->op);
    w->got = now_ms();
    if (!w->keep) sys(NR_flock, w->fd, LOCK_UN);
}

// Whether a thread of this process sleeps, by its /proc stat: "tid (name) S ...".
static int asleep(int tid) {
    char path[64] = "/proc/self/task/", digits[12], stat[128];
    u64 n = slen(path);
    int d = 0;
    for (; tid; tid /= 10) digits[d++] = (char)('0' + tid % 10);
    while (d) path[n++] = digits[--d];
    for (const char *s = "/stat"; *s;) path[n++] = *s++;
    path[n] = 0;
    int fd = (int)sys(NR_openat, -100, path, 0, 0);
    i64 len = sys(NR_read, fd, stat, sizeof stat);
    sys(NR_close, fd);
    for (i64 i = 0; i + 2 < len; i++)
        if (stat[i] == ')') return stat[i + 2] == 'S';
    return 0;
}

// Returns once it waits.
static void start_waiter(int i, int op) {
    struct waiter *w = &waiters[i];
    w->fd = (int)sys(NR_openat, -100, "/tmp/flock", 0102 /* O_RDWR|O_CREAT */, 0600);
    w->op = op;
    w->tid = 0;
    w->word = 1;
    if (start_thread(0x250f00 /* as pthread_create, without a TLS */, stacks[i] + sizeof stacks[i], wait_for_lock, w, &w->word) < 0) {
        check(0, "a thread to wait for a lock");
        sys(NR_exit_group, 1);
    }
    while (!__atomic_load_n(&w->tid, __ATOMIC_ACQUIRE)) nap_ms(1);
    for (int n = 0; n < 1000 && !asleep(w->tid); n++) nap_ms(1);
    nap_ms(50); // zeroemu says so from the start of the call
}

// zeroemu's waiters look again by themselves 2 s after they went to sleep. One that has the
// lock this soon after it asked, and after it could have had it, was woken.
#define PROMPT_MS 1500

// Whether it was woken for a lock it could have from `since` on.
static int woken(int i, i64 since) {
    struct waiter *w = &waiters[i];
    while (__atomic_load_n(&w->word, __ATOMIC_ACQUIRE)) sys(NR_futex, &w->word, 0 /* WAIT */, 1, 0);
    sys(NR_close, w->fd);
    return w->result == 0 && w->got >= since && w->got - w->asked < PROMPT_MS;
}

static void flock_waiters(void) {
    int fd = (int)sys(NR_openat, -100, "/tmp/flock", 0102, 0600);
    // A busy host can hold up one try, but not all. It makes no thread use more CPU time,
    // so the two must sleep in every try: awake, they use hundreds of ms.
    int slept = 1, both = 0, shared = 0;
    for (int i = 0; i < 3 && !both; i++) {
        sys(NR_flock, fd, LOCK_EX);
        start_waiter(0, LOCK_EX);
        start_waiter(1, LOCK_EX);
        i64 cpu = cpu_ms();
        nap_ms(500);
        slept &= cpu_ms() - cpu < 50;
        i64 freed = now_ms();
        sys(NR_flock, fd, LOCK_UN);
        both = woken(0, freed) & woken(1, freed);
    }
    check(slept, "two threads waiting for one flock sleep");
    check(both, "and both get it once it is freed");
    for (int i = 0; i < 3 && !shared; i++) {
        sys(NR_flock, fd, LOCK_EX);
        start_waiter(0, LOCK_SH);
        i64 turned = now_ms();
        int kept = sys(NR_flock, fd, LOCK_SH) == 0;
        shared = woken(0, turned) && kept;
    }
    check(shared, "turning an exclusive flock into a shared one lets in a reader that waits");
    sys(NR_close, fd);
}

static void on_signal(int sig) { (void)sig; }

// A thread waits to turn into a lock what its description doesn't have. Another takes a
// lock meanwhile through a dup, so for the same description: a signal that ends the wait
// leaves it that.
static void flock_interrupted(void) {
    struct { void (*handler)(int); u64 flags; void *restorer; u64 mask; } act = {on_signal, 0 /* no SA_RESTART */, 0, 0};
    sys(NR_rt_sigaction, 10 /* SIGUSR1 */, &act, 0, 8);
    int other = (int)sys(NR_openat, -100, "/tmp/flock", 0102, 0600);
    sys(NR_flock, other, LOCK_SH);
    start_waiter(0, LOCK_EX);
    struct waiter *w = &waiters[0];
    int same = (int)sys(NR_dup, w->fd);
    int took = sys(NR_flock, same, LOCK_SH | LOCK_NB) == 0;
    w->keep = 1;
    sys(NR_tkill, w->tid, 10);
    while (__atomic_load_n(&w->word, __ATOMIC_ACQUIRE)) sys(NR_futex, &w->word, 0 /* WAIT */, 1, 0);
    check(took && w->result == -EINTR, "a signal ends a wait for a flock");
    check(sys(NR_flock, other, LOCK_EX | LOCK_NB) == -EAGAIN, "and leaves the lock taken meanwhile for the same description");
    w->keep = 0;
    sys(NR_close, same);
    sys(NR_close, w->fd);
    sys(NR_close, other);
}

static void flock_calls(void) {
    int fd = (int)sys(NR_openat, -100, "/tmp/flock", 0102, 0600);
    int path = (int)sys(NR_openat, -100, "/tmp/flock", 010000000 /* O_PATH */, 0);
    check(path >= 0 && sys(NR_flock, path, LOCK_EX | LOCK_NB) == -EBADF, "no flock on an O_PATH descriptor");
    check(sys(NR_flock, fd, 0x100000000 | LOCK_EX) == 0 && sys(NR_flock, fd, LOCK_UN) == 0, "flock's command has 32 bits");
    check(sys(NR_flock, fd, 32 /* LOCK_MAND */) == 0 && sys(NR_flock, -1, 0) == -EINVAL && sys(NR_flock, -1, LOCK_EX) == -EBADF,
          "LOCK_MAND does nothing, and a command that isn't one is told before a bad descriptor");
    sys(NR_close, path);
    sys(NR_close, fd);
}

int cmain(void) {
    // Two opens: two open file descriptions of one file.
    int a = (int)sys(NR_openat, -100, "/tmp/locks", 0102 /* O_RDWR|O_CREAT */, 0600);
    int b = (int)sys(NR_openat, -100, "/tmp/locks", 02 /* O_RDWR */, 0);
    check(a >= 0 && b >= 0, "open one file twice");

    // As libbpf_android locks a map: one byte at the map's id.
    check(lock(a, F_OFD_SETLK, F_WRLCK, 5, 1, 0) == 0, "OFD write lock");
    check(lock(b, F_OFD_SETLK, F_WRLCK, 5, 1, 0) == -EAGAIN, "a second description cannot take it");
    check(lock(b, F_OFD_SETLK, F_RDLCK, 5, 1, 0) == -EAGAIN, "nor share it");
    check(lock(b, F_OFD_SETLK, F_WRLCK, 6, 1, 0) == 0, "the next byte is free");
    struct flock got;
    check(lock(b, F_OFD_GETLK, F_RDLCK, 0, 0, &got) == 0 && got.l_type == F_WRLCK && got.l_start == 5 && got.l_len == 1 && got.l_pid == -1,
          "OFD GETLK reports the holder");
    check(lock(a, F_OFD_SETLK, F_WRLCK, 6, 1, 0) == -EAGAIN, "OFD locks conflict within one process");
    sys(NR_close, a);
    check(lock(b, F_OFD_SETLK, F_WRLCK, 5, 1, 0) == 0, "closing the description releases its lock");
    check(lock(b, F_OFD_SETLK, F_UNLCK, 0, 0, 0) == 0 && lock(b, F_OFD_GETLK, F_WRLCK, 0, 0, &got) == 0 && got.l_type == F_UNLCK,
          "unlock everything; GETLK then says F_UNLCK");

    // POSIX locks belong to the process: its own opens never conflict.
    a = (int)sys(NR_openat, -100, "/tmp/locks", 02, 0);
    check(lock(a, F_SETLK, F_WRLCK, 0, 10, 0) == 0 && lock(b, F_SETLK, F_WRLCK, 0, 10, 0) == 0, "POSIX locks: one owner per process");

    // flock: whole file, per description.
    check(sys(NR_flock, a, LOCK_EX) == 0, "flock exclusive");
    check(sys(NR_flock, b, LOCK_SH | LOCK_NB) == -EAGAIN, "flock shared blocked by it");
    check(sys(NR_flock, a, LOCK_UN) == 0 && sys(NR_flock, b, LOCK_SH | LOCK_NB) == 0 && sys(NR_flock, a, LOCK_SH | LOCK_NB) == 0,
          "after unlock, two shared locks");
    check(sys(NR_flock, a, LOCK_EX | LOCK_NB) == -EAGAIN, "exclusive waits for the other shared lock");
    flock_waiters();
    flock_interrupted();
    flock_calls();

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
