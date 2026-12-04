#include <stddef.h>
#include <time.h>
#include <alloca.h>
void abort(void);
double trunc(double); double fmax(double, double); double fmin(double, double);
#define isnormal(x) __porf_isnormal(x)
int __porf_isnormal(double);
#ifndef CLOCK_MONOTONIC
#define CLOCK_MONOTONIC 1
#endif
int nanosleep(const struct timespec *, struct timespec *);
#define __builtin_frame_address(n) ((void*)__porf_frame())
void *__porf_frame(void);
#define __builtin_alloca alloca
double cbrt(double); double expm1(double); double log1p(double); double hypot(double, double);
double nearbyint(double); double nextafter(double, double);
int dup(int); int dup2(int, int); int isatty(int); long sysconf(int);
#define _SC_PAGESIZE 30
#define _Static_assert(c, m)
int getentropy(void *, size_t);
