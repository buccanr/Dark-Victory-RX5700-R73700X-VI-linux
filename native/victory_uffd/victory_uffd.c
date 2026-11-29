// Wine unixlib: userfaultfd async write-protect + PAGEMAP_SCAN over title
// memory views (memfd mappings Wine cannot write-watch). Loaded by
// victory.exe (VICTORY_VIEW_SCAN=1), called through __wine_unix_call_dispatcher.
// Each entry: NTSTATUS fn(void *args). Args are plain structs, see below.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/fs.h>
#include <linux/userfaultfd.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

typedef int32_t NTSTATUS;
#define STATUS_SUCCESS 0
#define STATUS_FAIL ((NTSTATUS)0xC0000001)
#define PG 4096ul
#define BLK 65536ul

static int uffd = -1, pmap = -1;
static uint64_t features;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
// Registered ranges, sorted, disjoint, coalesced.
struct rng { uint64_t a, b; };
static struct rng *reg; static size_t nreg, capreg;
static uint64_t lost_total;

static uint64_t now_ns(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000ull + t.tv_nsec; }

static int reg_reserve(void) {
  if (nreg + 2 <= capreg) return 0;
  size_t c = capreg ? capreg * 2 : 1024;
  struct rng *n = realloc(reg, c * sizeof *n);
  if (!n) return -1;
  reg = n; capreg = c; return 0;
}
// Remove [a,b) from the registry.
static void reg_cut(uint64_t a, uint64_t b) {
  if (reg_reserve()) return;
  size_t i = 0;
  while (i < nreg && reg[i].b <= a) i++;
  while (i < nreg && reg[i].a < b) {
    struct rng r = reg[i];
    if (r.a < a && r.b > b) { memmove(reg + i + 2, reg + i + 1, (nreg - i - 1) * sizeof *reg); reg[i] = (struct rng){r.a, a}; reg[i + 1] = (struct rng){b, r.b}; nreg++; return; }
    if (r.a < a) { reg[i].b = a; i++; }
    else if (r.b > b) { reg[i].a = b; return; }
    else { memmove(reg + i, reg + i + 1, (nreg - i - 1) * sizeof *reg); nreg--; }
  }
}
static void reg_add(uint64_t a, uint64_t b) {
  reg_cut(a, b);
  if (reg_reserve()) return;
  size_t i = 0;
  while (i < nreg && reg[i].a < a) i++;
  memmove(reg + i + 1, reg + i, (nreg - i) * sizeof *reg);
  reg[i] = (struct rng){a, b}; nreg++;
  if (i + 1 < nreg && reg[i + 1].a == b) { reg[i].b = reg[i + 1].b; memmove(reg + i + 1, reg + i + 2, (nreg - i - 2) * sizeof *reg); nreg--; }
  if (i > 0 && reg[i - 1].b == a) { reg[i - 1].b = reg[i].b; memmove(reg + i, reg + i + 1, (nreg - i - 1) * sizeof *reg); nreg--; }
}
static uint64_t reg_bytes(void) { uint64_t n = 0; for (size_t i = 0; i < nreg; i++) n += reg[i].b - reg[i].a; return n; }

static int do_init(uint64_t *feat) {
  if (uffd >= 0) { *feat = features; return 0; }
  int u = syscall(SYS_userfaultfd, O_CLOEXEC | O_NONBLOCK | UFFD_USER_MODE_ONLY);
  if (u < 0) return -errno;
  struct uffdio_api api = {.api = UFFD_API, .features = UFFD_FEATURE_WP_ASYNC | UFFD_FEATURE_WP_UNPOPULATED | UFFD_FEATURE_WP_HUGETLBFS_SHMEM};
  if (ioctl(u, UFFDIO_API, &api)) { int e = -errno; close(u); return e; }
  int p = open("/proc/self/pagemap", O_RDONLY | O_CLOEXEC);
  if (p < 0) { int e = -errno; close(u); return e; }
  uffd = u; pmap = p; features = api.features; *feat = features;
  return 0;
}
static int reg1(uint64_t a, uint64_t len) {
  struct uffdio_register r = {.range = {a, len}, .mode = UFFDIO_REGISTER_MODE_WP};
  if (ioctl(uffd, UFFDIO_REGISTER, &r)) return -errno;
  struct uffdio_writeprotect w = {.range = {a, len}, .mode = UFFDIO_WRITEPROTECT_MODE_WP};
  if (ioctl(uffd, UFFDIO_WRITEPROTECT, &w)) return -errno;
  return 0;
}
// Registers [a, a+len); by 64 KiB pieces if the whole range fails (holes).
static int do_register(uint64_t a, uint64_t len, uint64_t *bad) {
  if (uffd < 0) return -EBADF;
  int e = reg1(a, len);
  if (!e) { reg_add(a, a + len); return 0; }
  int last = e;
  for (uint64_t p = a; p < a + len; p += BLK) {
    uint64_t n = a + len - p < BLK ? a + len - p : BLK;
    if (reg1(p, n)) { *bad += n; last = -errno; } else reg_add(p, p + n);
  }
  return *bad ? last : 0;
}
static void do_unregister(uint64_t a, uint64_t len) {
  if (uffd >= 0) { struct uffdio_range r = {a, len}; ioctl(uffd, UFFDIO_UNREGISTER, &r); }
  reg_cut(a, a + len);
}
static long pscan(uint64_t a, uint64_t b, struct page_region *out, uint64_t cap, int reset, uint64_t *walk_end) {
  struct pm_scan_arg s; memset(&s, 0, sizeof s); s.size = sizeof s;
  s.flags = reset ? PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC : PM_SCAN_CHECK_WPASYNC;
  s.start = a; s.end = b; s.vec = (uintptr_t)out; s.vec_len = cap;
  s.category_mask = PAGE_IS_WRITTEN; s.return_mask = PAGE_IS_WRITTEN;
  long n = ioctl(pmap, PAGEMAP_SCAN, &s);
  if (n < 0) return -errno;
  *walk_end = s.walk_end;
  return n;
}

struct init_args { uint64_t features; int32_t err, pad; };
struct reg_args { uint64_t base, len; uint64_t total_bytes, ns, bad; int32_t err, pad; };
// Scans [base, base+len) clipped to registered ranges. Regions are written
// into out (struct page_region: start, end, categories; 24 bytes). Stops when
// out is full: resume is where to continue (base+len when done).
struct scan_args {
  uint64_t base, len, out, cap, reset;
  uint64_t regions, resume, scanned, ns, lost;
  int32_t err, pad;
};
struct test_args { uint64_t passed, failed; uint64_t features; int32_t err, step; };

static NTSTATUS f_init(void *p) {
  struct init_args *x = p;
  pthread_mutex_lock(&mu);
  int e = do_init(&x->features);
  pthread_mutex_unlock(&mu);
  x->err = e;
  return e ? STATUS_FAIL : STATUS_SUCCESS;
}
static NTSTATUS f_register(void *p) {
  struct reg_args *x = p;
  uint64_t t = now_ns();
  pthread_mutex_lock(&mu);
  x->bad = 0;
  int e = do_register(x->base, x->len, &x->bad);
  x->total_bytes = reg_bytes();
  pthread_mutex_unlock(&mu);
  x->ns = now_ns() - t; x->err = e;
  return e ? STATUS_FAIL : STATUS_SUCCESS;
}
static NTSTATUS f_unregister(void *p) {
  struct reg_args *x = p;
  uint64_t t = now_ns();
  pthread_mutex_lock(&mu);
  do_unregister(x->base, x->len);
  x->total_bytes = reg_bytes();
  pthread_mutex_unlock(&mu);
  x->ns = now_ns() - t; x->err = 0;
  return STATUS_SUCCESS;
}
static int do_scan(struct scan_args *x) {
  struct page_region *out = (struct page_region *)(uintptr_t)x->out;
  uint64_t end = x->base + x->len, n = 0, cur = x->base;
  x->regions = 0; x->scanned = 0; x->lost = 0; x->resume = end;
  if (uffd < 0) return -EBADF;
  for (size_t i = 0; i < nreg && cur < end;) {
    if (reg[i].b <= cur) { i++; continue; }
    uint64_t a = reg[i].a > cur ? reg[i].a : cur, b = reg[i].b < end ? reg[i].b : end;
    if (a >= end) break;
    if (n >= x->cap) { x->resume = a; break; }
    uint64_t walk = b;
    long r = pscan(a, b, out + n, x->cap - n, x->reset, &walk);
    if (r < 0) {
      // Something in the piece is not registered any more (the mapping was
      // replaced): by 64 KiB pieces, dropping those that fail.
      for (uint64_t p = a; p < b; p += BLK) {
        uint64_t q = p + BLK < b ? p + BLK : b, w = q;
        if (n >= x->cap) { x->resume = p; goto done; }
        long k = pscan(p, q, out + n, x->cap - n, x->reset, &w);
        if (k < 0) { x->lost += q - p; reg_cut(p, q); }
        else { n += k; x->scanned += w - p; if (w < q) { x->resume = w; goto done; } }
      }
      cur = b; i = 0; continue; // registry changed: restart the walk at cur
    }
    n += r; x->scanned += walk - a;
    if (walk < b) { x->resume = walk; break; }
    cur = b;
  }
done:
  x->regions = n;
  lost_total += x->lost;
  return 0;
}
static NTSTATUS f_scan(void *p) {
  struct scan_args *x = p;
  uint64_t t = now_ns();
  pthread_mutex_lock(&mu);
  int e = do_scan(x);
  pthread_mutex_unlock(&mu);
  x->ns = now_ns() - t; x->err = e;
  return e ? STATUS_FAIL : STATUS_SUCCESS;
}

// Self test, all on the unix side: a memfd mapped twice; per-mapping bits,
// reset, a protection cycle (the guards' VirtualProtect), a kernel write.
#define CHECK(bit, cond) do { if (cond) x->passed |= 1ull << (bit); else x->failed |= 1ull << (bit); } while (0)
static long tscan(char *b, size_t len, struct page_region *r, int n, int reset) {
  struct scan_args s = {.base = (uintptr_t)b, .len = len, .out = (uintptr_t)r, .cap = n, .reset = reset};
  if (do_scan(&s)) return -1;
  return s.regions;
}
static NTSTATUS f_self_test(void *p) {
  struct test_args *x = p;
  x->passed = x->failed = 0; x->err = 0; x->step = 0;
  pthread_mutex_lock(&mu);
  int e = do_init(&x->features);
  if (e) { x->err = e; x->step = 1; pthread_mutex_unlock(&mu); return STATUS_FAIL; }
  const size_t len = 16 * PG;
  int fd = memfd_create("victory_uffd_test", 0);
  if (fd < 0 || ftruncate(fd, len)) { x->err = -errno; x->step = 2; if (fd >= 0) close(fd); pthread_mutex_unlock(&mu); return STATUS_FAIL; }
  char *A = mmap(0, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  char *B = mmap(0, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  if (A == MAP_FAILED || B == MAP_FAILED) { x->err = -errno; x->step = 3; goto out; }
  uint64_t bad = 0;
  if ((e = do_register((uintptr_t)A, len, &bad)) || (e = do_register((uintptr_t)B, len, &bad))) { x->err = e; x->step = 4; goto out; }
  struct page_region r[16];
  CHECK(0, tscan(A, len, r, 16, 1) == 0 && tscan(B, len, r, 16, 1) == 0); // clean after registering
  B[5 * PG + 7] = 1;
  long nb = tscan(B, len, r, 16, 1);
  CHECK(1, nb == 1 && r[0].start == (uintptr_t)B + 5 * PG && r[0].end == r[0].start + PG); // seen through B
  CHECK(2, tscan(A, len, r, 16, 1) == 0); // not through A (per mapping)
  CHECK(3, tscan(B, len, r, 16, 1) == 0); // reset worked
  A[2 * PG] = 1; B[3 * PG] = 1;
  CHECK(4, tscan(A, len, r, 16, 0) == 1 && tscan(A, len, r, 16, 0) == 1); // no reset: stays
  CHECK(5, tscan(A, len, r, 16, 1) == 1 && tscan(A, len, r, 16, 1) == 0);
  tscan(B, len, r, 16, 1);
  mprotect(A, len, PROT_READ); mprotect(A, len, PROT_READ | PROT_WRITE);
  CHECK(6, tscan(A, len, r, 16, 1) == 0); // protection cycle alone writes nothing
  mprotect(A, len, PROT_READ); mprotect(A, len, PROT_READ | PROT_WRITE);
  A[9 * PG] = 1;
  long na = tscan(A, len, r, 16, 1);
  CHECK(7, na == 1 && r[0].start == (uintptr_t)A + 9 * PG); // write after a protection cycle
  int pf[2];
  if (!pipe(pf)) {
    if (write(pf[1], "x", 1) == 1 && read(pf[0], A + 12 * PG, 1) == 1) { long k = tscan(A, len, r, 16, 1); CHECK(8, k == 1 && r[0].start == (uintptr_t)A + 12 * PG); }
    close(pf[0]); close(pf[1]);
  }
  for (size_t i = 0; i < len; i += 2 * PG) A[i] = 1; // 8 separate pages: vec overflow resumes
  struct scan_args s = {.base = (uintptr_t)A, .len = len, .out = (uintptr_t)r, .cap = 3, .reset = 1};
  uint64_t got = 0; int loops = 0;
  do { do_scan(&s); got += s.regions; s.base = s.resume; s.len = (uintptr_t)A + len - s.resume; loops++; } while (s.resume < (uintptr_t)A + len && loops < 20);
  CHECK(9, got == 8 && loops >= 3);
out:
  if (A != MAP_FAILED) { do_unregister((uintptr_t)A, len); munmap(A, len); }
  if (B != MAP_FAILED) { do_unregister((uintptr_t)B, len); munmap(B, len); }
  close(fd);
  pthread_mutex_unlock(&mu);
  return x->failed || x->err ? STATUS_FAIL : STATUS_SUCCESS;
}

// Index = call code: 0 init, 1 register, 2 unregister, 3 scan, 4 self_test.
typedef NTSTATUS (*unixlib_entry_t)(void *args);
const unixlib_entry_t __wine_unix_call_funcs[] = { f_init, f_register, f_unregister, f_scan, f_self_test };
