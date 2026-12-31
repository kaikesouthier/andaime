/* The clock of one try, which its test can move: `robot.later(days=15)`.
 *
 * Every program of the try reads this before its C library (LD_PRELOAD). The file that $CLOCK names says when the clock was
 * moved and how far, so all of them see the same time at the same moment, also those that go on running. What was
 * written into a file before a move keeps its time and is that much older after it. Times on a clock that only counts
 * on (CLOCK_MONOTONIC) stay as they are, and so does how long a program sleeps.
 *
 * A program that asks the kernel past the C library, as Go's do, is not reached.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <pthread.h>
#include <semaphore.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>
#include <utime.h>

#define SEC 1000000000LL
#define MOVES 64
/* What counts on from the start of the machine is far below this, what the clock on the wall says is above. */
#define A_DATE 1000000000LL

/* The next one of this name: that of the C library. */
#define NEXT(name) ({ static __typeof__(&name) next; if (!next) next = dlsym(RTLD_NEXT, #name); next; })

/* When it was moved, in the time of the machine, and how far. The first with `at` 0 ends the list. */
struct move { int64_t at, by; };

static const struct move *moves(void) {
    static const struct move none[1];
    static const struct move *all;
    if (!all) {
        const char *name = getenv("CLOCK");
        int file = name ? open(name, O_RDONLY | O_CLOEXEC) : -1;
        void *seen = file < 0 ? MAP_FAILED : mmap(NULL, MOVES * sizeof(struct move), PROT_READ, MAP_SHARED, file, 0);
        if (file >= 0) close(file);
        all = seen == MAP_FAILED ? none : seen;
    }
    return all;
}

/* What the clock of the try says when that of the machine says `t`. */
static int64_t later(int64_t t) {
    int64_t by = 0;
    for (const struct move *m = moves(); m->at && m->at <= t; m++) by += m->by;
    return t + by;
}

/* The other way: when the clock of the try says `t`. A time that was passed over is the moment of the move. */
static int64_t machine(int64_t t) {
    for (const struct move *m = moves(); m->at && t >= m->at; m++) {
        t -= m->by;
        if (t < m->at) return m->at;
    }
    return t;
}

static void move(struct timespec *t, int64_t (*to)(int64_t)) {
    if (t->tv_sec < A_DATE) return;
    int64_t at = to(t->tv_sec * SEC + t->tv_nsec);
    t->tv_sec = at / SEC;
    t->tv_nsec = at % SEC;
}

static struct timespec moved(const struct timespec *t, int64_t (*to)(int64_t)) {
    struct timespec at = *t;
    move(&at, to);
    return at;
}

static int on_the_wall(clockid_t clock) {
    return clock == CLOCK_REALTIME || clock == CLOCK_REALTIME_COARSE || clock == CLOCK_TAI;
}

/* Asking what time it is. */

int clock_gettime(clockid_t clock, struct timespec *t) {
    int bad = NEXT(clock_gettime)(clock, t);
    if (!bad && on_the_wall(clock)) move(t, later);
    return bad;
}

time_t time(time_t *t) {
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    if (t) *t = now.tv_sec;
    return now.tv_sec;
}

int gettimeofday(struct timeval *t, void *zone) {
    (void)zone;
    struct timespec now;
    int bad = clock_gettime(CLOCK_REALTIME, &now);
    if (!bad) *t = (struct timeval){ now.tv_sec, now.tv_nsec / 1000 };
    return bad;
}

int timespec_get(struct timespec *t, int base) {
    return base == TIME_UTC && !clock_gettime(CLOCK_REALTIME, t) ? base : 0;
}

/* Waiting until a time. */

int clock_nanosleep(clockid_t clock, int flags, const struct timespec *t, struct timespec *left) {
    struct timespec at = *t;
    if ((flags & TIMER_ABSTIME) && on_the_wall(clock)) move(&at, machine);
    return NEXT(clock_nanosleep)(clock, flags, &at, left);
}

int pthread_cond_timedwait(pthread_cond_t *cond, pthread_mutex_t *mutex, const struct timespec *t) {
    static __typeof__(&pthread_cond_timedwait) next;
    /* The oldest one of this name wants another kind of `cond`, and `dlsym` may give that. */
    if (!next) next = dlvsym(RTLD_NEXT, "pthread_cond_timedwait", "GLIBC_2.3.2");
    if (!next) next = dlsym(RTLD_NEXT, "pthread_cond_timedwait");
    struct timespec at = moved(t, machine);
    return next(cond, mutex, &at);
}

int pthread_mutex_timedlock(pthread_mutex_t *mutex, const struct timespec *t) {
    struct timespec at = moved(t, machine);
    return NEXT(pthread_mutex_timedlock)(mutex, &at);
}

int sem_timedwait(sem_t *sem, const struct timespec *t) {
    struct timespec at = moved(t, machine);
    return NEXT(sem_timedwait)(sem, &at);
}

/* When a file was made, changed and read. */

static void moved_file(struct stat *of) {
    move(&of->st_atim, later);
    move(&of->st_mtim, later);
    move(&of->st_ctim, later);
}

#define LOOKS(name, kind, args, ...) \
    int name args { \
        int bad = NEXT(name)(__VA_ARGS__); \
        if (!bad) moved_file((struct stat *)of); \
        return bad; \
    }

LOOKS(stat, stat, (const char *path, struct stat *of), path, of)
LOOKS(lstat, stat, (const char *path, struct stat *of), path, of)
LOOKS(fstat, stat, (int file, struct stat *of), file, of)
LOOKS(fstatat, stat, (int dir, const char *path, struct stat *of, int flags), dir, path, of, flags)
LOOKS(stat64, stat64, (const char *path, struct stat64 *of), path, of)
LOOKS(lstat64, stat64, (const char *path, struct stat64 *of), path, of)
LOOKS(fstat64, stat64, (int file, struct stat64 *of), file, of)
LOOKS(fstatat64, stat64, (int dir, const char *path, struct stat64 *of, int flags), dir, path, of, flags)

/* The names that programs built with an older C library ask for. */
int __xstat(int, const char *, struct stat *);
int __lxstat(int, const char *, struct stat *);
int __fxstat(int, int, struct stat *);
int __fxstatat(int, int, const char *, struct stat *, int);
int __xstat64(int, const char *, struct stat64 *);
int __lxstat64(int, const char *, struct stat64 *);
int __fxstat64(int, int, struct stat64 *);
int __fxstatat64(int, int, const char *, struct stat64 *, int);
LOOKS(__xstat, stat, (int v, const char *path, struct stat *of), v, path, of)
LOOKS(__lxstat, stat, (int v, const char *path, struct stat *of), v, path, of)
LOOKS(__fxstat, stat, (int v, int file, struct stat *of), v, file, of)
LOOKS(__fxstatat, stat, (int v, int dir, const char *path, struct stat *of, int flags), v, dir, path, of, flags)
LOOKS(__xstat64, stat64, (int v, const char *path, struct stat64 *of), v, path, of)
LOOKS(__lxstat64, stat64, (int v, const char *path, struct stat64 *of), v, path, of)
LOOKS(__fxstat64, stat64, (int v, int file, struct stat64 *of), v, file, of)
LOOKS(__fxstatat64, stat64, (int v, int dir, const char *path, struct stat64 *of, int flags), v, dir, path, of, flags)

static void moved_statx(struct statx *of) {
    struct statx_timestamp *all[] = { &of->stx_atime, &of->stx_btime, &of->stx_ctime, &of->stx_mtime };
    for (int i = 0; i < 4; i++) {
        struct timespec t = { all[i]->tv_sec, all[i]->tv_nsec };
        move(&t, later);
        all[i]->tv_sec = t.tv_sec;
        all[i]->tv_nsec = (uint32_t)t.tv_nsec;
    }
}

int statx(int dir, const char *path, int flags, unsigned int mask, struct statx *of) {
    int bad = NEXT(statx)(dir, path, flags, mask, of);
    if (!bad) moved_statx(of);
    return bad;
}

/* Node's files are looked at this way. */
long syscall(long number, ...) {
    long a[6];
    va_list more;
    va_start(more, number);
    for (int i = 0; i < 6; i++) a[i] = va_arg(more, long);
    va_end(more);
    long got = NEXT(syscall)(number, a[0], a[1], a[2], a[3], a[4], a[5]);
    if (!got && number == SYS_statx) moved_statx((struct statx *)a[4]);
    if (!got && number == SYS_clock_gettime && on_the_wall((clockid_t)a[0])) move((struct timespec *)a[1], later);
    return got;
}

/* Saying when a file was changed. */

int utimensat(int dir, const char *path, const struct timespec t[2], int flags) {
    if (!t) return NEXT(utimensat)(dir, path, t, flags);
    struct timespec at[2] = { t[0], t[1] };
    for (int i = 0; i < 2; i++)
        if (at[i].tv_nsec < SEC) move(&at[i], machine); /* else it says "now" or "as it is" */
    return NEXT(utimensat)(dir, path, at, flags);
}

int futimens(int file, const struct timespec t[2]) {
    if (!t) return NEXT(futimens)(file, t);
    struct timespec at[2] = { t[0], t[1] };
    for (int i = 0; i < 2; i++)
        if (at[i].tv_nsec < SEC) move(&at[i], machine);
    return NEXT(futimens)(file, at);
}

static int changed(const char *path, const struct timeval t[2], int flags) {
    if (!t) return utimensat(AT_FDCWD, path, NULL, flags);
    struct timespec at[2] = { { t[0].tv_sec, t[0].tv_usec * 1000 }, { t[1].tv_sec, t[1].tv_usec * 1000 } };
    return utimensat(AT_FDCWD, path, at, flags);
}

int utimes(const char *path, const struct timeval t[2]) { return changed(path, t, 0); }

int lutimes(const char *path, const struct timeval t[2]) { return changed(path, t, AT_SYMLINK_NOFOLLOW); }

int utime(const char *path, const struct utimbuf *t) {
    struct timeval at[2] = { { t ? t->actime : 0, 0 }, { t ? t->modtime : 0, 0 } };
    return changed(path, t ? at : NULL, 0);
}
