// Wine unixlib: userfaultfd async write-protect + PAGEMAP_SCAN over title
// memory views (memfd mappings Wine cannot write-watch). Loaded by
// victory.exe (VICTORY_VIEW_SCAN=1), called through __wine_unix_call_dispatcher.
// Each entry: NTSTATUS fn(void *args). Args are plain structs, see below.
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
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
// Registration cost split (under mu): UFFDIO_REGISTER, UFFDIO_WRITEPROTECT, calls of each.
static uint64_t t_reg_ns, t_wp_ns, n_reg_io, n_wp_io;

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
  uint64_t t0 = now_ns();
  int rc = ioctl(uffd, UFFDIO_REGISTER, &r), e = errno;
  uint64_t t1 = now_ns();
  t_reg_ns += t1 - t0; n_reg_io++;
  if (rc) return -e;
  struct uffdio_writeprotect w = {.range = {a, len}, .mode = UFFDIO_WRITEPROTECT_MODE_WP};
  rc = ioctl(uffd, UFFDIO_WRITEPROTECT, &w); e = errno;
  t_wp_ns += now_ns() - t1; n_wp_io++;
  return rc ? -e : 0;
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
// Without PM_SCAN_CHECK_WPASYNC the kernel skips VMAs that are not WP-async
// registered (with it, the first such VMA fails the whole call with EPERM
// after the pages of the VMAs before it were already reset: writes lost).
static long pscan(uint64_t a, uint64_t b, struct page_region *out, uint64_t cap, int reset, uint64_t *walk_end) {
  struct pm_scan_arg s; memset(&s, 0, sizeof s); s.size = sizeof s;
  s.flags = reset ? PM_SCAN_WP_MATCHING : 0;
  s.start = a; s.end = b; s.vec = (uintptr_t)out; s.vec_len = cap;
  s.category_mask = PAGE_IS_WRITTEN; s.return_mask = PAGE_IS_WRITTEN;
  long n = ioctl(pmap, PAGEMAP_SCAN, &s);
  if (n < 0) return -errno;
  *walk_end = s.walk_end;
  return n;
}
// The parts of [a, b) that are not WP-allowed (not registered, replaced, or
// not mapped). Decided per VMA, so nearly free over allowed memory.
static long pprobe(uint64_t a, uint64_t b, struct page_region *out, uint64_t cap, uint64_t *walk_end) {
  struct pm_scan_arg s; memset(&s, 0, sizeof s); s.size = sizeof s;
  s.start = a; s.end = b; s.vec = (uintptr_t)out; s.vec_len = cap;
  s.category_mask = PAGE_IS_WPALLOWED; s.category_inverted = PAGE_IS_WPALLOWED; s.return_mask = PAGE_IS_WPALLOWED;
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


// register_many: ranges sorted and merged where they touch (one ioctl pair per
// merged run; a run that fails falls back to its pieces), under one lock.
struct many_reg_args { uint64_t ranges, n, total_bytes, ns, bad, merged, ns_register, ns_wp; int32_t err, pad; };
static int cmp_rng(const void *x, const void *y) { const uint64_t *a = x, *b = y; return a[0] < b[0] ? -1 : a[0] > b[0]; }
static NTSTATUS f_register_many(void *p) {
  struct many_reg_args *x = p;
  uint64_t t = now_ns();
  uint64_t (*in)[2] = (void *)(uintptr_t)x->ranges;
  size_t n = x->n;
  x->bad = 0; x->merged = 0; x->err = 0;
  uint64_t (*tmp)[2] = n ? malloc(n * sizeof *tmp) : 0;
  if (n && !tmp) { x->err = -ENOMEM; return STATUS_FAIL; }
  memcpy(tmp, in, n * sizeof *tmp);
  qsort(tmp, n, sizeof *tmp, cmp_rng);
  pthread_mutex_lock(&mu);
  uint64_t r0 = t_reg_ns, w0 = t_wp_ns;
  for (size_t i = 0; i < n;) {
    uint64_t a = tmp[i][0], b = tmp[i][0] + tmp[i][1];
    size_t k = i + 1;
    while (k < n && tmp[k][0] <= b) { if (tmp[k][0] + tmp[k][1] > b) b = tmp[k][0] + tmp[k][1]; k++; }
    x->merged++;
    if (uffd < 0) { x->err = -EBADF; x->bad += b - a; }
    else {
      int e = reg1(a, b - a);
      if (!e) reg_add(a, b);
      else for (size_t j = i; j < k; j++) { int e2 = do_register(tmp[j][0], tmp[j][1], &x->bad); if (e2) x->err = e2; }
    }
    i = k;
  }
  x->ns_register = t_reg_ns - r0; x->ns_wp = t_wp_ns - w0;
  x->total_bytes = reg_bytes();
  pthread_mutex_unlock(&mu);
  free(tmp);
  x->ns = now_ns() - t;
  return x->err ? STATUS_FAIL : STATUS_SUCCESS;
}

// scan_many: walks the given ranges (which should be registered; the caller
// merges touching ones), no lock, callable from several threads. Parts that
// are not WP-allowed any more are skipped by the kernel (no bits lost) and
// reported in gaps (struct page_region array, probed per range first, a few
// ms at most). Stops when out is full: resume is where to continue (0 when
// done). lost: bytes whose scan failed.
struct many_scan_args { uint64_t ranges, n, out, cap, reset, probe, regions, resume, scanned, ns, lost, calls, invalid, gaps, gaps_cap, gaps_n, ns_probe; int32_t err, pad; };
static NTSTATUS f_scan_many(void *p) {
  struct many_scan_args *x = p;
  uint64_t t = now_ns();
  uint64_t (*in)[2] = (void *)(uintptr_t)x->ranges;
  struct page_region *out = (struct page_region *)(uintptr_t)x->out;
  struct page_region *gaps = (struct page_region *)(uintptr_t)x->gaps;
  uint64_t n = 0, gn = 0, probe_ns = 0;
  x->regions = x->scanned = x->lost = x->calls = x->resume = x->invalid = x->gaps_n = x->ns_probe = 0; x->err = 0;
  if (uffd < 0) { x->err = -EBADF; return STATUS_FAIL; }
  // probe: all the ranges first (a resumed call does not repeat it).
  for (uint64_t i = 0; x->probe && gaps && i < x->n; i++) {
    uint64_t t0 = now_ns(), from = in[i][0], b = in[i][1];
    while (from < b) {
      uint64_t walk = b;
      x->calls++;
      long r = pprobe(from, b, gaps + gn, x->gaps_cap - gn, &walk);
      if (r < 0) break;
      for (long k = 0; k < r; k++) x->invalid += gaps[gn + k].end - gaps[gn + k].start;
      gn += r;
      if (walk >= b || walk <= from || gn >= x->gaps_cap) break;
      from = walk;
    }
    probe_ns += now_ns() - t0;
  }
  for (uint64_t i = 0; i < x->n; i++) {
    uint64_t a = in[i][0], b = in[i][1];
    while (a < b) {
      if (n >= x->cap) { x->resume = a; goto done; }
      uint64_t walk = b;
      x->calls++;
      long r = pscan(a, b, out + n, x->cap - n, x->reset != 0, &walk);
      if (r < 0) { x->lost += b - a; break; }
      n += r; x->scanned += walk - a;
      if (walk < b) { x->resume = walk; goto done; }
      a = b;
    }
  }
done:
  x->regions = n; x->gaps_n = gn; x->ns_probe = probe_ns;
  __atomic_add_fetch(&lost_total, x->lost, __ATOMIC_RELAXED);
  x->ns = now_ns() - t;
  return STATUS_SUCCESS;
}

// stats: the C-side registry and the registration cost split.
struct stats_args { uint64_t ranges, bytes, ns_register, ns_wp, n_register, n_wp, lost; };
static NTSTATUS f_stats(void *p) {
  struct stats_args *x = p;
  pthread_mutex_lock(&mu);
  x->ranges = nreg; x->bytes = reg_bytes();
  x->ns_register = t_reg_ns; x->ns_wp = t_wp_ns; x->n_register = n_reg_io; x->n_wp = n_wp_io;
  pthread_mutex_unlock(&mu);
  x->lost = lost_total;
  return STATUS_SUCCESS;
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

  // register_many merges touching ranges; scan_many across an unregistered gap.
  {
    const size_t L = 4 * BLK;
    int fd2 = memfd_create("victory_uffd_test2", 0);
    char *C = MAP_FAILED;
    if (fd2 >= 0 && !ftruncate(fd2, L)) C = mmap(0, L, PROT_READ | PROT_WRITE, MAP_SHARED, fd2, 0);
    if (C != MAP_FAILED) {
      uint64_t in[3][2] = {{(uintptr_t)C + BLK, BLK}, {(uintptr_t)C, BLK}, {(uintptr_t)C + 3 * BLK, BLK}};
      struct many_reg_args ra = {.ranges = (uintptr_t)in, .n = 3};
      pthread_mutex_unlock(&mu); // (the calls take it themselves)
      NTSTATUS st = f_register_many(&ra);
      CHECK(10, st == 0 && ra.merged == 2 && ra.total_bytes >= 3 * BLK);
      C[BLK + PG] = 1; C[2 * BLK + PG] = 1; C[3 * BLK + 5 * PG] = 1;
      uint64_t sr[1][2] = {{(uintptr_t)C, (uintptr_t)C + L}};
      struct page_region rr[8], gp[4];
      struct many_scan_args sa = {.ranges = (uintptr_t)sr, .n = 1, .out = (uintptr_t)rr, .cap = 8, .reset = 1, .probe = 1, .gaps = (uintptr_t)gp, .gaps_cap = 4};
      st = f_scan_many(&sa);
      // The gap (block 2, plain mapping) is skipped without losing block 1's write, and reported.
      CHECK(11, st == 0 && sa.lost == 0 && sa.invalid == BLK && sa.gaps_n == 1 && gp[0].start == (uintptr_t)C + 2 * BLK && sa.regions == 2 && rr[0].start == (uintptr_t)C + BLK + PG && rr[1].start == (uintptr_t)C + 3 * BLK + 5 * PG);
      sa.probe = 0; sa.regions = 0;
      st = f_scan_many(&sa);
      CHECK(12, st == 0 && sa.regions == 0 && sa.gaps_n == 0); // reset worked, no probe
      uint64_t two[2][2] = {{(uintptr_t)C, (uintptr_t)C + 2 * BLK}, {(uintptr_t)C + 3 * BLK, (uintptr_t)C + L}};
      C[PG] = 1; C[3 * BLK + 9 * PG] = 1;
      struct many_scan_args sb = {.ranges = (uintptr_t)two, .n = 2, .out = (uintptr_t)rr, .cap = 1, .reset = 1};
      uint64_t got2 = 0; int lp = 0;
      do { st = f_scan_many(&sb); got2 += sb.regions; if (sb.resume) { two[0][0] = sb.resume; two[0][1] = (uintptr_t)C + L; sb.n = 1; } lp++; } while (sb.resume && lp < 10);
      CHECK(13, got2 == 2);
      pthread_mutex_lock(&mu);
      uint64_t a = (uintptr_t)C, l2 = L;
      do_unregister(a, l2);
      munmap(C, L);
    }
    if (fd2 >= 0) close(fd2);
  }
  // Gap test: [reg][plain][reg][hole][reg] of one memfd (also mapped a second time, unregistered):
  // one reset scan over all of it loses nothing; the plain mapping and the hole are reported;
  // registered memory never touched is not a gap, and a write to it is seen.
  {
    const size_t L = 5 * BLK;
    int fd3 = memfd_create("victory_uffd_test3", 0);
    char *D = MAP_FAILED, *E = MAP_FAILED;
    if (fd3 >= 0 && !ftruncate(fd3, L)) { D = mmap(0, L, PROT_READ | PROT_WRITE, MAP_SHARED, fd3, 0); E = mmap(0, L, PROT_READ | PROT_WRITE, MAP_SHARED, fd3, 0); }
    if (D != MAP_FAILED && E != MAP_FAILED) {
      munmap(D + 3 * BLK, BLK);
      uint64_t bad3 = 0;
      do_register((uintptr_t)D, BLK, &bad3); do_register((uintptr_t)D + 2 * BLK, BLK, &bad3); do_register((uintptr_t)D + 4 * BLK, BLK, &bad3);
      D[PG] = 1; D[BLK + PG] = 1; D[2 * BLK + 7 * PG] = 1; D[4 * BLK + 15 * PG] = 1; E[3 * PG] = 1;
      struct page_region rr[8], gp[8];
      uint64_t sr[1][2] = {{(uintptr_t)D, (uintptr_t)D + L}};
      pthread_mutex_unlock(&mu);
      struct many_scan_args sa = {.ranges = (uintptr_t)sr, .n = 1, .out = (uintptr_t)rr, .cap = 8, .reset = 1, .probe = 1, .gaps = (uintptr_t)gp, .gaps_cap = 8};
      NTSTATUS st = f_scan_many(&sa);
      CHECK(14, st == 0 && sa.lost == 0 && sa.regions == 3 && rr[0].start == (uintptr_t)D + PG && rr[1].start == (uintptr_t)D + 2 * BLK + 7 * PG && rr[2].start == (uintptr_t)D + 4 * BLK + 15 * PG
                && sa.gaps_n >= 1 && sa.invalid >= BLK && gp[0].start == (uintptr_t)D + BLK);
      // fresh, never touched, registered: no gap; the first write is seen.
      int fd4 = memfd_create("victory_uffd_test4", 0);
      char *F = MAP_FAILED;
      if (fd4 >= 0 && !ftruncate(fd4, 2 * BLK)) F = mmap(0, 2 * BLK, PROT_READ | PROT_WRITE, MAP_SHARED, fd4, 0);
      if (F != MAP_FAILED) {
        uint64_t bad4 = 0;
        pthread_mutex_lock(&mu); do_register((uintptr_t)F, 2 * BLK, &bad4); pthread_mutex_unlock(&mu);
        uint64_t fr[1][2] = {{(uintptr_t)F, (uintptr_t)F + 2 * BLK}};
        struct many_scan_args sf = {.ranges = (uintptr_t)fr, .n = 1, .out = (uintptr_t)rr, .cap = 8, .reset = 1, .probe = 1, .gaps = (uintptr_t)gp, .gaps_cap = 8};
        f_scan_many(&sf);
        long clean = sf.regions;
        F[BLK + 3 * PG] = 1;
        f_scan_many(&sf);
        CHECK(15, sf.invalid == 0 && clean == 0 && sf.regions == 1 && rr[0].start == (uintptr_t)F + BLK + 3 * PG);
        pthread_mutex_lock(&mu); do_unregister((uintptr_t)F, 2 * BLK); pthread_mutex_unlock(&mu);
        munmap(F, 2 * BLK);
      }
      if (fd4 >= 0) close(fd4);
      pthread_mutex_lock(&mu);
      do_unregister((uintptr_t)D, L);
    }
    if (D != MAP_FAILED) munmap(D, L);
    if (E != MAP_FAILED) munmap(E, L);
    if (fd3 >= 0) close(fd3);
  }
out:
  if (A != MAP_FAILED) { do_unregister((uintptr_t)A, len); munmap(A, len); }
  if (B != MAP_FAILED) { do_unregister((uintptr_t)B, len); munmap(B, len); }
  close(fd);
  pthread_mutex_unlock(&mu);
  return x->failed || x->err ? STATUS_FAIL : STATUS_SUCCESS;
}


// DEBUG call 8: maps lines + pagemap flags of [addr, addr+64K)
struct dbg_args { uint64_t addr, out, cap, len; };
static NTSTATUS f_debug(void *p) {
  struct dbg_args *x = p; char *o = (char *)(uintptr_t)x->out; size_t n = 0, cap = x->cap;
  FILE *f = fopen("/proc/self/maps", "r"); char line[512];
  while (f && fgets(line, sizeof line, f)) {
    unsigned long a, b; if (sscanf(line, "%lx-%lx", &a, &b) != 2) continue;
    if (b <= x->addr || a >= x->addr + BLK) continue;
    n += snprintf(o + n, cap - n, "    maps: %s", line);
  }
  if (f) fclose(f);
  struct page_region r[16]; struct pm_scan_arg s; memset(&s, 0, sizeof s); s.size = sizeof s;
  s.start = x->addr; s.end = x->addr + BLK; s.vec = (uintptr_t)r; s.vec_len = 16;
  s.category_mask = 0; s.return_mask = PAGE_IS_WPALLOWED | PAGE_IS_WRITTEN | PAGE_IS_FILE | PAGE_IS_PRESENT | PAGE_IS_SWAPPED | PAGE_IS_PFNZERO;
  long k = ioctl(pmap, PAGEMAP_SCAN, &s);
  if (k < 0) n += snprintf(o + n, cap - n, "    pagemap_scan err %d\n", errno);
  for (long i = 0; i < k; i++) {
    uint64_t c = r[i].categories;
    n += snprintf(o + n, cap - n, "    pm +%lxK..+%lxK: %s%s%s%s%s%s\n", (unsigned long)((r[i].start - x->addr) >> 10), (unsigned long)((r[i].end - x->addr) >> 10),
      c & PAGE_IS_WPALLOWED ? "WPALLOWED " : "", c & PAGE_IS_WRITTEN ? "WRITTEN " : "", c & PAGE_IS_FILE ? "FILE " : "", c & PAGE_IS_PRESENT ? "PRESENT " : "", c & PAGE_IS_SWAPPED ? "SWAPPED " : "", c & PAGE_IS_PFNZERO ? "PFNZERO " : "");
  }
  x->len = n; return STATUS_SUCCESS;
}

// Index = call code: 0 init, 1 register, 2 unregister, 3 scan, 4 self_test, 5 register_many, 6 scan_many, 7 stats.
typedef NTSTATUS (*unixlib_entry_t)(void *args);
const unixlib_entry_t __wine_unix_call_funcs[] = { f_init, f_register, f_unregister, f_scan, f_self_test, f_register_many, f_scan_many, f_stats, f_debug };
