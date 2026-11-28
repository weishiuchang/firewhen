//! Setting one top-level key of a YAML file in place, keeping everything else (comments, order,
//! layout, line endings) as it is. Used for `enabled:` in object files and for keys of
//! `firewhen.yaml`.
//!
//! The edit is textual: it replaces the value on the first `key:` line at column 0 (keeping a
//! trailing comment), or inserts `key: value` after the leading comments, blank lines and
//! `---`. Callers re-parse the result and refuse it unless the key now holds the intended value,
//! which catches layouts this can't edit (a flow-style document, a value continued on the next
//! lines).

/// `text` with the top-level `key` set to `value` (a YAML scalar, written as given).
pub(crate) fn set_top_level(text: &str, key: &str, value: &str) -> String {
    let mut out = String::with_capacity(text.len() + key.len() + value.len() + 3);
    let mut done = false;
    for line in text.split_inclusive('\n') {
        match (done, value_of(line, key)) {
            (false, Some(rest)) => {
                let eol = &line[line.trim_end_matches(['\r', '\n']).len()..];
                let body = rest.trim_end_matches(['\r', '\n']);
                // A comment is a `#` after whitespace; keep it with all the whitespace before it.
                let hash = body
                    .char_indices()
                    .find(|&(i, c)| c == '#' && body[..i].ends_with([' ', '\t']));
                let comment = hash.map_or("", |(i, _)| &body[body[..i].trim_end().len()..]);
                out.push_str(&format!("{key}: {value}{comment}{eol}"));
                done = true;
            }
            _ => out.push_str(line),
        }
    }
    if done {
        return out;
    }
    // Insert after the preamble: blank lines, comments, directives and the document marker.
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with('%') || t == "---" {
            at += line.len();
        } else {
            break;
        }
    }
    let (head, tail) = text.split_at(at);
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let sep = if head.is_empty() || head.ends_with('\n') { "" } else { eol };
    format!("{head}{sep}{key}: {value}{eol}{tail}")
}

/// `text` without the first line setting the top-level `key` (a one-line value).
pub(crate) fn remove_top_level(text: &str, key: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut done = false;
    for line in text.split_inclusive('\n') {
        if !done && value_of(line, key).is_some() {
            done = true;
        } else {
            out.push_str(line);
        }
    }
    out
}

/// The rest of `line` after `key:` when the line sets the top-level `key`.
fn value_of<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?;
    rest.trim_start_matches([' ', '\t']).strip_prefix(':')
}

#[cfg(test)]
mod tests {
    use super::{remove_top_level, set_top_level};

    #[test]
    fn removes_only_the_top_level_line() {
        let text = "# s\nfailures: x # who\nweb: true\nnested:\n  failures: y\n";
        assert_eq!(remove_top_level(text, "failures"), "# s\nweb: true\nnested:\n  failures: y\n");
        assert_eq!(remove_top_level("web: true\n", "failures"), "web: true\n");
    }

    #[test]
    fn replaces_the_value_and_keeps_the_comment() {
        let text = "# heading\ndescription: x\nenabled: true   # on for now\ndo:\n  - enabled: x\n";
        assert_eq!(
            set_top_level(text, "enabled", "false"),
            "# heading\ndescription: x\nenabled: false   # on for now\ndo:\n  - enabled: x\n"
        );
        assert_eq!(set_top_level("enabled : yes\n", "enabled", "true"), "enabled: true\n");
    }

    #[test]
    fn inserts_after_the_preamble() {
        let text = "# a comment\n\n---\ndescription: >-\n  long\non: x\n";
        assert_eq!(
            set_top_level(text, "enabled", "false"),
            "# a comment\n\n---\nenabled: false\ndescription: >-\n  long\non: x\n"
        );
        assert_eq!(set_top_level("", "paused", "true"), "paused: true\n");
        assert_eq!(
            set_top_level("# only a comment", "paused", "true"),
            "# only a comment\npaused: true\n"
        );
    }

    #[test]
    fn leaves_nested_and_longer_keys_alone() {
        let text = "enabled_x: 1\ndo:\n  enabled: true\n";
        assert_eq!(
            set_top_level(text, "enabled", "false"),
            "enabled: false\nenabled_x: 1\ndo:\n  enabled: true\n"
        );
    }

    #[test]
    fn keeps_crlf_line_endings() {
        assert_eq!(
            set_top_level("a: 1\r\nenabled: true\r\n", "enabled", "false"),
            "a: 1\r\nenabled: false\r\n"
        );
        assert_eq!(set_top_level("a: 1\r\n", "enabled", "false"), "enabled: false\r\na: 1\r\n");
    }
}
