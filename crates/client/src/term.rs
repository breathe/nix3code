//! Lightweight ANSI/VT escape stripping and carriage-return/backspace normalization so thin
//! clients can display readable terminal text even without a full grid emulator.

/// Render raw PTY bytes into clean, human-readable text:
/// - decodes UTF-8 lossily,
/// - strips CSI (`ESC [ ...`), OSC (`ESC ] ... BEL/ST`), DCS/APC/PM/SOS (`ESC P/^/_/X ... ST`),
///   and 2-byte ESC sequences,
/// - normalizes `\r\n` to `\n`, rewinds the current line on bare `\r`, and handles `\x08` (BS).
pub fn render_plain(bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    let chars: Vec<char> = raw.chars().collect();
    let mut out: Vec<String> = vec![String::new()];
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        match c {
            '\x1b' => {
                i += 1;
                if i >= chars.len() {
                    break;
                }
                match chars[i] {
                    // CSI: ESC [ ... final byte 0x40..=0x7E
                    '[' => {
                        i += 1;
                        while i < chars.len() {
                            let ch = chars[i];
                            i += 1;
                            if ('@'..='~').contains(&ch) {
                                break;
                            }
                        }
                    }
                    // OSC: ESC ] ... BEL or ST (ESC \)
                    ']' => {
                        i += 1;
                        while i < chars.len() {
                            if chars[i] == '\x07' {
                                i += 1;
                                break;
                            }
                            if chars[i] == '\x1b' && i + 1 < chars.len() && chars[i + 1] == '\\' {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                    }
                    // DCS / SOS / PM / APC: ESC (P|X|^|_) ... ST (ESC \)
                    'P' | 'X' | '^' | '_' => {
                        i += 1;
                        while i < chars.len() {
                            if chars[i] == '\x1b' && i + 1 < chars.len() && chars[i + 1] == '\\' {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                    }
                    // Character-set selection: ESC ( X, ESC ) X, ESC * X, ESC + X
                    '(' | ')' | '*' | '+' => {
                        i = (i + 2).min(chars.len());
                    }
                    // Other 2-byte escape sequence
                    _ => {
                        i += 1;
                    }
                }
            }
            '\r' => {
                if i + 1 < chars.len() && chars[i + 1] == '\n' {
                    out.push(String::new());
                    i += 2;
                } else {
                    if let Some(line) = out.last_mut() {
                        line.clear();
                    }
                    i += 1;
                }
            }
            '\n' => {
                out.push(String::new());
                i += 1;
            }
            '\x08' => {
                if let Some(line) = out.last_mut() {
                    line.pop();
                }
                i += 1;
            }
            '\x07' | '\0' => {
                i += 1;
            }
            other if other.is_control() && other != '\t' => {
                i += 1;
            }
            other => {
                if let Some(line) = out.last_mut() {
                    line.push(other);
                }
                i += 1;
            }
        }
    }

    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_and_normalizes_cr_and_bs() {
        let input = b"\x1b]0;window title\x07\x1b[32mhello\x1b[0m\r\nold\rnew\r\nabc\x08d";
        assert_eq!(render_plain(input), "hello\nnew\nabd");
    }

    #[test]
    fn handles_incomplete_escape_at_end() {
        assert_eq!(render_plain(b"hi\x1b[31"), "hi");
        assert_eq!(render_plain(b"hi\x1b"), "hi");
    }
}
