//! Turns what a person types into an FTS5 query.

/// Quotes each term or "phrase" so punctuation is literal. A trailing `*` is a
/// prefix match and bare upper-case AND/OR/NOT stay operators.
pub fn query(input: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut rest = input.trim_start();
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix('"') {
            // An unbalanced quote is dropped.
            let Some(end) = tail.find('"') else {
                rest = tail.trim_start();
                continue;
            };
            let phrase = &tail[..end];
            rest = &tail[end + 1..];
            let mut star = "";
            if let Some(r) = rest.strip_prefix('*') {
                star = "*";
                rest = r;
            }
            if !phrase.trim().is_empty() {
                out.push(format!("\"{phrase}\"{star}"));
            }
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let term = &rest[..end];
            rest = &rest[end..];
            out.push(match term {
                "AND" | "OR" | "NOT" => term.to_string(),
                _ => match term.strip_suffix('*').filter(|t| !t.is_empty()) {
                    Some(t) => format!("{}*", quote(t)),
                    None => quote(term),
                },
            });
        }
        rest = rest.trim_start();
    }
    out.join(" ")
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    #[test]
    fn query() {
        for (input, want) in [
            ("ANT-1234 bleve", r#""ANT-1234" "bleve""#),
            (r#"say "hi"#, r#""say" "hi""#),
            (r#""exact phrase" x"#, r#""exact phrase" "x""#),
            (r#""exact phr"*"#, r#""exact phr"*"#),
            ("deploy*", r#""deploy"*"#),
            ("a OR b or c NOT d", r#""a" OR "b" "or" "c" NOT "d""#),
            (r#"5"x7"#, r#""5""x7""#),
            ("  *  ", r#""*""#),
            ("", ""),
            (r#"""#, ""),
        ] {
            assert_eq!(super::query(input), want, "{input}");
        }
    }
}
