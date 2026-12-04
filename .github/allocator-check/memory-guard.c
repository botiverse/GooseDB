/* B1 diagnostic library loaded into the measured CLI. All units are bytes.
 * Linux control binaries may opt into mallinfo2 explicitly at compile time.
 * Release binaries do not link this sampler. */
#define _GNU_SOURCE
#include <errno.h>
#include <inttypes.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

#if defined(__APPLE__)
#include <mach/mach.h>
static const char *metric = "process_rss";
static int read_guard_bytes(uint64_t *bytes) {
    mach_task_basic_info_data_t info;
    mach_msg_type_number_t count = MACH_TASK_BASIC_INFO_COUNT;
    if (task_info(mach_task_self(), MACH_TASK_BASIC_INFO, (task_info_t)&info, &count) != KERN_SUCCESS)
        return -1;
    *bytes = info.resident_size;
    return 0;
}
#elif defined(__linux__) && defined(B1_GLIBC_CONTROL)
#include <malloc.h>
static const char *metric = "glibc_live";
static int read_guard_bytes(uint64_t *bytes) {
    struct mallinfo2 info = mallinfo2();
    *bytes = info.uordblks + info.hblkhd;
    return 0;
}
#elif defined(__linux__)
#include <dlfcn.h>
static const char *metric = "jemalloc_allocated";
typedef int (*mallctl_fn)(const char *, void *, size_t *, void *, size_t);
static mallctl_fn ctl;
static int read_guard_bytes(uint64_t *bytes) {
    if (!ctl) ctl = (mallctl_fn)dlsym(RTLD_DEFAULT, "_rjem_mallctl");
    uint64_t epoch = 1;
    size_t allocated, size = sizeof(allocated);
    if (!ctl || ctl("epoch", NULL, NULL, &epoch, sizeof(epoch)) ||
            ctl("stats.allocated", &allocated, &size, NULL, 0))
        return -1;
    *bytes = allocated;
    return 0;
}
#else
#error Unsupported benchmark platform
#endif

struct guard {
    FILE *log;
    uint64_t limit;
};
static struct guard settings;

static void sample(void) {
    uint64_t bytes;
    struct timespec now;
    if (read_guard_bytes(&bytes) != 0 || clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
        fprintf(stderr, "B1 failed to read %s\n", metric);
        _exit(103);
    }
    uint64_t ns = (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
    if (fprintf(settings.log, "%" PRIu64 ",%s,%" PRIu64 "\n", ns, metric, bytes) < 0 ||
        fflush(settings.log) == EOF) _exit(104);
    if (bytes >= settings.limit) {
        fprintf(stderr, "B1 %s=%" PRIu64 " reached limit=%" PRIu64 "\n", metric, bytes, settings.limit);
        _exit(105);
    }
}
static void *monitor(void *unused) {
    (void)unused;
    for (;;) {
        usleep(20000);
        sample();
    }
    return NULL;
}
__attribute__((constructor)) static void start(void) {
    const char *path = getenv("B1_GUARD_LOG");
    if (!path) return;
    const char *value = getenv("B1_GUARD_BYTES");
    settings.limit = 3200ULL << 20;
    if (value) {
        char *end;
        errno = 0;
        unsigned long long limit = strtoull(value, &end, 10);
        if (value[0] < '0' || value[0] > '9' || *end || errno || !limit) _exit(102);
        settings.limit = limit;
    }
    settings.log = fopen(path, "wx");
    if (!settings.log) _exit(102);
    sample();
    pthread_t id;
    if (pthread_create(&id, NULL, monitor, NULL) || pthread_detach(id)) _exit(102);
}
