// tmpfile and mkstemps, which wasi-libc lacks, under the /tmp preopen.
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
static unsigned counter;
FILE *tmpfile(void) {
  char name[64];
  for (;;) {
    snprintf(name, sizeof name, "/tmp/wcc-%u.tmp", counter++);
    int fd = open(name, O_RDWR | O_CREAT | O_EXCL, 0600);
    if (fd >= 0) { unlink(name); return fdopen(fd, "w+"); }
  }
}
int mkstemps(char *tmpl, int suffixlen) {
  size_t n = strlen(tmpl);
  char *x = tmpl + n - suffixlen - 6;
  for (;;) {
    char six[7];
    snprintf(six, sizeof six, "%06u", counter++ % 1000000);
    memcpy(x, six, 6);
    int fd = open(tmpl, O_RDWR | O_CREAT | O_EXCL, 0600);
    if (fd >= 0) return fd;
  }
}
