#!/bin/sh
# Times at 66 kB, 338 kB and 1 MB next to blood/accel/c/prep.c. Hold blood/bench.lock around it.
set -e
W=/tmp/bench; mkdir -p $W
python3 - <<'P'
import sys; sys.path.insert(0, "/p/blood/accel/tests")
from bodies import agent
for name, text, asc in (("code", None, False), ("russian", "Привет, как дела? ", False), ("chinese", "漢字かな交じり文。", False), ("escaped-chinese", "漢字かな交じり文。", True), ("prose", "The quick brown fox jumps over the lazy dog and runs away. ", False)):
    for claude in (False, True) if text is None else (False,):
        for size in (66_000, 338_000, 1_000_000):
            open(f"/tmp/bench/{'claude' if claude else 'chat'}-{name}-{size // 1000}k.json", "wb").write(agent(size, claude, text, asc))
P
cat > $W/b.c <<'C'
#include "prep.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
static int cmp(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }
int main(int n, char **v) {
    static uint8_t raw[4 << 20], out[4 << 20]; static uint64_t rec[16], scratch[8192]; static double t[400];
    for (int f = 1; f < n; f++) {
        FILE *h = fopen(v[f], "rb"); size_t len = fread(raw, 1, sizeof raw, h); fclose(h);
        int claude = strstr(v[f], "claude") != 0; const char *m = claude ? "claude-sonnet" : "gpt-4o-mini";
        uint8_t table[64]; size_t k = strlen(m); table[0] = k; table[1] = 0; table[2] = k + 2; table[3] = 0;
        memcpy(table + 4, m, k); table[4 + k] = '"'; memcpy(table + 5 + k, m, k); table[5 + 2 * k] = '"';
        int64_t r = 0;
        for (int i = 0; i < 400; i++) {
            struct timespec a, b; clock_gettime(CLOCK_MONOTONIC, &a);
            r = prep_c(raw, len, table, 6 + 2 * k, claude, out, sizeof out, rec, 16, scratch, 8192);
            clock_gettime(CLOCK_MONOTONIC, &b); t[i] = (b.tv_sec - a.tv_sec) * 1e6 + (b.tv_nsec - a.tv_nsec) / 1e3;
        }
        qsort(t, 400, 8, cmp);
        printf("%-44s %8zu bytes  prep.c %7.1f us (it also copies the body) %s\n", strrchr(v[f], '/') + 1, len, t[200], r > 0 ? "accepted" : "declined");
    }
}
C
gcc -O3 -I/p/blood/accel/c -o $W/b $W/b.c /p/blood/accel/c/prep.c -lm
/target/release/examples/gwsize bench $W/*.json
$W/b $W/*.json
