//! Splits a shell command line into pipelines of words. Covers what bash,
//! PowerShell and cmd have in common; it does not expand anything.

/// One entry per pipeline, each with the words of its commands.
/// `literal`: a backslash does not escape, as in PowerShell and cmd.
pub(super) fn pipelines(text: &str, literal: bool) -> Vec<Vec<Vec<String>>> {
    let mut lexer = Lexer {
        chars: text.chars().collect(),
        literal,
        ..Lexer::default()
    };
    lexer.run();
    lexer.done
}

#[derive(Default)]
struct Lexer {
    chars: Vec<char>,
    at: usize,
    literal: bool,
    /// The word being read; `None` between words, so `""` is still a word.
    word: Option<String>,
    /// Part of the word was in quotes, so it is not syntax.
    was_quoted: bool,
    command: Vec<String>,
    pipeline: Vec<Vec<String>>,
    done: Vec<Vec<Vec<String>>>,
    /// The next word is the target of a redirection, not an argument.
    skip_word: bool,
    /// Ends of here-documents that start on the next line.
    heredocs: Vec<String>,
}

impl Lexer {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn starts_with(&self, text: &str) -> bool {
        text.chars()
            .enumerate()
            .all(|(i, c)| self.peek(i) == Some(c))
    }

    fn push(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    fn run(&mut self) {
        while let Some(c) = self.peek(0) {
            let start = self.word.is_none();
            match c {
                '@' if start && (self.starts_with("@'\n") || self.starts_with("@\"\n")) => {
                    self.here_string();
                    continue;
                }
                '\'' | '"' => {
                    self.quoted(c);
                    continue;
                }
                // Continued on the next line; otherwise both are ordinary,
                // so that `C:\dir` survives.
                '\\' | '`' if self.peek(1) == Some('\n') => {
                    self.end_word();
                    self.at += 1;
                }
                '\\' | '`' if self.starts_with_newline_after_cr() => {
                    self.end_word();
                    self.at += 2;
                }
                // `'don'\\''t'` in bash.
                '\\' if !self.literal && matches!(self.peek(1), Some('\'' | '"')) => {
                    self.at += 1;
                    let quote = self.peek(0).unwrap_or('\'');
                    self.push(quote);
                }
                // `OUT=$(npm install x)`: what is inside is a command.
                '$' if self.peek(1) == Some('(') && self.after_assignment() => {
                    self.word = None;
                    self.end_pipeline();
                    self.at += 1;
                }
                '#' if start => {
                    while self.peek(1).is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                '\n' => {
                    self.end_pipeline();
                    self.at += 1;
                    self.skip_heredocs();
                    continue;
                }
                ';' => self.end_pipeline(),
                '&' if self.peek(1) == Some('>') => self.end_word(),
                '&' => self.end_pipeline(),
                '|' if self.peek(1) == Some('|') => {
                    self.end_pipeline();
                    self.at += 1;
                }
                '|' => self.end_command(),
                '<' | '>' if self.peek(1) != Some('(') => {
                    self.redirection(c);
                    continue;
                }
                c if c.is_whitespace() => self.end_word(),
                c => self.push(c),
            }
            self.at += 1;
        }
        self.end_pipeline();
    }

    fn after_assignment(&self) -> bool {
        let word = self.word.as_ref().and_then(|w| w.strip_suffix('='));
        let name = |c: char| c.is_ascii_alphanumeric() || c == '_';
        word.is_some_and(|w| !w.is_empty() && w.chars().all(name))
    }

    fn starts_with_newline_after_cr(&self) -> bool {
        self.peek(1) == Some('\r') && self.peek(2) == Some('\n')
    }

    fn quoted(&mut self, quote: char) {
        self.word.get_or_insert_default();
        self.was_quoted = true;
        self.at += 1;
        while let Some(c) = self.peek(0) {
            if let Some(next @ ('"' | '\\')) = self.peek(1)
                && c == '\\'
                && quote == '"'
                && !self.literal
            {
                self.push(next);
                self.at += 2;
                continue;
            }
            self.at += 1;
            if c == quote {
                return;
            }
            self.push(c);
        }
    }

    /// PowerShell's `@'` … `'@`: one word, whatever is in it.
    fn here_string(&mut self) {
        let quote = self.peek(1).unwrap_or('\'');
        self.at += 3;
        self.word.get_or_insert_default();
        while let Some(c) = self.peek(0) {
            if c == '\n' && self.peek(1) == Some(quote) && self.peek(2) == Some('@') {
                self.at += 3;
                return;
            }
            self.push(c);
            self.at += 1;
        }
    }

    fn redirection(&mut self, c: char) {
        // `2>` and `*>`: the word so far only names a stream.
        if self
            .word
            .as_ref()
            .is_some_and(|w| w == "*" || w.chars().all(|c| c.is_ascii_digit()))
        {
            self.word = None;
        }
        self.end_word();
        if self.starts_with("<<") && !self.starts_with("<<<") {
            self.at += 2;
            self.heredoc_end();
            return;
        }
        while self.peek(0) == Some(c) {
            self.at += 1;
        }
        // `>&1` names a stream, not a background job.
        if self.peek(0) == Some('&') {
            self.at += 1;
        }
        self.skip_word = true;
    }

    /// Reads `EOF`, `-EOF` or `'EOF'` after `<<`.
    fn heredoc_end(&mut self) {
        while matches!(self.peek(0), Some(' ' | '-' | '\t')) {
            self.at += 1;
        }
        let quote = self.peek(0).filter(|c| matches!(c, '\'' | '"'));
        if quote.is_some() {
            self.at += 1;
        }
        let mut end = String::new();
        while let Some(c) = self.peek(0) {
            let ends = match quote {
                Some(quote) => c == quote || c == '\n',
                None => c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | ')'),
            };
            if ends {
                break;
            }
            if c != '\\' {
                end.push(c);
            }
            self.at += 1;
        }
        if quote.is_some() && self.peek(0) == quote {
            self.at += 1;
        }
        if !end.is_empty() {
            self.heredocs.push(end);
        }
    }

    /// The text of a here-document is data, not commands.
    fn skip_heredocs(&mut self) {
        for end in std::mem::take(&mut self.heredocs) {
            while self.at < self.chars.len() {
                let rest = &self.chars[self.at..];
                let length = rest.iter().position(|&c| c == '\n').unwrap_or(rest.len());
                let line: String = rest[..length].iter().collect();
                self.at = (self.at + length + 1).min(self.chars.len());
                if line.trim() == end {
                    break;
                }
            }
        }
    }

    fn end_word(&mut self) {
        let quoted = std::mem::take(&mut self.was_quoted);
        let Some(word) = self.word.take() else {
            return;
        };
        if std::mem::take(&mut self.skip_word) {
            return;
        }
        // `if ($?) { npm install x }`
        if !quoted && (word == "{" || word == "}") {
            self.end_pipeline();
        } else {
            self.command.push(word);
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        self.skip_word = false;
        let mut words = std::mem::take(&mut self.command);
        // `(cd web && npm install x)`: the brackets are not part of a name.
        if let Some(first) = words.first_mut() {
            *first = first.trim_start_matches(['(', '{']).to_owned();
        }
        if let Some(last) = words.last_mut() {
            let open = last.matches('(').count();
            let extra = last.matches(')').count().saturating_sub(open);
            for _ in 0..extra {
                if last.ends_with(')') {
                    last.pop();
                }
            }
        }
        words.retain(|w| !w.is_empty());
        if !words.is_empty() {
            self.pipeline.push(words);
        }
    }

    fn end_pipeline(&mut self) {
        self.end_command();
        if !self.pipeline.is_empty() {
            self.done.push(std::mem::take(&mut self.pipeline));
        }
    }
}
