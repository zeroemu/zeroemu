// Freestanding arm64 test of zeroemu's /dev/dma_heap, where Android's codecs get their
// buffers: what an allocation refuses, the buffer's size, shared and private mappings,
// a read-only descriptor's, the dma-buf ioctls, and its name in /proc.

typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

#define NR_ioctl 29
#define NR_openat 56
#define NR_close 57
#define NR_lseek 62
#define NR_read 63
#define NR_write 64
#define NR_readlinkat 78
#define NR_newfstatat 79
#define NR_fstat 80
#define NR_exit_group 94
#define NR_munmap 215
#define NR_mremap 216
#define NR_mmap 222

#define ENOMEM 12
#define EACCES 13
#define EFAULT 14
#define ENODEV 19
#define EINVAL 22
#define ENOTTY 25
#define O_RDWR 02
#define O_CLOEXEC 02000000
#define ALLOC 0xc0184800u
#define SYNC 0x40086200u
#define SET_NAME_B 0x40086201u
#define PRIME_FD_TO_HANDLE 0xc00c642eu

struct alloc { u64 len; u32 fd, fd_flags; u64 heap_flags; };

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
static u64 slen(const char *s) { u64 n = 0; while (s[n]) n++; return n; }
static void puts_(const char *s) { sys(NR_write, 1, s, slen(s)); }
static int streq(const char *a, const char *b) { while (*a && *a == *b) a++, b++; return *a == *b; }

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

static int heap;

// A buffer's descriptor, or the error.
static i64 alloc(u64 len, u32 fd_flags, u64 heap_flags) {
    struct alloc a = { len, 0, fd_flags, heap_flags };
    i64 r = sys(NR_ioctl, heap, ALLOC, &a);
    return r < 0 ? r : (i64)a.fd;
}

static i64 map(int fd, u64 len, int prot, int flags, u64 off) { return sys(NR_mmap, 0, len, prot, flags, fd, off); }

int cmain(void) {
    static u64 st[16], st2[16];
    check(sys(NR_newfstatat, -100, "/dev/dma_heap/system", st, 0) == 0 && ((u32 *)st)[4] == 0020444 && ((u32 *)st)[6] == 1000 && ((u32 *)st)[7] == 1000,
          "/dev/dma_heap/system is ueventd's: 0444 system system");
    int other = (int)sys(NR_openat, -100, "/dev/dma_heap/system-uncached", O_CLOEXEC, 0);
    check(other >= 0, "open the uncached heap");
    sys(NR_close, other);
    heap = (int)sys(NR_openat, -100, "/dev/dma_heap/system", O_CLOEXEC, 0);
    check(heap >= 0, "open the system heap, read-only as libdmabufheap does");

    struct alloc used = { PAGE, 1, O_RDWR, 0 };
    check(sys(NR_ioctl, heap, ALLOC, &used) == -EINVAL, "an allocation with a descriptor already in it: EINVAL");
    check(alloc(0, O_RDWR, 0) == -EINVAL, "of nothing: EINVAL");
    check(alloc(~0ul, O_RDWR, 0) == -EINVAL, "of a size that wraps when rounded up: EINVAL");
    check(alloc(1ul << 50, O_RDWR, 0) == -ENOMEM, "of more than there is: ENOMEM");
    check(alloc(PAGE, O_RDWR | 0x800, 0) == -EINVAL, "with O_NONBLOCK: EINVAL");
    check(alloc(PAGE, O_RDWR, 1) == -EINVAL, "with a heap flag: EINVAL");
    check(sys(NR_ioctl, heap, 0xc0184801u, &used) == -EINVAL, "another command: EINVAL");
    check(sys(NR_ioctl, heap, ALLOC, 8) == -EFAULT, "a bad address: EFAULT");

    int fd = (int)alloc(2 * PAGE + 1, O_RDWR | O_CLOEXEC, 0);
    check(fd >= 0, "allocate two pages and a byte");
    u64 size = 3 * PAGE;
    check(sys(NR_lseek, fd, 0, 2) == (i64)size, "three pages, by lseek to the end");
    char *a = (char *)map(fd, size, 3, 1 /* MAP_SHARED */, 0), *b = (char *)map(fd, PAGE, 3, 1, 2 * PAGE);
    check((i64)a > 0 && (i64)b > 0, "map it all, and its last page again");
    int zero = 1;
    for (u64 i = 0; i < size; i += 8) zero &= *(u64 *)(a + i) == 0;
    check(zero, "it starts as zeros");
    a[2 * PAGE + 5] = 42;
    check(b[5] == 42, "both mappings share the pages");
    char *p = (char *)map(fd, PAGE, 3, 2 /* MAP_PRIVATE */, 2 * PAGE);
    check((i64)p > 0 && p[5] == 42, "a private mapping of a page sees it");
    p[5] = 7;
    check(b[5] == 42 && p[5] == 7, "and keeps its writes to itself");
    check(map(fd, size, 3, 2, 0) == -EINVAL, "a private mapping of more: EINVAL");
    check(sys(NR_mremap, b, PAGE, 2 * PAGE, 1 /* MREMAP_MAYMOVE */, 0) == -EFAULT, "mremap can't grow a mapping past the buffer: EFAULT");
    check(map(fd, size + PAGE, 3, 1, 0) == -EINVAL && map(fd, PAGE, 3, 1, 3 * PAGE) == -EINVAL, "no mapping past the end: EINVAL");
    check(sys(NR_read, fd, st, 8) == -EINVAL && sys(NR_write, fd, st, 8) == -EINVAL && sys(NR_read, heap, st, 8) == -EINVAL && sys(NR_write, heap, st, 8) == -9,
          "a buffer has no read or write: EINVAL, as a heap has no read; written, a read-only heap is EBADF first");

    // A read-only descriptor, as a codec's client is given.
    int ro = (int)alloc(PAGE, 0, 0);
    check(ro >= 0 && map(ro, PAGE, 3, 1, 0) == -EACCES && map(ro, PAGE, 1, 1, 0) > 0, "a read-only one maps to read, not to write: EACCES");
    check(sys(NR_fstat, fd, st) == 0 && sys(NR_fstat, ro, st2) == 0 && st[1] != st2[1] && st[1] != 0, "two buffers have two inode numbers");

    u64 flags = 1 | 2;
    check(sys(NR_ioctl, fd, SYNC, &flags) == 0, "sync the start of an access");
    flags |= 4;
    check(sys(NR_ioctl, fd, SYNC, &flags) == 0, "and its end");
    flags = 0;
    check(sys(NR_ioctl, fd, SYNC, &flags) == -EINVAL, "neither read nor write: EINVAL");
    flags = 8 | 1;
    check(sys(NR_ioctl, fd, SYNC, &flags) == -EINVAL, "an unknown flag: EINVAL");
    check(sys(NR_ioctl, fd, 0x40086209u, &flags) == -ENOTTY, "an unknown command: ENOTTY");
    check(sys(NR_ioctl, fd, SET_NAME_B, "a name of thirty-two characters..") == -EINVAL, "a name too long: EINVAL");
    check(sys(NR_ioctl, fd, SET_NAME_B, "frame") == 0, "name it");
    static char link[] = "/proc/self/fd/00", to[64];
    link[14] = '0' + fd / 10;
    link[15] = '0' + fd % 10;
    char *path = link;
    if (fd < 10) link[14] = '0' + fd, link[15] = 0;
    i64 n = sys(NR_readlinkat, -100, path, to, sizeof to - 1);
    to[n > 0 ? n : 0] = 0;
    check(streq(to, "/dmabuf:frame"), "/proc/self/fd shows the name");

    // The GPU takes only buffers of its own.
    int gpu = (int)sys(NR_openat, -100, "/dev/dri/renderD128", O_RDWR, 0);
    u32 prime[3] = { 0, 0, (u32)fd };
    check(gpu >= 0 && sys(NR_ioctl, gpu, PRIME_FD_TO_HANDLE, prime) == -ENODEV, "the GPU doesn't import it: ENODEV");

    sys(NR_close, fd);
    check(a[2 * PAGE + 5] == 42, "a mapping outlives the descriptor");
    int next = (int)alloc(3 * PAGE, O_RDWR, 0);
    char *c = (char *)map(next, size, 3, 1, 0);
    check((i64)c > 0 && c[2 * PAGE + 5] == 0, "another buffer has its own pages");

    if (failures) {
        puts_("SOME CHECKS FAILED\n");
        return failures;
    }
    puts_("all checks passed\n");
    return 0;
}

void __attribute__((noreturn)) cstart(u64 *sp) {
    find_page_size(sp);
    sys(NR_exit_group, cmain());
    __builtin_unreachable();
}

// Entry: hand the initial stack (argc, argv, envp, auxv) to C.
__asm__(".global _start\n_start:\n mov x0, sp\n bl cstart\n");
