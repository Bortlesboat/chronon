#define _GNU_SOURCE
#include <assert.h>
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <unistd.h>

static void (*set_context)(const void *);
static pthread_barrier_t barrier;

static void *worker(void *record) {
    set_context(record);
    pthread_barrier_wait(&barrier);  // Both records are ready to read.
    pthread_barrier_wait(&barrier);  // Keep them live until the reader finishes.
    return NULL;
}

int main(void) {
    // Protobuf process attribute: threadlocal.schema_version = tls_v1.
    static const char schema[] = "\x12\x26\x0a\x1a" "threadlocal.schema_version"
                                 "\x12\x08\x0a\x06" "tls_v1";
    struct header {
        char signature[8];
        uint32_t version, size;
        uint64_t published_at;
        const char *payload;
    };
    int fd = memfd_create("OTEL_CTX", 0);
    assert(fd >= 0 && ftruncate(fd, sizeof(struct header)) == 0);
    struct header *ctx = mmap(NULL, sizeof(*ctx), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    assert(ctx != MAP_FAILED);
    *ctx = (struct header){"OTEL_CTX", 2, sizeof(schema) - 1, 1, schema};
    close(fd);

    void *lib = dlopen("./otel_tls.so", RTLD_NOW);
    assert(lib);
    set_context = dlsym(lib, "set_context");
    assert(set_context);
    pthread_t threads[2];
    struct {
        uint8_t trace_id[16], span_id[8], valid;
    } records[] = {
        {"trace-0000000001", "span-001", 1},
        {"trace-0000000002", "span-002", 1},
    };
    assert(pthread_barrier_init(&barrier, NULL, 3) == 0);
    for (int i = 0; i < 2; ++i)
        assert(pthread_create(&threads[i], NULL, worker, &records[i]) == 0);
    pthread_barrier_wait(&barrier);
    printf("%lu %lu %lu\n", (unsigned long)threads[0], (unsigned long)threads[1],
           (unsigned long)pthread_self());  // The main thread never publishes a span.
    fflush(stdout);
    getchar();
    pthread_barrier_wait(&barrier);
    for (int i = 0; i < 2; ++i)
        pthread_join(threads[i], NULL);
    return 0;
}
