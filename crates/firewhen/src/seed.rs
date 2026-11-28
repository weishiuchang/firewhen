//! `examples/config` (embedded at build time): the files a new config directory starts with,
//! and the example triggers and rules offered as templates.

use fw_core::control::{Kind, Template};
use rust_embed::RustEmbed;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// `$CARGO_MANIFEST_DIR/../../examples/config` (rust-embed resolves relative folders against
/// the crate directory).
#[derive(RustEmbed)]
#[folder = "../../examples/config"]
struct Examples;

/// The example folders that become templates (`/api/templates`), never files.
const OBJECT_DIRS: [&str; 2] = ["triggers/", "rules/"];

/// Fill a new config directory: `firewhen.yaml` (every setting, at its default or commented
/// out, with notes) and `bin/` (scripts
/// the examples call, created executable). No triggers and no rules: those start from the
/// examples as templates. Never overwrites a file; returns the number written.
pub fn seed_config(config_dir: &Path) -> io::Result<usize> {
    let mut written = 0;
    for rel in Examples::iter() {
        let rel = rel.as_ref();
        // Editor and Finder litter (`.DS_Store`, `._x`) is not part of the examples.
        if rel.split('/').any(|part| part.starts_with('.'))
            || OBJECT_DIRS.iter().any(|d| rel.starts_with(d))
        {
            continue;
        }
        let Some(file) = Examples::get(rel) else { continue };
        let path = config_dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mode = if rel.starts_with("bin/") { 0o755 } else { 0o644 };
        match OpenOptions::new().write(true).create_new(true).mode(mode).open(&path) {
            Ok(mut f) => {
                f.write_all(&file.data)?;
                written += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        }
    }
    Ok(written)
}

/// The example triggers and rules (`triggers/*.yaml`, `rules/*.yaml`), triggers first, each
/// kind by name.
pub fn templates() -> Vec<Template> {
    let mut out: Vec<Template> = Examples::iter()
        .filter_map(|rel| {
            let (dir, file) = rel.split_once('/')?;
            let kind = match dir {
                "triggers" => Kind::Trigger,
                "rules" => Kind::Rule,
                _ => return None,
            };
            let name = file.strip_suffix(".yaml")?;
            if name.starts_with('.') || name.contains('/') {
                return None;
            }
            let text = String::from_utf8(Examples::get(&rel)?.data.into_owned()).ok()?;
            Some(fw_config::template(kind, name, &text))
        })
        .collect();
    out.sort_by(|a, b| (a.kind != Kind::Trigger, &a.name).cmp(&(b.kind != Kind::Trigger, &b.name)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn templates_are_the_examples_with_descriptions() {
        let t = templates();
        let names: Vec<String> =
            t.iter().map(|t| format!("{}/{}", t.kind.as_str(), t.name)).collect();
        assert!(
            names.contains(&"trigger/heartbeat".into()) && names.contains(&"rule/heartbeat".into()),
            "{names:?}"
        );
        let first_rule = t.iter().position(|t| t.kind == Kind::Rule).unwrap();
        assert!(t[..first_rule].iter().all(|t| t.kind == Kind::Trigger), "{names:?}");
        assert!(t[first_rule..].iter().all(|t| t.kind == Kind::Rule), "{names:?}");
        let types: Vec<_> = t[..first_rule]
            .iter()
            .map(|t| (t.name.as_str(), t.source.as_deref().unwrap_or("?"), t.probe))
            .collect();
        assert_eq!(
            types,
            [
                ("app-errors", "stream", false),
                ("deploy", "event", false),
                ("example-com", "cron", true),
                ("heartbeat", "every", false),
                ("inbox", "file", false),
            ]
        );
        assert!(t[first_rule..].iter().all(|t| t.source.is_none() && !t.probe));
        for x in &t {
            assert!(
                x.description.as_deref().is_some_and(|d| !d.is_empty()),
                "{} has no description",
                x.name
            );
            assert_eq!(fw_core::util::content_hash(x.text.as_bytes()).len(), 32);
        }
    }

    #[test]
    fn seeds_settings_and_support_files_but_no_objects_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("config");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("firewhen.yaml"), "tz: UTC\n").unwrap();
        let n = seed_config(&root).unwrap();
        assert_eq!(n, 1, "bin/note");
        assert_eq!(fs::read_to_string(root.join("firewhen.yaml")).unwrap(), "tz: UTC\n");
        assert!(!root.join("triggers").exists() && !root.join("rules").exists());
        let mode = fs::metadata(root.join("bin/note")).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "bin/note is executable: {mode:o}");
        assert_eq!(seed_config(&root).unwrap(), 0);
        fs::remove_file(root.join("firewhen.yaml")).unwrap();
        assert_eq!(seed_config(&root).unwrap(), 1);
        assert!(
            fs::read_to_string(root.join("firewhen.yaml")).unwrap().contains("history_max_bytes")
        );
    }
}
