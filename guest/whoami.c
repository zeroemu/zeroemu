// Freestanding arm64 helper for guest/execcreds.c, which embeds it and runs it
// through execve: its exit status says what execve gave it.
//   1   effective uid 0
//   2   CAP_SETUID in force
//   4   AT_SECURE
//   8   effective gid 0
//   16  the auxiliary vector's AT_UID, AT_EUID, AT_GID and AT_EGID agree with the
//       ids the process has
//   32  the personality flag ADDR_NO_RANDOMIZE is still set
//   64  the soft stack limit is over 8 MiB
typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

#define NR_capget 90
#define NR_exit_group 94
#define NR_personality 92
#define NR_getrlimit 163
#define NR_getuid 174
#define NR_geteuid 175
#define NR_getgid 176
#define NR_getegid 177

static i64 sys(i64 n, i64 a, i64 b) {
    register i64 x8 __asm__("x8") = n;
    register i64 x0 __asm__("x0") = a;
    register i64 x1 __asm__("x1") = b;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1) : "memory");
    return x0;
}

void cmain(u64 *sp) {
    // argc, argv and its 0, envp and its 0, then the auxiliary vector.
    u64 *p = sp + 1 + sp[0] + 1;
    while (*p) p++;
    p++;
    u64 at[24] = {0};
    for (; p[0]; p += 2)
        if (p[0] < 24) at[p[0]] = p[1];
    i64 uid = sys(NR_getuid, 0, 0), euid = sys(NR_geteuid, 0, 0), gid = sys(NR_getgid, 0, 0), egid = sys(NR_getegid, 0, 0);
    u32 hdr[2] = {0x20080522, 0}, data[6] = {0};
    sys(NR_capget, (i64)hdr, (i64)data);
    int code = 0;
    if (euid == 0) code |= 1;
    if (data[0] & 1 << 7) code |= 2; // the effective set's low word
    if (at[23]) code |= 4;           // AT_SECURE
    if (egid == 0) code |= 8;
    if (at[11] == (u64)uid && at[12] == (u64)euid && at[13] == (u64)gid && at[14] == (u64)egid) code |= 16;
    if (sys(NR_personality, 0xffffffff, 0) & 0x0040000) code |= 32;
    u64 stack[2] = {0};
    if (sys(NR_getrlimit, 3 /* RLIMIT_STACK */, (i64)stack) == 0 && stack[0] > 8ul << 20) code |= 64;
    sys(NR_exit_group, code, 0);
}
__asm__(".global _start\n_start:\n mov x0, sp\n bl cmain\n");
