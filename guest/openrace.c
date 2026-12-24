// Freestanding arm64: N threads race openat(O_RDWR|O_CREAT|O_NOFOLLOW|O_CLOEXEC,0644)
// on a file that does not exist yet (flags = SQLite's unixOpen for a main db).
// On Linux this can never return EEXIST: O_CREAT without O_EXCL is atomic open-or-create.
// Nor EACCES, though they aren't root: a file or directory is its maker's from the start.
typedef unsigned long u64; typedef long i64;
#define NR_futex 98
#define NR_mmap 222
#define NR_write 64
#define NR_exit_group 94
#define NR_clone 220
#define NR_openat 56
#define NR_close 57
#define NR_unlinkat 35
#define NR_mkdirat 34
#define NR_fchownat 54
#define NR_setresuid 147
#define NR_sched_yield 124
static i64 sys6(i64 n,i64 a,i64 b,i64 c,i64 d,i64 e,i64 f){
 register i64 x8 __asm__("x8")=n,x0 __asm__("x0")=a,x1 __asm__("x1")=b,x2 __asm__("x2")=c,x3 __asm__("x3")=d,x4 __asm__("x4")=e,x5 __asm__("x5")=f;
 __asm__ volatile("svc #0":"+r"(x0):"r"(x8),"r"(x1),"r"(x2),"r"(x3),"r"(x4),"r"(x5):"memory"); return x0;}
#define sys(...) sys6_(__VA_ARGS__,0,0,0,0,0,0)
#define sys6_(n,a,b,c,d,e,f,...) sys6(n,(i64)(a),(i64)(b),(i64)(c),(i64)(d),(i64)(e),(i64)(f))
void *memset(void *d,int c,u64 n){char*p=d;while(n--)*p++=(char)c;return d;}
static u64 slen(const char*s){u64 n=0;while(s[n])n++;return n;}
static void puts_(const char*s){sys(NR_write,1,s,slen(s));}
static void putn(long v){char b[24];int i=23;b[i]=0;if(v==0)b[--i]='0';int neg=v<0;if(neg)v=-v;while(v){b[--i]='0'+v%10;v/=10;}if(neg)b[--i]='-';puts_(b+i);}
#define CLONE_THREAD_FLAGS (0x100|0x200|0x400|0x800|0x10000|0x40000|0x200000)
static i64 spawn(void*st,void(*fn)(void*),void*arg,int*ctid){
 register i64 x0 __asm__("x0")=CLONE_THREAD_FLAGS,x1 __asm__("x1")=(i64)st,x2 __asm__("x2")=0,x3 __asm__("x3")=0,x4 __asm__("x4")=(i64)ctid,x8 __asm__("x8")=NR_clone;
 register void*x19 __asm__("x19")=(void*)fn; register void*x20 __asm__("x20")=arg;
 __asm__ volatile("svc #0\ncbnz x0,1f\nmov x0,x20\nblr x19\nmov x0,#0\nmov x8,#93\nsvc #0\n1:\n":"+r"(x0):"r"(x1),"r"(x2),"r"(x3),"r"(x4),"r"(x8),"r"(x19),"r"(x20):"memory","x30");
 return x0;}
static void join(volatile int*c){for(int v;(v=__atomic_load_n(c,__ATOMIC_ACQUIRE))!=0;)sys(NR_futex,c,0,v,0);}
#define NT 4
#define ROUNDS 5000
#define DIR_ROUNDS 2000
#define STACK 65536
#define O_FLAGS (02|0100|0400000|02000000) /* O_RDWR|O_CREAT|O_NOFOLLOW(aarch64=0100000)... set below */
static const char *PATH="/data/local/tmp/persistent.sqlite";
// Then all make this directory, and each a file in it.
static const char *DIR="/data/local/tmp/made", *IN_DIR[NT]={"/data/local/tmp/made/0","/data/local/tmp/made/1","/data/local/tmp/made/2","/data/local/tmp/made/3"};
static volatile long dir_ok, dir_bad, last_dir, made;
// Rounds that began with what the one before had made still there.
static long uncleared;
// Rounds in which not exactly one mkdir made the directory.
static long uneven;
static volatile int round_no, ready, finished;
static volatile long eexist_total, ok_total, other_total, last_other;
static int tids[NT];
// Waits for `v` to reach `n`: spinning, so that all start together, but not for long
// where there are fewer cores free than threads.
static void until(volatile int*v,int n){for(int i=0;__atomic_load_n(v,__ATOMIC_ACQUIRE)<n;i++)if(i>2000)sys(NR_sched_yield,0);}
static void worker(void*arg){
 // aarch64 asm-generic overrides: O_NOFOLLOW=0100000, O_DIRECTORY=040000; O_CLOEXEC=02000000; O_LARGEFILE=0400000
 long fl=02|0100|0100000|0400000|02000000;
 for(int r=1;r<=ROUNDS;r++){
  __atomic_fetch_add(&ready,1,__ATOMIC_SEQ_CST);
  until(&round_no,r);
  long fd=sys(NR_openat,-100,PATH,fl,0644);
  if(fd>=0){__atomic_fetch_add(&ok_total,1,__ATOMIC_SEQ_CST);sys(NR_close,fd);}
  else if(fd==-17)__atomic_fetch_add(&eexist_total,1,__ATOMIC_SEQ_CST);
  else {__atomic_fetch_add(&other_total,1,__ATOMIC_SEQ_CST);last_other=fd;}
  __atomic_fetch_add(&finished,1,__ATOMIC_SEQ_CST);
 }
 for(int r=ROUNDS+1;r<=ROUNDS+DIR_ROUNDS;r++){
  __atomic_fetch_add(&ready,1,__ATOMIC_SEQ_CST);
  until(&round_no,r);
  long d=sys(NR_mkdirat,-100,DIR,0700);
  if(d==0)__atomic_fetch_add(&made,1,__ATOMIC_SEQ_CST);
  long fd=d==0||d==-17?sys(NR_openat,-100,IN_DIR[(long)arg],fl,0600):d;
  if(fd>=0){__atomic_fetch_add(&dir_ok,1,__ATOMIC_SEQ_CST);sys(NR_close,fd);}
  else {__atomic_fetch_add(&dir_bad,1,__ATOMIC_SEQ_CST);last_dir=fd;}
  __atomic_fetch_add(&finished,1,__ATOMIC_SEQ_CST);
 }
}
int cmain(void){
 // An ordinary user's, as keystore2 is (1017), in a directory of its own.
 long user=sys(NR_fchownat,-100,"/data/local/tmp",1017,1017,0);
 if(user==0)user=sys(NR_setresuid,1017,1017,1017);
 char*st=(char*)sys(NR_mmap,0,(u64)STACK*NT,3,0x22,-1,0);
 if((i64)st<0&&(i64)st>-4096){puts_("SOME CHECKS FAILED: no stacks\n");return 1;}
 for(int i=0;i<NT;i++){tids[i]=1;if(spawn(st+(u64)STACK*(i+1),worker,(void*)(long)i,&tids[i])<0){puts_("SOME CHECKS FAILED: no thread\n");return 1;}}
 for(int r=1;r<=ROUNDS;r++){
  until(&ready,NT*r);
  if(sys(NR_unlinkat,-100,PATH,0)!=0&&r>1)uncleared++;
  __atomic_store_n(&round_no,r,__ATOMIC_RELEASE);
  until(&finished,NT*r);
 }
 for(int r=ROUNDS+1;r<=ROUNDS+DIR_ROUNDS;r++){
  until(&ready,NT*r);
  long left=0;
  for(int i=0;i<NT;i++)left|=sys(NR_unlinkat,-100,IN_DIR[i],0);
  left|=sys(NR_unlinkat,-100,DIR,0x200);
  if(left&&r>ROUNDS+1)uncleared++;
  long before=made;
  __atomic_store_n(&round_no,r,__ATOMIC_RELEASE);
  until(&finished,NT*r);
  if(made!=before+1)uneven++;
 }
 for(int i=0;i<NT;i++)join(&tids[i]);
 puts_("rounds=");putn(ROUNDS);puts_(" threads=");putn(NT);
 puts_(" ok=");putn(ok_total);puts_(" EEXIST=");putn(eexist_total);puts_(" other=");putn(other_total);puts_(" lastother=");putn(last_other);puts_("\n");
 puts_("in a new directory: ok=");putn(dir_ok);puts_(" failed=");putn(dir_bad);puts_(" last=");putn(last_dir);puts_(" made=");putn(made);puts_(" uneven=");putn(uneven);puts_(" uncleared=");putn(uncleared);puts_(" as a user=");putn(user);puts_("\n");
 int bad=user||eexist_total||other_total||dir_bad||dir_ok!=(long)NT*DIR_ROUNDS||uneven||uncleared;
 puts_(bad?"SOME CHECKS FAILED\n":"all checks passed\n");
 return bad;
}
void __attribute__((noreturn)) cstart(void){sys(NR_exit_group,cmain());__builtin_unreachable();}
__asm__(".global _start\n_start:\n bl cstart\n");
