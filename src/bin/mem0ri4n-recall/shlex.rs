//! Port of CPython's `shlex.shlex(line, posix=True, punctuation_chars=True)`
//! with `whitespace_split = True` and the default `commenters = "#"`, iterated
//! to the end (`list(lex)`). Errors are the two `ValueError`s shlex raises:
//! an unclosed quote and a trailing escape.
//!
//! With `whitespace_split` on, shlex's `wordchars` set decides nothing: every
//! character that is not whitespace, punctuation, a quote, `#` or `\` starts
//! or extends a word either way, so the set is not modelled.

const WHITESPACE: &[char] = &[' ', '\t', '\r', '\n'];
const PUNCTUATION: &[char] = &['(', ')', ';', '<', '>', '|', '&'];

#[derive(Clone, Copy, PartialEq)]
enum State {
    Space,
    Word,
    Punct,
    Quote(char),
    Escape,
    Eof,
}

pub struct Lexer {
    chars: Vec<char>,
    pos: usize,
    state: State,
    pushback: Vec<char>,
}

#[derive(Debug, PartialEq)]
pub struct ShlexError;

impl Lexer {
    pub fn new(line: &str) -> Self {
        Lexer {
            chars: line.chars().collect(),
            pos: 0,
            state: State::Space,
            pushback: Vec::new(),
        }
    }

    fn read_char(&mut self) -> Option<char> {
        if let Some(c) = self.pushback.pop() {
            return Some(c);
        }
        let c = self.chars.get(self.pos).copied();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    /// `instream.readline()`: through the next `\n`, or to the end.
    fn skip_line(&mut self) {
        while let Some(&c) = self.chars.get(self.pos) {
            self.pos += 1;
            if c == '\n' {
                break;
            }
        }
    }

    /// `read_token()`: `Ok(None)` is shlex's end of input.
    fn read_token(&mut self) -> Result<Option<String>, ShlexError> {
        let mut token = String::new();
        let mut quoted = false;
        // Where an escape returns to: a word, or the double quote it sat in.
        let mut escaped_state = State::Word;
        loop {
            let next = self.read_char();
            match self.state {
                State::Eof => {
                    token.clear();
                    break;
                }
                State::Space => match next {
                    None => {
                        self.state = State::Eof;
                        break;
                    }
                    Some(c) if WHITESPACE.contains(&c) => {
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some('#') => self.skip_line(),
                    Some('\\') => {
                        escaped_state = State::Word;
                        self.state = State::Escape;
                    }
                    Some(c) if PUNCTUATION.contains(&c) => {
                        token.push(c);
                        self.state = State::Punct;
                    }
                    Some(c @ ('\'' | '"')) => self.state = State::Quote(c),
                    Some(c) => {
                        token.push(c);
                        self.state = State::Word;
                    }
                },
                State::Quote(q) => {
                    quoted = true;
                    match next {
                        None => return Err(ShlexError),
                        Some(c) if c == q => self.state = State::Word,
                        Some('\\') if q == '"' => {
                            escaped_state = State::Quote(q);
                            self.state = State::Escape;
                        }
                        Some(c) => token.push(c),
                    }
                }
                State::Escape => {
                    let c = next.ok_or(ShlexError)?;
                    // Inside quotes only the quote itself or `\` is escapable.
                    if let State::Quote(q) = escaped_state {
                        if c != '\\' && c != q {
                            token.push('\\');
                        }
                    }
                    token.push(c);
                    self.state = escaped_state;
                }
                State::Word | State::Punct => match next {
                    None => {
                        self.state = State::Eof;
                        break;
                    }
                    Some(c) if WHITESPACE.contains(&c) => {
                        self.state = State::Space;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some('#') => {
                        self.skip_line();
                        self.state = State::Space;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some(c) if self.state == State::Punct => {
                        if PUNCTUATION.contains(&c) {
                            token.push(c);
                        } else {
                            self.pushback.push(c);
                            self.state = State::Space;
                            break;
                        }
                    }
                    Some(c @ ('\'' | '"')) => self.state = State::Quote(c),
                    Some('\\') => {
                        escaped_state = State::Word;
                        self.state = State::Escape;
                    }
                    Some(c) if !PUNCTUATION.contains(&c) => token.push(c),
                    Some(c) => {
                        self.pushback.push(c);
                        self.state = State::Space;
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                },
            }
        }
        if !quoted && token.is_empty() {
            return Ok(None);
        }
        Ok(Some(token))
    }
}

/// `list(lex)` for one line.
pub fn tokens(line: &str) -> Result<Vec<String>, ShlexError> {
    let mut lex = Lexer::new(line);
    let mut out = Vec::new();
    while let Some(t) = lex.read_token()? {
        out.push(t);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Vec<String> {
        tokens(s).unwrap()
    }

    #[test]
    fn matches_python_shlex() {
        // Expected lists are CPython 3.14 list(shlex.shlex(s, posix=True,
        // punctuation_chars=True)) with whitespace_split=True.
        assert_eq!(
            t("ls -la 2>/dev/null"),
            ["ls", "-la", "2", ">", "/dev/null"]
        );
        assert_eq!(
            t("for i in $(seq 1 15); do x; done"),
            ["for", "i", "in", "$", "(", "seq", "1", "15", ");", "do", "x", ";", "done"]
        );
        assert_eq!(t(r#"grep "a\|b" f"#), ["grep", r"a\|b", "f"]);
        assert_eq!(t(r"echo '' x"), ["echo", "", "x"]);
        assert_eq!(t("echo a#b c"), ["echo", "a"]);
        assert_eq!(t("cat <<'EOF'"), ["cat", "<<", "EOF"]);
        assert_eq!(t(r"a\ b"), ["a b"]);
        assert_eq!(t(r#""a\"b\x""#), [r#"a"b\x"#]);
        assert!(tokens("echo 'open").is_err());
        assert!(tokens("echo \\").is_err());
    }
}
