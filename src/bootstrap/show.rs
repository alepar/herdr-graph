//! `show`, `list`, `path`: direct reads of the committed graph, no daemon needed (spec §9).
//! Paths printed are absolute working-tree paths of the committed revision's locations.
use crate::model::template::TemplateRecord;
use crate::model::{AnyId, IdKind, SeatId};
use crate::plan::grammar;
use crate::ports::store::{EntryKind, ObjectLocation, RepoPath, StoreError};
use crate::store::layout;
use crate::store::record::parse_toml;
use crate::store::tree::TreeRead;
use crate::templates::document::render_template;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum ShowError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Invalid(String),
}

/// One `list` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub lifecycle: String,
    pub path: PathBuf,
}

impl Row {
    /// `id  name  lifecycle  path`.
    pub fn render(&self) -> String {
        format!(
            "{}  {}  {}  {}",
            self.id,
            self.name,
            self.lifecycle,
            self.path.display()
        )
    }
}

pub const KINDS: &[&str] = &["teamspaces", "seats", "clones", "applications", "templates"];

/// The path of the object's folder for folder objects, of its record file otherwise.
fn object_path(root: &Path, loc: &ObjectLocation) -> PathBuf {
    let folder_object = matches!(
        loc.id.kind(),
        IdKind::Teamspace | IdKind::Seat | IdKind::Clone | IdKind::Template
    );
    root.join(if folder_object {
        loc.folder.as_str()
    } else {
        loc.record_path.as_str()
    })
}

/// Rows of the listed kinds (`None` = teamspaces and seats), each kind in tree order.
pub fn list(tree: &dyn TreeRead, root: &Path, kind: Option<&str>) -> Result<Vec<Row>, ShowError> {
    let mut rows = Vec::new();
    match kind {
        None => {
            let teamspaces = layout::list_teamspaces(tree)?;
            let mut seats = Vec::new();
            for (loc, r) in teamspaces {
                rows.push(row(root, &loc, &r.name, r.lifecycle.as_str()));
                seats.extend(layout::list_seats(tree, &loc.folder)?);
            }
            seats.sort_by(|a, b| a.0.record_path.cmp(&b.0.record_path));
            for (loc, r) in seats {
                rows.push(row(root, &loc, &r.name, r.lifecycle.as_str()));
            }
        }
        Some("teamspaces") => {
            for (loc, r) in layout::list_teamspaces(tree)? {
                rows.push(row(root, &loc, &r.name, r.lifecycle.as_str()));
            }
        }
        Some("seats") => {
            for (loc, r) in layout::all_seats(tree)? {
                rows.push(row(root, &loc, &r.name, r.lifecycle.as_str()));
            }
        }
        Some("clones") => {
            // Purge tombstones are inert records, not clones (§13).
            for (loc, r) in layout::all_clones(tree)?
                .into_iter()
                .filter(|(_, r)| !r.is_tombstone())
            {
                rows.push(row(root, &loc, &r.name, r.lifecycle.as_str()));
            }
        }
        Some("applications") => {
            for (loc, r) in layout::list_applications(tree)? {
                rows.push(row(root, &loc, &r.name, r.lifecycle.as_str()));
            }
        }
        Some("templates") => {
            for (loc, r) in layout::list_templates(tree)? {
                rows.push(row(root, &loc, &r.name, "-"));
            }
        }
        Some(k) => {
            return Err(ShowError::Invalid(format!(
                "unknown kind {k:?}; expected one of {}",
                KINDS.join(", ")
            )));
        }
    }
    Ok(rows)
}

fn row(root: &Path, loc: &ObjectLocation, name: &str, lifecycle: &str) -> Row {
    Row {
        id: loc.id.to_string(),
        name: name.to_owned(),
        lifecycle: lifecycle.to_owned(),
        path: object_path(root, loc),
    }
}

/// Resolve an id, or a unique live name, to its current location.
fn locate_target(tree: &dyn TreeRead, target: &str) -> Result<ObjectLocation, ShowError> {
    let id = match AnyId::parse(target) {
        Ok(id) => id,
        Err(_) => {
            grammar::resolve_object(tree, target).map_err(|e| ShowError::Invalid(e.to_string()))?
        }
    };
    layout::locate(tree, &id)?.ok_or_else(|| ShowError::Invalid(format!("no object {id}")))
}

/// The absolute working-tree path of the object's current folder (record file for file objects).
pub fn path(tree: &dyn TreeRead, root: &Path, id: &str) -> Result<PathBuf, ShowError> {
    Ok(object_path(root, &locate_target(tree, id)?))
}

/// `show <id|path>`: the record's TOML (a template as its summary), or the committed file or directory at
/// an instance-relative path.
pub fn show(tree: &dyn TreeRead, root: &Path, target: &str) -> Result<String, ShowError> {
    if AnyId::parse(target).is_err()
        && let Some(text) = show_path(tree, root, target)?
    {
        return Ok(text);
    }
    let loc = locate_target(tree, target)?;
    let bytes = tree.read_file(&loc.record_path)?.ok_or_else(|| {
        ShowError::Invalid(format!("record {} is missing", loc.record_path.as_str()))
    })?;
    let text = String::from_utf8(bytes).map_err(|e| {
        ShowError::Invalid(format!("{} is not UTF-8: {e}", loc.record_path.as_str()))
    })?;
    if loc.id.kind() == IdKind::Template {
        let rec: TemplateRecord = parse_toml(&loc.record_path, text.as_bytes())?;
        return Ok(render_template(&rec));
    }
    if loc.id.kind() == IdKind::Seat {
        let seat = SeatId::parse(loc.id.as_str()).map_err(|e| ShowError::Invalid(e.to_string()))?;
        let chain = crate::threads::named_manager_chain(tree, &seat)?;
        let sep = if text.ends_with('\n') { "" } else { "\n" };
        return Ok(format!(
            "{text}{sep}{}",
            crate::threads::manager_line(&chain)
        ));
    }
    Ok(text)
}

/// A committed file or directory at `target` (instance-relative, or absolute under `root`).
fn show_path(tree: &dyn TreeRead, root: &Path, target: &str) -> Result<Option<String>, ShowError> {
    let rel = match Path::new(target).strip_prefix(root) {
        Ok(r) => r.to_string_lossy().into_owned(),
        Err(_) => target.to_owned(),
    };
    let Ok(p) = RepoPath::new(&rel) else {
        return Ok(None);
    };
    if let Some(bytes) = tree.read_file(&p)? {
        return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
    }
    let entries = tree.list_dir(&p)?;
    if entries.is_empty() {
        return Ok(None);
    }
    let mut out = String::new();
    for e in entries {
        out.push_str(&e.name);
        if e.kind == EntryKind::Dir {
            out.push('/');
        }
        out.push('\n');
    }
    Ok(Some(out))
}
