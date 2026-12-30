// Freestanding test of things zeroemu once got wrong where ordinary programs
// could tell: each check is what Linux does.
typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

#define NR_eventfd2 19
#define NR_ioctl 29
#define NR_symlinkat 36
#define NR_ftruncate 46
#define NR_openat 56
#define NR_close 57
#define NR_pipe2 59
#define NR_getdents64 61
#define NR_read 63
#define NR_write 64
#define NR_pread64 67
#define NR_newfstatat 79
#define NR_fstat 80
#define NR_utimensat 88
#define NR_exit 93
#define NR_exit_group 94
#define NR_futex 98
#define NR_nanosleep 101
#define NR_setitimer 103
#define NR_kill 129
#define NR_tkill 130
#define NR_rt_sigaction 134
#define NR_rt_sigprocmask 135
#define NR_setresuid 147
#define NR_setresgid 149
#define NR_getpid 172
#define NR_gettid 178
#define NR_munmap 215
#define NR_madvise 233
#define NR_mremap 216
#define NR_clone 220
#define NR_mmap 222
#define NR_mprotect 226
#define NR_mincore 232
#define NR_madvise 233
#define NR_wait4 260
#define NR_socketpair 199
#define NR_fcntl 25
#define NR_pwrite64 68
#define NR_memfd_create 279
#define NR_splice 76
#define NR_dup3 24
#define NR_mknodat 33
#define NR_unlinkat 35
#define NR_lseek 62
#define NR_ppoll 73
#define NR_clock_gettime 113
#define NR_epoll_create1 20
#define NR_epoll_ctl 21
#define NR_epoll_pwait 22
#define NR_shutdown 210
#define NR_sendfile 71
#define NR_copy_file_range 285
#define NR_socket 198
#define NR_bind 200
#define NR_listen 201
#define NR_connect 203
#define NR_sendto 206
#define NR_recvfrom 207
#define NR_setsockopt 208
#define NR_accept4 242
#define NR_prlimit64 261

#define BINDER_WRITE_READ 0xc0306201
#define BINDER_SET_CONTEXT_MGR 0x40046207
#define BC_TRANSACTION_SG 0x40486311
#define BC_ENTER_LOOPER 0x630c
#define BR_FAILED_REPLY 0x7211
#define BR_REPLY 0x80407203
#define TYPE_PTR 0x70742a85

#include "arch.h"
#define sys(...) sys6_(__VA_ARGS__, 0, 0, 0, 0, 0, 0)
#define sys6_(n, a, b, c, d, e, f, ...) sys6(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), (i64)(e), (i64)(f))

void *memset(void *d, int c, u64 n) { char *p = d; while (n--) *p++ = (char)c; return d; }
static u64 slen(const char *s) { u64 n = 0; while (s[n]) n++; return n; }
static void puts_(const char *s) { sys(NR_write, 1, s, slen(s)); }
// The page size programs see (AT_PAGESZ): 4 KiB, or 16 KiB when zeroemu
// emulates bigger pages. Found on the initial stack, past argv and envp.
static u64 PAGE;
static void find_page_size(u64 *sp) {
    u64 *p = sp + sp[0] + 2; // past argc, argv and its null
    while (*p) p++;          // past envp
    for (p++; p[0]; p += 2)
        if (p[0] == 6 /* AT_PAGESZ */) PAGE = p[1];
}

static int failures;
static void check(int cond, const char *name) {
    puts_(cond ? "ok   " : "FAIL ");
    puts_(name);
    puts_("\n");
    if (!cond) failures++;
}
static int seq(const char *a, const char *b, u64 n) { while (n--) if (*a++ != *b++) return 0; return 1; }
static int streq(const char *a, const char *b) { while (*a && *a == *b) a++, b++; return *a == *b; }
static void nap_ms(i64 ms) { i64 ts[2] = {ms / 1000, (ms % 1000) * 1000000}; sys(NR_nanosleep, ts, 0); }

#define CLONE_THREAD_FLAGS (0x100 | 0x200 | 0x400 | 0x800 | 0x10000 | 0x40000 | 0x200000)
static i64 spawn(void *stack_top, void (*fn)(void *), void *arg, int *ctid) {
    return start_thread(CLONE_THREAD_FLAGS, stack_top, fn, arg, ctid);
}

static i64 fork_(void) { return sys(NR_clone, 17 /* SIGCHLD */, 0, 0, 0, 0); }
// Wait up to `ms` for child; returns wait status, or -1 if it had to be killed.
static i64 reap(i64 pid, i64 ms) {
    int st = 0;
    for (i64 t = 0; t < ms; t += 20) {
        if (sys(NR_wait4, pid, &st, 1 /* WNOHANG */, 0) == pid) return st;
        nap_ms(20);
    }
    sys(NR_kill, pid, 9);
    sys(NR_wait4, pid, &st, 0, 0);
    return -1;
}

static volatile int handled;
static void handler(int s) { (void)s; handled++; }

// Spins in user code, with no syscall, until a signal's handler says to stop.
static volatile int spin_tid, spin_stop, spin_done;
static void spin_handler(int s) { (void)s; spin_stop = 1; }
static void spin_on(void *arg) {
    (void)arg;
    spin_tid = (int)sys(NR_gettid);
    while (!spin_stop) {}
    spin_done = 1;
}

// Round after round, lets in with sigprocmask a SIGUSR1 that the main thread sends to
// the whole process at about the same time, while no other thread lets it in. Then
// it spins in user code until the handler has run: Linux delivers it on the way back
// from sigprocmask, or wakes this thread for it (complete_signal, kernel/signal.c).
// A round where it is still waiting after that long counts as missed.
#define RACE_ROUNDS 2000
static volatile int race_round, race_done, race_seen, race_missed;
static void race_handler(int s) { (void)s; race_seen++; }
static void race_on(void *arg) {
    (void)arg;
    u64 usr1 = 1UL << 9;
    for (int i = 1; i <= RACE_ROUNDS; i++) {
        while (race_round != i) {
            if (race_round < 0) return;
        }
        // A different moment each round, against the main thread's kill.
        for (int n = (i * 37) % 2000; n > 0; n--) __asm__ volatile("" ::: "memory");
        sys(NR_rt_sigprocmask, 1 /* SIG_UNBLOCK */, &usr1, 0, 8);
        for (long n = 0; race_seen != i && n < 50000000; n++) {}
        if (race_seen != i) {
            race_missed++;
            sys(NR_getpid); // takes it on the way back
        }
        sys(NR_rt_sigprocmask, 0 /* SIG_BLOCK */, &usr1, 0, 8);
        race_done = i;
    }
}

// Reads a page in user code, with no syscall, until it is told the page was dropped.
// Then whether it reads the zeros MADV_DONTNEED left (1) or the old value (2).
static volatile int *watched;
static volatile int watch_started, watch_dropped, watch_result;
static void watch(void *arg) {
    (void)arg;
    watch_started = 1;
    for (;;) {
        int dropped = watch_dropped;
        __atomic_thread_fence(__ATOMIC_SEQ_CST);
        int v = *watched;
        if (dropped) {
            watch_result = v == 0 ? 1 : 2;
            return;
        }
    }
}

// The condition flags after a syscall (gettid) or a page fault (a write to `p`), set
// to `in` just before.
#ifdef __aarch64__
static u64 flags_through_syscall(u64 in) {
    u64 out;
    __asm__ volatile("msr nzcv, %1\n" "mov x8, #178\n" "svc #0\n" "mrs %0, nzcv\n" : "=&r"(out) : "r"(in) : "x0", "x8", "memory", "cc");
    return out;
}
static u64 flags_through_fault(u64 in, volatile char *p) {
    u64 out;
    __asm__ volatile("msr nzcv, %1\n" "strb wzr, [%2]\n" "mrs %0, nzcv\n" : "=&r"(out) : "r"(in), "r"(p) : "memory", "cc");
    return out;
}
#else
// `f` has arm64's N, Z, C and V in bits 31 to 28: here SF, ZF, CF and OF.
static u64 to_rflags(u64 f) { return 0x202 | (f >> 31 & 1) << 7 | (f >> 30 & 1) << 6 | (f >> 29 & 1) | (f >> 28 & 1) << 11; }
static u64 from_rflags(u64 r) { return (r >> 7 & 1) << 31 | (r >> 6 & 1) << 30 | (r & 1) << 29 | (r >> 11 & 1) << 28; }
// Past the red zone, which the compiler may be using.
#define WITH_FLAGS(what) "lea -128(%%rsp), %%rsp\n push %1\n popfq\n" what "pushfq\n pop %0\n lea 128(%%rsp), %%rsp\n"
static u64 flags_through_syscall(u64 in) {
    u64 out;
    __asm__ volatile(WITH_FLAGS("mov $186, %%eax\n syscall\n") : "=&r"(out) : "r"(to_rflags(in)) : "rax", "rcx", "r11", "memory", "cc");
    return from_rflags(out);
}
static u64 flags_through_fault(u64 in, volatile char *p) {
    u64 out;
    __asm__ volatile(WITH_FLAGS("movb $0, (%2)\n") : "=&r"(out) : "r"(to_rflags(in)), "r"(p) : "memory", "cc");
    return from_rflags(out);
}
#endif

static int fa, fb;
static volatile i64 w1_ret = 99, w2_ret = 99;
static void waiter1(void *arg) { (void)arg; i64 ts[2] = {2, 0}; w1_ret = sys(NR_futex, &fa, 0 /* WAIT */, 0, ts); }
static void waiter2(void *arg) { (void)arg; i64 ts[2] = {3, 0}; w2_ret = sys(NR_futex, &fb, 0 /* WAIT */, 0, ts); }
static int fc;
static volatile i64 w3_ret = 99;
static void waiter3(void *arg) { (void)arg; w3_ret = sys(NR_futex, &fc, 9 /* WAIT_BITSET */, 0, 0, 0, 1); }
// Waits for a value the word never holds, over and over: each FUTEX_WAIT is EAGAIN.
static volatile int rq_word = 1, rq_dst, rq_stop;
static void rq_noise(void *arg) { (void)arg; while (!rq_stop) sys(NR_futex, &rq_word, 128 /* WAIT_PRIVATE */, 0); }
static volatile int wz, pi_word;
static volatile i64 wz_ret = 99, pi_ret = 99;
static void wz_waiter(void *arg) { (void)arg; i64 ts[2] = {2, 0}; wz_ret = sys(NR_futex, &wz, 128 /* WAIT_PRIVATE */, 0, ts); }
static void pi_waiter(void *arg) {
    (void)arg;
    pi_ret = sys(NR_futex, &pi_word, 6 | 128 /* LOCK_PI_PRIVATE */, 0, 0);
    if (pi_ret == 0) sys(NR_futex, &pi_word, 7 | 128 /* UNLOCK_PI_PRIVATE */);
}
static char stacks[6][16384] __attribute__((aligned(16)));
static int ctid[6];
// Waits up to a second for the threads spawned with these ctids, set nonzero first, to
// exit: CLONE_CHILD_CLEARTID zeroes each.
static int gone_in(int from, int to, int limit_ms) {
    for (int ms = 0; ms < limit_ms; ms += 5) {
        int left = 0;
        for (int n = from; n < to; n++) left |= ctid[n];
        if (!left) return 1;
        nap_ms(5);
    }
    return 0;
}
static int gone(int from, int to) { return gone_in(from, to, 1000); }
// Waits up to 2 s for a thread to wait on the futex `w` (`priv`: FUTEX_PRIVATE_FLAG or 0,
// as the waiter's call). A FUTEX_REQUEUE onto the same word moves a waiter to the back of
// its own queue, and its count says whether one was there.
static int queued(volatile int *w, int priv) {
    for (int ms = 0; ms < 2000; ms++) {
        if (sys(NR_futex, w, 3 | priv /* REQUEUE */, 0, 1, w) == 1) return 1;
        nap_ms(1);
    }
    return 0;
}

// MADV_DONTNEED of `pages` pages, one of which another thread is reading in user code:
// once madvise returns, that thread no longer reads the old page. Linux's
// flush_tlb_page and flush_tlb_range (arch/arm64/include/asm/tlbflush.h) reach every
// CPU and wait for them.
static void dropped_everywhere(u64 pages, int n, const char *name) {
    char *m = (char *)sys(NR_mmap, 0, 4 * PAGE, 3, 0x22, -1, 0);
    watched = (volatile int *)(m + PAGE);
    *watched = 1;
    watch_started = watch_dropped = watch_result = 0;
    spawn(stacks[n] + 16384, watch, 0, &ctid[n]);
    for (int i = 0; i < 200 && !watch_started; i++) nap_ms(5);
    nap_ms(20); // reading it through its TLB by now
    sys(NR_madvise, (u64)watched, pages * PAGE, 4 /* MADV_DONTNEED */);
    watch_dropped = 1;
    for (int i = 0; i < 200 && !watch_result; i++) nap_ms(5);
    check(watch_result == 1, name);
}

struct bwr { u64 wsize, wcons, wbuf, rsize, rcons, rbuf; };
// binder_buffer_object: a scatter-gather buffer, and where in its parent its address goes.
struct ptr_obj { u32 type, flags; u64 buffer, length, parent, parent_offset; };
static volatile u64 canary[2] = {0x1122334455667788, 0x1122334455667788};

static i64 bw(int fd, void *w, u64 wn, void *r, u64 rn, u64 *got) {
    struct bwr b = { wn, 0, (u64)w, rn, 0, (u64)r };
    i64 ret = sys(NR_ioctl, fd, BINDER_WRITE_READ, &b);
    if (got) *got = b.rcons;
    return ret;
}

// The d_type getdents64 gave `name`, or -1.
static int dtype_of(char *buf, i64 n, const char *name) {
    for (i64 off = 0; off < n; off += *(unsigned short *)(buf + off + 16)) {
        if (streq(buf + off + 19, name)) return *(unsigned char *)(buf + off + 18);
    }
    return -1;
}

// `pre`, `v` in decimal and `post`, in `out`.
static char *num_path(char *out, const char *pre, i64 v, const char *post) {
    char digits[20], *p = out;
    int nd = 0;
    while (*pre) *p++ = *pre++;
    do digits[nd++] = (char)('0' + v % 10); while ((v /= 10) > 0);
    while (nd) *p++ = digits[--nd];
    while (*post) *p++ = *post++;
    *p = 0;
    return out;
}

// A number in a /proc file: after `tag` if there is one, or else the `nth` field
// (from 0) of its first line.
static char pbuf[4096] __attribute__((aligned(4096)));
static i64 proc_num(const char *path, const char *tag, int nth) {
    i64 fd = sys(NR_openat, -100, path, 0, 0);
    i64 n = fd < 0 ? -1 : sys(NR_read, fd, pbuf, sizeof pbuf - 1);
    sys(NR_close, fd);
    if (n <= 0) return -1;
    pbuf[n] = 0;
    char *p = pbuf;
    if (tag) {
        for (u64 len = slen(tag); *p && !(*p == *tag && seq(p, tag, len)); p++) {}
        if (!*p) return -1;
        p += slen(tag);
    } else {
        for (; nth > 0 && *p; p++) if (*p == ' ') nth--;
    }
    while (*p == ' ' || *p == '\t') p++;
    i64 v = 0;
    for (; *p >= '0' && *p <= '9'; p++) v = v * 10 + (*p - '0');
    return v;
}
static i64 resident(void) { return proc_num("/proc/self/statm", 0, 1); }

// Whether `want` is among the commands the driver returns next.
static u32 rbuf[256];
static int saw(int fd, u32 want) {
    for (int tries = 0; tries < 20; tries++) {
        u64 got = 0;
        if (bw(fd, 0, 0, rbuf, sizeof rbuf, &got) < 0) return 0;
        char *p = (char *)rbuf, *end = p + got;
        while (p < end) {
            u32 cmd = *(u32 *)p;
            if (cmd == want) return 1;
            if (cmd == BR_REPLY || cmd == BR_FAILED_REPLY) return 0;
            p += 4 + ((cmd >> 16) & 0x3fff);
        }
    }
    return 0;
}

// splice from a socket into a pipe moves no more than the pipe has room for
// (fs/splice.c), so one thread can pass a stream through a pipe: Android's
// FileUtils.copyInternalSpliceSocket copies streamed installs (adb install) so,
// asking for 512 KiB at a time. Taking more off the socket than fits in the pipe
// left that thread waiting on itself to empty the pipe. Kept out of cmain, whose
// stack pages the RSS checks count.
__attribute__((noinline)) static void splice_socket_to_pipe(void) {
    const i64 total = 1 << 20;
    i64 pid = fork_();
    if (pid == 0) {
        char *buf = (char *)sys(NR_mmap, 0, total, 3, 0x22, -1, 0);
        int s2[2], sp[2];
        sys(NR_socketpair, 1, 1 /* SOCK_STREAM */, 0, s2);
        sys(NR_pipe2, sp, 0);
        // A small pipe, so the socket holds more than it whatever the page size.
        sys(NR_fcntl, sp[1], 1031 /* F_SETPIPE_SZ */, 16384);
        i64 cap = sys(NR_fcntl, sp[1], 1032 /* F_GETPIPE_SZ */);
        // Each 8 bytes say where they are, so a chunk moved, lost or repeated
        // anywhere in the MiB shows.
        for (i64 i = 0; i < total / 8; i++) ((u64 *)buf)[i] = (u64)i * 0x9e3779b97f4a7c15UL;
        i64 w = fork_();
        if (w == 0) {
            for (i64 done = 0; done < total;) {
                i64 n = sys(NR_write, s2[0], buf + done, total - done);
                if (n <= 0) sys(NR_exit_group, 4);
                done += n;
            }
            sys(NR_exit_group, 0);
        }
        sys(NR_close, s2[0]);
        int m = (int)sys(NR_memfd_create, "spliced", 0);
        i64 left = total, in_pipe = 0, most = 0;
        nap_ms(50); // the writer gets ahead, as adbd does
        while (left > 0 || in_pipe > 0) {
            if (left > 0) {
                i64 n = sys(NR_splice, s2[1], 0, sp[1], 0, left < (512 << 10) ? left : (512 << 10), 4 | 1 /* MORE | MOVE */);
                if (n <= 0) sys(NR_exit_group, 5);
                if (n > most) most = n;
                left -= n;
                in_pipe += n;
            }
            if (in_pipe > 0) {
                i64 n = sys(NR_splice, sp[0], 0, m, 0, in_pipe, 4 | 1);
                if (n <= 0) sys(NR_exit_group, 6);
                in_pipe -= n;
            }
        }
        if (cap <= 0 || most > cap) sys(NR_exit_group, 7);
        memset(buf, 0, total);
        if (sys(NR_pread64, m, buf, total, 0) != total) sys(NR_exit_group, 8);
        for (i64 i = 0; i < total / 8; i++)
            if (((u64 *)buf)[i] != (u64)i * 0x9e3779b97f4a7c15UL) sys(NR_exit_group, 9);
        sys(NR_exit_group, reap(w, 3000) == 0 ? 0 : 10);
    }
    check(reap(pid, 10000) == 0, "splice from a socket fills a pipe no further than it holds, so one thread can pass 1 MiB through");

    // Nothing asked for is 0 at once, whatever state the pipe is in: full, or with
    // no reader (which would otherwise be EAGAIN, or EPIPE and a SIGPIPE).
    int fp[2];
    sys(NR_pipe2, fp, 04000 /* O_NONBLOCK */);
    static char fill[4096];
    while (sys(NR_write, fp[1], fill, sizeof fill) > 0) {}
    int zm = (int)sys(NR_memfd_create, "zero", 0);
    sys(NR_write, zm, "x", 1);
    i64 off = 0;
    i64 full = sys(NR_splice, zm, &off, fp[1], 0, 0, 0);
    sys(NR_close, fp[0]);
    i64 unread = sys(NR_splice, zm, &off, fp[1], 0, 0, 0);
    check(full == 0 && unread == 0, "a splice of nothing into a full pipe, or one with no reader, is 0");
    sys(NR_close, fp[1]); sys(NR_close, zm);
}

// A splice that must not wait: a timer's signal (no SA_RESTART) turns a wait into EINTR.
static i64 splice_nowait(int in, i64 *off_in, int out, i64 *off_out, u64 len, u64 flags) {
    i64 itv[4] = {0, 0, 0, 300000}, none[4] = {0, 0, 0, 0};
    sys(NR_setitimer, 0, itv, 0);
    i64 r = sys(NR_splice, in, off_in, out, off_out, len, flags);
    sys(NR_setitimer, 0, none, 0);
    return r;
}
static void set_nonblock(int fd, int on) { sys(NR_fcntl, fd, 4 /* F_SETFL */, on ? 04000 : 0); }
static void fill_pipe(int fd) {
    static char junk[4096];
    set_nonblock(fd, 1);
    while (sys(NR_write, fd, junk, sizeof junk) > 0) {}
    while (sys(NR_write, fd, junk, 1) > 0) {}
    set_nonblock(fd, 0);
}
static int pending(int fd) { int n = -1; sys(NR_ioctl, fd, 0x541b /* FIONREAD */, &n); return n; }

// A splice into a pipe keeps the room it found while it waits for its input:
// Linux holds the pipe's lock from wait_for_space until what it read is in the pipe
// (splice_file_to_pipe). Another writer filling the pipe meanwhile left the bytes
// taken from the socket waiting for a reader that was the splicing thread itself.
// Whether a poll finds no room in the pipe whose write end is `fd`, within two seconds.
static int full_to_poll(int fd) {
    i64 now[2] = {0, 0};
    for (int ms = 0; ms < 2000; ms++) {
        int pfd[2] = {fd, 4 /* POLLOUT */};
        if (sys(NR_ppoll, pfd, 1, now, 0, 8) == 0) return 1;
        nap_ms(1);
    }
    return 0;
}
static i64 splice_holds_room(void) {
    int s[2], p[2];
    sys(NR_socketpair, 1, 1, 0, s);
    sys(NR_pipe2, p, 0);
    sys(NR_fcntl, p[1], 1031 /* F_SETPIPE_SZ */, 16384);
    i64 cap = sys(NR_fcntl, p[1], 1032 /* F_GETPIPE_SZ */);
    static char ws[16384], ss[1000], got[4096];
    memset(ws, 'W', sizeof ws);
    memset(ss, 'S', sizeof ss);
    // Room for just the splice's bytes, so that its hold on it shows: full to a poll.
    if (sys(NR_write, p[1], ws, cap - (i64)sizeof ss) != cap - (i64)sizeof ss) return 1;
    i64 other = fork_();
    if (other == 0) {
        sys(NR_close, p[0]);
        // Once the splice below holds the room, a writer finds none, and then the socket's
        // bytes come. Without the hold they come all the same, so the splice ends.
        int full = full_to_poll(p[1]);
        set_nonblock(p[1], 1);
        i64 w = full ? sys(NR_write, p[1], ws, cap) : 0;
        i64 sent = sys(NR_write, s[0], ss, sizeof ss);
        sys(NR_exit_group, full && w == -11 && sent == (i64)sizeof ss ? 0 : 1);
    }
    if (sys(NR_splice, s[1], 0, p[1], 0, sizeof ss, 0) != (i64)sizeof ss) return 2;
    i64 w = 0, n = 0;
    while (w + n < cap) {
        i64 r = sys(NR_read, p[0], got, sizeof got);
        if (r <= 0) return 3;
        for (i64 i = 0; i < r; i++) {
            if (got[i] == 'W' && n == 0) w++;
            else if (got[i] == 'S') n++;
            else return 4;
        }
    }
    if (reap(other, 2000) != 0) return 5;
    return w == cap - (i64)sizeof ss && n == (i64)sizeof ss ? 0 : 6;
}

// A splice holds the files it found at the start: another thread putting something
// else at the output's number while it waits doesn't redirect its bytes.
static volatile int swap_out, swap_with, swap_sock;
static void swap_output(void *arg) {
    (void)arg;
    nap_ms(150);
    sys(NR_dup3, swap_with, swap_out, 0);
    nap_ms(50);
    sys(NR_write, swap_sock, "0123456789", 10);
}
static i64 splice_keeps_files(void) {
    int s[2], p[2];
    sys(NR_socketpair, 1, 1, 0, s);
    sys(NR_pipe2, p, 0);
    int m = (int)sys(NR_memfd_create, "redirected", 0);
    swap_out = p[1], swap_with = m, swap_sock = s[0];
    spawn(stacks[0] + 16384, swap_output, 0, &ctid[0]);
    i64 n = sys(NR_splice, s[1], 0, p[1], 0, 10, 0);
    char got[16];
    i64 r = sys(NR_read, p[0], got, sizeof got);
    return n == 10 && r == 10 && seq(got, "0123456789", 10) && sys(NR_lseek, m, 0, 2 /* SEEK_END */) == 0 ? 0 : 1;
}

// A unix stream pair whose s[0] has room for `room` more bytes, both ends blocking: filled
// without waiting, then `room` bytes read from s[1], which were written alone first, so
// reading them frees exactly their room. Returns what s[1] has queued when full.
static int full_socket(int s[2], int room) {
    static char big[65536];
    sys(NR_socketpair, 1, 1 | 04000 /* SOCK_STREAM | SOCK_NONBLOCK */, 0, s);
    if (room) sys(NR_write, s[0], big, room);
    while (sys(NR_write, s[0], big, sizeof big) > 0) {}
    while (sys(NR_write, s[0], big, 1) > 0) {}
    int full = pending(s[1]);
    if (room) sys(NR_read, s[1], big, room);
    set_nonblock(s[0], 0);
    set_nonblock(s[1], 0);
    return full;
}
// Whether `fd` comes to have `n` bytes to read within `ms`.
static int pending_reaches(int fd, int n, int ms) {
    for (int t = 0; t < ms; t++) {
        if (pending(fd) == n) return 1;
        nap_ms(1);
    }
    return pending(fd) == n;
}
// Waits up to two seconds for the thread `tid`, spawned with ctid[k], to be in a syscall,
// as /proc/self/task/<tid>/stat says, or to have ended: whether it is in one.
static int in_call(i64 tid, int k) {
    char path[48];
    num_path(path, "/proc/self/task/", tid, "/stat");
    for (int ms = 0; ms < 2000 && ctid[k]; ms++) {
        i64 fd = sys(NR_openat, -100, path, 0, 0);
        i64 n = fd < 0 ? -1 : sys(NR_read, fd, pbuf, sizeof pbuf - 1);
        sys(NR_close, fd);
        char *p = pbuf;
        if (n > 0) {
            pbuf[n] = 0;
            while (*p && *p != ')') p++;
            if (*p && p[1] == ' ' && p[2] == 'S') return ctid[k] != 0;
        }
        nap_ms(1);
    }
    return 0;
}
static void interruptible(void) {
    i64 act[4] = {(i64)handler, 0, 0, 0}; // no SA_RESTART
    sys(NR_rt_sigaction, 14 /* SIGALRM */, act, 0, 8);
    sys(NR_rt_sigaction, 13 /* SIGPIPE */, act, 0, 8);
}
static i64 now_ms(void) { i64 ts[2]; sys(NR_clock_gettime, 1 /* CLOCK_MONOTONIC */, ts); return ts[0] * 1000 + ts[1] / 1000000; }
// A blocked socket send sleeps at most two seconds before it looks again whatever
// happens (IDLE, the fallback of unix.rs's wait_or_give_up), so a return that only took
// that long says nothing of a wake: a woken one must come well inside it.
#define WOKEN_MS 500
// Whether thread `tid` (ctid[k]) is in a syscall, as /proc says, and still is after long
// enough to have got from its entry to its wait. zeroemu shows nothing of the wait itself:
// /proc says S from the syscall's entry, and nothing else a guest can see tells a
// thread asleep from one about to be. With the margin, a wake that never comes leaves the
// thread for most of WOKEN_MS's fallback, and one that came too early to test the wake
// shows as a pass, never as a failure.
static int settled(i64 tid, int k) {
    if (!in_call(tid, k)) return 0;
    nap_ms(100);
    return in_call(tid, k);
}

// A splice out of a pipe into a socket that waits for room, on ctid[0], and another reader
// of that pipe, on ctid[1]: a read, or a splice into another pipe.
static volatile i64 held_n = 99, other_n = 99;
static volatile int held_in, held_out, other_in, other_out;
static volatile u64 held_count, other_count;
static char other_got[16384];
static void splice_holder(void *arg) { (void)arg; held_n = sys(NR_splice, held_in, 0, held_out, 0, held_count, 0); }
static void other_reader(void *arg) { (void)arg; other_n = sys(NR_read, other_in, other_got, other_count); }
static void other_splicer(void *arg) { (void)arg; other_n = sys(NR_splice, other_in, 0, other_out, 0, other_count, 0); }
static i64 start_holder(int in, int out, u64 count) {
    held_in = in, held_out = out, held_count = count, ctid[0] = 1;
    return spawn(stacks[0] + 16384, splice_holder, 0, &ctid[0]);
}
static i64 start_other(int in, int out, u64 count, int by_splice) {
    other_in = in, other_out = out, other_count = count, ctid[1] = 1;
    return spawn(stacks[1] + 16384, by_splice ? other_splicer : other_reader, 0, &ctid[1]);
}

// A reader of a pipe whose writers are gone doesn't find its end while a splice out of it
// waits for its output: splice_to_socket holds pipe->mutex across the send and moves the
// tail past what the socket took, and pipe_read takes the mutex before it looks for the
// end. Then it gets what the socket didn't take. So does a splice from the pipe into
// another (splice_pipe_to_pipe). The splice took the bytes out first, and the reader
// found the pipe empty with no writers: 0, though the bytes went back after.
static i64 splice_out_no_eof(int by_splice) {
    interruptible();
    int s[2], p[2], q[2];
    int full = full_socket(s, 1);
    sys(NR_pipe2, p, 0);
    sys(NR_pipe2, q, 0);
    static char pat[100];
    for (int i = 0; i < 100; i++) pat[i] = (char)('a' + i % 26);
    sys(NR_write, p[1], pat, sizeof pat);
    sys(NR_close, p[1]);
    i64 holder = start_holder(p[0], s[0], sizeof pat);
    // In its output's write: it put there the one byte there was room for.
    if (!pending_reaches(s[1], full, 2000)) return 1;
    i64 other = start_other(p[0], q[1], sizeof other_got, by_splice);
    // In its read, and still there while the splice waits.
    if (!in_call(other, 1) || gone_in(1, 2, 300)) return 2;
    sys(NR_tkill, holder, 14);
    if (!gone_in(0, 1, 2000) || held_n != 1) return 3;
    if (!gone_in(1, 2, 2000) || other_n != (i64)sizeof pat - 1) return 4;
    if (by_splice) {
        set_nonblock(q[0], 1);
        if (sys(NR_read, q[0], other_got, sizeof other_got) != (i64)sizeof pat - 1) return 5;
    }
    if (!seq(other_got, pat + 1, sizeof pat - 1)) return 6;
    return sys(NR_read, p[0], other_got, 1) == 0 ? 0 : 7; // and then the end
}
static i64 splice_out_no_eof_read(void) { return splice_out_no_eof(0); }
static i64 splice_out_no_eof_splice(void) { return splice_out_no_eof(1); }

// Two splices out of a pipe, interrupted, leave what they didn't move in the pipe's order:
// the second waits for the first's hold on the pipe, then gives its output the bytes the
// first left. Each took its own bytes out and put back what its socket didn't take at the
// front, so the second's went back ahead of the first's.
static volatile i64 order_n = 99;
static volatile int order_in, order_out;
static void order_second(void *arg) { (void)arg; order_n = sys(NR_splice, order_in, 0, order_out, 0, 8, 0); }
static i64 splice_out_in_order(void) {
    interruptible();
    int s1[2], s2[2], p[2];
    int full1 = full_socket(s1, 1), full2 = full_socket(s2, 1);
    sys(NR_pipe2, p, 0);
    sys(NR_write, p[1], "AAAAAAAA", 8);
    sys(NR_write, p[1], "BBBBBBBB", 8);
    i64 first = start_holder(p[0], s1[0], 8);
    if (!pending_reaches(s1[1], full1, 2000)) return 1; // the first is in its socket's write
    order_in = p[0], order_out = s2[0], ctid[1] = 1;
    i64 second = spawn(stacks[1] + 16384, order_second, 0, &ctid[1]);
    if (!in_call(second, 1)) return 2;
    // Taking its own bytes, the second would be in its socket's write by now.
    pending_reaches(s2[1], full2, 200);
    sys(NR_tkill, first, 14);
    if (!gone_in(0, 1, 2000) || held_n != 1) return 3;
    if (!pending_reaches(s2[1], full2, 2000)) return 4; // the second is in its socket's write
    sys(NR_tkill, second, 14);
    if (!gone_in(1, 2, 2000) || order_n != 1) return 5;
    char got[16];
    set_nonblock(p[0], 1);
    return sys(NR_read, p[0], got, sizeof got) == 14 && seq(got, "AAAAAABBBBBBBB", 14) ? 0 : 6;
}

// A splice out of a pipe leaves the bytes in it until its output has them: a writer adds
// behind them, into the room they don't use, and another reader, a nonblocking one too,
// waits for the splice and then gets them first. The splice took them out of the pipe,
// and that reader got the writer's bytes ahead of them.
static i64 splice_out_keeps_room(void) {
    interruptible();
    int s[2], p[2];
    static char as[8192], wr[16384];
    int full = full_socket(s, 1);
    sys(NR_pipe2, p, 0);
    sys(NR_fcntl, p[1], 1031 /* F_SETPIPE_SZ */, 16384);
    i64 cap = sys(NR_fcntl, p[1], 1032 /* F_GETPIPE_SZ */);
    memset(as, 'A', sizeof as);
    memset(wr, 'W', sizeof wr);
    if (cap != 16384 || sys(NR_write, p[1], as, sizeof as) != (i64)sizeof as) return 1;
    i64 holder = start_holder(p[0], s[0], sizeof as);
    if (!pending_reaches(s[1], full, 2000)) return 2; // in its socket's write
    set_nonblock(p[1], 1);
    if (sys(NR_write, p[1], wr, cap) != cap - (i64)sizeof as || sys(NR_write, p[1], wr, 1) != -11) return 3;
    set_nonblock(p[0], 1);
    i64 other = start_other(p[0], -1, sizeof other_got, 0);
    if (!in_call(other, 1) || gone_in(1, 2, 300)) return 4;
    sys(NR_tkill, holder, 14);
    if (!gone_in(0, 1, 2000) || held_n != 1) return 5;
    if (!gone_in(1, 2, 2000) || other_n != cap - 1) return 6;
    if (!seq(other_got, as, sizeof as - 1) || !seq(other_got + sizeof as - 1, wr, cap - sizeof as)) return 7;
    return pending(p[0]) == 0 ? 0 : 8;
}

// Growing a pipe announces room: pipe_resize_ring wakes the write waitqueue. A splice
// waiting for its input holds all of an empty pipe's room, so the pipe is full to a poll
// until the resize, and an edge-triggered epoll that has had the pipe's first EPOLLOUT
// gets another only if the resize announced it, wherever its wait started.
static volatile int grow_in, grow_out;
static void splice_waiting(void *arg) { (void)arg; sys(NR_splice, grow_in, 0, grow_out, 0, 65536, 0); }
static i64 splice_grow_wakes_poll(void) {
    int s[2], p[2];
    sys(NR_socketpair, 1, 1, 0, s);
    sys(NR_pipe2, p, 0);
    sys(NR_fcntl, p[1], 1031, 16384);
    int ep = (int)sys(NR_epoll_create1, 0);
    u64 reg[2] = {4 /* EPOLLOUT */ | 1UL << 31 /* EPOLLET */, 7}, out[2];
    if (sys(NR_epoll_ctl, ep, 1 /* ADD */, p[1], reg) != 0) return 1;
    if (sys(NR_epoll_pwait, ep, out, 1, 0, 0, 8) != 1) return 2; // the first edge
    grow_in = s[1], grow_out = p[1];
    spawn(stacks[0] + 16384, splice_waiting, 0, &ctid[0]);
    if (!full_to_poll(p[1])) return 3; // the splice holds the room
    if (sys(NR_epoll_pwait, ep, out, 1, 0, 0, 8) != 0) return 4;
    if (sys(NR_fcntl, p[1], 1031, 32768) != 32768) return 5;
    i64 r = sys(NR_epoll_pwait, ep, out, 1, 1000, 0, 8);
    return r == 1 && (u32)out[0] == 4 && out[1] == 7 ? 0 : 6;
}

// A send to a unix stream whose peer has shut down reading is EPIPE: unix_shutdown gives
// the sender SEND_SHUTDOWN and wakes it, and sock_alloc_send_pskb finds that before it
// waits again, and unix_stream_sendmsg before it starts. One that already queued some
// returns that. A sender waiting for room slept on, and a splice waiting there held its
// input pipe.
static volatile i64 send_n = 99;
static volatile int send_fd;
static void blocked_send(void *arg) { (void)arg; static char b[100]; send_n = sys(NR_write, send_fd, b, sizeof b); }
static i64 send_after_shut_rd(void) {
    interruptible();
    int s[2], t[2];
    full_socket(s, 0);
    send_fd = s[0], ctid[0] = 1;
    i64 sender = spawn(stacks[0] + 16384, blocked_send, 0, &ctid[0]);
    if (!settled(sender, 0)) return 1;
    i64 t0 = now_ms();
    sys(NR_shutdown, s[1], 0 /* SHUT_RD */);
    if (!gone_in(0, 1, 2000) || send_n != -32 || now_ms() - t0 > WOKEN_MS) return 2;
    // One that put a byte in first.
    int full = full_socket(t, 1);
    send_fd = t[0], send_n = 99, ctid[0] = 1;
    sender = spawn(stacks[0] + 16384, blocked_send, 0, &ctid[0]);
    if (!pending_reaches(t[1], full, 2000) || !settled(sender, 0)) return 3;
    t0 = now_ms();
    sys(NR_shutdown, t[1], 0);
    if (!gone_in(0, 1, 2000) || send_n != 1 || now_ms() - t0 > WOKEN_MS) return 4;
    // One that starts after it, with room: EPIPE and SIGPIPE.
    static char b[100];
    sys(NR_read, s[1], b, sizeof b);
    handled = 0;
    return sys(NR_write, s[0], "x", 1) == -32 && handled == 1 ? 0 : 5;
}
static i64 splice_after_shut_rd(void) {
    interruptible();
    int s[2], p[2];
    full_socket(s, 0);
    sys(NR_pipe2, p, 0);
    sys(NR_write, p[1], "0123456789", 10);
    i64 holder = start_holder(p[0], s[0], 10);
    if (!settled(holder, 0)) return 1;
    i64 t0 = now_ms();
    sys(NR_shutdown, s[1], 0 /* SHUT_RD */);
    if (!gone_in(0, 1, 2000) || held_n != -32 || now_ms() - t0 > WOKEN_MS) return 2;
    char got[16];
    set_nonblock(p[0], 1);
    return sys(NR_read, p[0], got, sizeof got) == 10 && seq(got, "0123456789", 10) ? 0 : 3;
}

// A splice that has found the pipe's reader puts what it then reads in the pipe even
// if that reader closes meanwhile: Linux holds the pipe's lock from wait_for_space to
// the end of the read (splice_file_to_pipe), and pipe_release waits for it. The bytes
// were taken from the socket and dropped, with EPIPE and a SIGPIPE.
static volatile i64 late_n = 99;
static volatile int late_in, late_out;
static void splice_late(void *arg) { (void)arg; late_n = sys(NR_splice, late_in, 0, late_out, 0, 100, 0); }
static i64 splice_outlives_reader(void) {
    int s[2], p[2];
    sys(NR_socketpair, 1, 1, 0, s);
    sys(NR_pipe2, p, 0);
    i64 act[4] = {(i64)handler, 0, 0, 0};
    sys(NR_rt_sigaction, 13 /* SIGPIPE */, act, 0, 8);
    handled = 0;
    late_in = s[1], late_out = p[1];
    ctid[0] = 1;
    spawn(stacks[0] + 16384, splice_late, 0, &ctid[0]);
    nap_ms(150); // the splice has found the reader and waits for the socket
    sys(NR_close, p[0]);
    nap_ms(50);
    sys(NR_write, s[0], "0123456789", 10);
    if (!gone(0, 1)) return 1;
    if (late_n != 10 || handled != 0) return 2;
    // The next one finds no reader: EPIPE, and a SIGPIPE.
    sys(NR_write, s[0], "x", 1);
    return sys(NR_splice, s[1], 0, p[1], 0, 1, 0) == -32 && handled == 1 ? 0 : 3;
}

// A second blocked sender, a write, on ctid[2].
static volatile i64 send2_n = 99;
static volatile int send2_fd;
static void blocked_send2(void *arg) { (void)arg; static char b[100]; send2_n = sys(NR_write, send2_fd, b, sizeof b); }
static i64 start_sender(int fd) {
    send2_fd = fd, send2_n = 99, ctid[2] = 1;
    return spawn(stacks[2] + 16384, blocked_send2, 0, &ctid[2]);
}

// A write and a splice, both waiting for room in a unix stream, and then the stream's other
// end is closed (`shut` < 0) or this end shuts down writing (`shut` == SHUT_WR): both are
// EPIPE, at once, and the splice leaves its pipe's bytes for a reader. Closing frees the
// other end's socket (unix_release_sock: SOCK_DEAD, and SEND_SHUTDOWN for the survivor),
// whoever holds it, and sock_alloc_send_pskb and unix_stream_sendmsg look at both on every
// pass. Each sender held the closed socket, which counted as open while two of them did;
// and a sender looked only at the peer's shutdown, never at its own.
static i64 senders_end(int shut) {
    interruptible();
    int s[2], p[2];
    full_socket(s, 0);
    sys(NR_pipe2, p, 0);
    sys(NR_write, p[1], "0123456789", 10);
    i64 holder = start_holder(p[0], s[0], 10);
    i64 writer = start_sender(s[0]);
    if (!settled(holder, 0) || !settled(writer, 2)) return 1;
    i64 t0 = now_ms();
    if (shut < 0) sys(NR_close, s[1]);
    else sys(NR_shutdown, s[0], shut);
    if (!gone_in(0, 1, 2000) || !gone_in(2, 3, 2000)) return 2;
    if (now_ms() - t0 > WOKEN_MS) return 3;
    if (held_n != -32 || send2_n != -32) return 4;
    char got[16];
    set_nonblock(p[0], 1);
    return sys(NR_read, p[0], got, sizeof got) == 10 && seq(got, "0123456789", 10) ? 0 : 5;
}
static i64 close_ends_senders(void) { return senders_end(-1); }
static i64 shut_wr_ends_senders(void) { return senders_end(1 /* SHUT_WR */); }

// Whether process `pid` is in a syscall, as /proc/<pid>/stat says, within two seconds.
static int proc_in_call(i64 pid) {
    char path[48];
    num_path(path, "/proc/", pid, "/stat");
    for (int ms = 0; ms < 2000; ms++) {
        i64 fd = sys(NR_openat, -100, path, 0, 0);
        i64 n = fd < 0 ? -1 : sys(NR_read, fd, pbuf, sizeof pbuf - 1);
        sys(NR_close, fd);
        char *p = pbuf;
        if (n > 0) {
            pbuf[n] = 0;
            while (*p && *p != ')') p++;
            if (*p && p[1] == ' ' && p[2] == 'S') return 1;
        }
        nap_ms(1);
    }
    return 0;
}
// And still is a while later, not having exited (as settled).
static int proc_settled(i64 pid) {
    int st;
    if (!proc_in_call(pid)) return 0;
    nap_ms(100);
    return proc_in_call(pid) && sys(NR_wait4, pid, &st, 1 /* WNOHANG */, 0) == 0;
}
// Its wait status within `ms`, or -1 (and then it is killed).
static i64 exits_within(i64 pid, i64 ms) {
    int st = 0;
    for (i64 t0 = now_ms(); now_ms() - t0 < ms; nap_ms(5))
        if (sys(NR_wait4, pid, &st, 1 /* WNOHANG */, 0) == pid) return st;
    sys(NR_kill, pid, 9);
    sys(NR_wait4, pid, &st, 0, 0);
    return -1;
}

// A process whose only thread waits to read a pipe that another process's splice holds ends
// when sent a signal whose default action ends it, while the splice still holds the pipe.
// A caught signal doesn't end that wait: the read then gets the bytes, and the handler
// runs after it. The wait looked only at whether the thread was dying, and zeroemu starts
// the group exit for SIGTERM only when the thread delivers it.
static void caught_usr1(void) {
    i64 act[4] = {(i64)handler, 0, 0, 0}; // no SA_RESTART: a wait it ended would be EINTR
    sys(NR_rt_sigaction, 10 /* SIGUSR1 */, act, 0, 8);
}
static i64 fatal_ends_held_wait(void) {
    interruptible();
    int s[2], p[2];
    int full = full_socket(s, 1);
    sys(NR_pipe2, p, 0);
    static char pat[100], got[128];
    for (int i = 0; i < 100; i++) pat[i] = (char)('A' + i % 26);
    sys(NR_write, p[1], pat, sizeof pat);
    i64 holder = start_holder(p[0], s[0], sizeof pat);
    if (!pending_reaches(s[1], full, 2000)) return 1; // in its write, holding the pipe
    i64 c = fork_();
    if (c == 0) sys(NR_exit_group, sys(NR_read, p[0], got, sizeof got) == 99 ? 0 : 1);
    if (!proc_settled(c)) return 2;
    sys(NR_kill, c, 15 /* SIGTERM */);
    i64 st = exits_within(c, 1000);
    if (st < 0 || (st & 0x7f) != 15) return 3;
    if (!ctid[0] || pending(s[1]) != full) return 4; // the splice still holds the pipe
    c = fork_();
    if (c == 0) {
        caught_usr1();
        handled = 0;
        i64 n = sys(NR_read, p[0], got, sizeof got);
        sys(NR_exit_group, n == 99 && seq(got, pat + 1, 99) && handled == 1 ? 0 : 1);
    }
    if (!proc_settled(c)) return 5;
    sys(NR_kill, c, 10 /* SIGUSR1 */);
    int ws;
    nap_ms(300);
    if (sys(NR_wait4, c, &ws, 1 /* WNOHANG */, 0) != 0) return 6; // still waiting
    sys(NR_tkill, holder, 14); // the splice lets go, its socket having taken one byte
    if (!gone_in(0, 1, 2000) || held_n != 1) return 7;
    return exits_within(c, 2000) == 0 ? 0 : 8;
}

// A pipe-to-pipe splice prepares both pipes before it waits for their locks
// (splice_pipe_to_pipe: ipipe_prep, opipe_prep, then pipe_double_lock), and the input,
// held by a splice out of it, still has its bytes: with the output full, SPLICE_F_NONBLOCK
// is EAGAIN at once, and a blocking one waits for room as a signal may end. Once the output
// has room, it waits for the hold and then moves what the holder's output didn't take. It
// waited for the hold first, as no signal ends that wait.
static i64 held_input_full_output(void) {
    interruptible();
    int s[2], a[2], b[2];
    int full = full_socket(s, 1);
    sys(NR_pipe2, a, 0);
    sys(NR_pipe2, b, 0);
    static char pat[100], got[65536];
    for (int i = 0; i < 100; i++) pat[i] = (char)('a' + i % 26);
    sys(NR_write, a[1], pat, sizeof pat);
    fill_pipe(b[1]);
    i64 holder = start_holder(a[0], s[0], sizeof pat);
    if (!pending_reaches(s[1], full, 2000)) return 1; // in its write, holding `a`
    i64 t0 = now_ms();
    if (splice_nowait(a[0], 0, b[1], 0, sizeof pat, 2 /* SPLICE_F_NONBLOCK */) != -11 || now_ms() - t0 > 200) return 2;
    if (splice_nowait(a[0], 0, b[1], 0, sizeof pat, 0) != -4) return 3; // the timer's signal
    set_nonblock(b[0], 1);
    while (sys(NR_read, b[0], got, sizeof got) > 0) {}
    set_nonblock(b[0], 0);
    i64 other = start_other(a[0], b[1], sizeof pat, 1);
    if (!in_call(other, 1) || gone_in(1, 2, 300)) return 4; // waits for the hold
    sys(NR_tkill, holder, 14);
    if (!gone_in(0, 1, 2000) || held_n != 1) return 5;
    if (!gone_in(1, 2, 2000) || other_n != 99) return 6;
    set_nonblock(b[0], 1);
    return sys(NR_read, b[0], got, sizeof got) == 99 && seq(got, pat + 1, 99) ? 0 : 7;
}

// Run in a child each, as they hang where they fail.
static int within(i64 (*fn)(void), i64 ms) {
    i64 pid = fork_();
    if (pid == 0) sys(NR_exit_group, fn());
    return reap(pid, ms) == 0;
}

// splice's checks, each as Linux's do_splice makes it before anything waits or moves,
// and the waits it may make, each by the O_NONBLOCK Linux goes by.
__attribute__((noinline)) static void splice_checks(void) {
    i64 alrm[4] = {(i64)handler, 0, 0, 0}, pipe_act[4] = {(i64)handler, 0, 0, 0}, dfl[4] = {0, 0, 0, 0};
    sys(NR_rt_sigaction, 14 /* SIGALRM */, alrm, 0, 8);
    const u64 NB = 2; // SPLICE_F_NONBLOCK
    int ip[2], op[2], s[2];
    sys(NR_pipe2, ip, 0);
    sys(NR_pipe2, op, 0);
    int m = (int)sys(NR_memfd_create, "out", 0);
    i64 off = 0;

    // An empty input pipe, its writer still open: the flag, or either pipe's O_NONBLOCK
    // when both ends are pipes, or the input's when the output isn't one.
    check(splice_nowait(ip[0], 0, m, 0, 16, NB) == -11 && splice_nowait(ip[0], 0, op[1], 0, 16, NB) == -11,
          "splice from an empty pipe with SPLICE_F_NONBLOCK is EAGAIN");
    set_nonblock(op[1], 1);
    check(splice_nowait(ip[0], 0, op[1], 0, 16, 0) == -11, "and so it is when the output pipe is O_NONBLOCK");
    set_nonblock(op[1], 0);
    set_nonblock(ip[0], 1);
    check(splice_nowait(ip[0], 0, m, 0, 16, 0) == -11 && splice_nowait(ip[0], 0, op[1], 0, 16, 0) == -11,
          "and when the input pipe is");
    set_nonblock(ip[0], 0);
    // A unix stream reading into a pipe goes by the flag (unix_stream_splice_read), and
    // by the output pipe's O_NONBLOCK, which do_splice makes the flag.
    sys(NR_socketpair, 1, 1, 0, s);
    check(splice_nowait(s[1], 0, op[1], 0, 16, NB) == -11, "splice from an empty unix stream with SPLICE_F_NONBLOCK is EAGAIN");
    set_nonblock(op[1], 1);
    check(splice_nowait(s[1], 0, op[1], 0, 16, 0) == -11, "and so it is into an O_NONBLOCK pipe");
    set_nonblock(op[1], 0);

    // A full output pipe, with something to move into it.
    sys(NR_write, m, "spliced", 7);
    sys(NR_write, ip[1], "x", 1);
    fill_pipe(op[1]);
    check(splice_nowait(m, &off, op[1], 0, 16, NB) == -11 && splice_nowait(ip[0], 0, op[1], 0, 16, NB) == -11,
          "splice into a full pipe with SPLICE_F_NONBLOCK is EAGAIN");
    set_nonblock(op[1], 1);
    check(splice_nowait(m, &off, op[1], 0, 16, 0) == -11 && splice_nowait(ip[0], 0, op[1], 0, 16, 0) == -11,
          "and so it is when the full pipe is O_NONBLOCK");
    set_nonblock(op[1], 0);
    set_nonblock(ip[0], 1);
    check(splice_nowait(ip[0], 0, op[1], 0, 16, 0) == -11, "and when the input pipe is");
    set_nonblock(ip[0], 0);
    check(off == 0 && pending(ip[0]) == 1, "and none of those moved anything");

    // Access first: the read end of the full pipe as the output, or a write-only input
    // with an output pipe that has lost its reader, is EBADF, with no wait and no SIGPIPE.
    check(splice_nowait(m, &off, op[0], 0, 16, 0) == -9, "splice into a pipe's read end is EBADF");
    check(splice_nowait(ip[1], 0, m, 0, 16, 0) == -9, "and from a pipe's write end");
    int dead[2];
    sys(NR_pipe2, dead, 0);
    sys(NR_close, dead[0]);
    int wo = (int)sys(NR_openat, -100, "/tmp/splice-wo", 01101 /* O_WRONLY|O_CREAT|O_TRUNC */, 0600);
    sys(NR_rt_sigaction, 13 /* SIGPIPE */, pipe_act, 0, 8);
    handled = 0;
    check(splice_nowait(wo, 0, dead[1], 0, 16, 0) == -9 && handled == 0, "from a write-only file into a pipe with no reader, EBADF and no SIGPIPE");
    sys(NR_rt_sigaction, 13, dfl, 0, 8);
    sys(NR_close, dead[1]);

    // A pipe into itself, through any of its descriptors, is EINVAL: empty, it would
    // wait on itself, and with something in it, it would move it round.
    int self[2];
    sys(NR_pipe2, self, 0);
    int again = (int)sys(NR_fcntl, self[1], 0 /* F_DUPFD */, 0);
    check(splice_nowait(self[0], 0, self[1], 0, 1, 0) == -22, "splice from an empty pipe into itself is EINVAL");
    sys(NR_write, self[1], "abc", 3);
    char got[8];
    set_nonblock(self[0], 1); // what went shows as EAGAIN, not as a wait
    check(splice_nowait(self[0], 0, again, 0, 1, 0) == -22 && sys(NR_read, self[0], got, 8) == 3 && seq(got, "abc", 3),
          "and with something in it, through a dup of its write end, it is too, and moves nothing");

    // Offsets and O_APPEND, checked before the pipe gives anything up.
    sys(NR_write, ip[1], "z", 1); // now "xz"
    i64 neg = -1;
    check(splice_nowait(ip[0], 0, m, &neg, 2, 0) == -22 && pending(ip[0]) == 2, "splice to a negative offset is EINVAL, and leaves the pipe as it was");
    i64 high = 0x7fffffffffffffffL - 1;
    check(splice_nowait(ip[0], 0, m, &high, 2, 0) == -22 && pending(ip[0]) == 2, "and so is one whose end is past the largest offset");
    int app = (int)sys(NR_openat, -100, "/tmp/splice-app", 02101 /* O_WRONLY|O_CREAT|O_APPEND */, 0600);
    check(splice_nowait(ip[0], 0, app, 0, 2, 0) == -22 && pending(ip[0]) == 2, "splice into an O_APPEND file is EINVAL, with or without an offset");
    i64 zero = 0;
    int sv[2];
    sys(NR_socketpair, 1, 1, 0, sv);
    check(splice_nowait(ip[0], 0, sv[0], &zero, 2, 0) == -22 && pending(ip[0]) == 2, "an offset for a socket is EINVAL");
    neg = -1;
    check(splice_nowait(m, &neg, op[1], 0, 1, 0) == -22, "splice from a negative offset is EINVAL");
    sys(NR_read, op[0], got, 1); // room for a byte
    check(splice_nowait(m, &zero, op[1], 0, 1UL << 63, 0) == -22, "and so is a count too big for a signed size");
    sys(NR_close, app);

    // Into a socket that takes less than it is given, the rest stays in the pipe, in
    // order: Linux takes from the pipe what the socket took (splice_to_socket).
    int full[2];
    sys(NR_socketpair, 1, 1 | 04000 /* SOCK_STREAM | SOCK_NONBLOCK */, 0, full);
    static char big[65536], pat[1000], back[1000];
    sys(NR_write, full[0], big, 100); // what is read to make a little room
    while (sys(NR_write, full[0], big, sizeof big) > 0) {}
    while (sys(NR_write, full[0], big, 1) > 0) {}
    int q[2];
    sys(NR_pipe2, q, 0);
    for (int i = 0; i < 1000; i++) pat[i] = (char)(i * 13 + i / 256);
    sys(NR_write, q[1], pat, sizeof pat);
    check(splice_nowait(q[0], 0, full[0], 0, sizeof pat, 0) == -11 && pending(q[0]) == 1000, "splice into a full O_NONBLOCK socket is EAGAIN, and leaves the pipe as it was");
    // Reading the first 100 bytes, which went as one write, frees exactly their room in
    // the socket, whatever the page size.
    sys(NR_read, full[1], big, 100);
    if (pending(q[0]) > 0) sys(NR_read, q[0], back, sizeof back);
    sys(NR_write, q[1], pat, sizeof pat); // the same again, whatever the last check did
    i64 took = splice_nowait(q[0], 0, full[0], 0, sizeof pat, 0);
    i64 left = pending(q[0]);
    check(took == 100 && left == 900 && sys(NR_read, q[0], back, sizeof back) == 900 && seq(back, pat + 100, 900),
          "what the socket doesn't take of a splice stays in the pipe, in order: it took the 100 bytes it had room for");

    // An O_PATH descriptor is neither readable nor writable (do_dentry_open), so splice
    // is EBADF through it, even when it asked for O_RDWR.
    int pw = (int)sys(NR_openat, -100, "/tmp/splice-path", 01102 /* O_RDWR|O_CREAT|O_TRUNC */, 0600);
    sys(NR_write, pw, "path", 4);
    sys(NR_close, pw);
    int po = (int)sys(NR_openat, -100, "/tmp/splice-path", 010000000 /* O_PATH */, 0);
    int prw = (int)sys(NR_openat, -100, "/tmp/splice-path", 010000000 | 2 /* O_PATH|O_RDWR */, 0);
    int pp[2];
    sys(NR_pipe2, pp, 0);
    check(po >= 0 && splice_nowait(po, 0, pp[1], 0, 4, 0) == -9 && pending(pp[0]) == 0, "splice from an O_PATH descriptor is EBADF");
    sys(NR_write, pp[1], "abcd", 4);
    check(prw >= 0 && splice_nowait(pp[0], 0, prw, 0, 4, 0) == -9 && pending(pp[0]) == 4, "and into one opened O_PATH|O_RDWR, leaving the pipe as it was");
    sys(NR_close, po); sys(NR_close, prw); sys(NR_close, pp[0]); sys(NR_close, pp[1]);
    sys(NR_unlinkat, -100, "/tmp/splice-path", 0);

    // Only a file whose operations have a splice_read can be spliced from (do_splice_read)
    // and one with a splice_write into (do_splice_from): eventfd has neither, and either
    // way is EINVAL before anything waits, its count is read or the pipe is held.
    // /dev/null has only a splice_write; /dev/zero has both.
    int ev = (int)sys(NR_eventfd2, 0, 0);
    int ep[2];
    sys(NR_pipe2, ep, 0);
    check(splice_nowait(ev, 0, ep[1], 0, 64, NB) == -22 && splice_nowait(ev, 0, ep[1], 0, 64, 0) == -22 && pending(ep[0]) == 0,
          "splice from an unsignalled eventfd is EINVAL at once, with or without SPLICE_F_NONBLOCK");
    u64 count = 5;
    sys(NR_write, ev, &count, 8);
    count = 0;
    i64 from_ev = splice_nowait(ev, 0, ep[1], 0, 64, 0);
    set_nonblock(ev, 1); // a count that went shows as EAGAIN, not as a wait
    check(from_ev == -22 && pending(ep[0]) == 0 && sys(NR_read, ev, &count, 8) == 8 && count == 5, "and from a signalled one, leaving its count");
    count = 3;
    sys(NR_write, ep[1], &count, 8);
    check(splice_nowait(ep[0], 0, ev, 0, 8, 0) == -22 && pending(ep[0]) == 8, "splice into an eventfd is EINVAL, leaving the pipe as it was");
    int dn = (int)sys(NR_openat, -100, "/dev/null", 0, 0);
    check(dn >= 0 && splice_nowait(dn, 0, ep[1], 0, 16, 0) == -22, "splice from /dev/null is EINVAL");
    sys(NR_close, dn);
    int dz = (int)sys(NR_openat, -100, "/dev/zero", 0, 0);
    dn = (int)sys(NR_openat, -100, "/dev/null", 1 /* O_WRONLY */, 0);
    check(dz >= 0 && splice_nowait(dz, 0, ep[1], 0, 16, 0) == 16 && pending(ep[0]) == 24 && dn >= 0 && splice_nowait(ep[0], 0, dn, 0, 24, 0) == 24 &&
              pending(ep[0]) == 0,
          "but from /dev/zero, and into /dev/null, it moves what it is asked to");
    sys(NR_close, dz); sys(NR_close, dn); sys(NR_close, ev); sys(NR_close, ep[0]); sys(NR_close, ep[1]);

    // Nor has a directory a splice_read (simple_offset_dir_operations and the others):
    // EINVAL, not the EISDIR of reading one.
    int dir = (int)sys(NR_openat, -100, "/tmp", 0200000 /* O_DIRECTORY */, 0);
    int dp[2];
    sys(NR_pipe2, dp, 0);
    check(dir >= 0 && splice_nowait(dir, 0, dp[1], 0, 16, 0) == -22 && pending(dp[0]) == 0, "splice from a directory is EINVAL");
    sys(NR_close, dir); sys(NR_close, dp[0]); sys(NR_close, dp[1]);

    // sendfile can't read a pipe: do_sendfile reads through do_splice_read, EINVAL for a
    // file with no splice_read, which pipes haven't, and an offset is ESPIPE first. Nor is
    // a pipe either end of copy_file_range, which takes regular files only
    // (generic_file_rw_checks). Both took the pipe's hold and then waited in their write
    // into the same full pipe for readers that waited for that hold.
    int fp[2];
    sys(NR_pipe2, fp, 0);
    fill_pipe(fp[1]);
    i64 fpn = pending(fp[0]);
    i64 itv[4] = {0, 0, 0, 300000}, none[4] = {0, 0, 0, 0};
    sys(NR_setitimer, 0, itv, 0); // what waits shows as EINTR
    i64 sf_self = sys(NR_sendfile, fp[1], fp[0], 0, 1);
    sys(NR_setitimer, 0, itv, 0);
    i64 cfr_self = sys(NR_copy_file_range, fp[0], 0, fp[1], 0, 1, 0);
    sys(NR_setitimer, 0, none, 0);
    check(sf_self == -22 && pending(fp[0]) == fpn, "sendfile from a pipe, even into itself full, is EINVAL at once");
    zero = 0;
    check(sys(NR_sendfile, m, fp[0], &zero, 1) == -29, "and with an offset, ESPIPE");
    check(cfr_self == -22 && sys(NR_copy_file_range, fp[0], 0, m, 0, 1, 0) == -22 && sys(NR_copy_file_range, m, 0, fp[1], 0, 1, 0) == -22 &&
              pending(fp[0]) == fpn,
          "copy_file_range with a pipe at either end is EINVAL at once");
    sys(NR_close, fp[0]); sys(NR_close, fp[1]);
    // From a file into a pipe and into a socket, and between files, they still copy.
    int sf = (int)sys(NR_memfd_create, "sendfile", 0), sf2 = (int)sys(NR_memfd_create, "copied", 0), sp[2], ss[2];
    sys(NR_write, sf, "sendfile", 8);
    sys(NR_pipe2, sp, 0);
    sys(NR_socketpair, 1, 1, 0, ss);
    set_nonblock(sp[0], 1); // bytes a copy reported but didn't queue show as EAGAIN, not as a wait
    set_nonblock(ss[1], 1);
    i64 o1 = 0, o2 = 0, o3 = 0, o4 = 0;
    char sgot[8];
    check(sys(NR_sendfile, sp[1], sf, &o1, 8) == 8 && o1 == 8 && sys(NR_read, sp[0], sgot, 8) == 8 && seq(sgot, "sendfile", 8),
          "sendfile from a file into a pipe still copies");
    check(sys(NR_sendfile, ss[0], sf, &o2, 8) == 8 && sys(NR_read, ss[1], sgot, 8) == 8 && seq(sgot, "sendfile", 8),
          "and into a socket");
    check(sys(NR_copy_file_range, sf, &o3, sf2, &o4, 8, 0) == 8 && sys(NR_pread64, sf2, sgot, 8, 0) == 8 && seq(sgot, "sendfile", 8),
          "and copy_file_range between files");
    sys(NR_close, sf); sys(NR_close, sf2); sys(NR_close, sp[0]); sys(NR_close, sp[1]); sys(NR_close, ss[0]); sys(NR_close, ss[1]);

    sys(NR_close, q[0]); sys(NR_close, q[1]);
    sys(NR_close, full[0]); sys(NR_close, full[1]);
    sys(NR_close, sv[0]); sys(NR_close, sv[1]);
    sys(NR_close, s[0]); sys(NR_close, s[1]);
    sys(NR_close, self[0]); sys(NR_close, self[1]); sys(NR_close, again);
    sys(NR_close, wo); sys(NR_close, m);
    sys(NR_close, ip[0]); sys(NR_close, ip[1]); sys(NR_close, op[0]); sys(NR_close, op[1]);
    sys(NR_unlinkat, -100, "/tmp/splice-wo", 0);
    sys(NR_unlinkat, -100, "/tmp/splice-app", 0);

    check(within(splice_holds_room, 3000), "a splice into a pipe keeps the room it found while it waits for its input");
    check(within(splice_keeps_files, 3000), "a splice writes to the file it started with, whatever another thread puts at its number");
    check(within(splice_out_keeps_room, 5000),
          "a splice out of a pipe leaves its bytes there until its output has them: writers add behind, and a nonblocking reader waits and gets them first");
    check(within(splice_out_no_eof_read, 5000), "a reader of a pipe with no writers doesn't see its end while a splice out of it waits, and then gets what it left");
    check(within(splice_out_no_eof_splice, 5000), "and neither does a splice from that pipe into another");
    check(within(splice_out_in_order, 6000), "two interrupted splices out of a pipe leave what they didn't move in order");
    check(within(splice_grow_wakes_poll, 4000), "growing a pipe whose room a waiting splice holds is news to an edge-triggered epoll");
    check(within(send_after_shut_rd, 5000), "a send to a unix stream whose peer shut down reading is EPIPE, waiting or not, or what it queued");
    check(within(splice_after_shut_rd, 3000), "and so is a splice waiting there, which leaves its pipe's bytes for a reader");
    check(within(splice_outlives_reader, 3000), "a splice that found the pipe's reader puts its bytes in the pipe though the reader closes meanwhile, with no SIGPIPE");
    check(within(close_ends_senders, 5000), "closing a unix stream ends a write and a splice both waiting to send to it, with EPIPE, and the splice leaves its pipe's bytes");
    check(within(shut_wr_ends_senders, 5000), "and so does another thread shutting the sending end down for writing");
    check(within(fatal_ends_held_wait, 8000), "a process waiting to read a pipe another's splice holds dies of SIGTERM, and a caught signal doesn't end that wait");
    check(within(held_input_full_output, 5000), "a pipe-to-pipe splice from a held input into a full pipe is EAGAIN at once with SPLICE_F_NONBLOCK, interruptible without");
}

// fstat of a device fd describes the node it was opened from: its device, inode and
// number, the node's /dev/random being 1:8 though zeroemu reads it as /dev/urandom;
// and once its last name is gone, the same, with no links (vfs_fstat).
__attribute__((noinline)) static void device_fstat(void) {
    static u64 st[16], node[16];
    int r = (int)sys(NR_openat, -100, "/dev/random", 0, 0);
    check(r >= 0 && sys(NR_fstat, r, st) == 0 && sys(NR_newfstatat, -100, "/dev/random", node, 0) == 0 && st[0] == node[0] && st[1] == node[1] &&
              st[0] != 0 && st[4] == 0x108,
          "fstat of /dev/random: its node's device, inode and number");
    sys(NR_close, r);
    check(sys(NR_mknodat, -100, "/tmp/rnd", 020600, 0x108) == 0 && sys(NR_newfstatat, -100, "/tmp/rnd", node, 0) == 0, "mknod of a char device in /tmp");
    int fd = (int)sys(NR_openat, -100, "/tmp/rnd", 0, 0);
    sys(NR_unlinkat, -100, "/tmp/rnd", 0);
    check(fd >= 0 && sys(NR_fstat, fd, st) == 0 && st[0] == node[0] && st[1] == node[1] && st[4] == 0x108 && ((u32 *)st)[5] == 0 &&
              (((u32 *)st)[4] & 0170000) == 0020000,
          "fstat of a device whose node is gone: the same device, inode and number, with no links");
    sys(NR_close, fd);
}

// The abstract unix address "\0" `name` in `sa`; its length.
static u64 abstract_addr(char *sa, const char *name) {
    u64 n = slen(name);
    sa[0] = 1, sa[1] = 0, sa[2] = 0; // AF_UNIX, and the abstract name's NUL
    for (u64 i = 0; i < n; i++) sa[3 + i] = name[i];
    return 3 + n;
}
// A datagram socket bound to the abstract `name`, or -1.
static int dgram_at(const char *name) {
    char sa[32];
    u64 len = abstract_addr(sa, name);
    int s = (int)sys(NR_socket, 1, 2 /* SOCK_DGRAM */, 0);
    return s >= 0 && sys(NR_bind, s, sa, len) == 0 ? s : -1;
}
// Sends from `s`, to the abstract `name` or to its peer, until the receiver has no room:
// whether that ended in EAGAIN.
static int fill_dgram(int s, const char *name) {
    static char b[1024];
    char sa[32];
    u64 len = name ? abstract_addr(sa, name) : 0;
    i64 n;
    while ((n = sys(NR_sendto, s, b, sizeof b, 0x40 /* MSG_DONTWAIT */, name ? sa : 0, len)) == (i64)sizeof b) {}
    return n == -11;
}
// A datagram send that waits for room, on ctid[0]: to the abstract name `dsend_to`, or to the
// socket's peer.
static volatile i64 dsend_n = 99;
static volatile int dsend_fd;
static const char *volatile dsend_to;
static void blocked_dgram(void *arg) {
    (void)arg;
    char sa[32];
    u64 len = dsend_to ? abstract_addr(sa, dsend_to) : 0;
    dsend_n = sys(NR_sendto, dsend_fd, "x", 1, 0, dsend_to ? sa : 0, len);
}
static i64 start_dgram(int fd, const char *to) {
    dsend_fd = fd, dsend_to = to, dsend_n = 99, ctid[0] = 1;
    return spawn(stacks[0] + 16384, blocked_dgram, 0, &ctid[0]);
}

// A connected datagram send waiting for room ends when the receiver closes, ECONNREFUSED,
// and ends the association with it: the next send without an address is ENOTCONN
// (unix_dgram_sendmsg finds SOCK_DEAD and, as other is still unix_peer(sk), clears it).
// The waiting send reported the closing and left the association, and the next send
// reported it again.
static i64 dgram_peer_closes(void) {
    interruptible();
    char sa[32];
    u64 len = abstract_addr(sa, "r5-recv");
    int r = dgram_at("r5-recv"), s = (int)sys(NR_socket, 1, 2, 0);
    if (r < 0 || sys(NR_connect, s, sa, len) != 0 || !fill_dgram(s, 0)) return 1;
    i64 sender = start_dgram(s, 0);
    if (!settled(sender, 0)) return 2;
    i64 t0 = now_ms();
    sys(NR_close, r);
    if (!gone_in(0, 1, 2000) || dsend_n != -111 || now_ms() - t0 > WOKEN_MS) return 3;
    return sys(NR_sendto, s, "y", 1, 0x40, 0, 0) == -107 ? 0 : 4;
}

// A send to an address, waiting for room there, ends ECONNREFUSED when that socket closes,
// and leaves the sender's association with another socket as it was: unix_dgram_sendmsg
// clears unix_peer(sk) only when it is the dead one.
static i64 dgram_sendto_closed(void) {
    interruptible();
    char sa[32];
    u64 len = abstract_addr(sa, "r5-live");
    int l = dgram_at("r5-live"), d = dgram_at("r5-dead"), s = (int)sys(NR_socket, 1, 2, 0);
    if (l < 0 || d < 0 || sys(NR_connect, s, sa, len) != 0 || !fill_dgram(s, "r5-dead")) return 1;
    i64 sender = start_dgram(s, "r5-dead");
    if (!settled(sender, 0)) return 2;
    sys(NR_close, d);
    if (!gone_in(0, 1, 2000) || dsend_n != -111) return 3;
    char got[4];
    if (sys(NR_sendto, s, "y", 1, 0x40, 0, 0) != 1) return 4;
    return sys(NR_recvfrom, l, got, sizeof got, 0x40, 0, 0) == 1 && got[0] == 'y' ? 0 : 5;
}

// A datagram send waiting for room at a receiver that connects to another socket
// meanwhile is EPERM once there is room, and queues nothing: unix_dgram_sendmsg looks at
// unix_may_send under the receiver's lock on every pass, not once before it waits.
static i64 dgram_receiver_connects(void) {
    interruptible();
    char sa[32];
    u64 len = abstract_addr(sa, "r6-other");
    int r = dgram_at("r6-recv"), b = dgram_at("r6-other"), s = (int)sys(NR_socket, 1, 2, 0);
    if (r < 0 || b < 0 || !fill_dgram(s, "r6-recv")) return 1;
    i64 sender = start_dgram(s, "r6-recv");
    if (!settled(sender, 0)) return 2;
    if (sys(NR_connect, r, sa, len) != 0) return 3;
    static char got[1024];
    i64 t0 = now_ms();
    if (sys(NR_recvfrom, r, got, sizeof got, 0x40, 0, 0) != (i64)sizeof got) return 4;
    if (!gone_in(0, 1, 2000) || dsend_n != -1 || now_ms() - t0 > WOKEN_MS) return 5;
    // What the fill queued stays; the waiting send's one byte is not among it.
    i64 n;
    while ((n = sys(NR_recvfrom, r, got, sizeof got, 0x40, 0, 0)) == (i64)sizeof got) {}
    return n == -11 ? 0 : 6;
}

// A datagram (`ty` 2) or seqpacket (5) send to a receiver that has shut down reading is
// EPIPE and queues nothing, through send and write alike, with no SIGPIPE:
// unix_dgram_sendmsg, which unix_seqpacket_sendmsg goes through, looks at RCV_SHUTDOWN
// under the receiver's lock before the queue's room, and only unix_stream_sendmsg raises
// SIGPIPE. The send was queued, or waited for room for ever.
static i64 dgram_shut_rd(int ty) {
    interruptible();
    int s[2];
    char got[4];
    if (sys(NR_socketpair, 1, ty, 0, s) != 0 || sys(NR_shutdown, s[1], 0 /* SHUT_RD */) != 0) return 1;
    handled = 0;
    if (sys(NR_sendto, s[0], "x", 1, 0x40 /* MSG_DONTWAIT */, 0, 0) != -32 || handled != 0) return 2;
    if (sys(NR_write, s[0], "x", 1) != -32 || handled != 0) return 3;
    return sys(NR_recvfrom, s[1], got, sizeof got, 0x40, 0, 0) <= 0 ? 0 : 4;
}
static i64 dgram_shut_rd_dgram(void) { return dgram_shut_rd(2); }
static i64 dgram_shut_rd_seqpacket(void) { return dgram_shut_rd(5); }
// And a send already waiting for room ends with it: zeroemu's shutdown wakes everyone
// watching the receiver. Linux's unix_shutdown doesn't wake a datagram sender asleep on
// the receiver's peer_wait or its own send buffer; it finds RCV_SHUTDOWN when it next
// wakes. A seqpacket sender is woken by the SEND_SHUTDOWN its peer's shutdown gives it.
static i64 dgram_waiting_shut_rd(int ty) {
    interruptible();
    int s[2];
    if (sys(NR_socketpair, 1, ty, 0, s) != 0 || !fill_dgram(s[0], 0)) return 1;
    handled = 0;
    i64 sender = start_dgram(s[0], 0);
    if (!settled(sender, 0)) return 2;
    i64 t0 = now_ms();
    sys(NR_shutdown, s[1], 0 /* SHUT_RD */);
    if (!gone_in(0, 1, 2000) || dsend_n != -32 || now_ms() - t0 > WOKEN_MS) return 3;
    return handled == 0 ? 0 : 4;
}
static i64 dgram_waiting_shut_rd_dgram(void) { return dgram_waiting_shut_rd(2); }
static i64 dgram_waiting_shut_rd_seqpacket(void) { return dgram_waiting_shut_rd(5); }
// A datagram (`ty` 2) or seqpacket (5) send waiting for room ends with EPIPE when another
// thread shuts the sending end down writing, raises no SIGPIPE, and queues nothing: the
// sender of a socketpair, of either type, waits for room in sock_alloc_send_pskb (the
// receiver is connected back to it, so unix_dgram_sendmsg never waits in
// unix_wait_for_peer), which unix_shutdown wakes with sk_state_change on the sender and
// which looks at SEND_SHUTDOWN each time round; unix_dgram_sendmsg, which
// unix_seqpacket_sendmsg goes through, raises no SIGPIPE. The send waited on, and queued
// its packet after the shutdown once the receiver read. Once drained, the datagram
// receiver has nothing more, and the seqpacket one is at the end its peer's shutdown made.
static i64 dgram_waiting_shut_wr(int ty) {
    interruptible();
    int s[2];
    if (sys(NR_socketpair, 1, ty, 0, s) != 0 || !fill_dgram(s[0], 0)) return 1;
    handled = 0;
    i64 sender = start_dgram(s[0], 0);
    if (!settled(sender, 0)) return 2;
    i64 t0 = now_ms();
    sys(NR_shutdown, s[0], 1 /* SHUT_WR */);
    if (!gone_in(0, 1, 2000) || dsend_n != -32 || now_ms() - t0 > WOKEN_MS) return 3;
    if (handled != 0) return 4;
    static char got[1024];
    i64 n;
    while ((n = sys(NR_recvfrom, s[1], got, sizeof got, 0x40 /* MSG_DONTWAIT */, 0, 0)) == (i64)sizeof got) {}
    return n == (ty == 2 ? -11 : 0) ? 0 : 5;
}
static i64 dgram_waiting_shut_wr_dgram(void) { return dgram_waiting_shut_wr(2); }
static i64 dgram_waiting_shut_wr_seqpacket(void) { return dgram_waiting_shut_wr(5); }
// A stream send after its peer closed is EPIPE with a SIGPIPE, through write and send, and
// without one under MSG_NOSIGNAL (unix_stream_sendmsg's pipe_err); a seqpacket's is EPIPE
// alone (unix_dgram_sendmsg raises none).
static i64 sigpipe_by_type(void) {
    interruptible();
    int s[2], q[2];
    sys(NR_socketpair, 1, 1 /* SOCK_STREAM */, 0, s);
    sys(NR_socketpair, 1, 5 /* SOCK_SEQPACKET */, 0, q);
    sys(NR_close, s[1]);
    sys(NR_close, q[1]);
    handled = 0;
    if (sys(NR_write, s[0], "x", 1) != -32 || handled != 1) return 1;
    if (sys(NR_sendto, s[0], "x", 1, 0, 0, 0) != -32 || handled != 2) return 2;
    if (sys(NR_sendto, s[0], "x", 1, 0x4000 /* MSG_NOSIGNAL */, 0, 0) != -32 || handled != 2) return 3;
    if (sys(NR_write, q[0], "x", 1) != -32 || handled != 2) return 4;
    return sys(NR_sendto, q[0], "x", 1, 0, 0, 0) == -32 && handled == 2 ? 0 : 5;
}

// accept with no descriptor to give is EMFILE before it looks at the backlog: an empty one,
// nonblocking, is not EAGAIN (__sys_accept4_file takes the descriptor before do_accept).
static i64 accept_no_fd(void) {
    char sa[32];
    u64 len = abstract_addr(sa, "r5-accept");
    int l = (int)sys(NR_socket, 1, 1 | 04000 /* SOCK_STREAM | SOCK_NONBLOCK */, 0);
    if (sys(NR_bind, l, sa, len) != 0 || sys(NR_listen, l, 1) != 0) return 1;
    int lowest = (int)sys(NR_fcntl, l, 0 /* F_DUPFD */, 0); // the lowest free descriptor
    sys(NR_close, lowest);
    u64 old[2], lim[2];
    if (sys(NR_prlimit64, 0, 7 /* RLIMIT_NOFILE */, 0, old) != 0) return 2;
    lim[0] = (u64)lowest, lim[1] = old[1];
    if (sys(NR_prlimit64, 0, 7, lim, 0) != 0) return 3;
    i64 r = sys(NR_accept4, l, 0, 0, 0);
    sys(NR_prlimit64, 0, 7, old, 0);
    sys(NR_close, l);
    return r == -24 ? 0 : 4;
}

// A bind of socket B to a listener's abstract name, again and again (EADDRINUSE), while B
// connects to that listener, round after round, each on its own thread (ctid[3] and
// ctid[4]). Neither waits for the other: Linux's bind takes B's bindlock and the name
// table's lock, never the lock of the socket that has the name (unix_bind_abstract). The
// bind held B's lock and the table's and took the listener's to see whether it was closed,
// while the connect held the listener's and took B's: both hung within a few dozen rounds,
// and every abstract name with them. A hang shows as a round that doesn't end in five
// seconds, which a loaded machine's scheduling doesn't come near. The run must have had a
// bind that returned EADDRINUSE while a connect was under way, the connect announced
// before the bind began and not done when it returned, or it tested nothing; and every
// connect and accept must have succeeded. Rounds and their ends are handed over with
// release and acquire, so a worker sees the round's socket.
static volatile int bc_round, bc_connecting, bc_connected, bc_bound, bc_stop, bc_fd, bc_raced, bc_connects;
static char bc_sa[32];
static volatile u64 bc_len;
static void bc_connector(void *arg) {
    (void)arg;
    for (int seen = 0; !bc_stop;) {
        if (__atomic_load_n(&bc_round, __ATOMIC_ACQUIRE) == seen) continue;
        seen = bc_round;
        __atomic_store_n(&bc_connecting, seen, __ATOMIC_SEQ_CST);
        if (sys(NR_connect, bc_fd, bc_sa, bc_len) == 0) bc_connects++;
        __atomic_store_n(&bc_connected, seen, __ATOMIC_SEQ_CST);
    }
}
static void bc_binder(void *arg) {
    (void)arg;
    for (int seen = 0; !bc_stop;) {
        if (__atomic_load_n(&bc_round, __ATOMIC_ACQUIRE) == seen) continue;
        seen = bc_round;
        while (__atomic_load_n(&bc_connected, __ATOMIC_SEQ_CST) != seen) {
            int under_way = __atomic_load_n(&bc_connecting, __ATOMIC_SEQ_CST) == seen;
            if (sys(NR_bind, bc_fd, bc_sa, bc_len) == -98 && under_way && __atomic_load_n(&bc_connected, __ATOMIC_SEQ_CST) != seen) bc_raced++;
        }
        __atomic_store_n(&bc_bound, seen, __ATOMIC_RELEASE);
    }
}
static i64 bind_races_connect(void) {
    bc_len = abstract_addr(bc_sa, "r5-race");
    int l = (int)sys(NR_socket, 1, 1 | 04000, 0);
    if (sys(NR_bind, l, bc_sa, bc_len) != 0 || sys(NR_listen, l, 4096) != 0) return 1;
    ctid[3] = ctid[4] = 1;
    spawn(stacks[3] + 16384, bc_connector, 0, &ctid[3]);
    spawn(stacks[4] + 16384, bc_binder, 0, &ctid[4]);
    i64 t0 = now_ms();
    int rounds = 0, accepts = 0;
    for (int i = 1; now_ms() - t0 < 1500; i++) {
        bc_fd = (int)sys(NR_socket, 1, 1, 0);
        if (bc_fd < 0) return 2;
        __atomic_store_n(&bc_round, i, __ATOMIC_RELEASE);
        for (i64 w = now_ms(); __atomic_load_n(&bc_connected, __ATOMIC_ACQUIRE) != i || __atomic_load_n(&bc_bound, __ATOMIC_ACQUIRE) != i;)
            if (now_ms() - w > 5000) return 3;
        i64 c = sys(NR_accept4, l, 0, 0, 0);
        if (c >= 0) accepts++;
        sys(NR_close, c);
        sys(NR_close, bc_fd);
        rounds = i;
    }
    bc_stop = 1;
    return bc_raced > 0 && bc_connects == rounds && accepts == rounds ? 0 : 4;
}

// As within, but a child that hasn't ended by then is killed and left: one whose threads
// hang on a lock inside zeroemu can't end, and waiting for it would hang the suite.
static int ends_within(i64 (*fn)(void), i64 ms) {
    i64 pid = fork_();
    if (pid == 0) sys(NR_exit_group, fn());
    int st = 0;
    for (i64 t0 = now_ms(); now_ms() - t0 < ms; nap_ms(20))
        if (sys(NR_wait4, pid, &st, 1 /* WNOHANG */, 0) == pid) return st == 0;
    sys(NR_kill, pid, 9);
    return 0;
}

// ppoll gives back only revents (do_sys_poll's __put_user of each revents): the fd and
// events stay what the caller's memory holds. Another thread may change an entry while
// the call waits, as Java's poll selector does when it wants to write, and the next call
// has to see that.
struct pollfd_ { int fd; short events, revents; };
static volatile struct pollfd_ pp_fds[2];
static volatile i64 pp_ret = 99;
static void pp_poller(void *arg) { (void)arg; pp_ret = sys(NR_ppoll, pp_fds, 2, 0, 0, 8); }
__attribute__((noinline)) static void ppoll_leaves_events(void) {
    int p[2], q[2];
    sys(NR_pipe2, p, 0);
    sys(NR_pipe2, q, 0);
    pp_fds[0].fd = p[0], pp_fds[0].events = 1 /* POLLIN */;
    pp_fds[1].fd = q[0], pp_fds[1].events = 1;
    ctid[0] = 1;
    i64 tid = spawn(stacks[0] + 16384, pp_poller, 0, &ctid[0]);
    int waiting = settled(tid, 0);
    pp_fds[1].events = 5 /* POLLIN|POLLOUT */;
    sys(NR_write, p[1], "x", 1);
    gone(0, 1);
    check(waiting && pp_ret == 1 && pp_fds[0].revents == 1 && pp_fds[1].events == 5,
          "ppoll gives back revents only, and keeps the events another thread set while it waited");
    sys(NR_close, p[0]), sys(NR_close, p[1]), sys(NR_close, q[0]), sys(NR_close, q[1]);
}

__attribute__((noinline)) static void unix_shutdown_checks(void) {
    int tys[3] = {1 /* SOCK_STREAM */, 2 /* SOCK_DGRAM */, 5 /* SOCK_SEQPACKET */};
    for (int i = 0; i < 3; i++) {
        int s = (int)sys(NR_socket, 1, tys[i], 0);
        check(s >= 0 && sys(NR_shutdown, s, 3) == -22, "shutdown with invalid how is EINVAL");
        check(sys(NR_shutdown, s, 1 /* SHUT_WR */) == 0, "shutdown on unconnected socket succeeds");
        check(sys(NR_sendto, s, "x", 1, 0x4000 /* MSG_NOSIGNAL */, 0, 0) == -107,
              "unconnected send after SHUT_WR is ENOTCONN");
        sys(NR_close, s);
        for (int how = 0; how <= 2; how += 2) {
            s = (int)sys(NR_socket, 1, tys[i], 0);
            check(s >= 0 && sys(NR_shutdown, s, how) == 0,
                  "unconnected SHUT_RD or SHUT_RDWR succeeds");
            char byte;
            const int recv_errors[] = {-22, -11, -107};
            check(sys(NR_recvfrom, s, &byte, 1, 0x40 /* MSG_DONTWAIT */, 0, 0) == recv_errors[i],
                  "unconnected receive after read shutdown: stream EINVAL, dgram EAGAIN, seqpacket ENOTCONN");
            sys(NR_close, s);
        }
    }

    char dsa[110];
    u64 dlen = abstract_addr(dsa, "shut-dgram-dst");
    int dst = dgram_at("shut-dgram-dst");
    int dg = (int)sys(NR_socket, 1, 2 /* SOCK_DGRAM */, 0);
    check(dst >= 0 && dg >= 0 && sys(NR_shutdown, dg, 1 /* SHUT_WR */) == 0 &&
              sys(NR_sendto, dg, "x", 1, 0x4000 /* MSG_NOSIGNAL */, dsa, dlen) == -32,
          "unconnected dgram sendto after SHUT_WR is EPIPE");
    sys(NR_close, dg);
    sys(NR_close, dst);

    int ltys[2] = {1 /* SOCK_STREAM */, 5 /* SOCK_SEQPACKET */};
    for (int i = 0; i < 2; i++) {
        char lsa[110];
        u64 llen = abstract_addr(lsa, i == 0 ? "shut-lst-stream" : "shut-lst-seq");
        int lst = (int)sys(NR_socket, 1, ltys[i], 0);
        int nb = (int)sys(NR_socket, 1, ltys[i] | 04000 /* SOCK_NONBLOCK */, 0);
        char nsa[110];
        u64 nlen = abstract_addr(nsa, i == 0 ? "shut-nb-stream" : "shut-nb-seq");
        int c = (int)sys(NR_socket, 1, ltys[i], 0);
        // Bound the blocking accept even if it stops observing shutdown.
        const i64 timeout[2] = {1, 0}; // timeval
        check(lst >= 0 && sys(NR_bind, lst, lsa, llen) == 0 && sys(NR_listen, lst, 4) == 0 &&
                  sys(NR_setsockopt, lst, 1 /* SOL_SOCKET */, 20 /* SO_RCVTIMEO */,
                      timeout, sizeof timeout) == 0 &&
                  sys(NR_shutdown, lst, 0 /* SHUT_RD */) == 0 &&
                  sys(NR_accept4, lst, 0, 0, 0) == -22 &&
                  sys(NR_connect, c, lsa, llen) == -111,
              "listening socket after SHUT_RD: blocking accept EINVAL, connect ECONNREFUSED");
        check(nb >= 0 && sys(NR_bind, nb, nsa, nlen) == 0 && sys(NR_listen, nb, 4) == 0 &&
                  sys(NR_shutdown, nb, 0 /* SHUT_RD */) == 0 &&
                  sys(NR_accept4, nb, 0, 0, 0) == -11,
              "nonblocking listening socket after SHUT_RD: accept EAGAIN");
        sys(NR_close, c);
        sys(NR_close, nb);
        sys(NR_close, lst);
    }
}

// What a datagram sender waiting at a unix socket that closes, connects elsewhere or shuts
// down reading is told, which sends raise SIGPIPE, accept with no descriptor to give, and
// a bind to a name whose socket the binder is connecting to.
__attribute__((noinline)) static void unix_close_checks(void) {
    check(within(dgram_peer_closes, 5000), "a connected datagram send waiting for room is ECONNREFUSED when the receiver closes, and the next is ENOTCONN");
    check(within(dgram_sendto_closed, 5000), "a datagram sendto waiting at a socket that closes is ECONNREFUSED, and leaves the sender connected to another");
    check(within(dgram_receiver_connects, 5000), "a datagram send waiting for room at a receiver that connects elsewhere meanwhile is EPERM, and queues nothing");
    check(within(dgram_shut_rd_dgram, 3000), "a datagram send to a receiver that shut down reading is EPIPE, queues nothing, and raises no SIGPIPE");
    check(within(dgram_shut_rd_seqpacket, 3000), "and so is a seqpacket send");
    check(within(dgram_waiting_shut_rd_dgram, 5000), "a datagram send waiting for room ends with EPIPE when the receiver shuts down reading");
    check(within(dgram_waiting_shut_rd_seqpacket, 5000), "and so does a seqpacket send");
    check(within(dgram_waiting_shut_wr_dgram, 5000), "a datagram send waiting for room ends with EPIPE when its own end shuts down writing, raises no SIGPIPE and queues nothing");
    check(within(dgram_waiting_shut_wr_seqpacket, 5000), "and so does a seqpacket send");
    check(within(sigpipe_by_type, 3000), "a stream send after its peer closed raises SIGPIPE, but not with MSG_NOSIGNAL, and a seqpacket send's EPIPE raises none");
    check(within(accept_no_fd, 3000), "accept with no descriptor free is EMFILE, before it looks at an empty backlog");
    // Last: a hang there holds the abstract names' lock for good.
    check(ends_within(bind_races_connect, 9000), "a bind to a listener's abstract name and a connect to it from the same socket, racing, never hang");
}

int cmain(void) {
    // --- eventfd2 refuses flags it doesn't know: Chromium's mojo probes for eventfd
    // with every bit set and kills the process if it gets a descriptor.
    check(sys(NR_eventfd2, 0, 0xffffffff) == -22, "eventfd2 with unknown flags is EINVAL");
    i64 efd = sys(NR_eventfd2, 0, 1 /* EFD_SEMAPHORE */ | 04000 /* O_NONBLOCK */ | 02000000 /* O_CLOEXEC */);
    check(efd >= 0, "and takes the ones it knows");
    sys(NR_close, efd);

    // --- FIONREAD on a pipe
    int p[2]; sys(NR_pipe2, p, 0); sys(NR_write, p[1], "hello", 5);
    int avail = -1;
    check(sys(NR_ioctl, p[0], 0x541b, &avail) == 0 && avail == 5, "FIONREAD on a pipe says what is waiting");

    // --- a unix stream takes what fits, and says how much is waiting
    int sv[2];
    sys(NR_socketpair, 1, 1 | 04000 /* SOCK_STREAM | SOCK_NONBLOCK */, 0, sv);
    static char big[200000];
    i64 first = sys(NR_write, sv[0], big, sizeof big);
    i64 second = sys(NR_write, sv[0], big, 100000);
    check(first == (i64)sizeof big && second > 0 && second < 100000, "a nonblocking stream write takes the part there is room for");
    avail = -1;
    check(sys(NR_ioctl, sv[1], 0x541b, &avail) == 0 && avail == first + second, "FIONREAD on a unix socket");
    sys(NR_close, sv[0]); sys(NR_close, sv[1]);

    // --- mtime follows a write
    i64 fd = sys(NR_openat, -100, "/tmp/f", 0102 /* O_RDWR|O_CREAT */, 0600);
    i64 times[4] = {1000, 0, 1000, 0};
    sys(NR_utimensat, fd, 0, times, 0);
    char st[128]; sys(NR_fstat, fd, st);
    int set = *(i64 *)(st + 88) == 1000;
    sys(NR_write, fd, "hello", 5);
    sys(NR_fstat, fd, st);
    check(set && *(i64 *)(st + 88) > 1700000000, "a write moves a file's mtime to now");
    sys(NR_close, fd);
    i64 dir = sys(NR_openat, -100, "/tmp", 0, 0);
    sys(NR_utimensat, dir, 0, times, 0);
    sys(NR_fstat, dir, st);
    set = *(i64 *)(st + 88) == 1000;
    sys(NR_close, sys(NR_openat, -100, "/tmp/g", 0102, 0600));
    sys(NR_fstat, dir, st);
    check(set && *(i64 *)(st + 88) > 1700000000, "making a file moves its directory's mtime");

    // --- O_NOFOLLOW on a symlink
    sys(NR_symlinkat, "/tmp/f", -100, "/tmp/l");
    check(sys(NR_openat, -100, "/tmp/l", 0100000 /* O_NOFOLLOW (arm64) */, 0) == -40, "open(symlink, O_NOFOLLOW) is ELOOP");
    check(sys(NR_openat, -100, "/tmp/l", 0, 0) >= 0, "and without it the link is followed");

    // --- lengths that can't be
    check(sys(NR_mmap, 0, -1L, 1, 0x22, -1, 0) == -12, "mmap of (size_t)-1 bytes is ENOMEM");
    i64 m = sys(NR_mmap, 0, 4 * PAGE, 3, 0x22, -1, 0);
    i64 pid = fork_();
    if (pid == 0) sys(NR_exit_group, sys(NR_mremap, m, -1L, PAGE, 0, 0) == -14 ? 0 : 3);
    check(reap(pid, 3000) == 0, "mremap with an old length of (size_t)-1 is EFAULT, and unmaps nothing");

    // --- prefaulting maps pages without touching them
    unsigned char vec[4];
    i64 pm = sys(NR_mmap, 0, 4 * PAGE, 3, 0x22, -1, 0);
    check(sys(NR_madvise, pm + PAGE, 2 * PAGE, 23 /* MADV_POPULATE_WRITE */) == 0 && sys(NR_mincore, pm, 4 * PAGE, vec) == 0
          && !vec[0] && vec[1] && vec[2] && !vec[3], "MADV_POPULATE_WRITE maps the pages it is given, and only those");
    i64 pp = sys(NR_mmap, 0, 2 * PAGE, 3, 0x8022 /* MAP_POPULATE */, -1, 0);
    check(sys(NR_mincore, pp, 2 * PAGE, vec) == 0 && vec[0] && vec[1], "MAP_POPULATE maps the pages at once");
    i64 pn = sys(NR_mmap, 0, 2 * PAGE, 3, 0x18022 /* MAP_POPULATE | MAP_NONBLOCK */, -1, 0);
    check(sys(NR_mincore, pn, 2 * PAGE, vec) == 0 && !vec[0] && !vec[1], "MAP_NONBLOCK cancels MAP_POPULATE");
    // Linux reads these in too (FOLL_FORCE in populate_vma_page_range, mm/gup.c), but
    // MADV_POPULATE_READ wants PROT_READ.
    i64 px = sys(NR_mmap, 0, 2 * PAGE, 4 /* PROT_EXEC */, 0x8022 /* MAP_POPULATE */, -1, 0);
    check(sys(NR_mincore, px, 2 * PAGE, vec) == 0 && vec[0] && vec[1], "MAP_POPULATE maps an execute-only mapping");
    i64 pw = sys(NR_mmap, 0, 2 * PAGE, 2 /* PROT_WRITE */, 0x8021 /* MAP_POPULATE | MAP_SHARED */, -1, 0);
    check(sys(NR_mincore, pw, 2 * PAGE, vec) == 0 && vec[0] && vec[1], "MAP_POPULATE maps a shared write-only mapping");
    check(sys(NR_madvise, px, PAGE, 22) == -22 && sys(NR_madvise, pw, PAGE, 22) == -22, "MADV_POPULATE_READ of either is EINVAL");
    sys(NR_mprotect, pm, PAGE, 0);
    check(sys(NR_madvise, pm, PAGE, 22 /* MADV_POPULATE_READ */) == -22, "MADV_POPULATE_READ of PROT_NONE is EINVAL");
    sys(NR_munmap, pm + 3 * PAGE, PAGE);
    check(sys(NR_madvise, pm + 2 * PAGE, 2 * PAGE, 22) == -12, "MADV_POPULATE_READ over a hole is ENOMEM");

    // --- nanosleep's remaining time
    i64 act[4] = {(i64)handler, 0, 0, 0};
    sys(NR_rt_sigaction, 14 /* SIGALRM */, act, 0, 8);
    i64 itv[4] = {0, 0, 0, 100000}; // one shot, 100 ms
    sys(NR_setitimer, 0, itv, 0);
    i64 req[2] = {1, 0}, rem[2] = {777, 777};
    i64 r = sys(NR_nanosleep, req, rem);
    check(r == -4 && rem[0] == 0 && rem[1] > 500000000 && rem[1] < 1000000000, "an interrupted nanosleep says how long was left");

    // --- a handler installed with a junk sa_restorer and no SA_RESTORER flag
    pid = fork_();
    if (pid == 0) {
        i64 a2[4] = {(i64)handler, 0, 0x7654321000, 0};
        sys(NR_rt_sigaction, 10 /* SIGUSR1 */, a2, 0, 8);
        sys(NR_tkill, sys(NR_gettid), 10);
        sys(NR_exit_group, handled ? 0 : 3);
    }
    check(reap(pid, 3000) == 0, "sa_restorer is ignored without SA_RESTORER");

    // --- a blocked signal runs its handler as soon as it is unblocked: Linux delivers it
    // on the way back from sigprocmask, before the next instruction
    handled = 0;
    i64 usr1[4] = {(i64)handler, 0, 0, 0};
    sys(NR_rt_sigaction, 10 /* SIGUSR1 */, usr1, 0, 8);
    u64 block = 1UL << 9, old = 0;
    sys(NR_rt_sigprocmask, 0 /* SIG_BLOCK */, &block, &old, 8);
    sys(NR_tkill, sys(NR_gettid), 10);
    int before = handled;
    sys(NR_rt_sigprocmask, 2 /* SIG_SETMASK */, &old, 0, 8);
    int after = handled;
    check(before == 0 && after == 1, "a pending signal runs once unblocked, before sigprocmask returns");

    // --- a signal reaches a thread that spins in user code and never makes a syscall
    i64 usr2[4] = {(i64)spin_handler, 0, 0, 0};
    sys(NR_rt_sigaction, 12 /* SIGUSR2 */, usr2, 0, 8);
    spawn(stacks[2] + 16384, spin_on, 0, &ctid[2]);
    for (int i = 0; i < 200 && !spin_tid; i++) nap_ms(5);
    nap_ms(20); // well into its loop
    sys(NR_tkill, spin_tid, 12);
    for (int i = 0; i < 200 && !spin_done; i++) nap_ms(5);
    check(spin_done, "a signal interrupts a thread spinning in user code");

    // --- a signal sent to the process reaches the one thread that lets it in, even as
    // it does so: Linux changes a mask, and picks a thread for a process's signal by
    // its mask, under the same lock (kernel/signal.c)
    i64 race_act[4] = {(i64)race_handler, 0, 0, 0};
    sys(NR_rt_sigaction, 10 /* SIGUSR1 */, race_act, 0, 8);
    u64 race_old = 0;
    sys(NR_rt_sigprocmask, 0 /* SIG_BLOCK */, &block, &race_old, 8); // the new thread's too
    spawn(stacks[5] + 16384, race_on, 0, &ctid[5]);
    i64 self_pid = sys(NR_getpid);
    for (int i = 1; i <= RACE_ROUNDS && race_missed < 4; i++) {
        race_round = i;
        sys(NR_kill, self_pid, 10);
        while (race_done != i) {}
    }
    race_round = -1;
    sys(NR_rt_sigprocmask, 2 /* SIG_SETMASK */, &race_old, 0, 8);
    check(race_missed == 0 && race_seen == RACE_ROUNDS, "a process's signal reaches the thread letting it in as it is sent");

    // --- the condition flags come back from a syscall and a page fault as they went in:
    // Linux's kernel_exit puts back the PSTATE the exception saved (arch/arm64/kernel/entry.S)
    char *fresh = (char *)sys(NR_mmap, 0, 16 * PAGE, 3, 0x22, -1, 0);
    int flags_kept = 1;
    for (u64 f = 0; f < 16; f++) {
        flags_kept &= flags_through_syscall(f << 28) == f << 28;
        flags_kept &= flags_through_fault(f << 28, fresh + f * PAGE) == f << 28;
    }
    check(flags_kept, "the condition flags survive a syscall and a page fault");

    // --- pages dropped are gone for every thread when madvise returns
    dropped_everywhere(1, 3, "another thread stops reading a page MADV_DONTNEED dropped");
    dropped_everywhere(2, 4, "and one of two pages");

    i64 status;
#ifdef __aarch64__
    // --- an exclusive load across a 16-byte boundary
    pid = fork_();
    if (pid == 0) {
        static char buf[32] __attribute__((aligned(16)));
        register char *x0 __asm__("x0") = buf + 14;
        __asm__ volatile("ldxr w1, [x0]\n clrex" : : "r"(x0) : "x1", "memory");
        sys(NR_exit_group, 0);
    }
    status = reap(pid, 3000);
    // Some CPUs allow it; none may spin on it.
    check(status == 0 || (status & 0x7f) == 7, "a misaligned exclusive load is SIGBUS, not a loop");
#endif

    // --- FUTEX_REQUEUE, then the requeued waiter times out. The futex checks wait for the
    // other thread by trying again, not for a set time: a guest thread can be slow to
    // start. Waiter 1 waits 2 s, as long as the requeue keeps trying.
    ctid[0] = -1;
    spawn(stacks[0] + 16384, waiter1, 0, &ctid[0]);
    i64 moved = 0;
    for (int ms = 0; moved == 0 && ms < 2000; ms++) {
        moved = sys(NR_futex, &fa, 3 /* REQUEUE */, 0, 1, &fb);
        if (moved == 0) nap_ms(1);
    }
    // FUTEX_REQUEUE returns the waiters it woke and moved (futex_requeue in kernel/futex/requeue.c).
    check(moved == 1, "FUTEX_REQUEUE counts the waiter it moved");
    int w1_gone = gone_in(0, 1, 4000); // waiter 1 times out, on fb's queue
    ctid[1] = -1;
    spawn(stacks[1] + 16384, waiter2, 0, &ctid[1]);
    i64 woke = 0;
    for (int ms = 0; woke == 0 && ms < 2000; ms++) {
        woke = sys(NR_futex, &fb, 1 /* WAKE */, 1);
        if (woke == 0) nap_ms(1);
    }
    check(w1_gone && w1_ret == -110 && woke == 1 && gone(1, 2) && w2_ret == 0, "a requeued waiter that timed out doesn't take a later wake");
    sys(NR_futex, &fb, 1, 10);

    // --- FUTEX_WAKE_BITSET wakes only the waiters it shares a bit with
    ctid[0] = -1;
    spawn(stacks[0] + 16384, waiter3, 0, &ctid[0]);
    int w3_queued = queued(&fc, 0);
    i64 none = sys(NR_futex, &fc, 10 /* WAKE_BITSET */, 1, 0, 0, 2);
    i64 one = sys(NR_futex, &fc, 10, 1, 0, 0, 3);
    check(w3_queued && none == 0 && one == 1 && gone(0, 1) && w3_ret == 0, "FUTEX_WAKE_BITSET wakes only waiters with a bit in common");
    sys(NR_futex, &fc, 1, 10);
    gone(0, 1);

    // --- FUTEX_REQUEUE moves only waiters that sleep. Linux queues a FUTEX_WAIT only
    // once the word holds its value (futex_wait_setup in kernel/futex/waitwake.c), so
    // the requeue below never moves the noise threads' waits, and the wake behind it
    // finds nobody. ART signals a condition variable this way: a stale wait moved in a
    // sleeper's place loses the sleeper's wakeup.
    for (int n = 0; n < 3; n++) {
        ctid[n] = -1;
        spawn(stacks[n] + 16384, rq_noise, 0, &ctid[n]);
    }
    nap_ms(20);
    i64 rq_moved = 0, rq_woke = 0;
    for (int i = 0; i < 20000; i++) {
        rq_moved += sys(NR_futex, &rq_word, 3 | 128 /* REQUEUE_PRIVATE */, 0, 1, &rq_dst);
        rq_woke += sys(NR_futex, &rq_dst, 1 | 128 /* WAKE_PRIVATE */, 0x7fffffff);
    }
    rq_stop = 1;
    check(gone(0, 3) && rq_moved == 0 && rq_woke == 0, "FUTEX_REQUEUE never moves a FUTEX_WAIT whose value was stale");

    // --- futex arguments Linux refuses or reads its own way (kernel/futex/core.c,
    // waitwake.c, requeue.c, syscalls.c)
    check(sys(NR_futex, (u64)&rq_word + 1, 1 | 128, 1) == -22 && sys(NR_futex, &rq_word, 3 | 128, 0, 1, (u64)&rq_dst + 2) == -22,
          "a futex word that isn't aligned is EINVAL");
    check(sys(NR_futex, &rq_word, 10 | 128 /* WAKE_BITSET */, 1, 0, 0, 0) == -22, "FUTEX_WAKE_BITSET with no bits is EINVAL");
    check(sys(NR_futex, &rq_word, 3 | 128, -1, 1, &rq_dst) == -22 && sys(NR_futex, &rq_word, 3 | 128, 0, 0xffffffffL, &rq_dst) == -22
          && sys(NR_futex, &rq_word, 3 | 128, 0, 0x100000000L, &rq_dst) == 0, "FUTEX_REQUEUE's counts are ints, the second in the timeout's low half");
    ctid[0] = -1;
    spawn(stacks[0] + 16384, wz_waiter, 0, &ctid[0]);
    int wz_queued = queued(&wz, 128);
    i64 wz_rt = sys(NR_futex, &wz, 1 | 128 | 256 /* CLOCK_REALTIME */, 1);
    nap_ms(20);
    i64 wz_still = wz_ret;
    check(wz_queued && wz_rt == -38 && wz_still == 99, "FUTEX_CLOCK_REALTIME on FUTEX_WAKE is ENOSYS, and wakes nobody");
    i64 wz_woke = sys(NR_futex, &wz, 1 | 128, 0);
    check(gone(0, 1) && wz_woke == 1 && wz_ret == 0, "FUTEX_WAKE of 0 wakes one, as on Linux");
    check(sys(NR_futex, &rq_word, 0 | 128 | 256, 0 /* not its value */, 0) == -38 && sys(NR_futex, &rq_word, 3 | 128 | 256, 0, 1, &rq_dst) == -38
          && sys(NR_futex, &rq_word, 9 | 128 | 256, 0, 0, 0, -1) == -11,
          "FUTEX_CLOCK_REALTIME is ENOSYS but on the calls whose clock the caller picks");
    i64 bad_ts[2] = {0, 2000000000};
    check(sys(NR_futex, &rq_word, 0 | 128 | 256, 0, 8 /* not mapped */) == -14 && sys(NR_futex, &rq_word, 0 | 128 | 256, 0, bad_ts) == -22,
          "and the timeout is read before that, as on Linux");
    check(sys(NR_futex, &rq_word, 1 | 128 | 0x200, 1) == -38, "a futex op with a bit Linux doesn't know is ENOSYS");
    check(sys(NR_futex, (u64)&rq_word + 1, 0x7f | 128, 1) == -38, "an unknown futex command is ENOSYS before its word's alignment is looked at");
    // A word whose page isn't in yet: futex_wait faults the page in without its bucket
    // locked, then reads the word again.
    char *cold = (char *)sys(NR_mmap, 0, 2 * PAGE, 3, 0x22, -1, 0);
    char *noprot = (char *)sys(NR_mmap, 0, PAGE, 0, 0x22, -1, 0);
    i64 cf = sys(NR_openat, -100, "/tmp/futex-word", 0102 /* O_RDWR|O_CREAT */, 0600);
    int fw = 0x12345678;
    sys(NR_write, cf, &fw, 4);
    char *fm = (char *)sys(NR_mmap, 0, PAGE, 1, 2 /* MAP_PRIVATE */, cf, 0);
    i64 ten_ms[2] = {0, 10000000};
    check(sys(NR_futex, cold, 128, 1, 0) == -11 && sys(NR_futex, cold + PAGE, 128, 0, ten_ms) == -110
          && sys(NR_futex, fm, 128, 0x12345678, ten_ms) == -110 && sys(NR_futex, noprot, 128, 0, 0) == -14,
          "FUTEX_WAIT reads a word whose page isn't in yet, and EFAULT where it can't be read");
    sys(NR_close, cf);
    check(sys(NR_futex, &pi_word, 6 | 128, 0, 0) == 0, "FUTEX_LOCK_PI takes a free lock");
    ctid[0] = -1;
    spawn(stacks[0] + 16384, pi_waiter, 0, &ctid[0]);
    // 0 until the waiter is queued.
    i64 pi_requeued = 0;
    for (int ms = 0; pi_requeued == 0 && ms < 2000; ms++) {
        pi_requeued = sys(NR_futex, &pi_word, 3 | 128, 1, 1, &rq_dst);
        if (pi_requeued == 0) nap_ms(1);
    }
    i64 pi_waiting = pi_ret;
    sys(NR_futex, &pi_word, 7 | 128 /* UNLOCK_PI */);
    check(pi_requeued == -22 && pi_waiting == 99 && gone(0, 1) && pi_ret == 0 && pi_word == 0,
          "FUTEX_REQUEUE leaves a PI lock's waiter alone (EINVAL), and it gets the lock at unlock");

    // --- binder: a buffer's pointer goes inside its parent, not wherever the sender says
    int mgr = (int)sys(NR_openat, -100, "/dev/binder", 02000002, 0);
    u64 area = (u64)sys(NR_mmap, 0, 128 * 1024, 1, 2, mgr, 0);
    sys(NR_ioctl, mgr, BINDER_SET_CONTEXT_MGR, 0);
    u32 enter = BC_ENTER_LOOPER;
    bw(mgr, &enter, 4, 0, 0, 0);
    pid = fork_();
    if (pid == 0) {
        int b = (int)sys(NR_openat, -100, "/dev/binder", 02000002, 0);
        sys(NR_mmap, 0, 128 * 1024, 1, 2, b, 0);
        static char parent_buf[16], child_buf[16];
        // The manager's first buffer starts its area: two objects, two offsets, then the
        // parent's bytes.
        u64 parent_at = area + 80 + 16;
        struct ptr_obj objs[2] = {
            { TYPE_PTR, 0, (u64)parent_buf, 16, 0, 0 },
            { TYPE_PTR, 1 /* HAS_PARENT */, (u64)child_buf, 16, 0, (u64)&canary[0] - parent_at },
        };
        u64 offs[2] = { 0, 40 };
        struct { u32 cmd; u64 target, cookie; u32 code, flags; int pid; u32 euid; u64 data_size, offsets_size, buffer, offsets, buffers_size; } __attribute__((packed)) w;
        memset(&w, 0, sizeof w);
        w.cmd = BC_TRANSACTION_SG;
        w.code = 1;
        w.data_size = sizeof objs;
        w.offsets_size = sizeof offs;
        w.buffer = (u64)objs;
        w.offsets = (u64)offs;
        w.buffers_size = 32;
        bw(b, &w, sizeof w, 0, 0, 0);
        sys(NR_exit_group, saw(b, BR_FAILED_REPLY) ? 0 : 3);
    }
    status = reap(pid, 3000);
    check(status == 0 && canary[0] == 0x1122334455667788, "binder refuses a fixup outside its parent buffer");

    // --- /proc: what stat and readdir say of a file, which they find out without making it
    char pst[128];
    check(sys(NR_newfstatat, -100, "/proc/self/status", pst, 0) == 0 && *(u32 *)(pst + 16) == 0100444 && *(i64 *)(pst + 48) == 0,
          "/proc/self/status is a read-only regular file of size 0");
    check(sys(NR_newfstatat, -100, "/proc/self/oom_score_adj", pst, 0) == 0 && *(u32 *)(pst + 16) == 0100644, "/proc/self/oom_score_adj is writable");
    check(sys(NR_newfstatat, -100, "/proc/self/fd", pst, 0) == 0 && (*(u32 *)(pst + 16) & 0170000) == 040000, "/proc/self/fd is a directory");
    check(sys(NR_newfstatat, -100, "/proc/999999/status", pst, 0) == -2, "a process that isn't there has no status");
    static char dents[8192];
    i64 pd = sys(NR_openat, -100, "/proc/self", 0, 0);
    i64 dn = sys(NR_getdents64, pd, dents, sizeof dents);
    check(dtype_of(dents, dn, "status") == 8 && dtype_of(dents, dn, "fd") == 4 && dtype_of(dents, dn, "exe") == 10 && dtype_of(dents, dn, "task") == 4,
          "readdir of /proc/self gives each entry's type");
    sys(NR_close, pd);
    check(sys(NR_newfstatat, -100, "/proc/self/nonesuch", pst, 0) == -2 && sys(NR_newfstatat, -100, "/proc/nonesuch", pst, 0) == -2, "names /proc doesn't have aren't there");
    check(sys(NR_newfstatat, -100, "/proc/thread-self/stat", pst, 0) == 0 &&
          sys(NR_newfstatat, -100, "/proc/sys/kernel", pst, 0) == 0 && sys(NR_newfstatat, -100, "/proc/pressure/memory", pst, 0) == 0 &&
          sys(NR_newfstatat, -100, "/proc/meminfo", pst, 0) == 0, "a thread's directory, /proc/sys, /proc/pressure and /proc/meminfo are found");
    char path[64];
    i64 me = sys(NR_gettid);
    check(sys(NR_newfstatat, -100, num_path(path, "/proc/self/task/", me, "/stat"), pst, 0) == 0 &&
          sys(NR_newfstatat, -100, num_path(path, "/proc/self/task/0", me, "/stat"), pst, 0) == -2 &&
          sys(NR_newfstatat, -100, "/proc/self/task/999999", pst, 0) == -2, "a thread's directory is found by its number, as readdir spells it");
    i64 nfd = sys(NR_openat, -100, "/proc/self/stat", 0, 0);
    check(sys(NR_newfstatat, -100, num_path(path, "/proc/self/fd/", nfd, ""), pst, 0x100 /* AT_SYMLINK_NOFOLLOW */) == 0 && (*(u32 *)(pst + 16) & 0170000) == 0120000 &&
          sys(NR_close, nfd) == 0 && sys(NR_newfstatat, -100, path, pst, 0x100) == -2, "an open fd is a link in /proc/self/fd, and a closed one isn't there");
    pid = fork_();
    if (pid == 0) sys(NR_exit_group, 0);
    // A zombie keeps its directory until it is reaped.
    char *zpath = num_path(path, "/proc/", pid, "/stat");
    nap_ms(100);
    i64 zst = sys(NR_newfstatat, -100, zpath, pst, 0);
    check(reap(pid, 3000) == 0 && zst == 0 && sys(NR_newfstatat, -100, zpath, pst, 0) == -2, "a zombie's /proc directory is there until it is reaped");

    // --- RSS: pages counted as they come and go, as Linux's mm counters count them
    memset(pbuf, 0, sizeof pbuf);
    // Once before counting, so the pages of its own code are in: the part that runs
    // after its read may be on a page no earlier call reached.
    resident();
    i64 r0 = resident();
    char *mem = (char *)sys(NR_mmap, 0, 64 * PAGE, 3, 0x22, -1, 0);
    for (int i = 0; i < 64; i++) mem[i * PAGE] = 1;
    i64 r1 = resident();
    sys(NR_madvise, mem, 16 * PAGE, 4 /* MADV_DONTNEED */);
    i64 r2 = resident();
    char *grown = (char *)sys(NR_mremap, mem, 64 * PAGE, 4096 * PAGE, 1 /* MREMAP_MAYMOVE */);
    i64 r3 = resident();
    check(r1 - r0 == 64 && r1 - r2 == 16 && r3 == r2, "statm's resident pages follow touching, MADV_DONTNEED and mremap");
    check(proc_num("/proc/self/status", "VmRSS:", 0) == r3 * (i64)(PAGE / 1024) && proc_num("/proc/self/stat", 0, 23) == r3, "status's VmRSS and stat's rss say the same");
    pid = fork_();
    if (pid == 0) {
        i64 c0 = resident();
        char *more = (char *)sys(NR_mmap, 0, 8 * PAGE, 3, 0x22, -1, 0);
        for (int i = 0; i < 8; i++) more[i * PAGE] = 1;
        sys(NR_exit_group, c0 > 48 && resident() - c0 == 8 ? 0 : 3);
    }
    check(reap(pid, 3000) == 0, "a forked child has the pages it shares, and counts its own");
    sys(NR_munmap, grown, 4096 * PAGE);
    check(resident() == r0, "munmap gives them back");

    // --- a mapping of a file that ends inside a page is one mapping, the whole page
    // long, so mremap can move it (one named piece in /proc/self/maps, not two)
    i64 sf = sys(NR_openat, -100, "/tmp/short", 0102 /* O_RDWR|O_CREAT */, 0600);
    char five[5000];
    memset(five, 'x', sizeof five);
    sys(NR_write, sf, five, sizeof five);
    char *sm = (char *)sys(NR_mmap, 0, sizeof five, 1 /* PROT_READ */, 2 /* MAP_PRIVATE */, sf, 0);
    char *smoved = (char *)sys(NR_mremap, sm, sizeof five, 10 * PAGE, 1 /* MREMAP_MAYMOVE */);
    check((i64)sm > 0 && (i64)smoved > 0 && smoved[4999] == 'x', "a mapping of a file ending inside a page moves whole");
    sys(NR_munmap, smoved, 10 * PAGE);
    sys(NR_close, sf);
    // madvise wants the start of a page, whatever the advice (4 KiB in, with bigger pages)
    char *ma = (char *)sys(NR_mmap, 0, 2 * PAGE, 3, 0x22, -1, 0);
    char *off = ma + (PAGE > 4096 ? 4096 : 1);
    check(sys(NR_madvise, off, PAGE, 3 /* MADV_WILLNEED */) == -22 && sys(NR_madvise, off, PAGE, 0 /* MADV_NORMAL */) == -22 &&
              sys(NR_madvise, ma, PAGE, 3) == 0,
          "madvise off a page's start is EINVAL");
    sys(NR_munmap, ma, 2 * PAGE);

    // --- a private file mapping's untouched rest of a page follows the file: the
    // hole at the page's end shows what is written there later
    i64 hf = sys(NR_openat, -100, "/tmp/holes", 0102 /* O_RDWR|O_CREAT */, 0600);
    sys(NR_ftruncate, hf, 4 * PAGE);
    sys(NR_pwrite64, hf, "A", 1, 0);
    char *hp = (char *)sys(NR_mmap, 0, PAGE, 1 /* PROT_READ */, 2 /* MAP_PRIVATE */, hf, 0);
    char at0 = hp[0];
    sys(NR_pwrite64, hf, "B", 1, PAGE - 1);
    check(at0 == 'A' && hp[PAGE - 1] == 'B', "a private file mapping shows later writes to the file all through its page");
    sys(NR_munmap, hp, PAGE);
    sys(NR_close, hf);

    // --- F_SEAL_GROW: a write past the end stops at the last page boundary before it
    i64 sm2 = sys(NR_memfd_create, "grow", 2 /* MFD_ALLOW_SEALING */);
    char *src = (char *)sys(NR_mmap, 0, 3 * PAGE, 3, 0x22, -1, 0);
    sys(NR_ftruncate, sm2, 2 * PAGE + PAGE / 2);
    sys(NR_fcntl, sm2, 1033 /* F_ADD_SEALS */, 4 /* F_SEAL_GROW */);
    check(sys(NR_pwrite64, sm2, src, 3 * PAGE, 0) == (i64)(2 * PAGE) && sys(NR_pwrite64, sm2, src, 100, 2 * PAGE + PAGE / 2 - 50) == -1,
          "F_SEAL_GROW stops a write at a page boundary, or refuses it");
    sys(NR_munmap, src, 3 * PAGE);
    sys(NR_close, sm2);

    // --- an mmap hint off a page is rounded down (round_hint_to_min), and munmap of
    // nothing is EINVAL
    char *gap = (char *)sys(NR_mmap, 0, 4 * PAGE, 0, 0x22, -1, 0);
    sys(NR_munmap, gap, 4 * PAGE);
    char *hinted = (char *)sys(NR_mmap, gap + PAGE + 1, PAGE, 3, 0x22, -1, 0);
    check(hinted == gap + PAGE, "an mmap hint off a page is rounded down");
    check(sys(NR_munmap, hinted, 0) == -22, "munmap of no bytes is EINVAL");
    sys(NR_munmap, hinted, PAGE);

    splice_socket_to_pipe();
    splice_checks();
    device_fstat();
    unix_close_checks();
    unix_shutdown_checks();
    ppoll_leaves_events();
    puts_(failures ? "SOME CHECKS FAILED\n" : "all checks passed\n");
    return failures;
}

void cstart(u64 *sp) {
    find_page_size(sp);
    sys(NR_exit_group, cmain());
}
