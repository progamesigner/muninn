//! Channels: cross-agent shared folders with a per-scope ACL.
//!
//! A channel is a folder under `MUNINN_CHANNELS_DIR` that several scopes may read
//! and write. It is a third region next to the per-scope agents folder and the
//! shared outside region. Notes inside carry no scope suffix, and the region is
//! default-deny: anything under the channels directory that no configured channel
//! covers is unreachable.
//!
//! ## Reader sets
//!
//! Every note has a reader set: `Private` is one scope, `Channel(X)` the scopes the
//! ACL of `X` lists, and `Global` everyone the policy lets read the outside region.
//! A link may only point at a note whose reader set contains the linking note's
//! readers — see [`may_link`]. That is what stops a channel note from naming a
//! private note, another channel, or itself becoming visible in a wider region.
//!
//! The ACL is evaluated against the caller's scope *map* (placeholder → value),
//! never against the rendered scope string: a rendered scope can be ambiguous when
//! values contain the scheme's separator.

use std::collections::BTreeMap;

use camino::{Utf8Path, Utf8PathBuf};
use serde::Deserialize;

use crate::config::{GrantEntry, ScopeMatcher};
use crate::error::MuninnError;
use crate::policy::Region;
use crate::scheme::Scheme;

/// The position of a channel in the configured list. Stable only within one
/// process: persisted state must identify a channel by its path instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelId(pub u16);

/// Where a virtual path sits relative to the channels directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelClass {
    /// Not under the channels directory.
    None,
    /// Inside a configured channel.
    Channel(ChannelId),
    /// Under the channels directory but covered by no configured channel.
    Unconfigured,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Channel {
    path: Utf8PathBuf,
    read: Vec<GrantEntry>,
    write: Vec<GrantEntry>,
}

/// The channels a caller may read and write, resolved once per request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelAccess {
    read: Vec<ChannelId>,
    write: Vec<ChannelId>,
}

impl ChannelAccess {
    pub fn can_read(&self, id: ChannelId) -> bool {
        self.read.contains(&id)
    }

    /// Write access implies read access; a write-only listing grants nothing.
    pub fn can_write(&self, id: ChannelId) -> bool {
        self.write.contains(&id)
    }

    /// The readable channels as regions, in configuration order.
    pub fn read_regions(&self) -> impl Iterator<Item = Region> + '_ {
        self.read.iter().map(|id| Region::Channel(*id))
    }
}

/// The channels configuration: the reserved directory and the configured channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSet {
    dir: Utf8PathBuf,
    channels: Vec<Channel>,
}

impl Default for ChannelSet {
    fn default() -> Self {
        ChannelSet::disabled()
    }
}

fn config_err(message: impl Into<String>) -> MuninnError {
    MuninnError::Config {
        message: message.into(),
    }
}

/// Normalise a configured relative folder path: no traversal, no absolute path.
fn parse_folder(raw: &str, what: &str) -> Result<Utf8PathBuf, MuninnError> {
    let mut out = Utf8PathBuf::new();
    if raw.contains('\0') || raw.starts_with('/') || raw.starts_with('\\') {
        return Err(config_err(format!(
            "{what} must be a relative folder: {raw:?}"
        )));
    }
    for component in Utf8Path::new(raw).components() {
        use camino::Utf8Component::*;
        match component {
            CurDir => {}
            // Hidden segments would be filtered out of every listing and read.
            Normal(seg) if seg.starts_with('.') => {
                return Err(config_err(format!(
                    "{what} must not contain a hidden (dot-prefixed) segment: {raw:?}"
                )));
            }
            Normal(seg) => out.push(seg),
            ParentDir | RootDir | Prefix(_) => {
                return Err(config_err(format!(
                    "{what} must not contain traversal or be absolute: {raw:?}"
                )));
            }
        }
    }
    if out.as_str().is_empty() {
        return Err(config_err(format!("{what} must name a folder: {raw:?}")));
    }
    Ok(out)
}

/// Two folders overlap when one is the other or contains it. Compared
/// case-insensitively so a case-folding filesystem cannot alias a channel.
fn overlaps(a: &Utf8Path, b: &Utf8Path) -> bool {
    let a = Utf8PathBuf::from(a.as_str().to_lowercase());
    let b = Utf8PathBuf::from(b.as_str().to_lowercase());
    a.starts_with(&b) || b.starts_with(&a)
}

impl ChannelSet {
    /// No channels, and no reserved directory (used when the feature cannot apply,
    /// e.g. the agents folder is the vault root, and by tests).
    pub fn disabled() -> ChannelSet {
        ChannelSet {
            dir: Utf8PathBuf::new(),
            channels: Vec::new(),
        }
    }

    /// A set that reserves `dir` but configures no channel: every path under `dir`
    /// is denied.
    pub fn reserved(dir: &str) -> Result<ChannelSet, MuninnError> {
        Ok(ChannelSet {
            dir: parse_folder(dir, "MUNINN_CHANNELS_DIR")?,
            channels: Vec::new(),
        })
    }

    /// Parse and validate the channels file against the active scheme and agents
    /// folder. Errors name the offending channel by position, never echo scope values.
    pub fn parse(
        text: &str,
        dir: &str,
        scheme: &Scheme,
        agents_dir: &Utf8Path,
    ) -> Result<ChannelSet, MuninnError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            channels: Vec<Entry>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Entry {
            path: String,
            #[serde(default)]
            read: Vec<BTreeMap<String, String>>,
            #[serde(default)]
            write: Vec<BTreeMap<String, String>>,
        }

        let file: File = serde_json::from_str(text).map_err(|e| {
            config_err(format!(
                "MUNINN_CHANNELS_FILE is not valid channels JSON (expected \
                 {{ \"channels\": [ {{ \"path\": …, \"read\": […], \"write\": […] }} ] }}; \
                 error near line {}, column {})",
                e.line(),
                e.column()
            ))
        })?;

        let dir = parse_folder(dir, "MUNINN_CHANNELS_DIR")?;
        if overlaps(&dir, agents_dir) {
            return Err(config_err(format!(
                "MUNINN_CHANNELS_DIR ({dir}) must not overlap MUNINN_AGENTS_DIR ({agents_dir})"
            )));
        }

        let placeholders = scheme.placeholders();
        let mut channels: Vec<Channel> = Vec::new();
        for (index, entry) in file.channels.iter().enumerate() {
            let n = index + 1;
            let path = parse_folder(&entry.path, &format!("channel {n} path"))?;
            if !path.starts_with(&dir) || path == dir {
                return Err(config_err(format!(
                    "channel {n} path must be inside MUNINN_CHANNELS_DIR ({dir}): {path}"
                )));
            }
            if overlaps(&path, agents_dir) {
                return Err(config_err(format!(
                    "channel {n} path overlaps MUNINN_AGENTS_DIR ({agents_dir}): {path}"
                )));
            }
            if let Some(other) = channels.iter().position(|c| overlaps(&c.path, &path)) {
                return Err(config_err(format!(
                    "channel {n} path overlaps channel {}: channels must not nest or repeat",
                    other + 1
                )));
            }
            let parse_list = |which: &str, list: &[BTreeMap<String, String>]| {
                list.iter()
                    .map(|raw| parse_grant(n, which, raw, &placeholders))
                    .collect::<Result<Vec<_>, _>>()
            };
            channels.push(Channel {
                path,
                read: parse_list("read", &entry.read)?,
                write: parse_list("write", &entry.write)?,
            });
        }
        if channels.len() > usize::from(u16::MAX) {
            return Err(config_err("too many channels"));
        }
        Ok(ChannelSet { dir, channels })
    }

    /// `true` when no directory is reserved (the feature is inert).
    pub fn is_disabled(&self) -> bool {
        self.dir.as_str().is_empty()
    }

    /// The reserved channels directory (empty when disabled).
    pub fn dir(&self) -> &Utf8Path {
        &self.dir
    }

    /// The configured channel ids in configuration order.
    pub fn ids(&self) -> impl Iterator<Item = ChannelId> + use<'_> {
        (0..self.channels.len()).map(|i| ChannelId(i as u16))
    }

    /// The vault-root-relative folder of a channel.
    pub fn path(&self, id: ChannelId) -> &Utf8Path {
        &self.channels[usize::from(id.0)].path
    }

    /// The id of the channel configured at exactly `path`, if any.
    pub fn id_for_path(&self, path: &str) -> Option<ChannelId> {
        self.channels
            .iter()
            .position(|c| c.path.as_str() == path)
            .map(|i| ChannelId(i as u16))
    }

    /// Classify a vault-root-relative path. The comparison is case-insensitive so a
    /// case-folding filesystem cannot reach a channel through another spelling.
    pub fn classify(&self, rel: &Utf8Path) -> ChannelClass {
        if self.is_disabled() {
            return ChannelClass::None;
        }
        let lower = Utf8PathBuf::from(rel.as_str().to_lowercase());
        let lower_dir = Utf8PathBuf::from(self.dir.as_str().to_lowercase());
        if !lower.starts_with(&lower_dir) {
            return ChannelClass::None;
        }
        for (i, channel) in self.channels.iter().enumerate() {
            let lower_channel = Utf8PathBuf::from(channel.path.as_str().to_lowercase());
            if lower.starts_with(&lower_channel) {
                // A different spelling of a configured path is not that channel.
                return if rel.starts_with(&channel.path) {
                    ChannelClass::Channel(ChannelId(i as u16))
                } else {
                    ChannelClass::Unconfigured
                };
            }
        }
        ChannelClass::Unconfigured
    }

    /// The region a path in the channel space belongs to, or `None` outside it.
    pub fn region_of(&self, rel: &Utf8Path) -> Option<Region> {
        match self.classify(rel) {
            ChannelClass::None => None,
            ChannelClass::Channel(id) => Some(Region::Channel(id)),
            ChannelClass::Unconfigured => Some(Region::UnconfiguredChannel),
        }
    }

    /// The channels the scope (placeholder → value) may read and write.
    pub fn access(&self, scope: &BTreeMap<String, String>) -> ChannelAccess {
        let matches = |entries: &[GrantEntry]| {
            entries.iter().any(|entry| {
                entry
                    .iter()
                    .all(|(key, matcher)| scope.get(key).is_some_and(|v| matcher.matches(v)))
            })
        };
        let mut access = ChannelAccess::default();
        for (i, channel) in self.channels.iter().enumerate() {
            let id = ChannelId(i as u16);
            if matches(&channel.read) {
                access.read.push(id);
                if matches(&channel.write) {
                    access.write.push(id);
                }
            }
        }
        access
    }

    /// A stable description of everything that decides which files a channel index
    /// or the shared index ingests: the reserved directory and each channel path.
    /// ACL entries are left out on purpose — they gate queries, not ingestion.
    pub fn fingerprint_text(&self) -> String {
        let mut out = format!("channels_dir={}\n", self.dir);
        for channel in &self.channels {
            out.push_str(&format!("channel={}\n", channel.path));
        }
        out
    }
}

fn parse_grant(
    n: usize,
    which: &str,
    raw: &BTreeMap<String, String>,
    placeholders: &[&str],
) -> Result<GrantEntry, MuninnError> {
    for key in raw.keys() {
        if !placeholders.contains(&key.as_str()) {
            return Err(config_err(format!(
                "channel {n} {which} grants unknown scope key '{key}' \
                 (not a placeholder of the active scheme)"
            )));
        }
    }
    let mut entry = GrantEntry::new();
    for ph in placeholders {
        let Some(value) = raw.get(*ph) else {
            return Err(config_err(format!(
                "channel {n} {which} entry omits scope key '{ph}'"
            )));
        };
        let matcher = if value == "*" {
            ScopeMatcher::Any
        } else if value.contains('*') || value.is_empty() {
            return Err(config_err(format!(
                "channel {n} {which} scope key '{ph}' must be an exact string or \"*\""
            )));
        } else {
            ScopeMatcher::Exact(value.clone())
        };
        entry.insert((*ph).to_string(), matcher);
    }
    Ok(entry)
}

/// The reader-set partial order over regions: may a note in `from` link to a note
/// in `to`? `Private` → `Private`/`Channel`/`Global`; `Channel(X)` → `Channel(X)`/
/// `Global`; `Global` → `Global`.
pub fn may_link(from: Region, to: Region) -> bool {
    use Region::*;
    match (from, to) {
        (_, UnconfiguredChannel) | (UnconfiguredChannel, _) => false,
        (InsideAgentsFolder, _) => true,
        (Channel(a), Channel(b)) => a == b,
        (Channel(_), OutsideAgentsFolder) => true,
        (Channel(_), InsideAgentsFolder) => false,
        (OutsideAgentsFolder, OutsideAgentsFolder) => true,
        (OutsideAgentsFolder, _) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scheme() -> Scheme {
        Scheme::parse("<agent>.<user>").unwrap()
    }

    fn set(json: &str) -> Result<ChannelSet, MuninnError> {
        ChannelSet::parse(json, "Channels", &scheme(), Utf8Path::new("Agents"))
    }

    fn scope(agent: &str, user: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("agent".to_string(), agent.to_string()),
            ("user".to_string(), user.to_string()),
        ])
    }

    const TWO: &str = r#"{"channels":[
        {"path":"Channels/a-xyz",
         "read":[{"agent":"default","user":"a"},{"agent":"abcc","user":"xyz"}],
         "write":[{"agent":"default","user":"a"}]},
        {"path":"Channels/open","read":[{"agent":"*","user":"*"}],"write":[]}
    ]}"#;

    #[test]
    fn acl_uses_the_scope_map_with_exact_and_wildcard_matchers() {
        let s = set(TWO).unwrap();
        let a = s.access(&scope("default", "a"));
        assert!(a.can_read(ChannelId(0)) && a.can_write(ChannelId(0)));
        assert!(a.can_read(ChannelId(1)) && !a.can_write(ChannelId(1)));
        let b = s.access(&scope("abcc", "xyz"));
        assert!(b.can_read(ChannelId(0)) && !b.can_write(ChannelId(0)));
        let c = s.access(&scope("abcc", "other"));
        assert!(!c.can_read(ChannelId(0)) && c.can_read(ChannelId(1)));
    }

    #[test]
    fn write_without_read_grants_nothing() {
        let s = set(
            r#"{"channels":[{"path":"Channels/x","read":[],"write":[{"agent":"*","user":"*"}]}]}"#,
        )
        .unwrap();
        let a = s.access(&scope("a", "b"));
        assert!(!a.can_read(ChannelId(0)) && !a.can_write(ChannelId(0)));
    }

    #[test]
    fn classify_denies_unconfigured_paths_under_the_dir() {
        let s = set(TWO).unwrap();
        let c = |p: &str| s.classify(Utf8Path::new(p));
        assert_eq!(
            c("Channels/a-xyz/n.md"),
            ChannelClass::Channel(ChannelId(0))
        );
        assert_eq!(
            c("Channels/open/d/n.md"),
            ChannelClass::Channel(ChannelId(1))
        );
        assert_eq!(c("Channels/other/n.md"), ChannelClass::Unconfigured);
        assert_eq!(c("Channels/n.md"), ChannelClass::Unconfigured);
        assert_eq!(c("Channels/a-xyz-evil/n.md"), ChannelClass::Unconfigured);
        assert_eq!(c("Notes/n.md"), ChannelClass::None);
        // A case variant must never alias a configured channel or escape the dir.
        assert_eq!(c("channels/a-xyz/n.md"), ChannelClass::Unconfigured);
        assert_eq!(c("CHANNELS/other/n.md"), ChannelClass::Unconfigured);
    }

    #[test]
    fn config_validation_rejects_bad_layouts() {
        let bad = |json: &str| set(json).unwrap_err().to_string();
        assert!(bad(r#"{"channels":[{"path":"Elsewhere/x"}]}"#).contains("inside"));
        assert!(bad(r#"{"channels":[{"path":"Channels"}]}"#).contains("inside"));
        assert!(bad(r#"{"channels":[{"path":"Channels/../Agents/x"}]}"#).contains("traversal"));
        assert!(bad(r#"{"channels":[{"path":"/Channels/x"}]}"#).contains("relative"));
        assert!(
            bad(r#"{"channels":[{"path":"Channels/x"},{"path":"Channels/x/y"}]}"#)
                .contains("overlaps channel 1")
        );
        assert!(
            bad(r#"{"channels":[{"path":"Channels/x"},{"path":"Channels/X"}]}"#)
                .contains("overlaps channel 1")
        );
        assert!(
            bad(r#"{"channels":[{"path":"Channels/x","read":[{"agent":"a","bogus":"b","user":"c"}]}]}"#)
                .contains("unknown scope key")
        );
        assert!(
            bad(r#"{"channels":[{"path":"Channels/x","read":[{"agent":"a"}]}]}"#)
                .contains("omits scope key 'user'")
        );
        assert!(
            bad(r#"{"channels":[{"path":"Channels/x","read":[{"agent":"a*","user":"c"}]}]}"#)
                .contains("exact string")
        );
        assert!(bad(r#"{"channels":[{"path":"Channels/x","extra":1}]}"#).contains("not valid"));
        assert!(bad("nope").contains("not valid"));
        assert!(bad(r#"{"channels":[{"path":"Channels/.team"}]}"#).contains("hidden"));
        let err = ChannelSet::parse(
            r#"{"channels":[]}"#,
            ".shared",
            &scheme(),
            Utf8Path::new("Agents"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("hidden"), "{err}");
    }

    #[test]
    fn dir_may_not_overlap_the_agents_folder() {
        let err = ChannelSet::parse(
            r#"{"channels":[]}"#,
            "Agents/Channels",
            &scheme(),
            Utf8Path::new("Agents"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("overlap"));
        let err = ChannelSet::parse(
            r#"{"channels":[]}"#,
            "Channels",
            &scheme(),
            Utf8Path::new("Channels/inner"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("overlap"));
    }

    #[test]
    fn fingerprint_text_tracks_dir_and_paths_but_not_acl() {
        let a = set(TWO).unwrap().fingerprint_text();
        let other_acl = set(r#"{"channels":[{"path":"Channels/a-xyz"},{"path":"Channels/open"}]}"#)
            .unwrap()
            .fingerprint_text();
        assert_eq!(a, other_acl);
        let renamed = set(r#"{"channels":[{"path":"Channels/b"},{"path":"Channels/open"}]}"#)
            .unwrap()
            .fingerprint_text();
        assert_ne!(a, renamed);
    }

    #[test]
    fn reader_set_order() {
        use Region::*;
        let (x, y) = (Channel(ChannelId(0)), Channel(ChannelId(1)));
        assert!(may_link(InsideAgentsFolder, InsideAgentsFolder));
        assert!(may_link(InsideAgentsFolder, x));
        assert!(may_link(InsideAgentsFolder, OutsideAgentsFolder));
        assert!(may_link(x, x));
        assert!(may_link(x, OutsideAgentsFolder));
        assert!(!may_link(x, y));
        assert!(!may_link(x, InsideAgentsFolder));
        assert!(may_link(OutsideAgentsFolder, OutsideAgentsFolder));
        assert!(!may_link(OutsideAgentsFolder, x));
        assert!(!may_link(OutsideAgentsFolder, InsideAgentsFolder));
        assert!(!may_link(InsideAgentsFolder, UnconfiguredChannel));
        assert!(!may_link(UnconfiguredChannel, OutsideAgentsFolder));
    }
}
