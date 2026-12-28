#define _DEFAULT_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static uint64_t monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(125);
    }
    return (uint64_t)ts.tv_sec * UINT64_C(1000000000) + (uint64_t)ts.tv_nsec;
}
static double timeval_ms(struct timeval x) {
    return (double)x.tv_sec * 1000.0 + (double)x.tv_usec / 1000.0;
}
int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr, "usage: wait4_exec stats.json timeout-seconds command [args...]\n");
        return 125;
    }
    char *end = NULL;
    unsigned long timeout = strtoul(argv[2], &end, 10);
    if (!end || *end || timeout == 0 || timeout > 120) return 125;
    const uint64_t start = monotonic_ns();
    pid_t child = fork();
    if (child < 0) { perror("fork"); return 125; }
    if (child == 0) {
        (void)setpgid(0, 0);
        execvp(argv[3], &argv[3]);
        perror("execvp");
        _exit(127);
    }
    (void)setpgid(child, child);
    int status = 0, timed_out = 0;
    struct rusage usage = {0};
    for (;;) {
        pid_t result = wait4(child, &status, WNOHANG, &usage);
        if (result == child) break;
        if (result < 0 && errno != EINTR) { perror("wait4"); return 125; }
        if (monotonic_ns() - start >= (uint64_t)timeout * UINT64_C(1000000000)) {
            timed_out = 1;
            (void)kill(-child, SIGKILL);
            (void)kill(child, SIGKILL);
            do { result = wait4(child, &status, 0, &usage); } while (result < 0 && errno == EINTR);
            if (result != child) { perror("wait4 timeout"); return 125; }
            break;
        }
        struct timespec pause = {0, 1000000};
        nanosleep(&pause, NULL);
    }
    const uint64_t finish = monotonic_ns();
    int returncode = WIFEXITED(status) ? WEXITSTATUS(status) :
                     WIFSIGNALED(status) ? -WTERMSIG(status) : 125;
    FILE *stats = fopen(argv[1], "w");
    if (!stats) { perror("stats"); return 125; }
    int written = fprintf(stats,
        "{\"returncode\":%d,\"timed_out\":%s,\"wall_ms\":%.6f,"
        "\"peak_rss_kib\":%ld,\"user_cpu_ms\":%.6f,\"system_cpu_ms\":%.6f}\n",
        returncode, timed_out ? "true" : "false", (double)(finish - start) / 1000000.0,
        usage.ru_maxrss, timeval_ms(usage.ru_utime), timeval_ms(usage.ru_stime));
    if (written < 0 || fclose(stats) != 0) return 125;
    return returncode == 0 ? 0 : 125;
}
