<p align="center">
  <img src="docs/notepad-map.gif" alt="The threads of Notepad as a turning 3D map: a ball per thread, and the threads of other processes that wake them" width="100%">
</p>

<p align="center">
  <a href="https://github.com/jhtrace/pdbtop/releases/latest"><img src="https://img.shields.io/github/v/release/jhtrace/pdbtop?color=f5a742" alt="Latest release"></a>
  <a href="https://github.com/jhtrace/pdbtop/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/jhtrace/pdbtop/ci.yml?branch=main&label=CI" alt="CI status"></a>
  <img src="https://img.shields.io/badge/Windows-x64-4fd8ef" alt="Windows x64">
  <img src="https://img.shields.io/badge/Linux%20%7C%20macOS-CPU%20view-ad9bff" alt="Linux and macOS: CPU view">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

pdbtop shows which of your functions use the CPU, which code took the
memory when it suddenly rose, and where your threads wait, each with the source file and
line from your PDBs. It works live on a running program, can wait for a
program to start and record it from its first moment, and lets Claude Code
do the same and fix what it finds. No trace files, nothing to install: one
exe that you double-click.

<sub>Above: the threads of Notepad while someone types into it, recorded
with pdbtop. Blue balls are Notepad's threads, pink ones are threads of
other programs that woke them, and the dots run from the thread that woke
to the one it woke.</sub>

## Key capabilities

- **Live, from the first second**: no recording step and nothing to open
  afterwards. Pick your process on the left and the table fills in.
- **Your code, not Windows**: time spent in `ntdll.dll`, `KernelBase.dll`
  or the C runtime is counted under the function of yours that called it,
  with the source line of that call.
- **Where memory jumps**: every heap and `VirtualAlloc` allocation with
  its call stack. Drag across the memory chart around a spike and the
  table shows which code's memory rose in it, even if it was freed again.
  Record each version of your program and `--compare` the two files to
  see which functions hold more memory or use more CPU in the new one.
- **From the program's first moment**: type a program's name and pdbtop
  waits for it to start, then records its CPU and memory from there. This also works on Windows 10 versions that cannot add heap
  recording to a program already running.
- **Where threads wait**: locks, condition variables, sleeps and file I/O,
  and for each wait the code that woke the thread.
- **A map of your threads**: a turning 3D picture of which thread runs,
  which waits, and which wakes which.
- **Any stretch of time**: drag across the chart to see only those
  seconds, or save the recording and open it later on another machine.
- **Works with Claude Code**: `pdbtop mcp` lets Claude record your
  program, read the hot call stacks and where memory jumped, open the
  source lines and fix them.

## Quick start

1. Download `pdbtop-<version>-x86_64-windows.zip` from the
   [latest release](https://github.com/jhtrace/pdbtop/releases/latest)
   and unzip it.
2. Double-click `pdbtop.exe`. It asks to restart as administrator, which
   kernel sampling needs.
3. Pick your process on the left. Add the folder with your PDBs on the
   folders page if they are not next to the exe.

On Linux and macOS, download the `.tar.gz` for your system from the same
page and run `pdbtop` from a terminal (see [Linux](#linux) and
[macOS](#macos)). There it shows the CPU view.

To try it first without admin rights, run `pdbtop --demo`.

## Install with a package manager

```
scoop bucket add pdbtop https://github.com/jhtrace/pdbtop
scoop install pdbtop
```

```
npm install -g pdbtop
```

```
cargo install pdbtop
```

On macOS and Linux, with Homebrew:

```
brew tap jhtrace/pdbtop https://github.com/jhtrace/pdbtop
brew install pdbtop
```

## Try it on Notepad

Every Windows machine has a program to try pdbtop on. Open Notepad, start
pdbtop, pick `notepad.exe` on the left and type something. Below is what
pdbtop showed for 40 seconds of typing and pasting, recorded on Windows
Server 2022. Microsoft does not ship Notepad's PDB, so Notepad's own
functions show as `notepad.exe+offset`; Windows DLLs show their exported
names. With your own program and its PDBs, every row also gets its source
file and line.

**Where the CPU goes.** Typing a line is mostly drawing it: `BitBlt` and
`ExtTextOutWImpl` paint the text, `CCSetScrollInfo` moves the scroll bar,
and `malloc` alone takes 12% of Notepad's time. The call stacks start with
`in NtGdiBitBlt (win32u.dll)`, the system call the time was spent in.

![CPU view of Notepad: drawing and scrolling functions at the top](docs/notepad-cpu.png)

**Which code holds memory.** Start recording on the Heap memory
tab and every allocation is counted by call stack. Notepad keeps very
little: 56 KB after 40 seconds, most of it in a common controls dialog
buffer and the text shaping cache. `tsfGetKeyState` allocated 35,198
times and holds 432 bytes, which is what a busy but tidy code path looks
like.

![Heap memory view of Notepad: 56 KB held, by call stack](docs/notepad-heap.png)

**Where the threads wait, and who wakes them.** Notepad's main thread
spends almost all its time waiting for the next message. The Waits tab
shows who ends those waits: the kernel (timers), `csrss.exe` (the
keyboard input) and `explorer.exe`.

![Waits view of Notepad: the message loop, woken by csrss.exe and explorer.exe](docs/notepad-waits.png)

**How the threads fit together.** The map at the top of this page is the
Threads tab for the same recording: Notepad's main thread in the middle,
its few helper threads around it, and the threads of other programs that
woke it in pink. Point at a pink ball to see which program it belongs to.
Threads that exited wait in the corner.

## A closer look

The screenshots in this section use `pdbtop --demo`, which shows made-up
data for a program with PDBs and sources, so source lines appear.

### Your functions, with the line that is hot

![CPU view: the hottest functions, the call stacks that led there and the hot line](docs/window.png)

### Which code holds memory

The Heap memory tab records every allocation with its call stack and
keeps a running total of what each stack still holds, how far it rose in
the stretch picked on the chart, and a line of the last 10 minutes.
`std::vector` and `operator new` are stepped over, so the bytes are
charged to your function. Sort by `Rose most` to put the code behind a
spike first.

![Heap memory view](docs/heap.png)

### Where threads wait, and who holds them up

The Waits tab shows where threads stop (locks, condition variables,
sleeps, file I/O) and which code woke them. For a lock, that is the code
that was holding it.

![Waits view: a lock in Cache::Lookup, released by Cache::Insert](docs/waits.png)

### What each thread is doing

The Threads tab draws the process as a small 3D map: a ball per thread,
bigger for more CPU. While waits are recorded, each ball is coloured by
what the thread does, and dots run from the thread that woke to the one
it woke.

Click a ball to see what that thread is running or waiting on, who wakes
it, and the source line.

![Thread map with one thread picked](docs/threads.png)

Heap and waits are recorded on Windows only. On Linux and macOS pdbtop
shows the CPU view (see [Linux](#linux) and [macOS](#macos)). Sampling the
CPU needs administrator rights on Windows, and root or a capability on
Linux and macOS; `--demo` needs nothing.

The same view works in a terminal, and as a text report for scripts:

```
pdbtop   CPU busy 27.2%   last 5s   40000 samples
scanner.exe (4242)  CPU 25.4%  private 182.0 MB  working set 240.0 MB
TOTAL%  PROC%   FUNCTION                 SOURCE           MODULE        PROCESS
 15.00   60.91  Parser::ReadToken        parser.cpp:90    scanner.exe   scanner.exe (4242)
  4.00   16.24  Hash::Update             hash.cpp:32      scanner.exe   scanner.exe (4242)
  3.12   12.69  Parser::Parse            parser.cpp:156   scanner.exe   scanner.exe (4242)
  2.50   10.15  Scanner::ScanFile        scanner.cpp:62   scanner.exe   scanner.exe (4242)
```

## Usage

Kernel CPU sampling needs administrator rights. Started without them,
the window offers to restart itself as administrator. In a terminal, open
it with "Run as administrator", then:

```
pdbtop                      open the window
pdbtop --name myapp         open the window with myapp.exe picked
pdbtop --name myapp --next-start    wait for myapp.exe to start, record everything
pdbtop --demo               made-up data, to try it without admin rights
pdbtop --tui --name myapp   the live view in the terminal instead
pdbtop --tui --name myapp --heap    also show which call stacks hold heap memory
pdbtop --name myapp --seconds 10    sample for 10 seconds, print a text report
pdbtop --name myapp --rate 250    take 250 samples a second instead of 1000, lighter on a slow machine
pdbtop --name myapp --seconds 60 --save run.pdbtop    record without a window, look later
pdbtop --open run.pdbtop    open a saved recording
pdbtop --open run.pdbtop --report    print a saved recording as a text report
pdbtop --compare old.pdbtop new.pdbtop    what takes more memory or CPU than before
pdbtop --list               list the running processes
pdbtop mcp                  serve Claude Code and other MCP clients (see below)
```

To record a program from its very first moment, start pdbtop before it.
In the window, type the program's name in the process filter and click
"Wait for myapp.exe to start"; from the command line, add `--next-start`.
While it waits, the window shows that it is waiting and Cancel, and nothing else.
When the program starts, pdbtop picks it, says so, and records its CPU
and heap memory from then on. Waits are not recorded while waiting, as
that would make Windows take a call stack on every context switch of the
machine for the whole wait; turn them on in the Waits view once the
program runs, or add `--waits` to `--next-start`. If that first process exits and the
program goes on in a new one (a launcher, a restart), pdbtop moves to the
new one. This also records the heap on Windows 10 versions that do not
pass heap recording on to a program that is already running.

Started from a terminal, pdbtop runs in that terminal, which waits for it
and shows its report or error. Started with a double click, it opens only
the window.

The table adds up everything since pdbtop started, so rows settle down
instead of jumping around. Above the table, `1 min` and `5 s` show only the
recent past, and `Reset` starts counting again from now, for example right
before you start the slow part of your program. In the terminal and the
text report, `--window 5` shows only the last 5 seconds.

To look at one stretch of time, drag across the CPU or memory chart. The
table, call stacks and waits then cover only those seconds, so a spike can
be picked apart after it is over. The last ten minutes are kept for this.
`All` goes back to everything.

`Record` measures without showing anything: the window only shows the
time so far and a Stop button, and pdbtop does nothing but collect
samples, so it disturbs the program as little as it can. After Stop, the
numbers stay frozen on what was measured, with every view and the charts
to pick stretches from. `Resume` goes back to the live view.

PDB and source folders can be added on the folders page (the folder icon
at the bottom of the left bar), or given with `--symbols` and `--source`
(see [Symbols](#symbols)). A folder works as soon as it is added, also
for a paused or finished recording, and the page shows how many functions
got names and how many source files were found. Folders added in the
window are remembered in `%APPDATA%\pdbtop\folders.txt`.

The columns:

- `TOTAL%` share of all CPU time on the machine, across all cores. A
  single thread spinning on an 8-core machine shows as 12.5%.
- `PROC%` share of the CPU time this process used.
- `SOURCE` the line inside the function that got the most samples.

Every row is a function of your own program. Time spent in Windows and
runtime code (`ntdll.dll`, `KernelBase.dll`, the C runtime, the kernel) is
counted against the function of yours that called it, because that is the
code you can change. Its call stacks then start with a line such as
`in ReadFile (KernelBase.dll)`, so you can still see what it was doing.
Your code is the code with source lines outside the Windows SDK and the
Visual C++ runtime; without your PDBs it is the first module that is not
part of Windows. Samples that never reached user code show as `[kernel]`.

Keys in the terminal view: arrows to move, Enter for call stacks and source, Esc to go back,
`m` to switch between CPU and memory (with `--heap`), `p` to pause, `q` to quit.

## Stack frames

Pick a row and open the Stack frame tab to see what one call of that
function puts on the stack: the frame size, and its parameters and local
variables with their types and sizes, largest first. The text report
prints the same for the hottest function.

- The frame size is read from the x64 unwind data in the binary, so it is
  exact even without a PDB. It covers locals, saved registers and the
  return address. 32-bit code has no such data, so the size is unknown.
- Variables come from the PDB. Optimized builds keep some of them in
  registers (marked so) or remove them entirely, and functions inlined
  into this one are not listed. Debug builds show everything.
- Only sizes and types are shown, never values.

## Memory: who holds it

```
pdbtop --name myapp --heap
```

With `--heap`, pdbtop records every heap allocation and free in the
chosen process together with its call stack, and keeps a running total of
the bytes each call stack still holds. Memory the program takes straight
from Windows with `VirtualAlloc` (custom allocators, pools, big buffers)
is recorded the same way:

```
HELD        BLOCKS    ALLOCS  FROM          FUNCTION          SOURCE            PROCESS
48.0 MB     768       768     heap          Cache::Insert     cache.cpp:43      myapp.exe (4242)
 8.0 MB     128       128     VirtualAlloc  Pool::Grow        pool.cpp:77       myapp.exe (4242)
 2.1 MB     1100      9310    heap          Parser::Parse     parser.cpp:148    myapp.exe (4242)
```

- `HELD` bytes allocated by this function and not freed yet, in KB or
  bytes when it is under a megabyte.
- `BLOCKS` how many allocations that is.
- `ALLOCS` every allocation from this function since recording started.
- `FROM` the heap (`malloc`, `new`, `HeapAlloc`) or `VirtualAlloc`.

**Where memory suddenly rose.** The `ROSE` column shows how far each
function's memory rose above where it was, at its highest, in the stretch
picked above the table: the last minute when everything is shown, or the
seconds dragged across the memory chart. A burst that was freed again
still shows, so drag around a spike in the chart, sort by `Rose most`, and
the code that took that memory comes first. The line next to it shows the
last 10 minutes. This works in a saved recording too.

The text report (`--seconds`, `--open FILE --report`) finds the steepest
rise by itself: the 5 seconds in which the heap rose the most, which code
rose then, and its call stacks.

**A new version that uses more memory.** Record the same work with each
version, heap on, and save it (`--save old.pdbtop`, `--save new.pdbtop`,
or Save in the window). Then:

```
pdbtop --compare old.pdbtop new.pdbtop
```

```
Memory: at most 5.5 MB held at once before, 25.3 MB now (+19.8 MB). By function, the most each held at one time:

    BEFORE        NOW     CHANGE  FUNCTION                                 SOURCE
       0 B    12.0 MB   +12.0 MB  Image::Decode                            image.cpp:57
    5.0 MB    12.5 MB    +7.5 MB  Cache::Insert                            cache.cpp:43
  480.0 KB   800.0 KB  +320.0 KB  Parser::Parse                            parser.cpp:148
```

For each function it shows the most it held at one time in each
recording, freed again or not, the one that grew the most first. CPU is
compared the same way, as each function's share of the program's CPU
time. Functions are matched by name, as addresses change from one build
to the next. Files saved before 0.7 have no heap second by second, so for
those it compares what was held at the end.

The function shown is the first frame that is your code: `malloc`,
`operator new`, `HeapAlloc` and the standard library's containers are
stepped over, so a `std::vector` growing inside `Cache::Insert` is charged
to `Cache::Insert`. Enter shows the full call stacks.

What to keep in mind:

- Only allocations made after recording started are counted. Memory the
  program allocated earlier is not in the table; to see everything, record
  it from its start (`--next-start`, or "Wait for" in the window).
- Some Windows 10 versions send no heap events for a program that is
  already running. The table then stays empty and pdbtop offers to record
  the program from its next start instead.
- Every allocation now writes an event and walks the stack, so the
  program runs slower while `--heap` is on, noticeably so if it allocates
  a lot. The CPU view stays as light as before.
- It covers the Windows heap, which is what `malloc`, `new` and
  `HeapAlloc` use, and committed `VirtualAlloc` memory. The pages the heap
  itself takes with `VirtualAlloc` are left out, since its blocks already
  count them. A `VirtualFree` is matched by the block's start address, so
  freeing only part of a block is not seen.
- At most 8 processes can be watched at once.

## Waits: where threads stop, and who holds them up

```
pdbtop --name myapp --waits --seconds 10
```

The Waits tab (or `--waits`) records every time a thread of the chosen
process stops to wait: on a lock, a condition variable, a sleep, or the
disk. Each row is the function that waited, with the total time, the
number of waits and the longest one. Pick a row to see who woke it. For a
lock that is the code that released it, which is the code that held it:

```
    WAITED   COUNT    LONGEST  KIND     FUNCTION        SOURCE         MODULE
    5.14 s    1245     5.4 ms  lock     wait_for_lock   busy.cpp:70    busy.exe

Most waiting: wait_for_lock in busy.exe

  woken by busy.exe (5120): 5.14 s over 1245 waits
    _Mtx_unlock                                        mutex.cpp
    hold_lock                                          busy.cpp:65
```

A wait that nothing in a program ended, such as a timer or finished I/O,
shows as woken by the kernel. Windows takes a call stack on every context
switch while this records, which costs the machine a few percent of CPU.

## Threads

The Threads tab shows how many threads the process has now and the most
it has had, with a chart over time. While waits are recorded it also shows
how long each thread ran and waited, and which thread woke which. The Map
view draws this as a slowly turning 3D picture: a ball per thread, bigger
for more CPU, with dots running from the thread that woke to the one it
woke. It covers the time picked above the table (everything, the last
minute, or a stretch dragged on the chart), and it is only drawn while it
is open, so it costs nothing during a measurement. Drag to turn it and
click a ball to see that thread's details. Point at a pink ball, a thread
of another process, to see which program it belongs to. Threads that have
exited leave the picture and gather in the bottom right corner. Picking
another process starts the recording over for that process.
What the threads pass to each other is not visible to a profiler; the map
shows who hands work to whom.

## Saving a recording

Save in the window writes what was recorded so far (up to the last ten
minutes) to a `.pdbtop` file. Open it later with Open, or with

```
pdbtop --open run.pdbtop
```

The CPU, memory, waits and threads views come back as they were, frozen,
and a stretch can still be picked on the chart. Function names and source
lines are stored in the file, so it opens on another machine without the
PDBs; only the source text needs a source folder there.

Without the window, record for a fixed time and save:

```
pdbtop --name myapp --heap --waits --seconds 60 --save run.pdbtop
```

A file holds at most ten minutes, so `--save` takes `--seconds 600` or
less. `Reset` and `Record` in the window also start what Save writes
again from that moment.

## Claude Code and other MCP clients

`pdbtop mcp` is a Model Context Protocol server. With it, Claude Code can
record your program and read where it spends CPU, which call stacks hold
memory that was never freed, and where threads wait, each with its source
file and line, then open that code and change it.

Add it to Claude Code from an administrator terminal (recording needs
admin rights, and the server runs with the rights of the terminal that
started Claude Code):

```
claude mcp add pdbtop -- C:\tools\pdbtop.exe mcp --symbols C:\build\out --source C:\src\myapp
```

or in `.mcp.json`:

```json
{
  "mcpServers": {
    "pdbtop": {
      "command": "C:\\tools\\pdbtop.exe",
      "args": ["mcp", "--symbols", "C:\\build\\out", "--source", "C:\\src\\myapp"]
    }
  }
}
```

`--symbols`, `--source` and `--source-map` work as on the command line and
apply to every recording. The tools:

| Tool | What it does |
| --- | --- |
| `list_processes` | Running processes, id and name, optionally filtered by name. |
| `record` | Records a pid or a program for 1 to 300 seconds and returns the text report: CPU by function, and with `heap` the memory still held at the end and the steepest rise during the recording, by call stack, with `waits` where threads waited and who woke them. `next_start` waits for the program to start and records it from its first moment. `save` also writes a `.pdbtop` file. |
| `read_recording` | The same report for a saved `.pdbtop` file. |
| `compare_recordings` | Compares two `.pdbtop` files, old and new, as `--compare` does. |

Then ask, for example, "record myapp.exe with heap for 60 seconds while I
open a big file, and find what makes the memory jump". Every tool runs pdbtop itself with options
it checks first: process ids, program names, numbers, existing folders,
and only `.pdbtop` files to read or write. Nothing else is run, and no
setting changes beyond what `--next-start` already does.

## Symbols

pdbtop uses DbgHelp, so it looks for PDBs where Visual Studio does: the
path stored in the binary, the binary's own folder, and `_NT_SYMBOL_PATH`.

If your PDBs are somewhere else, for example a build output copied into a
VM, point pdbtop at the folder. Its subfolders are searched too:

```
pdbtop --name myapp --symbols D:\copy\build
```

The PDB stores source paths from the machine that built it. To show
source lines, give the folder that holds a copy of the sources:

```
pdbtop --name myapp --source D:\copy\src
```

You do not need to know where the build ran. A build path like
`E:\agent\_work\7\s\lib\parser.cpp` is looked up as `lib\parser.cpp`
under that folder, then as `parser.cpp`. Both options can be repeated.

If you know the build machine's prefix, `--source-map FROM=TO` replaces it
directly:

```
pdbtop --name myapp --source-map E:\agent\_work\7\s=C:\src\myapp
```

## How it works

pdbtop starts its own kernel ETW session with the `PROFILE` flag and call
stacks turned on for `SampledProfile` events, about 1000 samples a second
per CPU. Heap memory comes from the `Microsoft-Windows-Heap` provider,
`VirtualAlloc` and waits from kernel events, all with call stacks. Events
are read in real time and counted in memory; nothing is written to disk.
Addresses are turned into names and lines with DbgHelp, and only for the
addresses that actually show up, so a large PDB costs nothing until one of
its functions gets hot.

Windows 10 takes a call stack for every sample of every process and has no
way to limit that to one. Once a process is picked (or a program is waited
for), pdbtop keeps only that process's stacks and just counts the samples of
the others, for the CPU column of the process list. Keeping, sorting and
looking up every stack on the machine was most of pdbtop's own work. With
"All processes" picked, every stack is kept.

Taking those stacks still costs Windows itself, which matters on a slow
machine or a VM. The sample rate in the status bar (`1000/s`, or `--rate`
on the command line) takes fewer: at 250 a second Windows walks a quarter
of the stacks, and the numbers are the same, only a little rougher. The
rate is a setting of the whole machine, so pdbtop puts back Windows'
default of 1000 when it closes.

It uses private "system logger" sessions, so it does not take the shared
"NT Kernel Logger" away from other tools. The sessions are stopped on
exit, on Ctrl+C and when the console window is closed. Recording a program
from its start sets the program's heap tracing flag in the registry
(Image File Execution Options), and pdbtop takes it off again when it
closes.

The window draws at most 30 frames a second, and 15 when Windows draws it
in software, as in a VM without a graphics card, so moving the mouse over
it does not take a slow machine's CPU.

## Limits

- x64 Windows 10 or later, x64 Linux or macOS (CPU view only on both).
- Native code only. .NET and other JIT code show as raw addresses.
- A process that exits before pdbtop has seen it may show raw addresses.

## Linux

pdbtop also runs on Linux (x64), for the CPU view: the window, the
terminal view and the text report. It samples with `perf_event_open` and
reads function names and lines from the DWARF debug info in your binaries
(build with `-g`). Heap and wait recording are Windows only for now.

```
tar xzf pdbtop-v0.7.3-x86_64-linux.tar.gz
cd pdbtop-v0.7.3-x86_64-linux
sudo ./pdbtop --name myapp
```

Sampling needs more rights than a normal user has. Run it with `sudo`, or
allow it once:

```
sudo setcap cap_perfmon,cap_sys_ptrace+ep ./pdbtop
```

## macOS

On macOS pdbtop samples one program at a time, the one picked in the
window or given with `--name` or `--pid`, for the CPU view. It needs root:

```
tar xzf pdbtop-v0.7.3-arm64-macos.tar.gz      # x86_64-macos on Intel Macs
cd pdbtop-v0.7.3-arm64-macos
xattr -d com.apple.quarantine pdbtop          # downloaded with a browser
sudo ./pdbtop --name myapp
```

The binary is not signed, so a copy downloaded with a browser is blocked
until the quarantine mark is removed as above.

Function names and lines come from the program's `.dSYM` (run `dsymutil`
on it, or keep the build's object files where they are). macOS keeps
system programs and apps signed with the hardened runtime closed even to
root, so pdbtop works with programs you build yourself. System libraries
show as the library name and an offset.

## Building

```
cargo build --release
```

The exe is in `target\release\pdbtop.exe` and has no other dependencies.

## Other tools

By the same author: [buildwhy](https://github.com/jhtrace/buildwhy) tells you why the clean build of a CMake project is slow and what to fix first, and [crashwhy](https://github.com/jhtrace/crashwhy) opens a crash dump in the browser and shows why it crashed.

## License

MIT
