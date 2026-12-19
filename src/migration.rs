//! Offline conversion. Nothing in the server reads the previous storage layout.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;

use anyhow::{Context, Result, bail, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use serde::Serialize;

use crate::channels::ChannelSet;
use crate::notes;
use crate::path::VirtualPath;
use crate::scheme::Scheme;
use crate::wikilink::{LinkKind, rewrite_links_with_spans};

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Copy channel ACLs to a new file, changing only the managed path prefix.
    MigrateAcl {
        #[arg(long)]
        input: Utf8PathBuf,
        #[arg(long)]
        output: Utf8PathBuf,
        #[arg(long, default_value = "<agent>.<user>", env = "MUNINN_VFS_SCHEME")]
        vfs_scheme: String,
    },
    /// Stage a v1.7 vault as a separate v1.8 tree. Omit --output for a dry run.
    Migrate {
        #[arg(long, env = "MUNINN_ROOT_DIR")]
        root_dir: Utf8PathBuf,
        /// Check cross-channel references against the deployment ACL.
        #[arg(long, env = "MUNINN_CHANNELS_FILE")]
        channels_file: Option<Utf8PathBuf>,
        /// Fresh directory to create, outside both source trees.
        #[arg(long)]
        output: Option<Utf8PathBuf>,
        /// JSON object mapping exceptional folder names to scope fields and optional "prefix".
        #[arg(long, default_value = "{}")]
        scope_map: String,
        #[arg(long, default_value = "<agent>.<user>", env = "MUNINN_VFS_SCHEME")]
        vfs_scheme: String,
    },
}

type Scope = BTreeMap<String, String>;

#[derive(Serialize)]
struct Note {
    old: Utf8PathBuf,
    new: Utf8PathBuf,
    #[serde(skip)]
    body: String,
    #[serde(skip)]
    rewritten: String,
}

#[derive(Default, Serialize)]
struct Plan {
    notes: Vec<Note>,
    links: usize,
    unresolved: BTreeMap<String, usize>,
    review: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    dirs: Vec<Utf8PathBuf>,
}

fn scope_dir(
    name: &str,
    scheme: &Scheme,
    overrides: &BTreeMap<String, Scope>,
) -> Result<Utf8PathBuf> {
    let mut values = if let Some(values) = overrides.get(name) {
        values.clone()
    } else {
        let keys = scheme.placeholders();
        let parts: Vec<_> = name.split('.').collect();
        ensure!(parts.len() == keys.len(), "supply --scope-map for {name}");
        keys.into_iter()
            .map(String::from)
            .zip(parts.into_iter().map(String::from))
            .collect()
    };
    let prefix = values.remove("prefix");
    ensure!(
        !values.is_empty() && values.values().all(|s| !s.is_empty()),
        "invalid scope for {name}"
    );
    let scope = scheme.render(&values)?;
    ensure!(
        overrides.contains_key(name)
            || scheme.decode_scope(&scope) == Some(values)
                && !scheme.to_string().split('.').any(|s| !s.starts_with('<')),
        "supply --scope-map for {name}"
    );
    let mut dir = Utf8PathBuf::from(format!("Agents/@{scope}"));
    if let Some(prefix) = prefix {
        ensure!(!prefix.contains('\\'), "invalid destination prefix");
        dir.push(VirtualPath::new(&prefix)?.as_path());
    }
    Ok(dir)
}

fn channel(path: &Utf8Path) -> &str {
    path.iter().nth(1).expect("validated channel path")
}

fn convert_acl(path: &Utf8Path, scheme: &Scheme) -> Result<(ChannelSet, Vec<u8>)> {
    let mut acl: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
    let entries = acl
        .get_mut("channels")
        .and_then(serde_json::Value::as_array_mut)
        .context("missing channels")?;
    for entry in entries {
        let old = entry["path"].as_str().context("missing channel path")?;
        if let Some(name) = old.strip_prefix("Channels/") {
            entry["path"] = format!("Agents/{name}").into();
        }
    }
    let text = serde_json::to_string_pretty(&acl)?;
    let channels = ChannelSet::parse(&text, scheme, Utf8Path::new("Agents"))?;
    Ok((channels, text.into_bytes()))
}

impl Plan {
    fn collect(
        root: &Utf8Path,
        scheme: &Scheme,
        overrides: &BTreeMap<String, Scope>,
    ) -> Result<Self> {
        let mut plan = Self::default();
        let mut ids = HashSet::new();
        let mut destinations = HashSet::new();
        let mut scopes = HashMap::new();
        for name in ["Agents", "Channels"] {
            let base = root.join(name);
            if !base.try_exists()? {
                continue;
            }
            ensure!(base.is_dir() && !base.is_symlink(), "invalid source {base}");
            let private = name == "Agents";
            for item in ignore::WalkBuilder::new(&base)
                .standard_filters(false)
                .follow_links(false)
                .sort_by_file_name(|a, b| a.cmp(b))
                .build()
            {
                let item = item?;
                if item.depth() == 0 {
                    continue;
                }
                let path = Utf8Path::from_path(item.path()).context("non UTF-8 path")?;
                let old = path.strip_prefix(root)?;
                let typ = item.file_type().context("missing file type")?;
                ensure!(
                    typ.is_dir() || typ.is_file(),
                    "unsupported file or symlink: {old}"
                );
                let group = channel(old);
                ensure!(
                    !group.starts_with('@') && !old.as_str().contains('\\'),
                    "invalid or already migrated path: {old}"
                );
                let to = if private {
                    if !scopes.contains_key(group) {
                        scopes.insert(group.to_owned(), scope_dir(group, scheme, overrides)?);
                    }
                    scopes[group].clone()
                } else {
                    Utf8Path::new("Agents").join(group)
                };
                let rel = old.strip_prefix(Utf8Path::new(name).join(group))?;
                if typ.is_dir() {
                    plan.dirs.push(to.join(rel));
                    continue;
                }
                ensure!(
                    item.depth() >= 2 && old.extension() == Some("md"),
                    "unsupported note: {old}"
                );
                let stem = rel.file_stem().context("missing stem")?;
                let clean = if private {
                    match stem.strip_suffix(&format!(".{group}")) {
                        Some(name) => name,
                        None if overrides.contains_key(group) => stem,
                        None => bail!("missing scope suffix on {old}"),
                    }
                } else {
                    stem
                };
                ensure!(!clean.is_empty(), "empty note name: {old}");
                let dir = to.join(rel.parent().unwrap());
                ensure!(
                    destinations.insert(dir.join(format!("{clean}.md")).as_str().to_lowercase()),
                    "duplicate destination for {old}"
                );
                let id = notes::generate()?;
                ensure!(ids.insert(id.clone()), "note ID collision");
                let new = dir.join(format!("{clean}.{id}.md"));
                ensure!(
                    new.file_name().unwrap().len() <= 255,
                    "filename too long: {old}"
                );
                let body = fs::read_to_string(path).with_context(|| format!("reading {old}"))?;
                plan.notes.push(Note {
                    old: old.to_owned(),
                    new,
                    body,
                    rewritten: String::new(),
                });
            }
        }
        ensure!(
            !plan.notes.is_empty(),
            "no notes found in Agents or Channels"
        );
        ensure!(
            overrides.keys().all(|k| scopes.contains_key(k)),
            "unused entry in --scope-map"
        );
        Ok(plan)
    }

    fn rewrite(
        &mut self,
        root: &Utf8Path,
        scheme: &Scheme,
        acl: Option<&ChannelSet>,
    ) -> Result<()> {
        // Personal files participate in disambiguation but are never opened or changed.
        let mut personal = HashSet::new();
        let mut walk = ignore::WalkBuilder::new(root);
        walk.standard_filters(false)
            .follow_links(false)
            .filter_entry(|e| {
                e.depth() != 1 || (e.file_name() != "Agents" && e.file_name() != "Channels")
            });
        for item in walk.build() {
            let item = item?;
            if item.file_type().is_some_and(|t| t.is_file())
                && let Some(path) = Utf8Path::from_path(item.path())
                && path.extension() == Some("md")
            {
                let mut suffix = Utf8PathBuf::new();
                for part in path.strip_prefix(root)?.with_extension("").iter().rev() {
                    suffix = Utf8Path::new(part).join(suffix);
                    personal.insert(suffix.as_str().trim_end_matches('/').to_lowercase());
                }
            }
        }
        let mut index: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, note) in self.notes.iter().enumerate() {
            index
                .entry(note.old.file_stem().unwrap().to_string())
                .or_default()
                .push(i);
        }
        for i in 0..self.notes.len() {
            let src = &self.notes[i];
            let access = if let Some(acl) = acl {
                let scope = channel(&src.new);
                if let Some(owner) = scope.strip_prefix('@') {
                    Some(
                        acl.access(
                            &scheme
                                .decode_scope(owner)
                                .context("invalid scope directory")?,
                        ),
                    )
                } else {
                    ensure!(
                        acl.id_for_path(&format!("Agents/{scope}")).is_some(),
                        "unconfigured channel: {scope}"
                    );
                    None
                }
            } else {
                None
            };
            let (body, spans) = rewrite_links_with_spans(&src.body, true, |kind, raw| {
                let target = raw.strip_suffix(".md").unwrap_or(raw);
                let Some(stem) = Utf8Path::new(target).file_name() else {
                    return Ok(None);
                };
                let mut matches = index
                    .get(stem)
                    .into_iter()
                    .flatten()
                    .map(|j| &self.notes[*j])
                    .filter(|dest| dest.old.with_extension("").ends_with(target));
                let Some(dest) = matches.next() else {
                    if target.starts_with("Channels/")
                        || target.starts_with("Agents/")
                        || target.ends_with(&format!(".{}", channel(&src.old)))
                    {
                        self.review
                            .entry(src.old.to_string())
                            .or_default()
                            .push(format!("missing: {raw}"));
                        *self.unresolved.entry("missing".to_string()).or_default() += 1;
                    }
                    return Ok(None);
                };
                let private = dest.old.starts_with("Agents");
                let same = src.old.starts_with("Agents") == private
                    && channel(&src.old) == channel(&dest.old);
                let reason =
                    if matches.next().is_some() || personal.contains(&target.to_lowercase()) {
                        Some("ambiguous")
                    } else if !same && (private || src.old.starts_with("Channels")) {
                        Some("cross-channel")
                    } else if !private
                        && let (Some(acl), Some(access)) = (acl, &access)
                        && !acl
                            .id_for_path(&format!("Agents/{}", channel(&dest.new)))
                            .is_some_and(|id| access.can_read(id))
                    {
                        Some("unreadable")
                    } else {
                        None
                    };
                if let Some(reason) = reason {
                    self.review
                        .entry(src.old.to_string())
                        .or_default()
                        .push(format!("{reason}: {raw}"));
                    *self.unresolved.entry(reason.into()).or_default() += 1;
                    return Ok(None);
                }
                Ok(Some(match kind {
                    LinkKind::Markdown => dest.new.to_string(),
                    LinkKind::Wikilink => dest.new.file_stem().unwrap().to_owned(),
                }))
            })?;
            self.links += spans.len();
            self.notes[i].rewritten = body;
        }
        Ok(())
    }

    fn stage(&self, root: &Utf8Path, out: &Utf8Path) -> Result<()> {
        let parent = out.parent().context("invalid output path")?;
        let parent = if parent.as_str().is_empty() {
            Utf8Path::new(".")
        } else {
            parent
        }
        .canonicalize_utf8()?;
        for source in ["Agents", "Channels"] {
            ensure!(
                !parent.starts_with(root.join(source)),
                "output inside source"
            );
        }
        fs::create_dir(out).context("output must be a new directory")?;
        for dir in &self.dirs {
            fs::create_dir_all(out.join(dir))?;
        }
        for note in &self.notes {
            let src = root.join(&note.old);
            let dst = out.join(&note.new);
            let metadata = fs::metadata(&src)?;
            ensure!(
                fs::read(&src)? == note.body.as_bytes(),
                "source changed: {}",
                note.old
            );
            let mut file = fs::File::create_new(&dst)?;
            file.set_permissions(metadata.permissions())?;
            file.write_all(note.rewritten.as_bytes())?;
            file.set_modified(metadata.modified()?)?;
            drop(file);
            ensure!(
                fs::read(&dst)? == note.rewritten.as_bytes(),
                "failed verification: {dst}"
            );
        }
        let mut manifest = fs::File::create_new(out.join("migration.json"))?;
        manifest.write_all(&serde_json::to_vec_pretty(self)?)?;
        manifest.sync_all()?;
        Ok(())
    }
}

impl Command {
    pub fn run(&self) -> Result<()> {
        match self {
            Self::Migrate {
                root_dir,
                channels_file,
                output,
                scope_map,
                vfs_scheme,
            } => {
                let root = root_dir.canonicalize_utf8()?;
                let scheme = Scheme::parse(vfs_scheme)?;
                let acl = channels_file
                    .as_ref()
                    .map(|path| convert_acl(path, &scheme))
                    .transpose()?;
                let mut plan = Plan::collect(&root, &scheme, &serde_json::from_str(scope_map)?)?;
                plan.rewrite(&root, &scheme, acl.as_ref().map(|(set, _)| set))?;
                if let Some(out) = output {
                    plan.stage(&root, out)?;
                }
                println!(
                    "{} notes, {} rewritten links, unchanged managed references: {:?}",
                    plan.notes.len(),
                    plan.links,
                    plan.unresolved
                );
                Ok(())
            }
            Self::MigrateAcl {
                input,
                output,
                vfs_scheme,
            } => {
                let (_, data) = convert_acl(input, &Scheme::parse(vfs_scheme)?)?;
                let mut file = fs::File::create_new(output)?;
                file.write_all(&data)?;
                file.sync_all()?;
                Ok(())
            }
        }
    }
}
