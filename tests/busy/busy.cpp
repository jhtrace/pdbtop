// A small program that keeps one CPU busy in a known function, so CI can
// check that pdbtop finds it and points at the right file.
//
// Build with symbols:  cl /nologo /O2 /Zi busy.cpp /link /DEBUG

#include <chrono>
#include <cstdio>
#include <cstdlib>

volatile unsigned long long g_sink;

__declspec(noinline) unsigned long long burn_cpu(unsigned long long rounds)
{
    unsigned long long value = 1;
    for (unsigned long long i = 0; i < rounds; ++i) {
        value = value * 6364136223846793005ULL + 1442695040888963407ULL;
    }
    return value;
}

int main(int argc, char** argv)
{
    int seconds = argc > 1 ? std::atoi(argv[1]) : 30;
    auto end = std::chrono::steady_clock::now() + std::chrono::seconds(seconds);
    while (std::chrono::steady_clock::now() < end) {
        g_sink = burn_cpu(10000000);
    }
    std::printf("done\n");
    return 0;
}
