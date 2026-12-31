//! update-exporter: tells Prometheus which running containers have a newer image tag.
//! It only reads: the container list from Docker and tag lists from the registries. It never pulls or changes anything.

#![allow(clippy::option_if_let_else)] // a `match` reads better than `map_or_else` here

mod rules;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const RETRY_AFTER_FAILURE: Duration = Duration::from_hours(1);

// container labels we read (the same can be said in rule files, see rules.rs); an image's own labels are among its container's
/// where the project lives, for the release-notes link (a standard label many images already carry)
const SOURCE_LABEL: &str = "org.opencontainers.image.source";
/// for our own builds: the image whose releases to watch instead, e.g. ghcr.io/sebadob/rauthy
const UPSTREAM_LABEL: &str = "update-exporter.upstream";
/// "false" leaves a container out, for images built on this server that no registry has
const WATCH_LABEL: &str = "update-exporter.watch";

// ───── versions ─────
//
// A tag is read the way a person reads it: the words must be the same, the numbers may go up. `parse` splits a tag into
// its "shape" (the words, with a placeholder for each number that counts) and those numbers. Two tags can be compared
// only when their shapes are equal, so `-alpine` is never offered `-bookworm`, nor a release a release candidate.

/// Processor names: their digits are part of the name, not a version.
const ARCHITECTURES: [&str; 10] = [
    "x86_64", "arm64v8", "arm32v7", "ppc64le", "riscv64", "amd64", "arm64", "s390x", "32bit", "64bit",
];

/// After the version itself, a number counts only if it follows one of these words (or no word at all, like the build
/// number in "26.8.4-2"): a newer OS or a newer build is an update, while "jdk21" or "pg17" is a different choice.
const COUNTING_WORDS: [&str; 17] = [
    "alpine",
    "debian",
    "ubuntu",
    "ubi",
    "oraclelinux",
    "fedora",
    "ltsc",
    "ls",
    "r",
    "rc",
    "alpha",
    "beta",
    "custom",
    "patch",
    "patched",
    "t",
    "z",
];

/// Words that mark our (or somebody's) rebuild of another project's release, as in "0.38.4-custom.1".
const REBUILD_WORDS: [&str; 4] = ["custom", "patched", "patch", "fork"];

/// A git commit hash: nobody can tell from two of them which is newer.
fn has_commit_hash(tag: &str) -> bool {
    tag.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| {
        let part = part.strip_prefix('g').unwrap_or(part);
        part.len() >= 7
            && part.bytes().all(|b| b.is_ascii_hexdigit())
            && part.bytes().any(|b| b.is_ascii_digit())
            && part.bytes().any(|b| b.is_ascii_alphabetic())
    })
}

/// "v3.6.0-alpine3.23" is ("v#.#.#-alpine#.#", [3, 6, 0, 3, 23]). None for a tag with no version, like "latest".
/// A year (2026.9.3) is marked Y and a date or timestamp (20250101) D, so "18" is never offered a date.
fn parse(tag: &str) -> Option<(String, Vec<u64>)> {
    if has_commit_hash(tag) {
        return None;
    }
    let (mut shape, mut numbers, mut word) = (String::new(), Vec::new(), String::new());
    // the first group of dot-separated numbers is the version itself
    let (mut versions_seen, mut in_version, mut in_word) = (false, false, false);
    let mut rest = tag;
    while let Some(c) = rest.chars().next() {
        if let Some(arch) = ARCHITECTURES.iter().find(|a| rest.starts_with(**a)) {
            shape += arch;
            rest = &rest[arch.len()..];
            word.clear();
            (in_version, in_word) = (false, false);
            continue;
        }
        let mut length = c.len_utf8();
        if c.is_ascii_digit() {
            length = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
            let digits = &rest[..length];
            if !versions_seen {
                (versions_seen, in_version) = (true, true);
                word.clear(); // a word before the version ("RELEASE.") says nothing about later numbers
            }
            if in_version || word.is_empty() || COUNTING_WORDS.contains(&word.as_str()) {
                let number: u64 = digits.parse().ok()?;
                let year = numbers.is_empty() && length == 4 && (1970..=2100).contains(&number);
                shape.push(if length >= 6 {
                    'D'
                } else if year {
                    'Y'
                } else {
                    '#'
                });
                numbers.push(number);
            } else {
                shape += digits;
            }
            in_word = false;
        } else {
            shape.push(c);
            if c.is_ascii_alphabetic() {
                if !in_word {
                    word.clear();
                }
                word.push(c.to_ascii_lowercase());
                (in_version, in_word) = (false, true);
            } else {
                in_version &= c == '.';
                in_word = false;
            }
        }
        rest = &rest[length..];
    }
    versions_seen.then_some((shape, numbers))
}

/// Which newer versions count: any, or only those keeping the major number (the first one), such as 16.x for 16.1.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Within {
    Any,
    Major,
}

/// The highest tag of the same shape as `current`, or `current` if none is higher.
fn newest<'a>(current: &'a str, tags: &'a [String], within: Within) -> &'a str {
    let Some((shape, mut best)) = parse(current) else {
        return current;
    };
    let mut result = current;
    let major = best.first().copied();
    for tag in tags {
        if let Some((other, numbers)) = parse(tag)
            && other == shape
            && (within == Within::Any || numbers.first().copied() == major)
            && numbers > best
        {
            (best, result) = (numbers, tag);
        }
    }
    result
}

/// Is this a rebuild of somebody else's release?
fn is_rebuild(tag: &str) -> bool {
    tag.split(|c: char| !c.is_ascii_alphabetic())
        .any(|w| REBUILD_WORDS.contains(&w.to_ascii_lowercase().as_str()))
}

/// For a rebuild: "0.38.4-custom.1" counts as upstream's "0.38.4", so it is offered upstream's "0.38.5". Returns
/// `current` if upstream has nothing higher.
fn newest_upstream<'a>(current: &'a str, tags: &'a [String], within: Within) -> &'a str {
    let base = current.split('-').next().unwrap_or(current);
    let found = newest(base, tags, within);
    if found == base { current } else { found }
}

/// Where a rebuild's original is likely published, judging by its "source" label: GitHub's own registry.
fn guess_upstream(source: &str) -> Option<String> {
    let project = source.strip_prefix("https://github.com/")?;
    (project.split('/').count() == 2).then(|| format!("ghcr.io/{}", project.to_ascii_lowercase()))
}

/// A setting from the environment, or its default when unset or empty.
fn setting(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// How often to ask the registries: `CHECK_EVERY_HOURS`, or daily.
fn check_every(hours: Option<&str>) -> Result<Duration> {
    match hours.map(str::trim).filter(|h| !h.is_empty()) {
        None => Ok(Duration::from_hours(24)),
        Some(h) => match h.parse::<u64>() {
            Ok(h @ 1..=8760) => Ok(Duration::from_hours(h)),
            _ => Err(format!("CHECK_EVERY_HOURS must be a whole number of hours, 1 to 8760, not {h:?}").into()),
        },
    }
}

/// "traefik:v3.6.0" is ("registry-1.docker.io", "library/traefik", "v3.6.0")
fn split_image(image: &str) -> (String, String, String) {
    let image = image.split('@').next().unwrap_or(image);
    let (image, tag) = match image.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') => (name, tag),
        _ => (image, "latest"),
    };
    let (mut registry, mut repo) = match image.split_once('/') {
        Some((host, rest)) if host.contains(['.', ':']) || host == "localhost" => (host.to_string(), rest.to_string()),
        _ => ("docker.io".to_string(), image.to_string()),
    };
    if registry == "docker.io" {
        registry = "registry-1.docker.io".into();
        if !repo.contains('/') {
            repo = format!("library/{repo}");
        }
    }
    (registry, repo, tag.to_string())
}

// ───── registries ─────

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        .build()
        .into()
}

/// Answers a registry's `Bearer realm="...",service="...",scope="..."` challenge.
fn anonymous_token(web: &ureq::Agent, challenge: &str) -> Result<String> {
    let param = |name: &str| {
        let start = challenge.find(&format!("{name}=\""))? + name.len() + 2;
        challenge[start..].split('"').next()
    };
    let realm = param("realm")
        .filter(|r| r.starts_with("https://"))
        .ok_or("registry asks for a login")?;
    let mut request = web.get(realm);
    for name in ["service", "scope"] {
        if let Some(value) = param(name) {
            request = request.query(name, value);
        }
    }
    let mut response = request.call()?;
    if response.status() != 200 {
        return Err(format!("token: {}", response.status()).into());
    }
    let body: Value = serde_json::from_str(&response.body_mut().read_to_string()?)?;
    let token = body["token"].as_str().or_else(|| body["access_token"].as_str());
    Ok(token.ok_or("no token")?.to_string())
}

fn list_tags(web: &ureq::Agent, registry: &str, repo: &str) -> Result<Vec<String>> {
    let origin = format!("https://{registry}");
    let mut next = Some(format!("{origin}/v2/{repo}/tags/list?n=1000"));
    let mut tags = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    while let Some(url) = next.clone().filter(|_| pages < 200) {
        let mut request = web.get(&url);
        if let Some(t) = &token {
            request = request.header("Authorization", format!("Bearer {t}"));
        }
        let mut response = request.call()?;
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        if response.status() == 401 && token.is_none() {
            token = Some(anonymous_token(web, &header("www-authenticate").unwrap_or_default())?);
            continue;
        }
        // more pages: Link: </v2/...>; rel="next"
        let link = header("link").filter(|l| l.contains("rel=\"next\""));
        if response.status() != 200 {
            return Err(format!("tags: {}", response.status()).into());
        }
        let body: Value = serde_json::from_str(&response.body_mut().read_to_string()?)?;
        tags.extend(
            body["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(str::to_string)),
        );
        pages += 1;
        next = link.and_then(|l| {
            let target = l.trim_start_matches('<').split('>').next()?.to_string();
            // never send the token to another host
            if target.starts_with('/') {
                Some(format!("{origin}{target}"))
            } else {
                target.starts_with(&format!("{origin}/")).then_some(target)
            }
        });
    }
    if next.is_some() {
        return Err("more tags than can be read".into());
    }
    Ok(tags)
}

// ───── Docker ─────

/// A GET on Docker's socket. HTTP/1.0, so the answer is never chunked and ends when the connection does.
fn docker_get(path: &str) -> Result<Value> {
    let mut socket = UnixStream::connect(setting("DOCKER_SOCKET", "/var/run/docker.sock"))?;
    socket.set_read_timeout(Some(Duration::from_secs(30)))?;
    write!(socket, "GET {path} HTTP/1.0\r\nHost: docker\r\n\r\n")?;
    let mut answer = String::new();
    socket.read_to_string(&mut answer)?;
    let (head, body) = answer.split_once("\r\n\r\n").ok_or("docker: no answer")?;
    if head.split(' ').nth(1) != Some("200") {
        return Err(format!("docker {path}: {}", head.lines().next().unwrap_or_default()).into());
    }
    Ok(serde_json::from_str(body)?)
}

struct Container {
    name: String,
    image: String,
    source: Option<String>,
    upstream: Option<String>,
}

/// Every running container that is to be watched
fn running(rules: &[rules::Rule]) -> Result<Vec<Container>> {
    let mut out = Vec::new();
    for c in docker_get("/containers/json")?.as_array().ok_or("docker: not a list")? {
        let name = c["Names"][0]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_string();
        let mut image = c["Image"].as_str().unwrap_or_default().to_string();
        if image.starts_with("sha256:") {
            // its tag has since moved to another image
            let id = c["Id"].as_str().unwrap_or_default();
            let Ok(full) = docker_get(&format!("/containers/{id}/json")) else {
                continue;
            };
            image = full["Config"]["Image"].as_str().unwrap_or_default().to_string();
        }
        let label = |key: &str| c["Labels"][key].as_str().filter(|v| !v.is_empty());
        let rule = rules::settings_for(rules, &name, &image);
        if label(WATCH_LABEL).map_or_else(|| rule.watch == Some(false), |v| v == "false") {
            continue;
        }
        // a rule wins here: many images carry their own source label, which a rule must be able to correct
        let source = rule.source.or_else(|| {
            label(SOURCE_LABEL)
                .filter(|url| url.starts_with("https://"))
                .map(|url| url.trim_end_matches('/').trim_end_matches(".git").to_string())
        });
        let upstream = label(UPSTREAM_LABEL).map(str::to_string).or(rule.upstream);
        out.push(Container {
            name,
            image,
            source,
            upstream,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

// ───── checking and reporting ─────

struct Answer {
    tags: Result<Vec<String>>,
    at: Instant,
}

/// The tags of an image's repository, asked from its registry only when the last answer is older than `every` (a
/// failure: an hour). None if the registry will not say.
fn tags_of<'a>(
    web: &ureq::Agent,
    cache: &'a mut HashMap<String, Answer>,
    every: Duration,
    image: &str,
) -> Option<&'a [String]> {
    let (registry, repo, _) = split_image(image);
    let key = format!("{registry}/{repo}");
    let stale = cache.get(&key).is_none_or(|a| {
        a.at.elapsed()
            >= if a.tags.is_ok() {
                every
            } else {
                every.min(RETRY_AFTER_FAILURE)
            }
    });
    if stale {
        let tags = list_tags(web, &registry, &repo);
        if let Err(e) = &tags {
            eprintln!("WARN {key}: {e}");
        }
        cache.insert(
            key.clone(),
            Answer {
                tags,
                at: Instant::now(),
            },
        );
    }
    cache.get(&key)?.tags.as_deref().ok()
}

/// The newest tag for a container: `tag` itself if there is none, None if that cannot be told.
fn latest_for(
    web: &ureq::Agent,
    cache: &mut HashMap<String, Answer>,
    every: Duration,
    c: &Container,
    within: Within,
) -> Option<String> {
    let (_, _, tag) = split_image(&c.image);
    parse(&tag)?;
    // whose releases a rebuild follows: the label says, or else its "source" hints at it
    let upstream = c.upstream.clone().or_else(|| {
        c.source
            .as_deref()
            .filter(|_| is_rebuild(&tag))
            .and_then(guess_upstream)
    });
    let Some(upstream) = upstream else {
        let tags = tags_of(web, cache, every, &c.image)?;
        // a rebuild published next to the original releases follows those first
        if is_rebuild(&tag) {
            let found = newest_upstream(&tag, tags, within);
            if found != tag {
                return Some(found.to_string());
            }
        }
        // a tag the registry does not have says nothing about what is newer: do not call that "up to date"
        return tags.contains(&tag).then(|| newest(&tag, tags, within).to_string());
    };
    let found = newest_upstream(&tag, tags_of(web, cache, every, &upstream)?, within).to_string();
    if found != tag {
        return Some(found);
    }
    // nothing newer upstream: perhaps a newer rebuild ("-custom.2") of the same release
    Some(tags_of(web, cache, every, &c.image).map_or(found, |tags| newest(&tag, tags, within).to_string()))
}

/// Looks at what runs now and writes the metrics text.
fn refresh(
    web: &ureq::Agent,
    cache: &mut HashMap<String, Answer>,
    every: Duration,
    rules: &[rules::Rule],
) -> Result<String> {
    let mut updates = String::new();
    let mut checks = String::new();
    for container in running(rules)? {
        let (_, repo, tag) = split_image(&container.image);
        let latest = latest_for(web, cache, every, &container, Within::Any);
        let name = &container.name;
        // {:?} quotes and escapes the way Prometheus reads it
        let labels = format!("name={name:?},image_name={repo:?},image_tag_value={tag:?}");
        writeln!(checks, "image_check_success{{{labels}}} {}", u8::from(latest.is_some()))?;
        if let Some(latest) = latest {
            let source = container
                .source
                .as_ref()
                .map(|url| format!(",source={url:?}"))
                .unwrap_or_default();
            // the newest without a major upgrade, said only when it is a third version: neither this one nor the newest
            let same_major = latest_for(web, cache, every, &container, Within::Major)
                .filter(|m| *m != tag && *m != latest)
                .map(|m| format!(",same_major={m:?}"))
                .unwrap_or_default();
            let newer = u8::from(latest != tag);
            writeln!(
                updates,
                "image_update_available{{{labels},result_tag={latest:?}{same_major}{source}}} {newer}"
            )?;
        }
    }
    Ok(format!(
        "# HELP update_exporter_build_info Always 1; the version is in the label.\n\
         # TYPE update_exporter_build_info gauge\nupdate_exporter_build_info{{version=\"{VERSION}\"}} 1\n\
         # HELP image_update_available 1 if the registry has a newer tag than the container runs.\n\
         # TYPE image_update_available gauge\n{updates}\
         # HELP image_check_success 0 if the image could not be checked (no version in its tag, or the registry refused).\n\
         # TYPE image_check_success gauge\n{checks}"
    ))
}

fn serve(mut stream: TcpStream, metrics: &RwLock<String>) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut request = String::new();
    BufReader::new((&stream).take(4096)).read_line(&mut request)?;
    let (status, body) = match request.split(' ').nth(1) {
        Some("/metrics") => ("200 OK", metrics.read().unwrap().clone()),
        Some("/healthz") => ("200 OK", String::new()),
        _ => ("404 Not Found", String::new()),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

fn listen_address() -> Result<SocketAddr> {
    let address = setting("LISTEN_ADDRESS", "0.0.0.0:9100");
    address
        .parse()
        .map_err(|_| format!("LISTEN_ADDRESS must look like 0.0.0.0:9100, not {address:?}").into())
}

fn healthy() -> Result<bool> {
    let port = listen_address()?.port();
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(stream, "GET /healthz HTTP/1.0\r\n\r\n")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer.starts_with("HTTP/1.1 200"))
}

fn main() -> Result<()> {
    if std::env::args().any(|a| a == "-health") {
        std::process::exit(i32::from(!healthy().unwrap_or(false)));
    }

    let every = check_every(std::env::var("CHECK_EVERY_HOURS").ok().as_deref())?;

    // the text served on /metrics, written by one thread and read by the other
    let metrics = Arc::new(RwLock::new(String::new()));
    let address = listen_address()?;
    let listener = TcpListener::bind(address)?;

    let shared = Arc::clone(&metrics);
    thread::spawn(move || {
        let web = agent();
        let mut cache = HashMap::new();
        let mut folder = rules::Folder::new(setting("RULES_DIR", "/etc/update-exporter"));
        loop {
            let text = refresh(&web, &mut cache, every, &folder.read()).unwrap_or_else(|e| {
                eprintln!("ERROR {e}");
                String::new() // report nothing rather than something old
            });
            *shared.write().unwrap() = text;
            thread::sleep(Duration::from_mins(1)); // an upgraded or new container shows within a minute
        }
    });

    eprintln!(
        "INFO update-exporter {VERSION} listening on {address}, asking registries every {} h",
        every.as_secs() / 3600
    );
    // one request at a time is plenty for Prometheus and the health check
    for stream in listener.incoming().flatten() {
        if let Err(e) = serve(stream, &metrics) {
            eprintln!("WARN {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (running, what the registry has, what should be offered)
    fn offers(cases: &[(&str, &str, &str)]) {
        for (current, registry, want) in cases {
            let tags: Vec<String> = registry.split_whitespace().map(String::from).collect();
            assert_eq!(
                newest(current, &tags, Within::Any),
                *want,
                "running {current}, registry has {registry}"
            );
        }
    }

    #[test]
    fn words_must_match_and_numbers_go_up() {
        offers(&[
            (
                "v3.6.0",
                "v3.6.9 v3.8.3 3.9.0 v3.9.0-rc1 v3.8 latest v3.10.0-alpine",
                "v3.8.3",
            ),
            (
                "v3.6.0-alpine",
                "v3.10.0-alpine v3.6.9-alpine v3.11.0",
                "v3.10.0-alpine",
            ),
            ("v3.6", "v3.8 v3.9.1", "v3.8"),
            ("latest", "v3.8 2.0", "latest"),
            (
                "8.8.0-management",
                "8.9.0 8.9.0-management 8.9.0-management-alpine",
                "8.9.0-management",
            ),
            ("version-1.30.8", "version-1.30.9 1.31.0", "version-1.30.9"),
            (
                "RELEASE.2025-04-22T22-12-26Z",
                "RELEASE.2025-09-07T16-13-09Z RELEASE.2024-01-01T00-00-00Z",
                "RELEASE.2025-09-07T16-13-09Z",
            ),
        ]);
    }

    #[test]
    fn newer_operating_system_or_build_is_an_update() {
        offers(&[
            (
                "18.1-alpine3.23",
                "18.1-alpine3.24 18.1-alpine 18.1-trixie",
                "18.1-alpine3.24",
            ),
            ("18.1-alpine3.23", "18.1-alpine3.24 19.0-alpine3.23", "19.0-alpine3.23"),
            ("1.30.8-r0-ls391", "1.30.8-r0-ls392 1.30.8", "1.30.8-r0-ls392"),
            (
                "8.2.1-debian-12-r0",
                "8.2.1-debian-12-r5 8.2.1-debian-13-r0",
                "8.2.1-debian-13-r0",
            ),
            ("26.8.4-1", "26.8.4-2 26.8.4", "26.8.4-2"),
            ("10.1.0-ubi9", "10.1.0-ubi10 10.1.0-ubi8", "10.1.0-ubi10"),
        ]);
    }

    #[test]
    fn another_runtime_or_processor_is_not_an_update() {
        offers(&[
            ("4.1.0-jdk17", "4.1.0-jdk21 4.2.0-jdk17", "4.2.0-jdk17"),
            ("17.5-pg16", "17.5-pg17", "17.5-pg16"),
            ("5.0.9-32bit", "5.0.9-64bit", "5.0.9-32bit"),
            ("3.6.9-arm64", "3.6.9-amd64 3.7.0-arm64", "3.7.0-arm64"),
        ]);
    }

    #[test]
    fn a_date_is_not_a_version() {
        offers(&[
            ("18", "19 20250101 2026 202612280809", "19"),
            ("2025.12.1", "2026.1.0 9.0.0", "2026.1.0"),
            ("20250101", "20260101 19", "20260101"),
        ]);
    }

    #[test]
    fn newest_without_a_major_upgrade() {
        let tags: Vec<String> = ["16.1-alpine", "16.5-alpine", "17.2-alpine", "19.0-alpine"]
            .map(String::from)
            .into();
        assert_eq!(newest("16.1-alpine", &tags, Within::Major), "16.5-alpine");
        assert_eq!(newest("16.1-alpine", &tags, Within::Any), "19.0-alpine");
        assert_eq!(newest("19.0-alpine", &tags, Within::Major), "19.0-alpine");
    }

    #[test]
    fn commit_hashes_cannot_be_ordered() {
        assert!(parse("829-0269062b2447").is_none());
        assert!(parse("gitops-poc-3ac6673").is_none());
        assert!(parse("1.9.7-oraclelinux9").is_some());
    }

    #[test]
    fn our_own_build_follows_upstream() {
        let tags: Vec<String> = ["0.38.3", "0.38.4", "0.38.5", "0.39.0-beta"].map(String::from).into();
        assert!(is_rebuild("0.38.4-custom.1") && is_rebuild("2.0.0-patched") && !is_rebuild("3.6.0-alpine"));
        assert_eq!(newest_upstream("0.38.4-custom.1", &tags, Within::Any), "0.38.5");
        assert_eq!(
            newest_upstream("0.38.5-custom.2", &tags, Within::Any),
            "0.38.5-custom.2"
        );
        assert_eq!(
            guess_upstream("https://github.com/sebadob/rauthy").as_deref(),
            Some("ghcr.io/sebadob/rauthy")
        );
        offers(&[("0.38.4-custom.1", "0.38.4-custom.2 0.38.5", "0.38.4-custom.2")]);
    }

    #[test]
    fn check_interval_comes_from_the_setting() {
        assert_eq!(check_every(None).unwrap(), Duration::from_hours(24));
        assert_eq!(check_every(Some("6")).unwrap(), Duration::from_hours(6));
        assert!(check_every(Some("0")).is_err());
        assert!(check_every(Some("daily")).is_err());
    }

    #[test]
    fn split_image_fills_in_the_defaults() {
        for (image, want) in [
            ("traefik:v3.6.0", ("registry-1.docker.io", "library/traefik", "v3.6.0")),
            (
                "grafana/loki:3.7.11",
                ("registry-1.docker.io", "grafana/loki", "3.7.11"),
            ),
            ("ghcr.io/sebadob/rauthy:0.38.5", ("ghcr.io", "sebadob/rauthy", "0.38.5")),
            ("localhost:5000/notifyd", ("localhost:5000", "notifyd", "latest")),
            (
                "docker.io/library/postgres:18@x",
                ("registry-1.docker.io", "library/postgres", "18"),
            ),
        ] {
            let (r, p, t) = split_image(image);
            assert_eq!((r.as_str(), p.as_str(), t.as_str()), want, "{image}");
        }
    }
}
