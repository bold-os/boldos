/* qhelper: the small helper programs qualify.sh needs, in one POSIX C file (no node, no python).
 *
 *   qhelper dummy <marker>             HTTP on 127.0.0.1:$PORT; answers "pid <pid>". The marker is
 *                                      only there so the gate can pgrep instances. LOG_EVERY_MS > 0
 *                                      prints a LOG_BYTES-wide "tick pid=<pid> <epoch ms> xxx" line
 *                                      that often. Exits 0 on SIGTERM.
 *   qhelper server                     HTTP on the inherited $LISTEN_FD, else a bind on 127.0.0.1:18601.
 *                                      Answers "pid <pid> req <n>". Writes "\n" to fd 3 and closes it
 *                                      (s6 readiness), ticks every second, exits 0 on SIGTERM.
 *   qhelper load <secs> <port>         Sequential HTTP load. Prints one JSON line:
 *                                      {"ok","fail","errs":{<ERRNAME>:n},"maxMs","pids":["<pid>"]}
 *   qhelper svc                        The integration test service (PORT or LISTEN_FD, HANG_AFTER_MS for /health).
 *   qhelper now                        Print the epoch time in ms.
 *   qhelper write <file> <kb>          Rewrite the first <kb> KiB of <file> and fsync it, 4 times a second,
 *                                      forever (the guard's disk-write budget test). SIGTERM ends it.
 *   qhelper bind-store <sock> <port> <s6-fdholder-store>
 *                                      Bind+listen on 127.0.0.1:<port>, dup2 onto fd 0, then exec
 *                                      s6-fdholder-store <sock> tcp:<port>.
 *
 * Build: cc -Wall -Wextra qhelper.c -o qhelper
 */
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <arpa/inet.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static long now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_REALTIME, &t);
  return (long)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static void die(const char *what) {
  perror(what);
  exit(1);
}

static int listen_on(int port) {
  struct sockaddr_in a = {0};
  int one = 1, s = socket(AF_INET, SOCK_STREAM, 0);
  if (s < 0) die("socket");
  setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
  a.sin_family = AF_INET;
  a.sin_port = htons((unsigned short)port);
  a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  if (bind(s, (struct sockaddr *)&a, sizeof a) < 0) die("bind");
  if (listen(s, 511) < 0) die("listen");
  return s;
}

static void set_timeouts(int fd, int secs) {
  struct timeval tv = {secs, 0};
  setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
  setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
}

static volatile sig_atomic_t stop;
static void on_term(int sig) { (void)sig; stop = 1; }

static void install_signals(void) {
  struct sigaction sa = {0};
  sa.sa_handler = on_term; /* no SA_RESTART: poll/accept return EINTR so the loop sees `stop` */
  sigaction(SIGTERM, &sa, NULL);
  signal(SIGPIPE, SIG_IGN);
}

/* One line to stdout. stdout is non-blocking: if s6-log stops reading (full disk) the line is dropped
 * and the service keeps serving, like a runtime with an async stdout. */
static void say(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
#include <stdarg.h>
static void say(const char *fmt, ...) {
  char buf[4096];
  va_list ap;
  va_start(ap, fmt);
  int n = vsnprintf(buf, sizeof buf, fmt, ap);
  va_end(ap);
  if (n > (int)sizeof buf - 1) n = (int)sizeof buf - 1;
  if (n > 0) { ssize_t r = write(1, buf, (size_t)n); (void)r; }
}

/* The shared HTTP loop. tick_ms > 0 prints a tick line; `server` selects the server flavour. */
static long g_hang_ms = -1, g_t0, g_n; /* svc: HANG_AFTER_MS, start time, requests served */

#define POLL_CAP_MS 200

static int serve(int lfd, int server, long tick_ms, int pad) {
  long n = 0, next = now_ms() + tick_ms;
  int pid = (int)getpid();
  char *xs = malloc((size_t)pad + 1);
  if (!xs) die("malloc");
  memset(xs, 'x', (size_t)pad);
  xs[pad] = 0;
  fcntl(1, F_SETFL, fcntl(1, F_GETFL) | O_NONBLOCK);
  while (!stop) {
    struct pollfd p = {lfd, POLLIN, 0};
    long wait = tick_ms > 0 ? next - now_ms() : POLL_CAP_MS;
    if (wait < 0) wait = 0;
    /* Capped: a SIGTERM that lands between the `stop` test and poll() is seen within POLL_CAP_MS. */
    int r = poll(&p, 1, wait > POLL_CAP_MS ? POLL_CAP_MS : (int)wait);
    if (r > 0) {
      int c = accept(lfd, NULL, NULL);
      if (c < 0 && errno != EINTR && errno != ECONNABORTED && errno != EAGAIN) {
        if (errno == EBADF || errno == ENOTSOCK || errno == EINVAL) { perror("accept"); return 1; } /* not a listening socket: never will be */
        usleep(50000); /* EMFILE and friends: do not spin */
      }
      if (c >= 0) {
        char req[1024], body[128], resp[512];
        set_timeouts(c, 1);
        size_t got = 0;
        for (;;) { /* up to the end of the header, or the cap, or the 1 s timeout; a SIGTERM must not cut a request in half */
          ssize_t k = read(c, req + got, sizeof req - 1 - got);
          if (k < 0 && errno == EINTR) continue;
          if (k <= 0) break;
          got += (size_t)k;
          req[got] = 0;
          if (strstr(req, "\r\n\r\n") || got >= sizeof req - 1) break;
        }
        if (got == 0) { close(c); continue; } /* a probe that sent nothing: not a request, no reply, not counted */
        req[got] = 0;
        if (g_hang_ms >= 0 && got >= 12 && !strncmp(req, "GET /health ", 12) && now_ms() - g_t0 > g_hang_ms)
          continue; /* hung but alive: keep the fd open, never answer */
        n++; g_n = n;
        if (server) snprintf(body, sizeof body, "pid %d req %ld\n", pid, n);
        else snprintf(body, sizeof body, "pid %d\n", pid);
        int len = snprintf(resp, sizeof resp,
          "HTTP/1.1 200 OK\r\nContent-Length: %zu\r\nConnection: close\r\n\r\n%s", strlen(body), body);
        ssize_t w = write(c, resp, (size_t)len); (void)w;
        close(c);
      }
    }
    if (tick_ms > 0 && now_ms() >= next) {
      if (server) say("tick pid=%d served=%ld\n", pid, n);
      else say("tick pid=%d %ld %s\n", pid, now_ms(), xs);
      next += tick_ms;
      if (next < now_ms()) next = now_ms() + tick_ms;
    }
  }
  return 0;
}

static long env_long(const char *name, long def) {
  const char *v = getenv(name);
  char *end;
  long n;
  if (!v || !*v) return def;
  errno = 0;
  n = strtol(v, &end, 10);
  if (errno || *end || end == v) { fprintf(stderr, "qhelper: %s=%s is not a number\n", name, v); exit(2); }
  return n;
}

/* A decimal argument in [lo, hi], else a usage exit. */
static long arg_num(const char *what, const char *v, long lo, long hi) {
  char *end;
  long n;
  errno = 0;
  n = strtol(v, &end, 10);
  if (errno || *end || end == v || n < lo || n > hi) { fprintf(stderr, "qhelper: %s must be a number from %ld to %ld, got \"%s\"\n", what, lo, hi, v); exit(2); }
  return n;
}

static int cmd_dummy(const char *marker) {
  int port = (int)env_long("PORT", 0);
  if (port <= 0) { fprintf(stderr, "dummy: PORT not set\n"); return 2; }
  install_signals();
  int l = listen_on(port);
  say("listening pid=%d port=%d %s\n", (int)getpid(), port, marker);
  return serve(l, 0, env_long("LOG_EVERY_MS", 0), (int)env_long("LOG_BYTES", 200));
}

static int cmd_server(void) {
  long fd = env_long("LISTEN_FD", -1);
  install_signals();
  if (fd >= 0 && fcntl((int)fd, F_GETFD) < 0) { fprintf(stderr, "server: LISTEN_FD=%ld is not open\n", fd); return 1; }
  int l = fd >= 0 ? (int)fd : listen_on(18601);
  say("listening pid=%d via %s%s\n", (int)getpid(), fd >= 0 ? "fd " : "bind", fd >= 0 ? getenv("LISTEN_FD") : "");
  { ssize_t w = write(3, "\n", 1); (void)w; close(3); } /* readiness; harmless if fd 3 is not open */
  int rc = serve(l, 1, 1000, 0);
  say("SIGTERM pid=%d, draining\n", (int)getpid());
  return rc;
}

/* The integration test's service: PORT or an inherited LISTEN_FD; "pid <pid> req <n>" on every path;
 * HANG_AFTER_MS=n makes /health never answer after n ms; drains on SIGTERM. No fd-3 readiness. */
static int cmd_svc(void) {
  long fd = env_long("LISTEN_FD", -1), port = env_long("PORT", 0);
  install_signals();
  g_t0 = now_ms();
  g_hang_ms = env_long("HANG_AFTER_MS", -1);
  if (fd < 0 && port <= 0) { fprintf(stderr, "svc: neither LISTEN_FD nor PORT set\n"); return 2; }
  if (fd >= 0 && fcntl((int)fd, F_GETFD) < 0) { fprintf(stderr, "svc: LISTEN_FD=%ld is not open\n", fd); return 1; }
  int l = fd >= 0 ? (int)fd : listen_on((int)port);
  if (fd >= 0) say("listening pid=%d via fd %ld\n", (int)getpid(), fd);
  else say("listening pid=%d via port %ld\n", (int)getpid(), port);
  int rc = serve(l, 1, 0, 0);
  say("SIGTERM pid=%d, draining after %ld requests\n", (int)getpid(), g_n);
  return rc;
}

static const char *errname(int e) {
  switch (e) {
    case ECONNREFUSED: return "ECONNREFUSED";
    case ECONNRESET: return "ECONNRESET";
    case EPIPE: return "EPIPE";
    case ETIMEDOUT: case EAGAIN: return "TIMEOUT";
    default: return "EOTHER";
  }
}

/* One request. Returns 0 and fills pid_out on success, else an errno-ish value. */
static int one_request(int port, char *pid_out, size_t cap) {
  struct sockaddr_in a = {0};
  char buf[2048];
  size_t len = 0;
  int s = socket(AF_INET, SOCK_STREAM, 0);
  if (s < 0) return errno;
  set_timeouts(s, 5);
  a.sin_family = AF_INET;
  a.sin_port = htons((unsigned short)port);
  a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  if (connect(s, (struct sockaddr *)&a, sizeof a) < 0) { int e = errno; close(s); return e; }
  const char *rq = "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
  if (write(s, rq, strlen(rq)) < 0) { int e = errno; close(s); return e; }
  for (;;) {
    ssize_t r = read(s, buf + len, sizeof buf - 1 - len);
    if (r < 0) { int e = errno; close(s); return e; }
    if (r == 0) break;
    len += (size_t)r;
    if (len >= sizeof buf - 1) break;
  }
  close(s);
  buf[len] = 0;
  char *body = strstr(buf, "\r\n\r\n");
  if (!body || strncmp(body + 4, "pid ", 4) != 0) return ECONNRESET; /* empty or cut reply */
  body += 8;
  size_t i = 0;
  while (body[i] >= '0' && body[i] <= '9' && i + 1 < cap) { pid_out[i] = body[i]; i++; }
  pid_out[i] = 0;
  return 0;
}

static int cmd_load(int secs, int port) {
  long ok = 0, fail = 0, maxms = 0, end = now_ms() + (long)secs * 1000;
  long errs[5] = {0};
  const char *names[5] = {"ECONNREFUSED", "ECONNRESET", "EPIPE", "TIMEOUT", "EOTHER"};
  static char pids[256][16];
  int npids = 0;
  signal(SIGPIPE, SIG_IGN);
  while (now_ms() < end) {
    char pid[16];
    long t0 = now_ms();
    int e = one_request(port, pid, sizeof pid);
    if (e == 0) {
      int k, seen = 0;
      ok++;
      if (now_ms() - t0 > maxms) maxms = now_ms() - t0;
      for (k = 0; k < npids; k++) if (!strcmp(pids[k], pid)) seen = 1;
      if (!seen && npids < 256) strcpy(pids[npids++], pid);
    } else {
      const char *nm = errname(e);
      int k;
      fail++;
      for (k = 0; k < 5; k++) if (!strcmp(names[k], nm)) errs[k]++;
    }
  }
  printf("{\"ok\":%ld,\"fail\":%ld,\"errs\":{", ok, fail);
  { int k, first = 1;
    for (k = 0; k < 5; k++) if (errs[k]) { printf("%s\"%s\":%ld", first ? "" : ",", names[k], errs[k]); first = 0; } }
  printf("},\"maxMs\":%ld,\"pids\":[", maxms);
  { int k; for (k = 0; k < npids; k++) printf("%s\"%s\"", k ? "," : "", pids[k]); }
  printf("]}\n");
  return 0;
}

static int cmd_write(const char *file, int kb) {
  static char buf[65536];
  int fd = open(file, O_WRONLY | O_CREAT, 0644);
  if (fd < 0) die("open");
  memset(buf, 'w', sizeof buf);
  for (;;) {
    int k;
    for (k = 0; k < kb; k += 64) {
      int n = (kb - k) >= 64 ? 65536 : (kb - k) * 1024;
      if (pwrite(fd, buf, (size_t)n, (off_t)k * 1024) < 0) die("pwrite");
    }
    if (fsync(fd) < 0) die("fsync");
    usleep(250000);
  }
  return 0;
}

static int cmd_bind_store(const char *sock, int port, const char *store) {
  char tcp[32];
  int s = listen_on(port);
  if (s != 0) {
    if (dup2(s, 0) < 0) die("dup2");
    close(s);
  }
  snprintf(tcp, sizeof tcp, "tcp:%d", port);
  execl(store, store, sock, tcp, (char *)NULL);
  die("exec s6-fdholder-store");
  return 1;
}

int main(int argc, char **argv) {
  setvbuf(stdout, NULL, _IOLBF, 0);
  if (argc >= 3 && !strcmp(argv[1], "dummy")) return cmd_dummy(argv[2]);
  if (argc >= 2 && !strcmp(argv[1], "server")) return cmd_server();
  if (argc >= 2 && !strcmp(argv[1], "svc")) return cmd_svc();
  if (argc >= 2 && !strcmp(argv[1], "now")) { printf("%ld\n", now_ms()); return 0; }
  if (argc >= 4 && !strcmp(argv[1], "load")) return cmd_load((int)arg_num("secs", argv[2], 0, 86400), (int)arg_num("port", argv[3], 1, 65535));
  if (argc >= 4 && !strcmp(argv[1], "write")) return cmd_write(argv[2], (int)arg_num("kb", argv[3], 1, 1048576));
  if (argc >= 5 && !strcmp(argv[1], "bind-store")) return cmd_bind_store(argv[2], (int)arg_num("port", argv[3], 1, 65535), argv[4]);
  fprintf(stderr, "usage: qhelper dummy <marker> | server | svc | now | load <secs> <port> | write <file> <kb> | bind-store <sock> <port> <store>\n");
  return 2;
}
