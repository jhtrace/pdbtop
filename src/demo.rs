//! `pdbtop --demo`: made-up samples, so the screen can be tried on any
//! machine without admin rights. Also used to test the screen itself.

use crate::profile::{Location, Resolver, Tick};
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
];

pub struct DemoSystem {
    second: u64,
}

impl DemoSystem {
    pub fn new() -> Self {
        DemoSystem { second: 0 }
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
                module: "demo.exe".to_string(),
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Filter, Window, build_report};

    #[test]
    fn demo_top_row_is_the_token_reader() {
        let mut system = DemoSystem::new();
        let mut window = Window::new(3);
        for _ in 0..3 {
            window.push(system.take_tick());
        }
        let report = build_report(&window, &Filter::default(), &mut system);
        assert_eq!(report.rows[0].function, "Parser::ReadToken");
        assert_eq!(report.rows[0].line, 90);
    }
}
