//! Text for the bar: Pango markup escaping, and a limit on its length.

/// At most `max` characters of `s`, the last an ellipsis when it was cut.
/// Clip before escaping, so a cut never lands inside an entity.
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{}\u{2026}", keep.trim_end())
}

/// Escapes text for Pango markup, which waybar renders.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// `s` as one word for a POSIX shell, on one line: nothing in it runs or
/// expands when the command it is part of is pasted.
pub fn shell_word(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("'{}'", flat.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn shell_words_do_not_expand() {
        assert_eq!(super::shell_word("a $(b) `c` \"d\""), "'a $(b) `c` \"d\"'");
        assert_eq!(super::shell_word("it's\nhere"), "'it'\\''s here'");
    }

    #[test]
    fn clips() {
        assert_eq!(super::clip("chrome", 6), "chrome");
        assert_eq!(super::clip("chromium", 6), "chrom\u{2026}");
        assert_eq!(super::clip("ab cdef", 4), "ab\u{2026}");
        assert_eq!(super::clip("\u{e9}\u{e9}\u{e9}", 2), "\u{e9}\u{2026}");
    }

    #[test]
    fn escapes() {
        assert_eq!(super::escape("a<b>&'\""), "a&lt;b&gt;&amp;&#39;&quot;");
    }
}
