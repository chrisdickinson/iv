// What wcc's libc lacks that Porffor's runtime calls. Prototype quality.
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include <time.h>
#include <sys/random.h>
#include "sys/mman.h"
#include "dirent.h"

void *mmap(void *a, size_t n, int prot, int flags, int fd, off_t off) {
  (void)a; (void)prot; (void)flags; (void)fd; (void)off;
  void *p = calloc(1, n);
  return p ? p : MAP_FAILED;
}
int munmap(void *p, size_t n) { (void)n; free(p); return 0; }
int mprotect(void *p, size_t n, int prot) { (void)p; (void)n; (void)prot; return -1; }
int madvise(void *p, size_t n, int a) { (void)p; (void)n; (void)a; return 0; }
int dup(int fd) { return fd; }
int dup2(int from, int to) { (void)from; return to; }
int isatty(int fd) { (void)fd; return 0; }
long sysconf(int name) { (void)name; return 65536; }
int getentropy(void *buf, size_t n) { return getrandom(buf, n, 0) == (ssize_t)n ? 0 : -1; }
int nanosleep(const struct timespec *a, struct timespec *b) { (void)a; (void)b; return 0; }
void abort(void) { exit(134); }
void *__porf_frame(void) { volatile int x = 0; return (void *)&x; }
DIR *opendir(const char *p) { (void)p; return NULL; }
struct dirent *readdir(DIR *d) { (void)d; return NULL; }
int closedir(DIR *d) { (void)d; return 0; }

double trunc(double x) { return x < 0 ? ceil(x) : floor(x); }
double fmax(double a, double b) { return isnan(a) ? b : isnan(b) ? a : a > b ? a : b; }
double fmin(double a, double b) { return isnan(a) ? b : isnan(b) ? a : a < b ? a : b; }
int __porf_isnormal(double x) { return x == x && !isinf(x) && x != 0 && fabs(x) >= 2.2250738585072014e-308; }
double cbrt(double x) { if (x == 0 || isnan(x) || isinf(x)) return x; double y = x < 0 ? -pow(-x, 1.0 / 3) : pow(x, 1.0 / 3); return y - (y * y * y - x) / (3 * y * y); }
double expm1(double x) { if (fabs(x) < 1e-5) return x + x * x / 2 + x * x * x / 6; return exp(x) - 1; }
double log1p(double x) { if (fabs(x) < 1e-4) return x - x * x / 2 + x * x * x / 3; return log(1 + x); }
double hypot(double a, double b) { a = fabs(a); b = fabs(b); if (isinf(a) || isinf(b)) return INFINITY; if (a < b) { double t = a; a = b; b = t; } if (a == 0) return 0; double r = b / a; return a * sqrt(1 + r * r); }
double nearbyint(double x) { double r = round(x); if (fabs(x - trunc(x)) == 0.5) r = 2.0 * round(x / 2.0); return r; }
double nextafter(double x, double y) {
  if (isnan(x) || isnan(y)) return x + y;
  if (x == y) return y;
  union { double d; uint64_t u; } u = { x };
  if (x == 0) { u.u = 1; return y > 0 ? u.d : -u.d; }
  if ((x < y) == (x > 0)) u.u++; else u.u--;
  return u.d;
}
