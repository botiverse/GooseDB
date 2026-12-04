#include <stdlib.h>
#include <unistd.h>

int main(void) {
    const size_t bytes = 16UL << 20;
    volatile unsigned char *p = malloc(bytes);
    if (p == NULL) return 1;
    for (size_t offset = 0; offset < bytes; offset += 4096) p[offset] = 1;
    usleep(200000);
    free((void *)p);
    return 0;
}
