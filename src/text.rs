/// Replaces control characters with '?'.
///
/// Function names, file paths and source lines come from PDBs and files
/// pdbtop did not write. Printing them raw would let an escape sequence
/// inside one of them drive the terminal.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_replaced() {
        assert_eq!(printable("ok\x1b[31mred"), "ok?[31mred");
        assert_eq!(printable("a\rb\nc"), "a?b?c");
        assert_eq!(printable("Parser::Read<int>"), "Parser::Read<int>");
    }
}
