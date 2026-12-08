//! `pdbtop --demo`: made-up samples, so the screen can be tried on any
//! machine without admin rights. Also used to test the screen itself.

use crate::events::HeapEvent;
use crate::memory::{HeapLedger, HeapSnapshot};
use crate::profile::{Location, Resolver, StackFrame, Tick, Variable};
use crate::ui::{Memory, System, ThreadInfo};
use crate::waits::{ThreadStats, WaitKey, WaitStats, WaitTick};

const DEMO_PID: u32 = 4242;
/// A Windows process whose thread wakes the demo's main thread.
const CSRSS_PID: u32 = 588;
const SAMPLES_PER_SECOND: u64 = 8 * 1000;

/// (address, function, file, line). Addresses are made up.
const FUNCTIONS: &[(u64, &str, &str, u32)] = &[
    (0x1000, "Parser::ReadToken", r"C:\src\demo\parser.cpp", 88),
    (0x2000, "Parser::Parse", r"C:\src\demo\parser.cpp", 140),
    (0x3000, "Hash::Update", r"C:\src\demo\hash.cpp", 31),
    (0x4000, "Scanner::ScanFile", r"C:\src\demo\scanner.cpp", 57),
    (0x5000, "main", r"C:\src\demo\main.cpp", 12),
    (0x6000, "Cache::Insert", r"C:\src\demo\cache.cpp", 40),
    (
        0x7000,
        "malloc",
        r"minkernel\crts\ucrt\src\appcrt\heap\malloc.cpp",
        25,
    ),
    (0x8000, "Cache::Lookup", r"C:\src\demo\cache.cpp", 22),
    (0xD000, "WorkQueue::Pop", r"C:\src\demo\queue.cpp", 61),
    (0xE000, "WorkQueue::Push", r"C:\src\demo\queue.cpp", 35),
    (0xF000, "Logger::Flush", r"C:\src\demo\logger.cpp", 77),
    (0x11000, "Image::Decode", r"C:\src\demo\image.cpp", 53),
];

/// System functions the demo threads wait in, without source lines.
const SYSTEM_FUNCTIONS: &[(u64, &str, &str)] = &[
    (0xA000, "RtlAcquireSRWLockExclusive", "ntdll.dll"),
    (0xA800, "RtlReleaseSRWLockExclusive", "ntdll.dll"),
    (0xB000, "SleepConditionVariableSRW", "KernelBase.dll"),
    (0xB800, "WakeConditionVariable", "KernelBase.dll"),
    (0xC000, "WriteFile", "KernelBase.dll"),
    (0xC800, "ReadFile", "KernelBase.dll"),
    (0x9800, "NtReadFile", "ntdll.dll"),
];

const KERNEL: u64 = 0xFFFF_F800_0000_1000;

/// (waiting stack, waking stack, count, total ns, longest ns).
type DemoWait<'a> = (&'a [u64], Option<&'a [u64]>, u64, u64, u64);

const PROCESSES: &[(u32, &str)] = &[
    (4, "System"),
    (77, "other.exe"),
    (612, "svchost.exe"),
    (1180, "explorer.exe"),
    (2316, "Code.exe"),
    (DEMO_PID, "demo.exe"),
    (5120, "msedge.exe"),
    (6004, "devenv.exe"),
];

pub struct DemoSystem {
    second: u64,
    heap: Option<HeapLedger>,
    next_address: u64,
    /// Blocks the parser still holds, oldest first.
    parser_blocks: std::collections::VecDeque<u64>,
    /// The blocks of the current image, freed a few seconds later.
    burst_blocks: Vec<u64>,
    waits: bool,
}

impl DemoSystem {
    /// The short-lived helper thread alive this second, if any: a new
    /// one every seven seconds, so exited threads pile up like in a real
    /// program.
    fn helper(&self) -> Option<u32> {
        (self.second % 7 < 3).then(|| 4307 + (self.second / 7) as u32)
    }

    pub fn new(heap: bool) -> Self {
        DemoSystem {
            second: 0,
            heap: heap.then(HeapLedger::default),
            next_address: 0x1_0000_0000,
            parser_blocks: Default::default(),
            burst_blocks: Vec::new(),
            waits: false,
        }
    }

    /// The cache keeps everything (a slow leak); the parser holds on to at
    /// most its last 400 blocks, so it stops growing. Every 30 seconds an
    /// image is decoded: 12 MB for a few seconds, then freed (a spike).
    fn allocate(&mut self) {
        let Some(ledger) = &mut self.heap else {
            return;
        };
        match self.second % 30 {
            15..=17 => {
                for _ in 0..4 {
                    let address = self.next_address;
                    self.next_address += 0x100_0000;
                    let event = HeapEvent::Alloc {
                        heap: 1,
                        address,
                        size: 1024 * 1024,
                    };
                    ledger.apply(DEMO_PID, event, vec![0x7000, 0x11004, 0x4001, 0x5000]);
                    self.burst_blocks.push(address);
                }
            }
            21 => {
                for address in self.burst_blocks.drain(..) {
                    ledger.apply(DEMO_PID, HeapEvent::Free { heap: 1, address }, Vec::new());
                }
            }
            _ => {}
        }
        for index in 0..40u64 {
            let address = self.next_address;
            self.next_address += 0x1000;
            let (size, frames) = if index % 4 == 0 {
                (64 * 1024, vec![0x7000, 0x6003, 0x4001, 0x5000])
            } else {
                (2 * 1024, vec![0x7000, 0x2008, 0x4001, 0x5000])
            };
            let event = HeapEvent::Alloc {
                heap: 1,
                address,
                size,
            };
            ledger.apply(DEMO_PID, event, frames);
            if index % 4 != 0 {
                self.parser_blocks.push_back(address);
            }
            if self.parser_blocks.len() > 400
                && let Some(oldest) = self.parser_blocks.pop_front()
            {
                let free = HeapEvent::Free {
                    heap: 1,
                    address: oldest,
                };
                ledger.apply(DEMO_PID, free, Vec::new());
            }
        }
    }
}

impl Resolver for DemoSystem {
    fn locate(&mut self, _pid: u32, address: u64) -> Location {
        if let Some((_, function, module)) = SYSTEM_FUNCTIONS
            .iter()
            .find(|(start, ..)| address >= *start && address < start + 0x800)
        {
            return Location {
                function: function.to_string(),
                module: module.to_string(),
                file: None,
                line: 0,
            };
        }
        let entry = FUNCTIONS
            .iter()
            .find(|(start, ..)| address >= *start && address < start + 0x1000);
        match entry {
            Some((start, function, file, line)) => Location {
                function: function.to_string(),
                module: if *start == 0x7000 {
                    "ucrtbase.dll"
                } else {
                    "demo.exe"
                }
                .to_string(),
                file: Some(file.to_string()),
                line: line + (address - start) as u32,
            },
            None => Location {
                function: format!("0x{address:x}"),
                module: "?".to_string(),
                file: None,
                line: 0,
            },
        }
    }

    fn stack_frame(&mut self, pid: u32, address: u64) -> Option<StackFrame> {
        let function = self.locate(pid, address).function;
        let variable = |name: &str, type_name: &str, size, parameter, in_register| Variable {
            name: name.to_string(),
            type_name: type_name.to_string(),
            size,
            parameter,
            in_register,
        };
        let (frame_bytes, variables) = match function.as_str() {
            "Parser::ReadToken" => (
                88,
                vec![
                    variable("token", "Token", 48, false, false),
                    variable("word", "std::basic_string<char>", 32, false, false),
                    variable("this", "Parser*", 8, true, true),
                ],
            ),
            "Scanner::ScanFile" => (
                4296,
                vec![
                    variable("buffer", "char[4096]", 4096, false, false),
                    variable("parser", "Parser", 104, false, false),
                    variable("path", "const std::filesystem::path&", 8, true, true),
                    variable("root", "Node*", 8, false, true),
                ],
            ),
            _ => (56, vec![variable("this", "void*", 8, true, true)]),
        };
        Some(StackFrame {
            frame_bytes: Some(frame_bytes),
            variables,
        })
    }

    fn process_name(&mut self, pid: u32) -> String {
        if pid == DEMO_PID {
            "demo.exe"
        } else if pid == CSRSS_PID {
            "csrss.exe"
        } else {
            "other.exe"
        }
        .to_string()
    }
}

impl System for DemoSystem {
    fn set_sample_rate(&mut self, _per_second: u32) -> Result<(), String> {
        Ok(())
    }
    fn take_tick(&mut self) -> Tick {
        self.second += 1;
        self.allocate();
        // The hash share grows and shrinks so the table visibly moves.
        let wave = self.second % 10;
        let stacks: &[(&[u64], u64)] = &[
            (&[0x1002, 0x2004, 0x4001, 0x5000], 900),
            (&[0x1000, 0x2004, 0x4001, 0x5000], 300),
            (&[0x3001, 0x4003, 0x5000], 200 + wave * 60),
            (&[0x2010, 0x4001, 0x5000], 250),
            (&[0x4005, 0x5000], 120),
            (&[KERNEL, 0x4002, 0x5000], 80),
            // Reading the files: time inside Windows, counted under ScanFile.
            (&[KERNEL, 0x9800, 0xC800, 0x4004, 0x5000], 140),
        ];

        let mut tick = Tick::default();
        for (frames, count) in stacks {
            tick.stacks.insert((DEMO_PID, frames.to_vec()), *count);
        }
        tick.stacks.insert((77, vec![0x9000]), 150);
        // What each demo thread was last seen running.
        tick.threads
            .insert(4301, (DEMO_PID, vec![0x1002, 0x2004, 0x4001, 0x5000]));
        for tid in 4302..4306 {
            tick.threads
                .insert(tid, (DEMO_PID, vec![0x3001, 0x4003, 0x5000]));
        }

        let busy: u64 = tick.stacks.values().sum();
        tick.samples = SAMPLES_PER_SECOND;
        tick.idle_samples = SAMPLES_PER_SECOND - busy;
        tick
    }

    fn memory(&mut self, pid: u32) -> Option<Memory> {
        (pid == DEMO_PID).then_some(Memory {
            private_bytes: 182 * 1024 * 1024,
            working_set: 240 * 1024 * 1024,
        })
    }

    fn heap_snapshot(&mut self) -> Option<HeapSnapshot> {
        self.heap.as_ref().map(HeapLedger::snapshot)
    }

    fn processes(&mut self) -> Vec<(u32, String)> {
        PROCESSES
            .iter()
            .map(|(pid, name)| (*pid, name.to_string()))
            .collect()
    }

    fn start_heap(&mut self, _pids: &[u32]) -> Result<(), String> {
        self.heap = Some(HeapLedger::default());
        Ok(())
    }

    fn stop_heap(&mut self) {
        self.heap = None;
    }

    fn set_symbol_folders(&mut self, _folders: &[String]) {}

    fn start_waits(&mut self, _pids: &[u32]) -> Result<(), String> {
        self.waits = true;
        Ok(())
    }

    fn stop_waits(&mut self) {
        self.waits = false;
    }

    fn threads(&mut self, pid: u32) -> Vec<ThreadInfo> {
        if pid != DEMO_PID {
            return Vec::new();
        }
        let thread = |tid, name: &str, start_address| ThreadInfo {
            tid,
            name: name.to_string(),
            start_address,
        };
        let mut threads = vec![thread(4301, "", 0x5000), thread(4306, "logger", 0xF000)];
        threads.extend((4302..4306).map(|tid| thread(tid, "worker", 0xD000)));
        // A short-lived helper comes and goes, so the count moves.
        if let Some(tid) = self.helper() {
            threads.push(thread(tid, "", 0x4000));
        }
        threads
    }

    /// Workers wait for the queue, the scanner waits for the cache lock
    /// that inserts hold, and the logger waits for the disk.
    fn take_waits(&mut self) -> Option<WaitTick> {
        if !self.waits {
            return None;
        }
        let wave = self.second % 10;
        let ms = 1_000_000;
        let waits: &[DemoWait] = &[
            (
                &[KERNEL, 0xA004, 0x8004, 0x4001, 0x5000],
                Some(&[KERNEL, 0xA804, 0x6003, 0x4001, 0x5000]),
                120,
                (380 + wave * 40) * ms,
                14 * ms,
            ),
            (
                &[KERNEL, 0xB004, 0xD002, 0x5000],
                Some(&[KERNEL, 0xB804, 0xE001, 0x4001, 0x5000]),
                900,
                2100 * ms,
                9 * ms,
            ),
            (
                &[KERNEL, 0xC004, 0xF003, 0x5000],
                Some(&[KERNEL]),
                40,
                150 * ms,
                22 * ms,
            ),
        ];
        let mut tick = WaitTick::default();
        // main (4301) runs the scanner and feeds four workers; one logger.
        let ms = |value: u64| value * 1_000_000;
        let thread = |running, waiting, waits| ThreadStats {
            pid: DEMO_PID,
            running: ms(running),
            waiting: ms(waiting),
            waits,
        };
        tick.threads.insert(4301, thread(640, 330, 120));
        for (index, tid) in (4302..4306).enumerate() {
            let busy = 90 + index as u64 * 25 + wave * 3;
            tick.threads.insert(tid, thread(busy, 1000 - busy, 225));
            let pushed = WaitStats {
                count: 200,
                total: ms(500 - busy / 2),
                longest: ms(9),
            };
            tick.wakes.insert((DEMO_PID, 4301, tid), pushed);
            tick.wakes.insert(
                (DEMO_PID, tid, 4301),
                WaitStats {
                    count: 30,
                    total: ms(80 + index as u64 * 10),
                    longest: ms(14),
                },
            );
        }
        tick.threads.insert(4306, thread(20, 980, 40));
        if let Some(tid) = self.helper() {
            tick.threads.insert(tid, thread(300, 700, 30));
        }
        // Window messages come from another process.
        tick.wakes.insert(
            (CSRSS_PID, 720, 4301),
            WaitStats {
                count: 12,
                total: ms(40),
                longest: ms(5),
            },
        );
        // Workers wait for work, one is stuck behind the cache lock, and
        // the logger waits for the disk.
        let queue = vec![KERNEL, 0xB004, 0xD002, 0x5000];
        for tid in 4302..4305 {
            tick.longest.insert(tid, (queue.clone(), ms(9)));
        }
        let lock = vec![KERNEL, 0xA004, 0x8004, 0x4001, 0x5000];
        tick.longest.insert(4305, (lock, ms(14)));
        let disk = vec![KERNEL, 0xC004, 0xF003, 0x5000];
        tick.longest.insert(4306, (disk, ms(22)));
        for (frames, waker, count, total, longest) in waits {
            tick.waits.insert(
                WaitKey {
                    pid: DEMO_PID,
                    frames: frames.to_vec(),
                    waker: waker.map(|w| (DEMO_PID, w.to_vec())),
                },
                WaitStats {
                    count: *count,
                    total: *total,
                    longest: *longest,
                },
            );
        }
        Some(tick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Filter, Period, Window, build_report};

    #[test]
    fn demo_top_row_is_the_token_reader() {
        let mut system = DemoSystem::new(false);
        let mut window = Window::new(Period::All);
        for _ in 0..3 {
            window.push(system.take_tick());
        }
        let report = build_report(&window, &Filter::default(), &mut system);
        assert_eq!(report.rows[0].function, "Parser::ReadToken");
        assert_eq!(report.rows[0].line, 90);
    }

    #[test]
    fn demo_heap_blames_the_cache() {
        use crate::memory::build_heap_report;

        let mut system = DemoSystem::new(true);
        system.take_tick();
        let snapshot = system.heap_snapshot().unwrap();
        let rows = build_heap_report(&snapshot, &Filter::default(), &mut system);
        assert_eq!(rows[0].function, "Cache::Insert");
        assert_eq!(rows[0].live_bytes, 10 * 64 * 1024);
        assert_eq!(rows[1].function, "Parser::Parse");
    }
}
