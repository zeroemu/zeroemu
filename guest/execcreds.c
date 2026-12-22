// Freestanding arm64 test of the credentials execve gives (no libc): set-uid and
// set-gid files, file capabilities (security.capability), nosuid mounts,
// no_new_privs, a #! script's interpreter, AT_SECURE and the auxiliary vector's
// ids, and how writes, truncation and chown take a file's privileges away. Each
// is what Linux does (fs/exec.c, security/commoncap.c, fs/inode.c, fs/attr.c).
// Also execveat, which Android 17's bionic runs every program with, and fchmodat2.
// Runs as root on zeroemu's tmpfs; the programs it runs are guest/whoami.c, which
// build-guests.sh embeds as target/guest/whoami.h, and their exit status says
// what they were given.
typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

#include "whoami.h"

#define NR_setxattr 5
#define NR_getxattr 8
#define NR_mkdirat 34
#define NR_symlinkat 36
#define NR_unlinkat 35
#define NR_renameat 38
#define NR_chdir 49
#define NR_pipe2 59
#define NR_mount 40
#define NR_ftruncate 46
#define NR_fchmodat 53
#define NR_fchownat 54
#define NR_linkat 37
#define NR_openat 56
#define NR_close 57
#define NR_write 64
#define NR_pwrite64 68
#define NR_newfstatat 79
#define NR_exit_group 94
#define NR_personality 92
#define NR_setresuid 147
#define NR_setresgid 149
#define NR_setgroups 159
#define NR_umask 166
#define NR_prctl 167
#define NR_setrlimit 164
#define NR_clone 220
#define NR_execve 221
#define NR_wait4 260
#define NR_execveat 281
#define NR_fchmodat2 452
#define AT_FDCWD -100
#define AT_SYMLINK_NOFOLLOW 0x100
#define AT_EMPTY_PATH 0x1000
#define O_DIRECTORY 040000
#define O_RDONLY 0
#define O_WRONLY 1
#define O_RDWR 2
#define O_CREAT 0100
#define O_TRUNC 01000
#define O_APPEND 02000
#define O_CLOEXEC 02000000
#define MS_NOSUID 2
#define PR_CAPBSET_DROP 24
#define PR_SET_NO_NEW_PRIVS 38
#define CAP_SETGID 6
#define EPERM 1
#define EACCES 13
#define EFAULT 14
#define ENOENT 2
#define ENOEXEC 8
#define EINVAL 22
#define EFBIG 27
#define ELOOP 40
#define ENODATA 61
#define EOPNOTSUPP 95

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
#define sys(n, ...) sys_n(n, __VA_ARGS__, 0, 0, 0, 0, 0, 0)
#define sys_n(n, a, b, c, d, e, f, ...) sys6(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), (i64)(e), (i64)(f))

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

// run-as's capabilities as Android builds them: CAP_SETUID and CAP_SETGID,
// effective (revision 2). Then the same only permitted, and one of the wrong size.
static const unsigned char RUN_AS[20] = {1, 0, 0, 2, 0xc0};
static const unsigned char PERMITTED[20] = {0, 0, 0, 2, 0xc0};
static const unsigned char BAD[12] = {1, 0, 0, 2, 0xc0};
// Revision 3 for root uid 0, and for -1, which no user namespace has.
static const unsigned char ROOT0[24] = {1, 0, 0, 3, 0xc0};
static const unsigned char NO_ROOT[24] = {1, 0, 0, 3, 0xc0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff};

static i64 put(const char *p, const void *data, u64 n, u32 mode) {
    i64 fd = sys(NR_openat, AT_FDCWD, p, O_CREAT | O_RDWR | O_CLOEXEC, 0700);
    if (fd < 0) return fd;
    i64 w = sys(NR_write, fd, data, n);
    sys(NR_close, fd);
    if (w != (i64)n) return -1;
    return sys(NR_fchmodat, AT_FDCWD, p, mode);
}
static i64 helper(const char *p, u32 mode) { return put(p, whoami, sizeof whoami, mode); }
static i64 setcap(const char *p, const unsigned char *v, u64 n) { return sys(NR_setxattr, p, "security.capability", v, n, 0); }
static int has_caps(const char *p) {
    unsigned char v[24];
    return sys(NR_getxattr, p, "security.capability", v, sizeof v) != -ENODATA;
}
struct stat { u64 dev, ino; u32 mode, nlink, uid, gid; u64 rdev, pad; i64 size; int blksize, pad2; i64 blocks, at[2], mt[2], ct[2]; u32 unused[2]; };
static u32 mode_of(const char *p) { struct stat st; memset(&st, 0, sizeof st); sys(NR_newfstatat, AT_FDCWD, p, &st, 0); return st.mode & 07777; }
static i64 size_of(const char *p) { struct stat st; memset(&st, 0, sizeof st); st.size = -1; sys(NR_newfstatat, AT_FDCWD, p, &st, 0); return st.size; }

enum { AS_ROOT = 1, NNP = 2, NO_SETGID = 4, NO_RANDOM = 8, BIG_STACK = 16, BAD_FLAG_TOO = 32 };
enum { EXEC, WRITE, TRUNCATE, OPEN_TRUNC, READ_TRUNC, WRITE_UNLINKED, CREATE_TRUNC, WRITE_FAR, CREATE_SGID, SETCAP_NO_ROOT,
       AT_DIR, AT_FD, AT_FD_NO_FLAG, AT_NOFOLLOW, AT_BAD_FLAG, AT_FD_RENAMED, AT_CWD, AT_PIPE, AT_BAD_ARGV, AT_WIDE_FLAG, CHMOD_CWD };

// In a child: sets ADDR_NO_RANDOMIZE if NO_RANDOM, an unlimited stack if
// BIG_STACK, drops to uid and gid 10001 (no capabilities left) unless AS_ROOT,
// then does `op` to `path` (a write appends, so a program still runs after;
// WRITE_UNLINKED removes the file's only name between opening and writing it;
// CREATE_TRUNC makes it 04700 with O_TRUNC; WRITE_FAR writes past the largest file;
// CREATE_SGID makes it 02755; SETCAP_NO_ROOT sets revision 3 capabilities for
// root uid -1, which is EPERM without CAP_SETFCAP). Returns the child's exit status: for EXEC the
// program's, or 200 + errno if execve failed; for the others 0 if it worked.
static int child(int op, const char *path, int flags) {
    i64 pid = sys(NR_clone, 17 /* SIGCHLD */, 0, 0, 0, 0);
    if (pid == 0) {
        if (flags & NO_SETGID && sys(NR_prctl, PR_CAPBSET_DROP, CAP_SETGID, 0, 0, 0)) sys(NR_exit_group, 99);
        if (flags & NO_RANDOM && sys(NR_personality, 0x0040000) < 0) sys(NR_exit_group, 99);
        u64 unlimited[2] = {~0ul, ~0ul};
        if (flags & BIG_STACK && sys(NR_setrlimit, 3 /* RLIMIT_STACK */, unlimited)) sys(NR_exit_group, 99);
        if (!(flags & AS_ROOT) && (sys(NR_setgroups, 0, 0) || sys(NR_setresgid, 10001, 10001, 10001) || sys(NR_setresuid, 10001, 10001, 10001)))
            sys(NR_exit_group, 99);
        if (flags & NNP && sys(NR_prctl, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)) sys(NR_exit_group, 99);
        if (op == EXEC) {
            const char *argv[] = {path, 0};
            const char *envp[] = {0};
            i64 r = sys(NR_execve, path, argv, envp);
            sys(NR_exit_group, 200 + (-r & 0x3f));
        }
        // In a directory of its own that it can't search.
        if (op == CHMOD_CWD) {
            if (sys(NR_chdir, "/tmp") || sys(NR_mkdirat, AT_FDCWD, "/tmp/mine", 0700) || sys(NR_chdir, "/tmp/mine") || sys(NR_fchmodat, AT_FDCWD, "/tmp/mine", 0600)) sys(NR_exit_group, 94);
            if (sys(NR_fchmodat, AT_FDCWD, ".", 0700) != -EACCES) sys(NR_exit_group, 95);
            sys(NR_exit_group, sys(NR_fchmodat2, AT_FDCWD, "", 0700, AT_EMPTY_PATH) ? 96 : 0);
        }
        // execveat: `path` in /tmp/x by a descriptor on the directory, the program
        // by a descriptor on it (AT_EMPTY_PATH, and without it), not following a
        // symbolic link, and with a flag it doesn't have. By a descriptor on it once
        // another file, that can't be run, has its name; an empty path from the working
        // directory, and on a pipe; a bad flag and a bad argv; a flag past an int's bits.
        if (op >= AT_DIR) {
            const char *argv[] = {path, 0};
            const char *envp[] = {0};
            i64 r;
            if (op == AT_DIR) {
                r = sys(NR_execveat, sys(NR_openat, AT_FDCWD, "/tmp/x", O_RDONLY | O_DIRECTORY), path, argv, envp, 0);
            } else if (op == AT_FD || op == AT_FD_NO_FLAG) {
                i64 fd = sys(NR_openat, AT_FDCWD, path, O_RDONLY);
                if (fd < 0) sys(NR_exit_group, 94);
                r = sys(NR_execveat, fd, "", argv, envp, op == AT_FD ? AT_EMPTY_PATH : 0);
            } else if (op == AT_FD_RENAMED) {
                i64 fd = sys(NR_openat, AT_FDCWD, path, O_RDONLY);
                if (fd < 0 || sys(NR_renameat, AT_FDCWD, path, AT_FDCWD, "/tmp/x/elsewhere") || put(path, "no", 2, 0644)) sys(NR_exit_group, 94);
                r = sys(NR_execveat, fd, "", argv, envp, AT_EMPTY_PATH);
            } else if (op == AT_CWD || op == AT_PIPE) {
                int pp[2] = {AT_FDCWD, 0};
                if (op == AT_PIPE && sys(NR_pipe2, pp, 0)) sys(NR_exit_group, 94);
                r = sys(NR_execveat, pp[0], "", argv, envp, AT_EMPTY_PATH);
            } else if (op == AT_BAD_ARGV) {
                r = sys(NR_execveat, AT_FDCWD, path, 8, envp, flags & BAD_FLAG_TOO ? 1 : 0);
            } else {
                r = sys(NR_execveat, AT_FDCWD, path, argv, envp, op == AT_NOFOLLOW ? AT_SYMLINK_NOFOLLOW : op == AT_WIDE_FLAG ? 1L << 32 : 1);
            }
            sys(NR_exit_group, 200 + (-r & 0x3f));
        }
        if (op == SETCAP_NO_ROOT) sys(NR_exit_group, setcap(path, NO_ROOT, sizeof NO_ROOT) == -EPERM ? 0 : 95);
        i64 how = op == OPEN_TRUNC ? O_WRONLY | O_TRUNC
                : op == READ_TRUNC ? O_RDONLY | O_TRUNC
                : op == CREATE_TRUNC ? O_CREAT | O_RDONLY | O_TRUNC
                : op == CREATE_SGID ? O_CREAT | O_WRONLY
                : op == TRUNCATE || op == WRITE_FAR ? O_WRONLY : O_WRONLY | O_APPEND;
        if (op == CREATE_SGID) sys(NR_umask, 010); // after the set-gid rule, not before it
        i64 fd = sys(NR_openat, AT_FDCWD, path, how | O_CLOEXEC, op == CREATE_SGID ? 02755 : 04700);
        if (op == WRITE_FAR) sys(NR_exit_group, sys(NR_pwrite64, fd, "x", 1, 1L << 62) == -EFBIG ? 0 : 95);
        if (fd < 0) sys(NR_exit_group, 98);
        if (op == WRITE_UNLINKED && sys(NR_unlinkat, AT_FDCWD, path, 0)) sys(NR_exit_group, 96);
        i64 r = op == WRITE || op == WRITE_UNLINKED ? sys(NR_write, fd, "x", 1) - 1 : op == TRUNCATE ? sys(NR_ftruncate, fd, 0) : 0;
        sys(NR_exit_group, r ? 97 : 0);
    }
    int st = 0;
    sys(NR_wait4, pid, &st, 0, 0);
    return st & 0x7f ? -1 : (st >> 8) & 0xff;
}
static int run(const char *path, int flags) { return child(EXEC, path, flags); }

static int cmain(void) {
    sys(NR_umask, 0);
    check(sys(NR_mkdirat, AT_FDCWD, "/tmp/x", 0755) == 0, "/tmp/x");
    check(helper("/tmp/x/plain", 0755) == 0, "a plain program");
    check(run("/tmp/x/plain", AS_ROOT) == (1 | 2 | 8 | 16), "root keeps root and its capabilities, not a secure exec");
    check(run("/tmp/x/plain", 0) == 16, "an app gets nothing, and the auxiliary vector has its ids");

    // --- set-uid and set-gid
    check(helper("/tmp/x/suid", 04755) == 0, "a set-uid-root program");
    check(run("/tmp/x/suid", 0) == (1 | 2 | 4 | 16), "set-uid root: effective uid 0, root's capabilities, a secure exec");
    check(helper("/tmp/x/sgid", 02755) == 0 && sys(NR_fchownat, AT_FDCWD, "/tmp/x/sgid", 1000, 0, 0) == 0 && sys(NR_fchmodat, AT_FDCWD, "/tmp/x/sgid", 02755) == 0,
          "a set-gid program of group 0");
    check(run("/tmp/x/sgid", 0) == (4 | 8 | 16), "set-gid: effective gid 0, no capabilities, a secure exec");
    check(helper("/tmp/x/sgid-nx", 02745) == 0 && run("/tmp/x/sgid-nx", 0) == 16, "set-gid without group execute does nothing");
    check(run("/tmp/x/suid", NNP) == 16, "no_new_privs: set-uid does nothing");
    check(sys(NR_mkdirat, AT_FDCWD, "/tmp/x/ns", 0755) == 0 && sys(NR_mount, "none", "/tmp/x/ns", "tmpfs", MS_NOSUID, 0) == 0 && helper("/tmp/x/ns/suid", 04755) == 0,
          "a set-uid program on a nosuid mount");
    check(run("/tmp/x/ns/suid", 0) == 16, "nosuid: set-uid does nothing");

    // --- file capabilities
    check(helper("/tmp/x/caps", 0755) == 0 && setcap("/tmp/x/caps", RUN_AS, sizeof RUN_AS) == 0, "a program with run-as's capabilities");
    check(run("/tmp/x/caps", 0) == (2 | 4 | 16), "an app running it has CAP_SETUID in force, a secure exec");
    check(run("/tmp/x/caps", NNP) == (4 | 16), "no_new_privs: no capabilities, still a secure exec");
    check(run("/tmp/x/caps", NO_SETGID) == 200 + EPERM, "effective capabilities the bounding set holds back: EPERM");
    check(helper("/tmp/x/permitted", 0755) == 0 && setcap("/tmp/x/permitted", PERMITTED, sizeof PERMITTED) == 0, "a program with them only permitted");
    check(run("/tmp/x/permitted", 0) == (4 | 16), "they aren't in force, and it is a secure exec");
    check(helper("/tmp/x/bad", 0755) == 0 && setcap("/tmp/x/bad", BAD, sizeof BAD) == -EINVAL && !has_caps("/tmp/x/bad"),
          "setxattr refuses capabilities of the wrong size");
    check(put("/tmp/x/text", "hello\n", 6, 0755) == 0 && setcap("/tmp/x/text", RUN_AS, sizeof RUN_AS) == 0 && run("/tmp/x/text", NO_SETGID) == 200 + ENOEXEC,
          "a file that isn't a program is ENOEXEC before its capabilities are looked at");
    check(helper("/tmp/x/ns/caps", 0755) == 0 && setcap("/tmp/x/ns/caps", RUN_AS, sizeof RUN_AS) == 0 && run("/tmp/x/ns/caps", 0) == 16,
          "nosuid: capabilities do nothing");
    const char script[] = "#!/tmp/x/caps\n";
    check(put("/tmp/x/script", script, sizeof script - 1, 04755) == 0 && run("/tmp/x/script", 0) == (2 | 4 | 16),
          "a #! script runs with its interpreter's capabilities, not its own set-uid bit");

    // --- personality flags and the stack limit
    check(run("/tmp/x/plain", NO_RANDOM) == (16 | 32), "a plain program keeps the personality flags");
    check(run("/tmp/x/suid", AS_ROOT | NO_RANDOM) == (1 | 2 | 8 | 16), "set-uid clears them, even for root running a root-owned file");
    check(run("/tmp/x/caps", NNP | NO_RANDOM) == (4 | 16), "capabilities the file would give clear them, even under no_new_privs");
    check(run("/tmp/x/plain", BIG_STACK) == (16 | 64), "an unlimited stack stays for a plain program");
    check(run("/tmp/x/suid", BIG_STACK) == (1 | 2 | 4 | 16), "a secure exec holds it to 8 MiB");

    // --- what a write takes away
    check(helper("/tmp/x/w1", 04777) == 0 && setcap("/tmp/x/w1", RUN_AS, sizeof RUN_AS) == 0, "a world-writable set-uid program with capabilities");
    check(child(WRITE, "/tmp/x/w1", 0) == 0, "an app writes it");
    check(mode_of("/tmp/x/w1") == 0777 && !has_caps("/tmp/x/w1"), "... and it is no longer set-uid nor has capabilities");
    check(run("/tmp/x/w1", 0) == 16, "... so it runs with nothing");
    check(helper("/tmp/x/w2", 02777) == 0 && child(TRUNCATE, "/tmp/x/w2", 0) == 0 && mode_of("/tmp/x/w2") == 0777, "ftruncate by an app takes set-gid away");
    check(helper("/tmp/x/w3", 02767) == 0 && sys(NR_fchownat, AT_FDCWD, "/tmp/x/w3", 0, 10001, 0) == 0 && sys(NR_fchmodat, AT_FDCWD, "/tmp/x/w3", 02767) == 0 &&
              child(WRITE, "/tmp/x/w3", 0) == 0 && mode_of("/tmp/x/w3") == 02767,
          "set-gid without group execute stays for a writer in the file's group");
    check(helper("/tmp/x/w3b", 02767) == 0 && child(WRITE, "/tmp/x/w3b", 0) == 0 && mode_of("/tmp/x/w3b") == 0767,
          "... and goes for one outside it");
    check(helper("/tmp/x/w4", 04777) == 0 && child(OPEN_TRUNC, "/tmp/x/w4", 0) == 0 && mode_of("/tmp/x/w4") == 0777, "O_TRUNC by an app takes set-uid away");
    check(helper("/tmp/x/w4b", 04766) == 0 && child(READ_TRUNC, "/tmp/x/w4b", 0) == 0 && mode_of("/tmp/x/w4b") == 0766 && size_of("/tmp/x/w4b") == 0,
          "O_RDONLY | O_TRUNC truncates too, and takes set-uid away");
    check(sys(NR_mkdirat, AT_FDCWD, "/tmp/x/ww", 0777) == 0 && helper("/tmp/x/ww/gone", 04777) == 0 && child(WRITE_UNLINKED, "/tmp/x/ww/gone", 0) == 0,
          "a set-uid file can still be written once its last name is gone");
    check(child(CREATE_TRUNC, "/tmp/x/ww/made", 0) == 0 && mode_of("/tmp/x/ww/made") == 04700, "O_TRUNC doesn't touch a file open just made");
    check(helper("/tmp/x/w8", 04777) == 0 && child(WRITE_FAR, "/tmp/x/w8", 0) == 0 && mode_of("/tmp/x/w8") == 04777,
          "a write past the largest file is EFBIG and takes nothing away");
    check(helper("/tmp/x/w9", 0755) == 0 && setcap("/tmp/x/w9", RUN_AS, 0) == 0 && child(WRITE, "/tmp/x/w9", AS_ROOT) == 0 && has_caps("/tmp/x/w9"),
          "an empty capability value is none, and a write leaves it");
    check(helper("/tmp/x/w10", 0755) == 0 && setcap("/tmp/x/w10", NO_ROOT, sizeof NO_ROOT) == -EINVAL, "revision 3 for root uid -1 is EINVAL");
    check(child(SETCAP_NO_ROOT, "/tmp/x/w10", 0) == 0, "... but EPERM for an app without CAP_SETFCAP");
    check(sys(NR_mkdirat, AT_FDCWD, "/tmp/x/sg", 0777) == 0 && sys(NR_fchmodat, AT_FDCWD, "/tmp/x/sg", 02777) == 0 && child(CREATE_SGID, "/tmp/x/sg/f", 0) == 0 &&
              mode_of("/tmp/x/sg/f") == 0745,
          "a set-gid, group-executable file made in a set-gid directory of a group its maker isn't in isn't set-gid");
    unsigned char got[24];
    check(helper("/tmp/x/w11", 0755) == 0 && setcap("/tmp/x/w11", ROOT0, sizeof ROOT0) == 0 &&
              sys(NR_getxattr, "/tmp/x/w11", "security.capability", got, sizeof got) == 20 && got[3] == 2 && got[0] == 1 && got[4] == 0xc0,
          "revision 3 for root uid 0 reads back as revision 2");
    check(run("/tmp/x/w11", 0) == (2 | 4 | 16), "... and gives what it says");
    check(sys(NR_getxattr, "/tmp/x/w9", "security.capability", got, sizeof got) == -EINVAL, "an empty capability value reads as EINVAL");
    const int ROOT = 1 | 2 | 8 | 16;
    check(child(AT_DIR, "plain", AS_ROOT) == ROOT, "execveat: a path relative to a directory descriptor");
    check(child(AT_FD, "/tmp/x/plain", AS_ROOT) == ROOT, "execveat: the program's own descriptor, AT_EMPTY_PATH");
    check(child(AT_FD_NO_FLAG, "/tmp/x/plain", AS_ROOT) == 200 + ENOENT, "... an empty path without it is ENOENT");
    check(sys(NR_symlinkat, "plain", AT_FDCWD, "/tmp/x/link") == 0 && run("/tmp/x/link", AS_ROOT) == ROOT, "a symbolic link to the program runs it");
    check(child(AT_NOFOLLOW, "/tmp/x/link", AS_ROOT) == 200 + ELOOP, "... and AT_SYMLINK_NOFOLLOW makes that ELOOP");
    check(child(AT_BAD_FLAG, "/tmp/x/plain", AS_ROOT) == 200 + EINVAL, "execveat with an unknown flag: EINVAL");
    check(helper("/tmp/x/moved", 0755) == 0 && child(AT_FD_RENAMED, "/tmp/x/moved", AS_ROOT) == ROOT, "execveat: a descriptor's own file, though another has its name now");
    check(child(AT_CWD, "/tmp/x", AS_ROOT) == 200 + EACCES, "execveat: the working directory itself is EACCES");
    check(child(AT_PIPE, "/tmp/x", AS_ROOT) == 200 + EACCES, "... and so is a pipe");
    check(child(AT_BAD_ARGV, "/tmp/x/plain", AS_ROOT) == 200 + EFAULT, "a bad argv: EFAULT");
    check(child(AT_BAD_ARGV, "/tmp/x/plain", AS_ROOT | BAD_FLAG_TOO) == 200 + EINVAL, "... after an unknown flag");
    check(child(AT_BAD_ARGV, "/tmp/x", AS_ROOT) == 200 + EACCES, "... and after a file that can't be run");
    check(child(AT_WIDE_FLAG, "/tmp/x/plain", AS_ROOT) == ROOT, "only an int's worth of flags counts");
    // A relative interpreter is looked for in the working directory, wherever the script is.
    struct stat cwd;
    const char rel[] = "#!plain\n";
    check(sys(NR_chdir, "/tmp/x") == 0 && put("/tmp/rel", rel, sizeof rel - 1, 0755) == 0 && run("/tmp/rel", AS_ROOT) == ROOT, "a script's relative interpreter");
    check(sys(NR_fchmodat2, AT_FDCWD, "", 0711, AT_EMPTY_PATH) == 0 && mode_of("/tmp/x") == 0711, "fchmodat2 on the working directory, AT_EMPTY_PATH");
    check(sys(NR_fchmodat2, AT_FDCWD, "", 0755, 0) == -ENOENT && sys(NR_fchmodat2, AT_FDCWD, 0, 0755, 0) == -EFAULT, "... without it ENOENT, and no path at all EFAULT");
    sys(NR_fchmodat2, AT_FDCWD, "/tmp/x", 0755, 0);
    i64 plain = sys(NR_openat, AT_FDCWD, "/tmp/x/plain", O_RDONLY);
    check(sys(NR_fchownat, plain, 0, 0, 0, AT_EMPTY_PATH) == -EFAULT && sys(NR_linkat, plain, 0, AT_FDCWD, "/tmp/x/linked", AT_EMPTY_PATH) == -EFAULT, "fchownat and linkat with a descriptor and no path at all: EFAULT");
    sys(NR_close, plain);
    check(sys(NR_fchownat, AT_FDCWD, 0, 1000, 1000, AT_EMPTY_PATH) == -EFAULT && sys(NR_newfstatat, AT_FDCWD, "/tmp/x", &cwd, 0) == 0 && cwd.uid == 0, "fchownat with no path at all changes nothing");
    check(child(CHMOD_CWD, "", 0) == 0, "a directory's owner without search permission: chmod by its empty path, not by \".\"");
    sys(NR_chdir, "/");
    check(sys(NR_fchmodat2, AT_FDCWD, "/tmp/x/plain", 0700, AT_SYMLINK_NOFOLLOW) == 0 && mode_of("/tmp/x/plain") == 0700, "fchmodat2 not following a link, on a file");
    check(sys(NR_fchmodat2, AT_FDCWD, "/tmp/x/link", 0755, AT_SYMLINK_NOFOLLOW) == -EOPNOTSUPP && mode_of("/tmp/x/plain") == 0700, "... on a link: EOPNOTSUPP");
    i64 pfd = sys(NR_openat, AT_FDCWD, "/tmp/x/plain", O_RDONLY | O_CLOEXEC);
    check(sys(NR_fchmodat2, pfd, "", 0755, AT_EMPTY_PATH) == 0 && mode_of("/tmp/x/plain") == 0755, "fchmodat2 on a descriptor, AT_EMPTY_PATH");
    check(sys(NR_fchmodat2, AT_FDCWD, "/tmp/x/plain", 0755, 1) == -EINVAL, "fchmodat2 with an unknown flag: EINVAL");
    sys(NR_close, pfd);
    check(helper("/tmp/x/w5", 04755) == 0 && setcap("/tmp/x/w5", RUN_AS, sizeof RUN_AS) == 0 && child(WRITE, "/tmp/x/w5", AS_ROOT) == 0,
          "root writes its set-uid program with capabilities");
    check(mode_of("/tmp/x/w5") == 04755 && !has_caps("/tmp/x/w5"), "... CAP_FSETID keeps set-uid, the capabilities go anyway");
    check(helper("/tmp/x/w6", 0755) == 0 && setcap("/tmp/x/w6", RUN_AS, sizeof RUN_AS) == 0 && sys(NR_fchownat, AT_FDCWD, "/tmp/x/w6", 0, 0, 0) == 0 && !has_caps("/tmp/x/w6"),
          "chown takes capabilities away, even to the same owner");

    puts_(failures ? "SOME CHECKS FAILED\n" : "all checks passed\n");
    return failures;
}

void cstart(void) { sys(NR_exit_group, cmain()); }
__asm__(".global _start\n_start:\n bl cstart\n");
