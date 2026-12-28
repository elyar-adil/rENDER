#include <stddef.h>
#include <stdlib.h>
#include <unistd.h>
int main(void) {
    const size_t size=64u*1024u*1024u;
    volatile unsigned char *p=malloc(size);
    if (!p) return 1;
    for (size_t i=0;i<size;i+=4096) p[i]=1;
    usleep(20000);
    free((void*)p);
    return 0;
}
