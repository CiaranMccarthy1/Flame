/* Fixture proving Flame is language-agnostic: plain C, ~80% in crunch(), ~20% in shuffle().
 * Built by the test with -O2 -fomit-frame-pointer to prove CFI unwinding works. */
#include <stdint.h>
#include <time.h>

static volatile uint64_t sink;

__attribute__((noinline)) static uint64_t crunch(uint64_t n) {
    uint64_t x = 1;
    for (uint64_t i = 0; i < n; i++) x = x * 6364136223846793005ULL + (i ^ (x >> 7));
    return x;
}

__attribute__((noinline)) static uint64_t shuffle(uint64_t n) {
    uint64_t x = 7;
    for (uint64_t i = 0; i < n; i++) x ^= (x << 13) ^ (x >> 7) ^ i;
    return x;
}

__attribute__((noinline)) static void batch(void) {
    sink = crunch(40000000);
    sink = shuffle(10000000);
}

int main(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    time_t end = t.tv_sec + 6;
    for (;;) {
        batch();
        clock_gettime(CLOCK_MONOTONIC, &t);
        if (t.tv_sec >= end) break;
    }
    return 0;
}
