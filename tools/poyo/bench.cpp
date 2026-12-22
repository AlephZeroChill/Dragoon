// Runs the PowerPC benchmark's kernels in Cemu-Poyo's engine and counts CPU cycles, as `dragoon-ppc`'s benchmark does.
// See `docs/ppc.md`.
#include "mem/guest_memory.h"
#include "poyo/engine.h"

#include <algorithm>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <iterator>
#include <linux/perf_event.h>
#include <string>
#include <sys/syscall.h>
#include <unistd.h>
#include <vector>

struct Kernel {
    std::string name;
    uint32_t pc;
    double count;
    uint32_t result;
    std::vector<double> cycles;
};

static uint64_t Now(int fd) {
    uint64_t n = 0;
    if (read(fd, &n, 8) != 8) abort();
    return n;
}

int main(int argc, char** argv) {
    if (argc < 3) return fprintf(stderr, "usage: bench IMAGE LAYOUTS [quantum] < LIST\n"), 1;
    std::ifstream file(argv[1], std::ios::binary);
    const std::vector<char> image{std::istreambuf_iterator<char>(file), {}};
    const int layouts = atoi(argv[2]);
    const bool quantum = argc > 3;
    std::vector<Kernel> kernels;
    char name[32];
    Kernel k;
    while (scanf("%31s %x %lf %x", name, &k.pc, &k.count, &k.result) == 4) k.name = name, kernels.push_back(k);

    perf_event_attr attr{};
    attr.size = sizeof attr, attr.exclude_kernel = 1, attr.exclude_hv = 1;
    const int fd = syscall(SYS_perf_event_open, &attr, 0, -1, -1, 0);
    if (fd < 0) return perror("no cycle counter"), 1;

    uint32_t seed = 1;
    std::vector<double> compile, means(layouts);
    for (int layout = 0; layout < layouts; layout++) {
        double first = 0;
        for (Kernel& k : kernels) {
            poyo::EngineOptions options;
            options.enableQuantum = quantum;
            std::string error;
            auto engine = poyo::Engine::Create(options, &error);
            if (!engine) return fprintf(stderr, "%s\n", error.c_str()), 1;
            engine->Write(0x80010000, image.data(), image.size());
            // Some other code first, so that the kernel's lands somewhere else each time.
            seed = seed * 1664525 + 1013904223;
            poyo::State s{};
            auto call = [&](uint32_t pc) {
                s.gpr[1] = 0x80300000, s.msr = 0x2000, s.remainingCycles = INT32_MAX;
                if (engine->Call(s, pc).kind != poyo::ExitKind::Returned) abort();
            };
            for (uint32_t i = 0, at = 0x80200000; i < (seed >> 8 & 31); i++, at += 256) {
                std::vector<uint8_t> code;
                const uint32_t length = 1 + (seed >> (i & 15) & 15);
                for (uint32_t j = 0; j <= length; j++) {
                    const uint32_t w = j == length ? 0x4E800020 : 0x7C632214 + (j << 16 & 0x10000);
                    for (int shift = 24; shift >= 0; shift -= 8) code.push_back(w >> shift);
                }
                engine->Write(at, code.data(), code.size());
                call(at);
            }
            using Clock = std::chrono::steady_clock;
            auto seconds = [&] {
                const auto start = Clock::now();
                call(k.pc);
                return std::chrono::duration<double>(Clock::now() - start).count();
            };
            const double cold = seconds();
            if (s.gpr[3] != k.result) return fprintf(stderr, "%s: %x, not %x\n", k.name.c_str(), s.gpr[3], k.result), 1;
            double best = INFINITY, warm = INFINITY;
            for (int i = 0; i < 3; i++) {
                const uint64_t start = Now(fd);
                warm = std::min(warm, seconds());
                best = std::min(best, (Now(fd) - start) / k.count);
            }
            k.cycles.push_back(best);
            means[layout] += std::log(best) / kernels.size();
            first += cold - warm;
        }
        compile.push_back(first * 1e6);
    }
    for (Kernel& k : kernels) {
        std::sort(k.cycles.begin(), k.cycles.end());
        double sum = 0;
        for (double x : k.cycles) sum += x;
        printf("%-9s %6.3f (%4.2f-%4.2f)\n", k.name.c_str(), sum / layouts, k.cycles.front(), k.cycles.back());
    }
    double mean = 0, variance = 0;
    for (double x : means) mean += x / layouts;
    for (double x : means) variance += (x - mean) * (x - mean) / std::max(1, layouts - 1);
    std::sort(compile.begin(), compile.end());
    printf("geometric mean %.3f (+-%.1f%%), first runs took %.0f us longer\n", std::exp(mean),
           200 * std::sqrt(variance / layouts), compile[layouts / 2]);
}
