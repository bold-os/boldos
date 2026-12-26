/* labrow: the one program of the lab package `labpool` (docs/app-move-vm-test.md). VM test only, never shipped.
 * Each row writes down which ids the kernel gives it, so the check does not depend on what BoldOS says about itself.
 *
 *   labrow server <port> <data dir> <session dir>   listen on 127.0.0.1, answer "ok"; each second read the session
 *                                                   row's link.json and append to from-hub.log (hub to cell)
 *   labrow tick <name> <data dir> <seconds>         a timer's run: write the ids, stay <seconds>, exit
 *   labrow session <session dir>                    the owner's session row: write link.json each second
 *   labrow ids <name>                               print the ids and exit
 */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static void ids(FILE *f, const char *row) {
    gid_t g[64];
    int n = getgroups(64, g);
    fprintf(f, "{\"row\":\"%s\",\"ts\":%ld,\"pid\":%d,\"uid\":%u,\"euid\":%u,\"gid\":%u,\"egid\":%u,\"groups\":[", row,
            (long)time(NULL), getpid(), getuid(), geteuid(), getgid(), getegid());
    for (int i = 0; i < n; i++) fprintf(f, "%s%u", i ? "," : "", g[i]);
    fprintf(f, "],\"root_again\":%s}\n", setuid(0) == 0 ? "true" : "false");
    fflush(f);
}

static int note(const char *dir, const char *row) {
    char p[1024];
    snprintf(p, sizeof p, "%s/who-%s.jsonl", dir, row);
    FILE *f = fopen(p, "a");
    if (!f) { fprintf(stderr, "labrow: %s: %s\n", p, strerror(errno)); return 1; }
    ids(f, row);
    return fclose(f) != 0;
}

/* 0, or the errno of the step that failed. */
static int read_link(const char *cell) {
    char p[1024], b[256];
    snprintf(p, sizeof p, "%s/link.json", cell);
    int fd = open(p, O_RDONLY | O_NOFOLLOW);
    if (fd < 0) return errno;
    ssize_t n = read(fd, b, sizeof b);
    int e = n > 0 ? 0 : (n < 0 ? errno : ENODATA);
    close(fd);
    return e;
}
static int add_line(const char *cell) {
    char p[1024], b[64];
    snprintf(p, sizeof p, "%s/from-hub.log", cell);
    int fd = open(p, O_WRONLY | O_APPEND | O_CREAT | O_NOFOLLOW, 0600);
    if (fd < 0) return errno;
    int n = snprintf(b, sizeof b, "%ld\n", (long)time(NULL));
    int e = write(fd, b, (size_t)n) == n ? 0 : errno;
    close(fd);
    return e;
}

static int server(int port, const char *data, const char *cell) {
    if (note(data, "labpool-hub")) return 1;
    int s = socket(AF_INET, SOCK_STREAM, 0), on = 1;
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons((unsigned short)port);
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on);
    if (s < 0 || bind(s, (struct sockaddr *)&a, sizeof a) || listen(s, 16)) { perror("labrow: listen"); return 1; }
    char p[1024];
    snprintf(p, sizeof p, "%s/hub-to-cell.jsonl", data);
    time_t last = 0;
    for (;;) {
        struct pollfd pf = {s, POLLIN, 0};
        if (poll(&pf, 1, 1000) > 0) {
            int c = accept(s, NULL, NULL);
            if (c >= 0) {
                static const char r[] = "HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok";
                (void)!write(c, r, sizeof r - 1);
                close(c);
            }
        }
        time_t now = time(NULL);
        if (now != last) {
            last = now;
            FILE *f = fopen(p, "a");
            if (f) {
                fprintf(f, "{\"ts\":%ld,\"uid\":%u,\"read\":%d,\"write\":%d}\n", (long)now, getuid(), read_link(cell), add_line(cell));
                fclose(f);
            }
        }
    }
}

static int session(const char *cell) {
    char p[1024], t[1024];
    snprintf(p, sizeof p, "%s/link.json", cell);
    snprintf(t, sizeof t, "%s/link.json.new", cell);
    if (note(cell, "labpool-cell")) return 1;
    for (;; sleep(1)) {
        FILE *f = fopen(t, "w");
        if (!f) { perror("labrow: link.json"); return 1; }
        fprintf(f, "{\"ts\":%ld,\"uid\":%u}\n", (long)time(NULL), getuid());
        if (fclose(f) || rename(t, p)) { perror("labrow: link.json"); return 1; }
    }
}

int main(int c, char **v) {
    signal(SIGPIPE, SIG_IGN);
    if (c == 5 && !strcmp(v[1], "server")) return server(atoi(v[2]), v[3], v[4]);
    if (c == 5 && !strcmp(v[1], "tick")) { int e = note(v[3], v[2]); sleep((unsigned)atoi(v[4])); return e; }
    if (c == 3 && !strcmp(v[1], "session")) return session(v[2]);
    if (c == 3 && !strcmp(v[1], "ids")) { ids(stdout, v[2]); return 0; }
    fprintf(stderr, "usage: labrow server|tick|session|ids ...\n");
    return 64;
}
