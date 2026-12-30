//! REP (`ESC [ n b`, "the last character n times more"), which vt100 does not know. Claude Code
//! draws its lines with it in terminals that have it, so a screen made from what a program wrote
//! is given the characters themselves.

/// No line is longer, and a made-up count must not fill the memory.
const MOST: usize = 4096;

#[derive(Default)]
enum At {
    #[default]
    Text,
    Escape,
    Csi,
    /// OSC, DCS and the like, up to BEL or ST.
    Words,
}

/// Follows one program's output, in pieces of any size.
#[derive(Default)]
pub struct Repeats {
    at: At,
    /// The last character shown.
    last: Vec<u8>,
    /// A control sequence not yet whole.
    held: Vec<u8>,
}

impl Repeats {
    pub fn expand(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for &b in bytes {
            match self.at {
                At::Text if b == 0x1b => {
                    self.at = At::Escape;
                    self.held.push(b);
                    continue;
                }
                At::Text => {
                    match b {
                        0x80..0xc0 => self.last.push(b),
                        0x20.. => self.last = vec![b],
                        _ => {}
                    }
                    out.push(b);
                    continue;
                }
                At::Escape => {
                    self.held.push(b);
                    match b {
                        b'[' => {
                            self.at = At::Csi;
                            continue;
                        }
                        b']' | b'P' | b'_' | b'^' | b'X' => self.at = At::Words,
                        // Such as the choice of a character set, which has one more byte.
                        0x20..0x30 => continue,
                        _ => self.at = At::Text,
                    }
                }
                At::Csi => {
                    self.held.push(b);
                    match b {
                        0x40..=0x7e => self.at = At::Text,
                        0x1b => self.at = At::Escape,
                        _ if self.held.len() < 256 => continue,
                        _ => self.at = At::Text,
                    }
                    if b == b'b' && self.held[2..self.held.len() - 1].iter().all(u8::is_ascii_digit) {
                        let n = std::str::from_utf8(&self.held[2..self.held.len() - 1]).unwrap_or("");
                        let n = n.parse::<usize>().unwrap_or(1).clamp(1, MOST);
                        out.extend(self.last.repeat(n));
                        self.held.clear();
                        continue;
                    }
                }
                At::Words => {
                    out.push(b);
                    match b {
                        0x07 => self.at = At::Text,
                        // ST is ESC and a backslash, which the escape state ends with.
                        0x1b => {
                            out.pop();
                            self.held.push(b);
                            self.at = At::Escape;
                        }
                        _ => {}
                    }
                    continue;
                }
            }
            out.append(&mut self.held);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Repeats;

    #[test]
    fn a_repeated_character_is_written_out() {
        for (from, to) in [
            ("─\x1b[3b─", "─────"),
            ("a\x1b[b", "aa"),
            // The color between the two is no character.
            ("x\x1b[38;2;1;2;3m\x1b[2by", "x\x1b[38;2;1;2;3mxxy"),
            ("x\x1b]0;title\x07\x1b[1b", "x\x1b]0;title\x07x"),
            ("x\x1b]0;title\x1b\\\x1b[1b", "x\x1b]0;title\x1b\\x"),
            ("x\x1b(B\x1b[1b", "x\x1b(Bx"),
            ("\x1b[?1b\x1b[2Jk\r\n", "\x1b[?1b\x1b[2Jk\r\n"),
        ] {
            assert_eq!(String::from_utf8_lossy(&Repeats::default().expand(from.as_bytes())), to);
            let mut one = Repeats::default();
            let all: Vec<u8> = from.bytes().flat_map(|b| one.expand(&[b])).collect();
            assert_eq!(String::from_utf8_lossy(&all), to);
        }
        assert!(Repeats::default().expand(b"x\x1b[999999999b").len() < 5000);
    }
}
