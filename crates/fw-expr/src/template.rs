//! Splitting `{{ expr }}` templates into literal text and expressions.

/// One part of a template, borrowed from its source.
#[derive(Debug, PartialEq)]
pub(crate) enum Piece<'a> {
    Text(String),
    Expr(&'a str),
}

/// Split `src`. `{{{{` is a literal `{{`. An expression ends at the first `}}` outside string
/// literals and outside braces it opened itself, so `{{ {"a": {"b": 1}} }}` is one map literal.
pub(crate) fn split(src: &str) -> Result<Vec<Piece<'_>>, String> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut rest = src;
    while let Some(at) = rest.find("{{") {
        text.push_str(&rest[..at]);
        let after = &rest[at..];
        if let Some(escaped) = after.strip_prefix("{{{{") {
            text.push_str("{{");
            rest = escaped;
            continue;
        }
        let body = &after[2..];
        let end = close(body)
            .ok_or_else(|| format!("`{{{{` at byte {} is never closed", src.len() - after.len()))?;
        let expr = body[..end].trim();
        if expr.is_empty() {
            return Err("empty `{{ }}`".into());
        }
        if !text.is_empty() {
            pieces.push(Piece::Text(std::mem::take(&mut text)));
        }
        pieces.push(Piece::Expr(expr));
        rest = &body[end + 2..];
    }
    text.push_str(rest);
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    Ok(pieces)
}

/// Byte offset of the `}}` that closes an expression starting at `body[0]`.
fn close(body: &str) -> Option<usize> {
    let b = body.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'"' | b'\'') => i = skip_string(b, i, q)?,
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' if depth == 0 && b.get(i + 1) == Some(&b'}') => return Some(i),
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Index just past the CEL string literal whose opening quote is at `b[i]`.
fn skip_string(b: &[u8], i: usize, q: u8) -> Option<usize> {
    let prefix = |k: usize| i.checked_sub(k).map(|j| b[j].to_ascii_lowercase());
    let raw = prefix(1) == Some(b'r') || (prefix(1) == Some(b'b') && prefix(2) == Some(b'r'));
    let triple = b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q);
    let mut j = i + if triple { 3 } else { 1 };
    while j < b.len() {
        if b[j] == b'\\' && !raw {
            j += 2;
            continue;
        }
        if b[j] == q && (!triple || (b.get(j + 1) == Some(&q) && b.get(j + 2) == Some(&q))) {
            return Some(j + if triple { 3 } else { 1 });
        }
        j += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Piece::*, split};

    #[test]
    fn pieces() {
        assert_eq!(split("plain").unwrap(), vec![Text("plain".into())]);
        assert_eq!(split("").unwrap(), vec![]);
        assert_eq!(
            split("a {{ x }} b{{y}}").unwrap(),
            vec![Text("a ".into()), Expr("x"), Text(" b".into()), Expr("y")]
        );
        assert_eq!(split("{{{{ x }}").unwrap(), vec![Text("{{ x }}".into())]);
        assert_eq!(split("{{{{{{ x }}").unwrap(), vec![Text("{{".into()), Expr("x")]);
        assert_eq!(split(r#"{{ {"a": {"b": 1}} }}"#).unwrap(), vec![Expr(r#"{"a": {"b": 1}}"#)]);
        assert_eq!(
            split(r#"{{ "}}" + '}}' }}!"#).unwrap(),
            vec![Expr(r#""}}" + '}}'"#), Text("!".into())]
        );
        assert_eq!(split(r#"{{ "a\"}}" }}"#).unwrap(), vec![Expr(r#""a\"}}""#)]);
        assert_eq!(split(r#"{{ r"\" }}"#).unwrap(), vec![Expr(r#"r"\""#)]);
        assert_eq!(split(r#"{{ """x"}}""" }}"#).unwrap(), vec![Expr(r#""""x"}}""""#)]);
        assert_eq!(
            split("x}} {{ y }}}").unwrap(),
            vec![Text("x}} ".into()), Expr("y"), Text("}".into())]
        );
        assert_eq!(
            split("é{{ x }}ü").unwrap(),
            vec![Text("é".into()), Expr("x"), Text("ü".into())]
        );
    }

    #[test]
    fn errors() {
        assert!(split("{{ x").is_err());
        assert!(split("{{ 'x }}").is_err());
        assert!(split("a {{ }} b").is_err());
        assert!(split("{{}}").is_err());
    }
}
