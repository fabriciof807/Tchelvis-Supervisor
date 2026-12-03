pub fn strip_ansi_and_control(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\n' {
            out.push('\n');
        } else if c == '\t' {
            out.push(' ');
        } else if c == '\r' || c.is_control() {
            // drop
        } else {
            out.push(c);
        }
    }

    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" / ")
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut res: String = s.chars().take(max_chars - 1).collect();
    res.push('…');
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_and_truncate_preserve_text() {
        let cleaned = strip_ansi_and_control("\x1b[32mok\x1b[0m\nnext\tline");
        assert_eq!(cleaned, "ok / next line");
        assert_eq!(truncate_chars("abcdef", 4), "abc…");
        assert_eq!(truncate_chars("abc", 4), "abc");
    }
}
