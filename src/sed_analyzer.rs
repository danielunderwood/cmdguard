//! Static analysis for sed command lines
//!
//! A sed script can write files (`w`, `W`, `s///w`), run commands (`e`,
//! `s///e`) and read other files (`r`, `R`). This parser decides whether a
//! `sed` invocation does nothing but transform stdin to stdout, and exposes the
//! answer to policies as `input.sed_analysis`.
//!
//! It recognises harmless commands and refuses everything else, so an unknown
//! command, option or piece of syntax is never reported as harmless. It accepts
//! a construct only where the seds it may run under agree on where it ends;
//! otherwise text that one of them skips could be a command to another. Those
//! are GNU sed 4.8 to 4.10 and the BSD sed of macOS and FreeBSD, in a UTF-8 or C
//! locale. (In a locale such as GBK, `|` can be the second byte of a character.)

use serde::Serialize;

/// BSD sed reads at most 2048 bytes of a script line at a time and takes the rest
/// for a new line, so the end of a long comment or label could be a command.
const MAX_LINE_BYTES: usize = 2000;

/// What a `sed` command line does, as exposed to policies
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SedAnalysis {
    /// Whether every option and script was recognised as only transforming
    /// stdin to stdout
    pub is_stdout_only: bool,
    /// The first thing that was not
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concern: Option<String>,
}

/// Analyze a command if it is sed
pub fn analyze_if_sed(binary_name: &str, raw_command: &str) -> Option<SedAnalysis> {
    (binary_name == "sed").then(|| analyze(raw_command))
}

/// Analyze a `sed` command as written in the shell
pub fn analyze(raw_command: &str) -> SedAnalysis {
    let concern = check_command(raw_command).err();
    SedAnalysis {
        is_stdout_only: concern.is_none(),
        concern,
    }
}

fn check_command(raw_command: &str) -> Result<(), String> {
    let words = literal_words(raw_command)
        .ok_or("the shell may change the arguments before sed sees them")?;
    let mut words = words.iter().map(String::as_str);
    if words.next() != Some("sed") {
        return Err("it is run through a path, a variable or another command".to_string());
    }

    let mut expressions = 0;
    let mut operands = 0;
    while let Some(word) = words.next() {
        if operands > 0 {
            // GNU sed still accepts options here, but to BSD sed it is a file.
            return Err("it may read another file".to_string());
        }
        let script = match word {
            "--quiet" | "--silent" | "--regexp-extended" | "--separate" | "--unbuffered"
            | "--null-data" => continue,
            "--expression" => {
                expressions += 1;
                words.next().ok_or("`--expression` has no script")?
            }
            _ if word.starts_with("--expression=") => {
                expressions += 1;
                &word["--expression=".len()..]
            }
            _ if word.starts_with('-') => {
                let options = word[1..].trim_start_matches(['n', 'E', 'r', 's', 'u', 'z']);
                match options.strip_prefix('e') {
                    Some("") => {
                        expressions += 1;
                        words.next().ok_or("`-e` has no script")?
                    }
                    Some(attached) => {
                        expressions += 1;
                        attached
                    }
                    None if options.is_empty() && word != "-" => continue,
                    None => return Err(format!("option `{word}` is not recognised")),
                }
            }
            _ => {
                operands += 1;
                word
            }
        };
        check_script(script)?;
    }

    // With `-e` every operand is an input file, otherwise the first is the script.
    match (expressions, operands) {
        (0, 0) => Err("there is no script".to_string()),
        (0, 1) | (_, 0) => Ok(()),
        _ => Err("it may read another file".to_string()),
    }
}

/// Split a command into the words the shell passes to it, or `None` if anything
/// in it is expanded or otherwise not plain text.
fn literal_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();

    while let Some(c) = chars.next() {
        if matches!(c, ' ' | '\t') {
            words.extend(word.take());
            continue;
        }
        let word = word.get_or_insert_with(String::new);
        match c {
            '\'' => loop {
                match chars.next()? {
                    // With RC_QUOTES, zsh would continue the string here.
                    '\'' if chars.peek() == Some(&'\'') => return None,
                    '\'' => break,
                    c => word.push(c),
                }
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    '`' => return None,
                    // Only before these is a `$` certain to stay a `$`.
                    '$' if !matches!(chars.peek(), Some('/' | '|' | '"')) => return None,
                    '\\' => match chars.next()? {
                        '\n' => return None,
                        c @ ('$' | '`' | '"' | '\\') => word.push(c),
                        c => word.extend(['\\', c]),
                    },
                    c => word.push(c),
                }
            },
            '\\' => word.push(chars.next().filter(|c| *c != '\n')?),
            'A'..='Z' | 'a'..='z' | '0'..='9' => word.push(c),
            '_' | '/' | '.' | ',' | ':' | '=' | '@' | '%' | '+' | '^' | '-' => word.push(c),
            _ => return None,
        }
    }
    words.extend(word);
    Some(words)
}

/// Check that a script consists of harmless commands.
///
/// Every construct has to end on the line it starts on, so a newline always
/// separates commands. BSD sed reads a label up to the end of its line, which
/// then only ever hides commands that were checked anyway.
fn check_script(script: &str) -> Result<(), String> {
    let mut open_blocks = 0;
    for line in script.split('\n') {
        if line.len() > MAX_LINE_BYTES {
            return Err("a script line is too long".to_string());
        }
        ScriptLine {
            rest: line.as_bytes(),
        }
        .check(&mut open_blocks)?;
    }
    match open_blocks {
        0 => Ok(()),
        _ => Err("a `{` is not closed".to_string()),
    }
}

/// The part of a script line that has not been parsed yet
struct ScriptLine<'a> {
    rest: &'a [u8],
}

impl ScriptLine<'_> {
    fn check(&mut self, open_blocks: &mut usize) -> Result<(), String> {
        loop {
            self.skip(|b| matches!(b, b' ' | b'\t' | b';'));
            if matches!(self.peek(), None | Some(b'#')) {
                return Ok(());
            }
            self.addresses()?;
            match self.next().ok_or("a command is missing")? {
                b'{' => {
                    *open_blocks += 1;
                    continue;
                }
                b'}' => {
                    *open_blocks = open_blocks
                        .checked_sub(1)
                        .ok_or("a `}` has no matching `{`")?;
                }
                b'=' | b'd' | b'D' | b'g' | b'G' | b'h' | b'H' | b'n' | b'N' | b'p' | b'P'
                | b'x' | b'z' => {}
                b'l' | b'q' | b'Q' => {
                    self.skip_blanks();
                    self.skip(|b| b.is_ascii_digit());
                }
                b':' => {
                    if self.label() == 0 {
                        return Err("a label is not recognised".to_string());
                    }
                }
                b'b' | b't' | b'T' => {
                    self.skip_blanks();
                    self.label();
                }
                b's' => {
                    let delimiter = self.delimiter()?;
                    self.regex(delimiter)?;
                    self.text(delimiter)?;
                    self.skip(|b| {
                        matches!(b, b'g' | b'p' | b'i' | b'I' | b'm' | b'M' | b'0'..=b'9')
                    });
                    self.skip_blanks();
                    match self.peek() {
                        Some(b'w') => return Err("`s///w` writes to a file".to_string()),
                        Some(b'e') => return Err("`s///e` runs a command".to_string()),
                        _ => {}
                    }
                }
                b'y' => {
                    let delimiter = self.delimiter()?;
                    let start = self.rest;
                    self.text(delimiter)?;
                    self.text(delimiter)?;
                    // Older macOS sed looks for a closing `]` here.
                    if start[..start.len() - self.rest.len()].contains(&b'[') {
                        return Err("a `[` in `y` is not recognised".to_string());
                    }
                }
                command @ (b'w' | b'W') => {
                    return Err(format!("`{}` writes to a file", command as char))
                }
                command @ (b'r' | b'R') => {
                    return Err(format!("`{}` reads another file", command as char))
                }
                b'e' => return Err("`e` runs a command".to_string()),
                command => {
                    return Err(format!(
                        "sed command `{}` is not recognised",
                        command.escape_ascii()
                    ))
                }
            }
            self.skip_blanks();
            if !matches!(self.peek(), None | Some(b';' | b'}' | b'#')) {
                return Err("the text after a command is not recognised".to_string());
            }
        }
    }

    /// `addr`, `addr,addr` or nothing, with an optional `!`
    fn addresses(&mut self) -> Result<(), String> {
        if self.address()? {
            self.skip_blanks();
            if self.eat(b',') {
                self.skip_blanks();
                if self.eat(b'+') || self.eat(b'~') {
                    self.number()?;
                } else if !self.address()? {
                    return Err("an address is not recognised".to_string());
                }
                self.skip_blanks();
            }
        }
        if self.eat(b'!') {
            self.skip_blanks();
        }
        Ok(())
    }

    fn address(&mut self) -> Result<bool, String> {
        match self.peek() {
            Some(b'0'..=b'9') => {
                self.number()?;
                if self.eat(b'~') {
                    self.number()?;
                }
            }
            Some(b'$') => {
                self.next();
            }
            Some(b'/' | b'\\') => {
                self.eat(b'\\');
                let delimiter = self.delimiter()?;
                self.regex(delimiter)?;
                self.skip(|b| matches!(b, b'I' | b'M'));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn number(&mut self) -> Result<(), String> {
        match self.skip(|b| b.is_ascii_digit()) {
            0 => Err("an address is not recognised".to_string()),
            _ => Ok(()),
        }
    }

    fn label(&mut self) -> usize {
        self.skip(|b| b.is_ascii_alphanumeric() || b == b'_')
    }

    fn delimiter(&mut self) -> Result<u8, String> {
        self.next()
            .filter(|b| b.is_ascii_punctuation() && !matches!(b, b'\\' | b'[' | b']'))
            .ok_or_else(|| "a delimiter is not recognised".to_string())
    }

    /// Skip a regex and its closing delimiter
    fn regex(&mut self, delimiter: u8) -> Result<(), String> {
        loop {
            match self.next().ok_or("a regex is not closed")? {
                b if b == delimiter => return Ok(()),
                b'[' => self.bracket_expression()?,
                // GNU sed 4.10 reads `\cX` as one escape even if X is the
                // delimiter; other versions do not.
                b'\\' if self.next().is_none_or(|b| b == b'c') => {
                    return Err("a regex escape is not recognised".to_string())
                }
                _ => {}
            }
        }
    }

    /// Skip the rest of a bracket expression, in which the delimiter and a
    /// backslash are ordinary characters
    fn bracket_expression(&mut self) -> Result<(), String> {
        self.eat(b'^');
        self.eat(b']');
        loop {
            match self.next().ok_or("a bracket expression is not closed")? {
                b']' => return Ok(()),
                b'[' if self.eat(b':') => {
                    self.skip(|b| b.is_ascii_lowercase());
                    if !(self.eat(b':') && self.eat(b']')) {
                        return Err("a character class is not recognised".to_string());
                    }
                }
                b'[' if matches!(self.peek(), Some(b'.' | b'=')) => {
                    return Err("a collating element is not recognised".to_string())
                }
                _ => {}
            }
        }
    }

    /// Skip a replacement or `y` string and its closing delimiter
    fn text(&mut self, delimiter: u8) -> Result<(), String> {
        loop {
            match self.next().ok_or("a command is not closed")? {
                b if b == delimiter => return Ok(()),
                b'\\' => {
                    self.next().ok_or("a command continues on the next line")?;
                }
                _ => {}
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.rest.first().copied()
    }

    fn next(&mut self) -> Option<u8> {
        let (first, rest) = self.rest.split_first()?;
        self.rest = rest;
        Some(*first)
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        if found {
            self.next();
        }
        found
    }

    /// Skip matching bytes and return how many there were
    fn skip(&mut self, matches: impl Fn(u8) -> bool) -> usize {
        let count = self.rest.iter().take_while(|b| matches(**b)).count();
        self.rest = &self.rest[count..];
        count
    }

    fn skip_blanks(&mut self) {
        self.skip(|b| matches!(b, b' ' | b'\t'));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn concern(command: &str) -> Option<String> {
        analyze(command).concern
    }

    fn assert_harmless(scripts: &[&str]) {
        for script in scripts {
            assert_eq!(check_script(script), Ok(()), "script: {script:?}");
        }
    }

    fn assert_refused(scripts: &[&str]) {
        for script in scripts {
            assert!(check_script(script).is_err(), "script: {script:?}");
        }
    }

    #[test]
    fn stdout_only_scripts_are_harmless() {
        assert_harmless(&[
            "s/a/b/",
            "s/w file/e cmd/2gpI",
            "s|/usr|/opt|;s#a#b#g ; y/wer/abc/",
            "s!a!b!;s%a%b%;s;a;b;;p",
            "1,/^end/p;/a/,$p;$!d;2~3p;/x/I,+2p;0,/x/M!d",
            r"\|/usr/|d;\,a,I,\;b;p",
            "/a/{s/b/c/;/d/{n;d};p}",
            "/a/{\n s/b/c/ # w comment\n}\n# e comment",
            r":a;N;$!ba;s/\n/ /g",
            "/x/{q5};$Q;l 5",
            "",
        ]);
    }

    #[test]
    fn delimiters_inside_brackets_do_not_end_the_regex() {
        assert_harmless(&[
            "s/[^/]*$//",
            "s/[^]]*//",
            "s/[]/]w/x/",
            r"s/\[[^]]*\]//g",
            "s/[&/]/x/",
            r"s/[\/]/x/",
            r"s/[\]/x/",
            "s/[[:alpha:]/]/x/",
            "s/[[/]/x/",
            "/[^/]/d",
        ]);
        // The text after each bracket expression is a command.
        assert_refused(&[
            "s/[/]/;s/w f/x/",
            "/[[:alpha:]/s/]/e id;#/",
            "s#[]#]#;s#w out#b#",
            "s#[^]#]#;s#w out#b#",
            r"s#[\]x[]#]#;s#w out#b#",
            "s/[/]/x/w f",
            "/[/]/w f",
        ]);
    }

    #[test]
    fn commands_and_flags_with_side_effects_are_refused() {
        assert_refused(&[
            "w f",
            "W f",
            "r f",
            "R f",
            "e",
            "1e id",
            "/x/ w f",
            "/x/!w f",
            "p;w f",
            "p\nw f",
            "{w f\n}",
            "s/a/b/w f",
            "s/a/b/ w f",
            "s/a/b/gw f",
            "s/a/b/e",
            "s/a/b/2ge",
            "y/a/b/w f",
            r"s/a\/b/c/w f",
        ]);
    }

    #[test]
    fn anything_not_recognised_is_refused() {
        assert_refused(&[
            "s/a/b",
            "s/a",
            "s/[a/b/",
            r"s/a\",
            "sxaxbx",
            r"s\a\b\",
            "s a b ",
            "y/a/b/g",
            "pp",
            "p}",
            "{p",
            "}",
            "1",
            "1,",
            "1,2,3p",
            "v",
            "a text",
            "i\\\ntext",
            "k",
            ":",
            ": a b",
            "s/a/b\\\nc/",
            "s/a\nb/c/",
            "1!!p",
            "é",
        ]);
    }

    /// Where sed implementations read a script differently, the parser must not
    /// pick one of the readings.
    #[test]
    fn scripts_that_implementations_read_differently_are_refused() {
        // GNU sed 4.10 lets `\c` escape the delimiter; earlier versions do not.
        assert_refused(&[r"s/\c/;s/w f/x/", r"s/a\c//b/"]);
        // Collating elements are rare and easy to misread.
        assert_refused(&["s/[[.a.]]/x/", "s/[[=a=]]/x/", "s/[[:a/]/x/"]);
        // Older macOS sed also reads `[` as a bracket expression in `y`.
        assert_refused(&["y,abcdefg,[B,;s,],;w out,", "y/[/(/"]);
        // BSD sed splits a script line after 2048 bytes, here inside a comment.
        let long = format!("#{}w f", "a".repeat(2047));
        assert_refused(&[&long]);
    }

    #[test]
    fn concern_names_the_command() {
        assert_eq!(concern("sed 'w f'").unwrap(), "`w` writes to a file");
        assert_eq!(concern("sed 's/a/b/e'").unwrap(), "`s///e` runs a command");
        assert_eq!(concern("sed '$r f'").unwrap(), "`r` reads another file");
    }

    #[test]
    fn options_and_scripts_are_recognised() {
        for command in [
            "sed p",
            "sed -n p",
            "sed -nE -e p -e'1d' --expression=2d --expression 3d",
            "sed -ne p",
            "sed -nep",
            "sed --quiet --regexp-extended p",
        ] {
            assert_eq!(concern(command), None, "command: {command}");
            assert!(analyze(command).is_stdout_only);
        }
        for command in [
            "sed",
            "sed -n",
            "sed -e",
            "sed -f x",
            "sed -i p",
            "sed -ni p",
            "sed --in-place p",
            "sed --bogus p",
            "sed --expr=p",
            "sed -l 5 p",
            "sed -- p",
            // BSD sed takes an option after the script for a file.
            "sed p -n",
            // A second operand, or any operand after `-e`, is a file to read.
            "sed p p",
            "sed -e p p",
            "sed -e 'w f'",
            "sed -ne'w f'",
            "sed --expression 'w f'",
            // A command left open by one `-e` is finished by the next.
            r"sed -e 'a\' -e 'x'",
            "sed -e '{' -e 'p' -e '}'",
            "timeout 5 sed p",
            "LC_ALL=C sed p",
        ] {
            assert!(!analyze(command).is_stdout_only, "command: {command}");
            assert!(concern(command).is_some(), "command: {command}");
        }
    }

    #[test]
    fn literal_words_are_what_the_shell_passes() {
        let words = |text: &str| literal_words(text);
        let some = |expected: &[&str]| Some(expected.iter().map(|w| w.to_string()).collect());
        assert_eq!(words("sed  -n\t1,5p"), some(&["sed", "-n", "1,5p"]));
        assert_eq!(words(r#"sed 'a"$x`\'"#), some(&["sed", r#"a"$x`\"#]));
        assert_eq!(
            words(r#"sed "a\"\$x\\\`\n""#),
            some(&["sed", r#"a"$x\`\n"#])
        );
        assert_eq!(words(r#"sed "a$/b$|c$""#), some(&["sed", "a$/b$|c$"]));
        assert_eq!(words(r"sed 'it'\''s'"), some(&["sed", "it's"]));
        assert_eq!(words("sed -e'a b'\"c\"d ''"), some(&["sed", "-ea bcd", ""]));
        for changed_by_the_shell in [
            // zsh with RC_QUOTES reads `''` inside quotes as a quote.
            "sed 'a''b'",
            "sed $x",
            "sed \"$x\"",
            "sed \"${x}\"",
            "sed \"$(x)\"",
            "sed \"`x`\"",
            "sed `x`",
            "sed {a,b}",
            "sed a*",
            "sed a?",
            "sed [a]",
            "sed ~",
            "sed $'a'",
            "sed 'a",
            "sed \"a",
            "sed a;b",
            "sed a>b",
            "sed a\nb",
            "sed a\\",
            "sed #a",
            "sed \"a\\\nb\"",
            "sed a\\\nb",
            "sed <(x)",
            "sed !a",
        ] {
            assert_eq!(
                words(changed_by_the_shell),
                None,
                "{changed_by_the_shell:?}"
            );
        }
    }
}
