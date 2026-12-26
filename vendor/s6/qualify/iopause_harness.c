/* iopause regression harness for skarnet/skalibs#10 (vendor/s6/qualify.sh stage 2).
 *
 * The macOS select() backend used to report a readable fd as IOPAUSE_READ = POLLIN|POLLHUP.
 * POLLHUP is also in IOPAUSE_EXCEPT, so s6-svscan (and s6-ipcserverd) treated every readable
 * fd as an exception and died. This program asserts:
 *   1. a plain readable pipe has no IOPAUSE_EXCEPT bit in revents (the #10 regression);
 *   2. a real hangup (writer closed) is still seen: the fd is reported readable and read() is 0;
 *   3. data followed by a hangup: readable, the byte comes out, then EOF.
 * Each case runs through iopause_ (the backend the build picked) and iopause_select directly.
 * --simulate-10 wraps select() to re-create the bug (a self-test of this harness).
 * Exit 0 = all pass; 1 = a case failed. Build: cc -I OUT/include harness.c OUT/lib/libskarnet.a
 */
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <skalibs/iopause.h>
#include <skalibs/tai.h>

static int failures = 0;

static void check(int ok, char const *backend, char const *what, short revents)
{
  printf("  %s  %-7s %s (revents=0x%x)\n", ok ? "ok  " : "FAIL", backend, what, (unsigned)revents);
  if (!ok) failures++;
}

/* Wait up to 2 s for readability on fd; returns the revents seen (0 on timeout/error). */
static short wait_read(iopause_func_ref f, int fd)
{
  iopause_fd x = { .fd = fd, .events = IOPAUSE_READ, .revents = 0 };
  tain now, deadline;
  tain_now(&now);
  tain_addsec(&deadline, &now, 2);
  int r = (*f)(&x, 1, &deadline, &now);
  if (r < 0) { printf("  iopause error: %s\n", strerror(errno)); return 0; }
  return r ? x.revents : 0;
}

static void run(iopause_func_ref f, char const *name)
{
  int p[2];
  char c;
  short rv;

  /* 1. readable pipe, writer still open */
  if (pipe(p) < 0) { perror("pipe"); failures++; return; }
  if (write(p[1], "x", 1) != 1) { perror("write"); failures++; return; }
  rv = wait_read(f, p[0]);
  check(rv & POLLIN, name, "readable pipe is reported readable", rv);
  check(!(rv & IOPAUSE_EXCEPT), name, "readable pipe has no IOPAUSE_EXCEPT bit (#10)", rv);
  close(p[0]); close(p[1]);

  /* 2. hangup only: writer closed, nothing buffered */
  if (pipe(p) < 0) { perror("pipe"); failures++; return; }
  close(p[1]);
  rv = wait_read(f, p[0]);
  check(rv & IOPAUSE_READ, name, "hangup is still seen (readable/HUP)", rv);
  check(read(p[0], &c, 1) == 0, name, "  ... and read() returns EOF", rv);
  close(p[0]);

  /* 3. data then hangup */
  if (pipe(p) < 0) { perror("pipe"); failures++; return; }
  if (write(p[1], "y", 1) != 1) { perror("write"); failures++; return; }
  close(p[1]);
  rv = wait_read(f, p[0]);
  check(rv & IOPAUSE_READ, name, "data+hangup is reported readable", rv);
  check(read(p[0], &c, 1) == 1 && c == 'y' && read(p[0], &c, 1) == 0, name, "  ... byte, then EOF", rv);
  close(p[0]);
}

/* --simulate-10: the stock skalibs 2.15/2.16 select() behaviour (readable → POLLIN|POLLHUP),
   so the gate can prove this harness catches #10 even after the patch is dropped upstream. */
static int iopause_sim10(iopause_fd *x, unsigned int n, tain const *d, tain const *s)
{
  int r = iopause_select(x, n, d, s);
  for (unsigned int i = 0 ; r > 0 && i < n ; i++) if (x[i].revents & POLLIN) x[i].revents |= POLLHUP;
  return r;
}

int main(int argc, char **argv)
{
  char const *picked = iopause_ == &iopause_select ? "select" : iopause_ == &iopause_poll ? "poll" : "ppoll";
  if (argc > 1 && !strcmp(argv[1], "--simulate-10"))
  {
    printf("iopause_ backend: simulated #10 (select + POLLHUP on readable)\n");
    run(&iopause_sim10, "sim10");
    printf("%s\n", failures ? "HARNESS FAIL" : "HARNESS PASS");
    return failures ? 1 : 0;
  }
  printf("iopause_ backend: %s\n", picked);
  run(iopause_, "iopause_");
  run(&iopause_select, "select");
  printf("%s\n", failures ? "HARNESS FAIL" : "HARNESS PASS");
  return failures ? 1 : 0;
}
