//! `pdbtop --demo`: made-up samples, so the screen can be tried on any
//! machine without admin rights. Also used to test the screen itself.

use crate::events::HeapEvent;
use crate::memory::{HeapLedger, HeapSnapshot};
use crate::profile::{Location, Resolver, StackFrame, Tick, Variable};
use crate::ui::{Memory, System};

const DEMO_PID: u32 = 4242;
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
];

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
}

impl DemoSystem {
    pub fn new(heap: bool) -> Self {
        DemoSystem {
            second: 0,
            heap: heap.then(HeapLedger::default),
            next_address: 0x1_0000_0000,
        }
    }

    /// The cache keeps everything (a slow leak); the parser frees half.
    fn allocate(&mut self) {
        let Some(ledger) = &mut self.heap else {
            return;
        };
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
            if index % 4 != 0 && index % 2 == 0 {
                ledger.apply(DEMO_PID, HeapEvent::Free { heap: 1, address }, Vec::new());
            }
        }
    }
}

impl Resolver for DemoSystem {
    fn locate(&mut self, _pid: u32, address: u64) -> Location {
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
        } else {
            "other.exe"
        }
        .to_string()
    }
}

impl System for DemoSystem {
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
            (&[0xFFFF_F800_0000_1000, 0x4002, 0x5000], 80),
        ];

        let mut tick = Tick::default();
        for (frames, count) in stacks {
            tick.stacks.insert((DEMO_PID, frames.to_vec()), *count);
        }
        tick.stacks.insert((77, vec![0x9000]), 150);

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
