//! Rules from files, for whoever would rather not label containers. Every `*.toml` file in the rules folder is read,
//! and read again on each pass, so a saved change applies without a restart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::{Result, split_image};

/// What to do with the containers a rule names. A rule names them by `image`, `container` or both.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Rule {
    image: Option<String>,
    container: Option<String>,
    watch: Option<bool>,
    upstream: Option<String>,
    source: Option<String>,
}

/// What all the matching rules say together: a later one wins.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub watch: Option<bool>,
    pub upstream: Option<String>,
    pub source: Option<String>,
}

/// `*` stands for any run of characters.
fn matches(pattern: &str, text: &str) -> bool {
    let Some((first, rest)) = pattern.split_once('*') else {
        return pattern == text;
    };
    let Some(text) = text.strip_prefix(first) else {
        return false;
    };
    // whatever follows the star may begin at any later place
    (0..=text.len())
        .filter(|i| text.is_char_boundary(*i))
        .any(|i| matches(rest, &text[i..]))
}

/// "postgres", "library/postgres" and "docker.io/library/postgres" are one image.
fn full_name(image: &str) -> String {
    let (registry, repo, _) = split_image(image);
    format!("{registry}/{repo}")
}

pub fn settings_for(rules: &[Rule], container: &str, image: &str) -> Settings {
    let image = full_name(image);
    let mut out = Settings::default();
    for rule in rules {
        if rule.container.as_ref().is_some_and(|p| !matches(p, container))
            || rule.image.as_ref().is_some_and(|p| !matches(p, &image))
        {
            continue;
        }
        out.watch = rule.watch.or(out.watch);
        out.upstream = rule.upstream.clone().or(out.upstream);
        out.source = rule.source.clone().or(out.source);
    }
    out
}

/// One file: any number of `[[rule]]` blocks. Unknown names are errors, so that a typing mistake does not pass silently.
fn parse_file(text: &str) -> Result<Vec<Rule>> {
    let table: toml::Table = text.parse()?;
    if let Some(key) = table.keys().find(|k| *k != "rule") {
        return Err(format!("unknown entry {key:?}, only [[rule]] blocks are read").into());
    }
    let Some(blocks) = table.get("rule") else {
        return Ok(Vec::new());
    };
    let blocks = blocks.as_array().ok_or("write each rule as [[rule]]")?;
    let mut rules = Vec::new();
    for block in blocks {
        let mut rule = Rule::default();
        for (key, value) in block.as_table().ok_or("write each rule as [[rule]]")? {
            let string = || {
                value
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| format!("{key} must be a text in quotes"))
            };
            match key.as_str() {
                "image" => {
                    let image = string()?;
                    if image.contains('@') || image.rsplit('/').next().is_some_and(|last| last.contains(':')) {
                        return Err(format!("image is named without a tag, not {image:?}").into());
                    }
                    rule.image = Some(full_name(&image));
                }
                "container" => rule.container = Some(string()?),
                "upstream" => rule.upstream = Some(string()?),
                "source" => {
                    let url = string()?;
                    if !url.starts_with("https://") {
                        return Err(format!("source must start with https://, not {url:?}").into());
                    }
                    rule.source = Some(url.trim_end_matches('/').to_string());
                }
                "watch" => rule.watch = Some(value.as_bool().ok_or("watch must be true or false")?),
                _ => return Err(format!("unknown setting {key:?}").into()),
            }
        }
        if rule.image.is_none() && rule.container.is_none() {
            return Err("every rule needs an image or a container".into());
        }
        rules.push(rule);
    }
    Ok(rules)
}

/// What was last read from one file.
#[derive(Default)]
struct File {
    text: String,
    rules: Vec<Rule>,
}

/// The rules folder, remembering what each file said the last time it made sense.
pub struct Folder {
    path: PathBuf,
    files: BTreeMap<PathBuf, File>,
}

impl Folder {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            files: BTreeMap::new(),
        }
    }

    /// The rules of all files, in the order of the file names. A file with a mistake is reported once and keeps the
    /// rules it had before, so that half-finished editing does not change anything.
    pub fn read(&mut self) -> Vec<Rule> {
        let entries = match std::fs::read_dir(&self.path) {
            Ok(entries) => entries.filter_map(|e| Some(e.ok()?.path())).collect(),
            // no folder: no rules, which is the usual case
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                eprintln!("ERROR {}: {e}", self.path.display());
                return self.rules();
            }
        };
        let mut found = BTreeMap::new();
        for path in entries {
            let hidden = path.file_name().is_none_or(|n| n.to_string_lossy().starts_with('.'));
            if hidden || path.extension().is_none_or(|e| e != "toml") {
                continue;
            }
            let old = self.files.remove(&path);
            let file = match std::fs::read_to_string(&path) {
                Ok(text) if old.as_ref().is_some_and(|f| f.text == text) => old.unwrap_or_default(),
                Ok(text) => match parse_file(&text) {
                    Ok(rules) => {
                        eprintln!("INFO {}: {} rules read", path.display(), rules.len());
                        File { text, rules }
                    }
                    Err(e) => {
                        eprintln!("ERROR {}: {e}", path.display());
                        File {
                            text,
                            rules: old.map(|f| f.rules).unwrap_or_default(),
                        }
                    }
                },
                Err(e) => {
                    eprintln!("ERROR {}: {e}", path.display());
                    old.unwrap_or_default()
                }
            };
            found.insert(path, file);
        }
        for gone in self.files.keys() {
            eprintln!("INFO {}: removed", gone.display());
        }
        self.files = found;
        self.rules()
    }

    fn rules(&self) -> Vec<Rule> {
        self.files.values().flat_map(|f| f.rules.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_stands_for_anything() {
        assert!(matches("notifyd*", "notifyd-mailcrab") && matches("*-sidecar", "minio-sidecar"));
        assert!(matches("a*b*c", "a-b-b-c") && matches("*", ""));
        assert!(!matches("notifyd", "notifyd-mailcrab") && !matches("*-sidecar", "sidecar"));
    }

    #[test]
    fn rules_match_by_image_or_container_and_the_later_wins() {
        let rules = parse_file(
            r#"
            [[rule]]
            image = "postgres"
            watch = false

            [[rule]]
            image = "ghcr.io/julaw-energy/*"
            upstream = "ghcr.io/sebadob/rauthy"

            [[rule]]
            container = "keep-*"
            watch = true
            "#,
        )
        .unwrap();
        assert_eq!(
            settings_for(&rules, "db", "docker.io/library/postgres:18").watch,
            Some(false)
        );
        assert_eq!(settings_for(&rules, "keep-db", "postgres:18").watch, Some(true));
        assert_eq!(
            settings_for(&rules, "r", "ghcr.io/julaw-energy/rauthy-custom:1")
                .upstream
                .as_deref(),
            Some("ghcr.io/sebadob/rauthy")
        );
        assert_eq!(settings_for(&rules, "web", "nginx:1"), Settings::default());
    }

    #[test]
    fn mistakes_are_refused() {
        for text in [
            "[[rule]]\nwatch = false",
            "[[rule]]\nimage = \"nginx:1.2\"",
            "[[rule]]\nimage = \"nginx\"\nwatc = false",
            "[[rule]]\nimage = \"nginx\"\nwatch = \"no\"",
            "[[rule]]\nimage = \"nginx\"\nsource = \"github.com/x\"",
            "[rule]\nimage = \"nginx\"",
            "ignore = [\"nginx\"]",
        ] {
            assert!(parse_file(text).is_err(), "{text}");
        }
    }

    #[test]
    fn folder_is_read_again_and_a_broken_file_keeps_its_old_rules() {
        let dir = std::env::temp_dir().join(format!("update-exporter-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut folder = Folder::new(&dir);
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        let ignored = |rules: &[Rule], name: &str| settings_for(rules, name, "x").watch == Some(false);

        write("a.toml", "[[rule]]\ncontainer = \"one\"\nwatch = false");
        write("notes.txt", "not a rules file");
        assert!(ignored(&folder.read(), "one"));

        write("b.toml", "[[rule]]\ncontainer = \"two\"\nwatch = false");
        write("a.toml", "[[rule]]\ncontainer = ");
        let rules = folder.read();
        assert!(ignored(&rules, "one") && ignored(&rules, "two"));

        std::fs::remove_file(dir.join("a.toml")).unwrap();
        let rules = folder.read();
        assert!(!ignored(&rules, "one") && ignored(&rules, "two"));

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(folder.read(), Vec::new());
    }
}
