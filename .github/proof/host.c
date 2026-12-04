#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <signal.h>
#include <string.h>
#include <unistd.h>
#include <spawn.h>
#include <sys/wait.h>
#include <pthread.h>
#include <time.h>
extern void start_work(int);
extern char **environ;
static volatile unsigned long hits;
static void on_chld(int s) { hits++; }
static void *spawner(void *arg) {
    char *argv[] = {"/bin/true", NULL};
    time_t end = time(NULL) + atoi(getenv("SECS") ? getenv("SECS") : "20");
    while (time(NULL) < end) {
        pid_t p;
        posix_spawn(&p, "/bin/true", NULL, NULL, argv, environ);
        int st; waitpid(p, &st, 0);
    }
    return NULL;
}
int main(int argc, char **argv) {
    int onstack = argc > 1 && !strcmp(argv[1], "onstack");
    struct sigaction sa; memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_chld;
    sa.sa_flags = SA_RESTART | (onstack ? SA_ONSTACK : 0);
    sigaction(SIGCHLD, &sa, NULL);
    start_work(64);
    usleep(300000);
    /* keep SIGCHLD off the main + spawner threads so it lands on Go threads, as it does
       when the main thread is already busy with a pending signal */
    sigset_t m; sigemptyset(&m); sigaddset(&m, SIGCHLD);
    pthread_sigmask(SIG_BLOCK, &m, NULL);
    pthread_t t[4];
    for (int i = 0; i < 4; i++) pthread_create(&t[i], NULL, spawner, NULL);
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    printf("%s survived, sigchld handler ran %lu times\n", onstack ? "onstack" : "plain", hits);
    return 0;
}
