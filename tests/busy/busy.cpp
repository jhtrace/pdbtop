// A small program with known hot spots, so CI can check that pdbtop
// finds them and points at the right file.
//
//   busy.exe 30          keeps one CPU busy in burn_cpu for 30 seconds
//   busy.exe 30 memory   keeps allocating in keep_buffers, and on Windows
//                        takes pages with VirtualAlloc in keep_pages
//   busy.exe 30 lock     two threads fight over one lock: wait_for_lock
//                        waits while hold_lock has it
//
// Build with symbols:
//   Windows:  cl /nologo /O2 /Zi /EHsc busy.cpp /link /DEBUG
//   Linux:    g++ -O2 -g -pthread -o busy busy.cpp

#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <thread>
#include <vector>

#ifdef _WIN32
#include <windows.h>
#endif

#ifdef _MSC_VER
#define NOINLINE __declspec(noinline)
#else
#define NOINLINE __attribute__((noinline))
#endif

volatile unsigned long long g_sink;

// The volatile array stays on the stack even in an optimized build, so CI
// can check that pdbtop reports a 4 KB local and a frame of at least that.
NOINLINE unsigned long long burn_cpu(unsigned long long rounds)
{
    volatile unsigned long long history[512];
    unsigned long long value = 1;
    for (unsigned long long i = 0; i < rounds; ++i) {
        value = value * 6364136223846793005ULL + 1442695040888963407ULL;
        history[i & 511] = value;
    }
    return value + history[rounds & 511];
}

// Holds on to everything it allocates, like a cache that never evicts.
static std::vector<char*> g_kept;

NOINLINE void keep_buffers()
{
    char* buffer = new char[64 * 1024];
    std::memset(buffer, 1, 64 * 1024);
    g_kept.push_back(buffer);
}

#ifdef _WIN32
// Takes memory straight from Windows, outside the heap, and keeps it.
NOINLINE void keep_pages()
{
    void* pages = VirtualAlloc(nullptr, 64 * 1024, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    if (pages) {
        static_cast<char*>(pages)[0] = 1;
    }
}
#endif

// Allocates and frees right away. Should not show up as held memory.
NOINLINE void churn()
{
    char* buffer = static_cast<char*>(std::malloc(4096));
    buffer[0] = 1;
    g_sink = buffer[0];
    std::free(buffer);
}

// hold_lock keeps the lock for a few milliseconds at a time, so
// wait_for_lock spends most of its time blocked behind it.
static std::mutex g_lock;

NOINLINE void hold_lock()
{
    {
        std::lock_guard<std::mutex> guard(g_lock);
        g_sink = burn_cpu(3000000);
    }
    // Keeps the unlock from becoming a tail call, which would drop this
    // function from the stack of the code that releases the lock.
    g_sink = g_sink + 1;
}

NOINLINE void wait_for_lock()
{
    std::lock_guard<std::mutex> guard(g_lock);
    g_sink = g_sink + 1;
}

static void fight_over_lock(std::chrono::steady_clock::time_point end)
{
    std::thread holder([end] {
        while (std::chrono::steady_clock::now() < end) {
            hold_lock();
            // A short gap outside the lock lets the waiter in.
            g_sink = burn_cpu(100000);
        }
    });
    std::thread waiter([end] {
        while (std::chrono::steady_clock::now() < end) {
            wait_for_lock();
        }
    });
    holder.join();
    waiter.join();
}

int main(int argc, char** argv)
{
    int seconds = argc > 1 ? std::atoi(argv[1]) : 30;
    bool memory = argc > 2 && std::strcmp(argv[2], "memory") == 0;
    bool lock = argc > 2 && std::strcmp(argv[2], "lock") == 0;

    auto end = std::chrono::steady_clock::now() + std::chrono::seconds(seconds);
    if (lock) {
        fight_over_lock(end);
        return 0;
    }
    while (std::chrono::steady_clock::now() < end) {
        if (memory) {
            keep_buffers();
#ifdef _WIN32
            static int round = 0;
            if (++round % 10 == 0) {
                keep_pages();
            }
#endif
            for (int i = 0; i < 20; ++i) {
                churn();
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        } else {
            g_sink = burn_cpu(10000000);
        }
    }
    std::printf("done, kept %zu buffers\n", g_kept.size());
    return 0;
}
