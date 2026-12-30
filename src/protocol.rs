//! The text of the MPD protocol, after its published description:
//! <https://mpd.readthedocs.io/en/latest/protocol.html>. No I/O.

use crate::library::{Filter, Match, Tag};
use std::ops::Range;

/// The numbers clients know errors by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    NotList = 1,
    Argument = 2,
    Password = 3,
    Permission = 4,
    Unknown = 5,
    NoExist = 50,
    TooLarge = 51,
    System = 52,
    PlayerSync = 55,
    Exist = 56,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    pub code: Code,
    pub message: String,
}
pub type Result<T> = std::result::Result<T, Ack>;

impl Ack {
    pub fn new(code: Code, message: impl Into<String>) -> Ack {
        Ack { code, message: message.into() }
    }
    pub fn argument(message: impl Into<String>) -> Ack {
        Ack::new(Code::Argument, message)
    }
    /// The line for command number `index` of a list.
    pub fn line(&self, index: usize, command: &str) -> String {
        format!("ACK [{}@{index}] {{{command}}} {}\n", self.code as u32, self.message.replace('\n', " "))
    }
}

/// Split a line into the command and its arguments.
pub fn words(line: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        if let Some(quoted) = rest.strip_prefix('"') {
            let (word, after) = quoted_word(quoted, '"')?;
            if !after.is_empty() && !after.starts_with([' ', '\t']) {
                return Err(Ack::argument("Space expected after closing '\"'"));
            }
            words.push(word);
            rest = after.trim_start();
        } else {
            let end = rest.find([' ', '\t']).unwrap_or(rest.len());
            words.push(rest[..end].to_string());
            rest = rest[end..].trim_start();
        }
    }
    Ok(words)
}

/// The text up to the closing quote, and what follows it.
fn quoted_word(s: &str, quote: char) -> Result<(String, &str)> {
    let mut word = String::new();
    let mut chars = s.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => word.extend(chars.next().map(|(_, c)| c)),
            c if c == quote => return Ok((word, &s[at + c.len_utf8()..])),
            c => word.push(c),
        }
    }
    Err(Ack::argument("Missing closing '\"'"))
}

pub fn number<T: std::str::FromStr>(s: &str) -> Result<T> {
    s.parse().map_err(|_| Ack::argument(format!("Integer expected: {s}")))
}

pub fn boolean(s: &str) -> Result<bool> {
    match s {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(Ack::argument(format!("Boolean (0/1) expected: {s}"))),
    }
}

/// Seconds, possibly with a fraction, as milliseconds.
pub fn seconds(s: &str) -> Result<i64> {
    match s.parse::<f64>() {
        Ok(t) if t.is_finite() && t.abs() < 1e9 => Ok((t * 1000.0).round() as i64),
        _ => Err(Ack::argument(format!("Float expected: {s}"))),
    }
}

/// `5`, `5:9` or `5:`. An open end is `usize::MAX`.
pub fn range(s: &str) -> Result<Range<usize>> {
    let bad = || Ack::argument(format!("Integer or range expected: {s}"));
    let n = |s: &str| s.parse::<u32>().map(|n| n as usize).map_err(|_| bad());
    match s.split_once(':') {
        None => n(s).map(|at| at..at + 1),
        Some((from, "")) => Ok(n(from)?..usize::MAX),
        Some((from, to)) => {
            let (from, to) = (n(from)?, n(to)?);
            if from > to { Err(bad()) } else { Ok(from..to) }
        }
    }
}

/// Regular expressions in one filter.
const MAX_PATTERNS: usize = 8;

/// What to look for: an expression, or the older pairs of a tag and a value.
/// `fold` for commands that ignore case, whose pairs also match a part.
pub fn filter(args: &[String], fold: bool) -> Result<Filter> {
    let mut all = Vec::new();
    let mut args = args.iter();
    while let Some(first) = args.next() {
        if first.starts_with('(') {
            let mut parser = Parser { rest: first, fold, depth: 0 };
            all.push(parser.expression()?);
            if !parser.rest.trim().is_empty() {
                return Err(Ack::argument("Unparsed garbage after expression"));
            }
            continue;
        }
        let value = args.next().ok_or_else(|| Ack::argument("Incorrect number of filter arguments"))?;
        all.push(match first.to_ascii_lowercase().as_str() {
            "base" => Filter::Base(value.trim_matches('/').into()),
            "modified-since" => Filter::ModifiedSince(time(value)?),
            _ => {
                let kind = if fold { Match::Contains } else { Match::Equals };
                Filter::Tag { tag: tag_or_any(first)?, kind, value: value.clone(), fold }
            }
        });
    }
    let filter = Filter::And(all);
    if filter.patterns() > MAX_PATTERNS {
        return Err(Ack::argument("Too many regular expressions"));
    }
    Ok(filter)
}

/// None stands for any tag.
fn tag_or_any(name: &str) -> Result<Option<Tag>> {
    if name.eq_ignore_ascii_case("any") { Ok(None) } else { tag(name).map(Some) }
}

pub fn tag(name: &str) -> Result<Tag> {
    Tag::parse(name).ok_or_else(|| Ack::argument(format!("Unknown tag type: {name}")))
}

struct Parser<'a> {
    rest: &'a str,
    fold: bool,
    depth: u32,
}

impl<'a> Parser<'a> {
    fn skip(&mut self) {
        self.rest = self.rest.trim_start();
    }
    fn take(&mut self, what: &str) -> Result<()> {
        self.skip();
        self.rest = self.rest.strip_prefix(what).ok_or_else(|| Ack::argument(format!("'{what}' expected")))?;
        Ok(())
    }
    fn word(&mut self) -> &'a str {
        self.skip();
        let end = self.rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).unwrap_or(self.rest.len());
        let (word, rest) = self.rest.split_at(end);
        self.rest = rest;
        word
    }
    fn value(&mut self) -> Result<String> {
        self.skip();
        let quote = self.rest.chars().next().filter(|c| matches!(c, '"' | '\'')).ok_or_else(|| Ack::argument("Quoted string expected"))?;
        let (value, rest) = quoted_word(&self.rest[1..], quote)?;
        self.rest = rest;
        Ok(value)
    }

    fn expression(&mut self) -> Result<Filter> {
        self.depth += 1;
        if self.depth > 32 {
            return Err(Ack::argument("Expression is nested too deeply"));
        }
        self.take("(")?;
        self.skip();
        let found = if self.rest.starts_with('(') {
            let mut all = vec![self.expression()?];
            loop {
                self.skip();
                if self.rest.starts_with(')') {
                    break Filter::And(all);
                }
                if self.word() != "AND" {
                    return Err(Ack::argument("'AND' expected"));
                }
                all.push(self.expression()?);
            }
        } else if self.rest.starts_with('!') {
            self.take("!")?;
            Filter::Not(Box::new(self.expression()?))
        } else {
            self.condition()?
        };
        self.take(")")?;
        self.depth -= 1;
        Ok(found)
    }

    fn condition(&mut self) -> Result<Filter> {
        let name = self.word();
        match name.to_ascii_lowercase().as_str() {
            "base" => return Ok(Filter::Base(self.value()?.trim_matches('/').into())),
            "modified-since" => return Ok(Filter::ModifiedSince(time(&self.value()?)?)),
            _ => {}
        }
        let tag = tag_or_any(name)?;
        self.skip();
        const SIGNS: [(&str, Match, bool); 4] = [
            ("==", Match::Equals, false), ("!=", Match::Equals, true), ("=~", Match::Regex, false), ("!~", Match::Regex, true),
        ];
        let (kind, not, fold) = if let Some((sign, kind, not)) = SIGNS.into_iter().find(|(s, ..)| self.rest.starts_with(s)) {
            self.rest = &self.rest[sign.len()..];
            (kind, not, self.fold)
        } else {
            let (word, not) = match self.word() {
                "" => match self.rest.strip_prefix('!') {
                    Some(rest) => {
                        self.rest = rest;
                        (self.word(), true)
                    }
                    None => ("", false),
                },
                word => (word, false),
            };
            let (word, fold) = match word.rsplit_once('_') {
                Some((w, "cs")) => (w, false),
                Some((w, "ci")) => (w, true),
                _ => (word, self.fold),
            };
            let kind = match word {
                "eq" => Match::Equals,
                "contains" => Match::Contains,
                "starts_with" => Match::StartsWith,
                _ => return Err(Ack::argument("Unknown filter operator")),
            };
            (kind, not, fold)
        };
        let value = self.value()?;
        if kind == Match::Regex && crate::library::pattern(&value).is_err() {
            return Err(Ack::argument(format!("Bad regular expression: {value}")));
        }
        let found = Filter::Tag { tag, kind, value, fold };
        Ok(if not { Filter::Not(Box::new(found)) } else { found })
    }
}

/// A time as seconds since 1970 or in ISO 8601, UTC.
pub fn time(s: &str) -> Result<i64> {
    if let Ok(n) = s.parse() {
        return Ok(n);
    }
    let parse = || {
        let (date, clock) = match s.split_once('T') {
            Some((d, c)) => (d, c.strip_suffix('Z')?),
            None => (s, "00:00:00"),
        };
        let numbers = |s: &str, by| s.split(by).map(|n| n.parse::<u32>().ok().map(i64::from)).collect::<Option<Vec<i64>>>();
        let (d, c) = (numbers(date, '-')?, numbers(clock, ':')?);
        let ([y, m, d], [h, min, sec]) = (d[..].try_into().ok()?, c[..].try_into().ok()?);
        let sane: bool = (1..=9999).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) && h < 24 && min < 60 && sec < 61;
        sane.then(|| days(y, m, d) * 86400 + h * 3600 + min * 60 + sec)
    };
    parse().ok_or_else(|| Ack::argument(format!("Failed to parse time stamp: {s}")))
}

/// Days from 1970-01-01, counting years from March so that a leap day is last.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let day = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + day - 719_468
}

pub fn iso(seconds: i64) -> String {
    let (day, s) = (seconds.div_euclid(86400) + 719_468, seconds.rem_euclid(86400));
    let era = day.div_euclid(146_097);
    let doe = day.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{:02}T{:02}:{:02}:{:02}Z", doy - (153 * mp + 2) / 5 + 1, s / 3600, s / 60 % 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(line: &str) -> Vec<String> {
        words(line).unwrap()
    }

    #[test]
    fn a_line_is_split_as_clients_quote_it() {
        assert_eq!(w(r#"find  artist "AC/DC" "a \"b\" \\ c" """#), ["find", "artist", "AC/DC", r#"a "b" \ c"#, ""]);
        assert_eq!(w("\tplay 1 "), ["play", "1"]);
        assert!(words(r#"add "open"#).is_err());
        assert!(words(r#"add "a"b"#).is_err());
    }

    #[test]
    fn ranges() {
        assert_eq!(range("3"), Ok(3..4));
        assert_eq!(range("3:5"), Ok(3..5));
        assert_eq!(range("3:"), Ok(3..usize::MAX));
        for bad in ["", "-1", "5:3", "a", ":", "1:2:3"] {
            assert!(range(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn times_go_both_ways() {
        // Checked with `date -u -d @N`.
        for (n, s) in [(0, "1970-01-01T00:00:00Z"), (951_782_400, "2000-02-29T00:00:00Z"), (1_735_689_599, "2024-12-31T23:59:59Z")] {
            assert_eq!(iso(n), s);
            assert_eq!(time(s), Ok(n));
        }
        assert_eq!(time("2024-12-31"), Ok(1_735_603_200));
        assert_eq!(time("86400"), Ok(86400));
        assert!(time("yesterday").is_err());
        assert!(time("2024-13-01T00:00:00Z").is_err());
    }

    fn eq(tag: Tag, value: &str) -> Filter {
        Filter::Tag { tag: Some(tag), kind: Match::Equals, value: value.into(), fold: false }
    }

    #[test]
    fn filters_old_and_new() {
        assert_eq!(filter(&w(r#"album "A B" artist C"#), false), Ok(Filter::And(vec![eq(Tag::Album, "A B"), eq(Tag::Artist, "C")])));
        let line = w(r#""((artist == 'It\\'s \"X\"') AND (!(base \"a/b\")) AND (Date != '1999'))""#);
        let want = Filter::And(vec![Filter::And(vec![
            eq(Tag::Artist, "It's \"X\""),
            Filter::Not(Box::new(Filter::Base("a/b".into()))),
            Filter::Not(Box::new(eq(Tag::Date, "1999"))),
        ])]);
        assert_eq!(filter(&line, false), Ok(want));
        let part = |fold| Filter::And(vec![Filter::Tag { tag: None, kind: Match::Contains, value: "x".into(), fold }]);
        assert_eq!(filter(&["(any contains 'x')".into()], true), Ok(part(true)));
        assert_eq!(filter(&["(any contains_cs 'x')".into()], true), Ok(part(false)));
        assert_eq!(filter(&w("any x"), true), Ok(part(true)));
    }

    #[test]
    fn bad_filters_are_errors() {
        for bad in ["(", "()", "(artist)", "(artist == x)", "(artist == 'x'", "(artist == 'x') y", "(foo == 'x')",
            "(artist is 'x')", "((artist == 'x') OR (album == 'y'))", "(artist =~ '(')", "(é"] {
            assert!(filter(&[bad.into()], false).is_err(), "{bad}");
        }
        assert!(filter(&w("artist"), false).is_err());
        assert!(filter(&["(!".repeat(100_000)], false).is_err());
    }
}
