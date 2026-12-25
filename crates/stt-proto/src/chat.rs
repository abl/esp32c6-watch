//! A question to a chat model and its answer, as JSON (`/v1/chat/completions`).

use heapless::String;

use crate::Json;

/// Appends `text` as the inside of a JSON string. `None` if it does not fit.
pub fn escape<const N: usize>(text: &str, out: &mut String<N>) -> Option<()> {
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\').ok()?;
                out.push(c).ok()?;
            }
            // Line breaks and other control characters mean nothing in speech.
            c if c < ' ' => out.push(' ').ok()?,
            c => out.push(c).ok()?,
        }
    }
    Some(())
}

/// Collects the answer from the reply's bytes as they arrive: its first `"content"` string,
/// cut at `N` bytes, plus an optional `"watch_cmds"` action string emitted by watch-agent
/// tools (timers/alarms). Reasoning models add their thoughts under other names.
pub struct Answer<const N: usize> {
    json: Json,
    text: String<N>,
    cmds_json: Json,
    cmds: String<256>,
}

impl<const N: usize> Default for Answer<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Answer<N> {
    pub const fn new() -> Self {
        Self {
            json: Json::new(),
            text: String::new(),
            cmds_json: Json::new(),
            cmds: String::new(),
        }
    }
    pub fn feed(&mut self, input: &[u8]) {
        for &b in input {
            self.json.push(b"\"content\":\"", b, &mut self.text);
            self.cmds_json.push(b"\"watch_cmds\":\"", b, &mut self.cmds);
        }
    }
    /// Optional compact watch commands returned by watch-agent tools (e.g. `"T+600|Pasta"`).
    pub fn cmds(&self) -> &str {
        self.cmds.as_str()
    }
    /// The answer for the screen and the voice: printable ASCII, all the screen's font has,
    /// without Markdown marks and repeated spaces.
    pub fn plain(&self) -> String<N> {
        let mut out = String::new();
        for c in self.text.chars() {
            let c = match c {
                '*' | '`' | '#' => continue,
                '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
                '\u{2018}' | '\u{2019}' => '\'',
                '\u{201C}' | '\u{201D}' => '"',
                'à'..='å' => 'a',
                'ç' => 'c',
                'è'..='ë' => 'e',
                'ì'..='ï' => 'i',
                'ñ' => 'n',
                'ò'..='ö' => 'o',
                'ù'..='ü' => 'u',
                'É' => 'E',
                'Ö' => 'O',
                'Ü' => 'U',
                ' '..='~' => c,
                c if c.is_whitespace() => ' ',
                _ => continue,
            };
            if c == ' ' && (out.is_empty() || out.ends_with(' ')) {
                continue;
            }
            let _ = out.push(c); // never longer than `text`
        }
        if out.ends_with(' ') {
            out.pop();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answer_from_a_reasoning_model() {
        // Shape of a real reply (2026-12-25).
        let reply = r#"{"id":"c","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Frank\u202fHerbert wrote **Dune** \u2013 it\u2019s \"great\".\n\nCaf\u00e9 20\u00b0 \ud83d\ude00","reasoning":"Say \"content\":\"no\"","reasoning_content":"x"}}]}"#;
        for cut in 0..=reply.len() {
            let mut a = Answer::<128>::new();
            a.feed(&reply.as_bytes()[..cut]);
            a.feed(&reply.as_bytes()[cut..]);
            assert_eq!(a.plain(), "Frank Herbert wrote Dune - it's \"great\". Cafe 20");
        }
    }
    #[test]
    fn no_answer() {
        let mut a = Answer::<128>::new();
        a.feed(br#"{"choices":[{"message":{"content":null,"reasoning":"hm"}}]}"#);
        assert_eq!(a.plain(), "");
    }
    #[test]
    fn extracts_watch_cmds_alongside_content() {
        let reply = r#"{"id":"c","choices":[{"message":{"role":"assistant","content":"I set a 10 minute timer for pasta."}}],"watch_cmds":"T+600|Pasta;A+08:30:3e|School"}"#;
        for cut in 0..=reply.len() {
            let mut a = Answer::<128>::new();
            a.feed(&reply.as_bytes()[..cut]);
            a.feed(&reply.as_bytes()[cut..]);
            assert_eq!(a.plain(), "I set a 10 minute timer for pasta.");
            assert_eq!(a.cmds(), "T+600|Pasta;A+08:30:3e|School");
        }
    }
    #[test]
    fn escaping() {
        let mut out = String::<16>::new();
        assert_eq!(escape("a\"b\\c\nd é", &mut out), Some(()));
        assert_eq!(out, "a\\\"b\\\\c d é");
        assert_eq!(escape("12345", &mut out), None);
    }
}
