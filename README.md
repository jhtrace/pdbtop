# pdbtop

`top` for the functions in your Windows programs.

pdbtop samples every CPU about 1000 times a second and shows, live, which
functions are using the CPU right now, with the source file and line from
your PDBs. No recording step, no trace files, nothing to open afterwards.

```
pdbtop   CPU busy 27.2%   last 5s   40000 samples
scanner.exe (4242)  CPU 25.4%  private 182.0 MB  working set 240.0 MB
TOTAL%  PROC%   FUNCTION                 SOURCE           MODULE        PROCESS
 15.00   60.91  Parser::ReadToken        parser.cpp:90    scanner.exe   scanner.exe (4242)
  4.00   16.24  Hash::Update             hash.cpp:32      scanner.exe   scanner.exe (4242)
  3.12   12.69  Parser::Parse            parser.cpp:156   scanner.exe   scanner.exe (4242)
  2.50   10.15  Scanner::ScanFile        scanner.cpp:62   scanner.exe   scanner.exe (4242)
```

Press Enter on a row to see the call stacks that led there and the source
around the hot line.

## Usage

Open a terminal with "Run as administrator" (kernel CPU sampling needs it),
then:

```
pdbtop                      every process on the machine
pdbtop --name myapp         only myapp.exe
pdbtop --pid 1234           only process 1234
pdbtop --name myapp --seconds 10    sample for 10 seconds, print a text report
pdbtop --demo               made-up data, to try the screen without admin rights
```

The columns:

- `TOTAL%` share of all CPU time on the machine, across all cores. A
  single thread spinning on an 8-core machine shows as 12.5%.
- `PROC%` share of the CPU time this process used.
- `SOURCE` the line inside the function that got the most samples.

Time spent in the kernel (system calls, page faults) is counted against the
user function that made the call, because that is the code you can change.
Samples that never reached user code show as `[kernel]`.

Keys: arrows to move, Enter for call stacks and source, Esc to go back,
`p` to pause, `q` to quit.

## Symbols

pdbtop uses DbgHelp, so it looks for PDBs where Visual Studio does: the
path stored in the binary, the binary's own folder, and `_NT_SYMBOL_PATH`.

If your PDBs are somewhere else:

```
pdbtop --name myapp --symbols D:\builds\1234\pdb
```

If the binary was built on another machine, the source paths in the PDB
point there. Map them to your checkout:

```
pdbtop --name myapp --source-map D:\agent\_work\1\s=C:\src\myapp
```

## How it works

pdbtop starts its own kernel ETW session with the `PROFILE` flag and call
stacks turned on for `SampledProfile` events. Events are read in real time
and counted in memory; nothing is written to disk. Addresses are turned
into names and lines with DbgHelp, and only for the addresses that actually
show up, so a large PDB costs nothing until one of its functions gets hot.

It uses a private "system logger" session, so it does not take the shared
"NT Kernel Logger" away from other tools. The session is stopped on exit,
on Ctrl+C and when the console window is closed.

## Limits

- x64 Windows 10 or later.
- Native code only. .NET and other JIT code show as raw addresses.
- No memory allocation tracking yet; memory is per-process totals.
- A process that exits before pdbtop has seen it may show raw addresses.

## Building

```
cargo build --release
```

The exe is in `target\release\pdbtop.exe` and has no other dependencies.

## License

MIT
