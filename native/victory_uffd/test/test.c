// Guard path vs uffd-wp tracking on a shared section view, under Wine.
#include <windows.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>

#define BLK 65536ull
#define PG 4096ull
#define SZ (16ull << 20)

typedef LONG (NTAPI *Query)(HANDLE, const void *, int, void *, SIZE_T, SIZE_T *);
typedef LONG (*Dispatch)(uint64_t, unsigned, void *);
typedef PVOID (WINAPI *VA2)(HANDLE, PVOID, SIZE_T, ULONG, ULONG, void *, ULONG);
typedef PVOID (WINAPI *MVF3)(HANDLE, HANDLE, PVOID, ULONG64, SIZE_T, ULONG, ULONG, void *, ULONG);

static Dispatch disp; static uint64_t lib;
static LONG call(unsigned c, void *a) { return disp(lib, c, a); }

struct init_args { uint64_t features; int32_t err, pad; };
struct reg_args { uint64_t base, len, total, ns, bad; int32_t err, pad; };
struct scan_args { uint64_t base, len, out, cap, reset, regions, resume, scanned, ns, lost; int32_t err, pad; };
struct dbg_args { uint64_t addr, out, cap, len; };
struct pr { uint64_t start, end, cat; };

static char *V1, *V2;
static volatile LONG faults;

static LONG CALLBACK veh(EXCEPTION_POINTERS *ep) {
  EXCEPTION_RECORD *r = ep->ExceptionRecord;
  if (r->ExceptionCode == EXCEPTION_ACCESS_VIOLATION && r->NumberParameters >= 2 && r->ExceptionInformation[0] == 1) {
    uintptr_t at = r->ExceptionInformation[1] & ~(BLK - 1);
    DWORD old;
    InterlockedIncrement(&faults);
    if (VirtualProtect((void *)at, BLK, PAGE_READWRITE, &old)) return EXCEPTION_CONTINUE_EXECUTION;
  }
  return EXCEPTION_CONTINUE_SEARCH;
}

static void reg(char *p) { struct reg_args a = {(uintptr_t)p, BLK}; LONG s = call(1, &a); if (s) printf("  register fail %lx err %d\n", s, a.err); }
// returns number of written pages in the block (all scans reset)
static int scan(char *p, int reset, int *first) {
  struct pr out[64]; struct scan_args a = {(uintptr_t)p, BLK, (uintptr_t)out, 64, (uint64_t)reset};
  LONG s = call(3, &a);
  if (s) { printf("  scan fail %lx err %d\n", s, a.err); return -1; }
  int pages = 0; if (first) *first = -1;
  for (uint64_t i = 0; i < a.regions; i++) { pages += (out[i].end - out[i].start) / PG; if (first && *first < 0) *first = (out[i].start - (uintptr_t)p) / PG; }
  return pages;
}
static void dbg(const char *what, char *p) {
  static char buf[8192]; struct dbg_args a = {(uintptr_t)p, (uintptr_t)buf, sizeof buf};
  buf[0] = 0; call(8, &a); buf[a.len] = 0;
  printf("  [%s] %p\n%s", what, p, buf);
}
// Full check of a block: scan view1 (reset), view2 (reset), then both again.
static void report(const char *name, int b) {
  char *p1 = V1 + b * BLK, *p2 = V2 + b * BLK; int f1, f2;
  int w1 = scan(p1, 1, &f1), w2 = scan(p2, 1, &f2);
  int r1 = scan(p1, 1, 0), r2 = scan(p2, 1, 0);
  printf("%s: view1 written pages=%d (first pg %d)  view2 written pages=%d (first pg %d)  | after reset: v1=%d v2=%d | faults so far %ld\n", name, w1, f1, w2, f2, r1, r2, faults);
}
static void prot(char *p, DWORD np) { DWORD old; if (!VirtualProtect(p, BLK, np, &old)) printf("  VirtualProtect fail %lu\n", GetLastError()); }

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IONBF, 0);
  HMODULE nt = GetModuleHandleA("ntdll.dll");
  Query q = (Query)GetProcAddress(nt, "NtQueryVirtualMemory");
  wchar_t path[600]; GetModuleFileNameW(0, path, 600);
  wchar_t *sl = wcsrchr(path, L'\\'); wcscpy(sl + 1, L"victory_uffd.so");
  wchar_t nm[700]; wsprintfW(nm, L"\\??\\%s", path);
  struct { USHORT l, m; const wchar_t *b; } us = {(USHORT)(wcslen(nm) * 2), (USHORT)(wcslen(nm) * 2 + 2), nm};
  uint64_t out[2] = {0};
  LONG st = q((HANDLE)-1, &us, 1002, out, 16, 0);
  if (st) { printf("load fail %lx\n", st); return 1; }
  lib = out[1];
  disp = *(Dispatch *)GetProcAddress(nt, "__wine_unix_call_dispatcher");
  struct init_args ia = {0}; printf("init %lx features %llx\n", call(0, &ia), (unsigned long long)ia.features);

  AddVectoredExceptionHandler(1, veh);
  HANDLE sec = CreateFileMappingW(INVALID_HANDLE_VALUE, 0, PAGE_READWRITE | SEC_COMMIT, 0, (DWORD)SZ, 0);
  HMODULE kb = LoadLibraryA("kernelbase.dll");
  VA2 va2 = (VA2)GetProcAddress(kb, "VirtualAlloc2"); MVF3 mvf3 = (MVF3)GetProcAddress(kb, "MapViewOfFile3");
  void *ph = va2(GetCurrentProcess(), 0, SZ, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, 0, 0);
  V1 = mvf3(sec, GetCurrentProcess(), ph, 0, SZ, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, 0, 0);
  V2 = MapViewOfFile(sec, FILE_MAP_WRITE, 0, 0, SZ);
  printf("V1 %p (placeholder+MapViewOfFile3)  V2 %p (MapViewOfFile)\n", V1, V2);
  if (!V1 || !V2) return 1;
  // touch every page so the shmem pages are populated (title memory is)
  if (argc < 2) for (uint64_t o = 0; o < SZ; o += PG) V1[o] = 0; else printf("NO PRETOUCH\n");
  // block 0..: each case its own block. register both views for the block.
#define R(b) do { reg(V1 + (b) * BLK); reg(V2 + (b) * BLK); } while (0)
#define W1(b, pg) (V1[(b) * BLK + (pg) * PG + 7] = 1)
#define W2(b, pg) (V2[(b) * BLK + (pg) * PG + 7] = 1)

  R(0); report("baseline (registered, no write)   ", 0);
  R(1); W1(1, 3); report("A plain write via v1, pg3          ", 1);
  R(2); W2(2, 5); report("A' plain write via v2, pg5         ", 2);

  R(3); prot(V1 + 3 * BLK, PAGE_READONLY); dbg("B before write (RO)", V1 + 3 * BLK); long f0 = faults; W1(3, 4);
  printf("  faults during B write: %ld\n", faults - f0); dbg("B after write+VEH", V1 + 3 * BLK); dbg("B v2 alias", V2 + 3 * BLK);
  report("B guard RO, write v1 (fault+VEH RW)", 3);

  prot(V1 + 4 * BLK, PAGE_READONLY); R(4); f0 = faults; W1(4, 6);
  printf("  faults: %ld\n", faults - f0); report("C1 guard BEFORE register, write v1    ", 4);
  R(5); prot(V1 + 5 * BLK, PAGE_READONLY); f0 = faults; W1(5, 6);
  printf("  faults: %ld\n", faults - f0); report("C2 guard AFTER register, write v1     ", 5);

  R(6); prot(V1 + 6 * BLK, PAGE_READONLY); f0 = faults; W2(6, 2);
  printf("  faults on v2 write (expect 0): %ld\n", faults - f0); report("D guard v1, write via v2 (alias)      ", 6);
  // D2: guard v1, write v1 (faults), check v2 too was reported above? covered by B (v2 count)

  R(7); prot(V1 + 7 * BLK, PAGE_READONLY); prot(V1 + 7 * BLK, PAGE_READWRITE); report("F RO then RW, no write               ", 7);

  // E: repeated cycles on block 8
  R(8);
  for (int fr = 1; fr <= 3; fr++) {
    char nmb[64]; sprintf(nmb, "E frame %d guard, write v1 pg%d", fr, fr);
    prot(V1 + 8 * BLK, PAGE_READONLY); f0 = faults; W1(8, fr);
    printf("  faults: %ld\n", faults - f0);
    if (fr == 2) dbg("E frame2 after write", V1 + 8 * BLK);
    report(nmb, 8);
  }
  // E2: guard but write nothing in frame 2 -> nothing; then write w/o guard
  prot(V1 + 8 * BLK, PAGE_READONLY); report("E frame 4 guard, no write            ", 8);
  prot(V1 + 8 * BLK, PAGE_READWRITE); W1(8, 9); report("E frame 5 guard opened manually, write", 8);

  // G: kernel writes (ReadFile)
  HANDLE hf = CreateFileA("gtest.bin", GENERIC_READ | GENERIC_WRITE, 0, 0, CREATE_ALWAYS, 0, 0);
  char junk[PG]; memset(junk, 0x5a, sizeof junk); DWORD n; WriteFile(hf, junk, sizeof junk, &n, 0); CloseHandle(hf);
  hf = CreateFileA("gtest.bin", GENERIC_READ, 0, 0, OPEN_EXISTING, 0, 0);
  R(9); SetFilePointer(hf, 0, 0, FILE_BEGIN); BOOL ok = ReadFile(hf, V1 + 9 * BLK + 2 * PG, PG, &n, 0);
  printf("  ReadFile unguarded ok=%d n=%lu\n", ok, n); report("G1 ReadFile into unguarded v1 pg2     ", 9);
  R(10); prot(V1 + 10 * BLK, PAGE_READONLY); f0 = faults; SetFilePointer(hf, 0, 0, FILE_BEGIN);
  ok = ReadFile(hf, V1 + 10 * BLK + 2 * PG, PG, &n, 0);
  printf("  ReadFile guarded ok=%d n=%lu err=%lu faults=%ld\n", ok, n, GetLastError(), faults - f0);
  dbg("G2 after", V1 + 10 * BLK); report("G2 ReadFile into guarded v1 pg2       ", 10);
  CloseHandle(hf); DeleteFileA("gtest.bin");
  printf("done\n");
  return 0;
}
