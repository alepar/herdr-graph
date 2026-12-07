//! The verbatim, ordered instruction stack of one seat at one commit (spec §4.1); reads only the committed
//! tree; never truncates (the hook does, through `fit_hook`).
use crate::model::application::ApplicationRecord;
use crate::model::seat::SeatRecord;
use crate::model::template::{TemplateMember, TemplateRecord};
use crate::model::{CommitId, SeatId};
use crate::ports::store::{DirEntry, EntryKind, ObjectLocation, RepoPath, StoreError, unresolved};
use crate::store::instruction_source::{
    self as source, InstructionError, InstructionScope, ListedFile, check_content,
};
use crate::store::layout;
use crate::store::record::read_toml;
use crate::store::slug::slugify;
use crate::store::tree::TreeRead;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Conservative hook-output cap in bytes (spec §4.4). No documented Claude Code hook output limit was found
/// (`claude --help`, installed binary), so the 9000 default stands.
pub const HOOK_RENDER_CAP: usize = 9000;

const AGENTS_MD: &str = "AGENTS.md";

/// One render part: the instruction manifest entry (spec §1.2).
///
/// Owns: `bytes` and `digest` of the rendered body, set in one place, `Collector::add`. Must not: compute
/// staleness, read `.graph-local`, or change the rendered text. Where new behavior goes: a new per-part
/// fact is computed in `Collector::add`; readers (`instructions stack`, the loaded comparison) consume it.
#[derive(Debug, Clone, Serialize)]
pub struct Part {
    pub label: String,
    pub path: String,
    pub body: String,
    /// Length of `body` in bytes.
    pub bytes: usize,
    /// `sha256:<lowercase hex>` of `body`.
    pub digest: String,
}

/// The digest of a rendered part body: `sha256:` and lowercase hex of the SHA-256 of `body`'s bytes.
pub fn part_digest(body: &str) -> String {
    let hash = Sha256::digest(body.as_bytes());
    let mut out = String::from("sha256:");
    for b in hash {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct RenderedInstructions {
    pub rev: String,
    pub seat: SeatId,
    pub seat_name: String,
    pub parts: Vec<Part>,
    pub text: String,
}

/// One template taking part in a seat's instruction stack: a shared reusable seat template (`shared`), an
/// applied template root (`member: None`) or a team template with the member bound to the seat.
#[derive(Debug, Clone)]
pub struct Participation {
    pub template: ObjectLocation,
    pub record: TemplateRecord,
    pub member: Option<TemplateMember>,
    pub shared: bool,
}

struct Walk {
    out: Vec<Participation>,
    seen: BTreeSet<(String, Option<String>)>,
}

impl Walk {
    fn push(
        &mut self,
        template: &ObjectLocation,
        record: &TemplateRecord,
        member: Option<&TemplateMember>,
        shared: bool,
    ) {
        let key = (record.id.to_string(), member.map(|m| m.id.to_string()));
        if self.seen.insert(key) {
            self.out.push(Participation {
                template: template.clone(),
                record: record.clone(),
                member: member.cloned(),
                shared,
            });
        }
    }

    /// The member's shared seat template (if any), then the member itself.
    fn push_member(
        &mut self,
        tree: &dyn TreeRead,
        template: &ObjectLocation,
        record: &TemplateRecord,
        member: Option<&TemplateMember>,
    ) -> Result<(), StoreError> {
        if let Some(shared) = crate::model::effective::referenced_seat_template(tree, member)? {
            let shared_loc = layout::locate(tree, &shared.id.to_any())?.ok_or_else(|| {
                unresolved(
                    member.map_or_else(|| record.id.to_string(), |m| m.id.to_string()),
                    "seat_template",
                    &shared.id,
                )
            })?;
            self.push(&shared_loc, &shared, None, true);
        }
        self.push(template, record, member, false);
        Ok(())
    }
}

/// The ordered, de-duplicated templates (and members) that take part in `seat`'s instructions: its own
/// template reference first, then each application's template and the members mapped to the seat.
pub fn template_participation(
    tree: &dyn TreeRead,
    seat: &SeatRecord,
) -> Result<Vec<Participation>, StoreError> {
    let mut walk = Walk {
        out: Vec::new(),
        seen: BTreeSet::new(),
    };
    if let Some(r) = &seat.template_ref {
        let no_template = || unresolved(&seat.id, "template_ref", &r.template);
        let loc = layout::locate(tree, &r.template.to_any())?.ok_or_else(no_template)?;
        let record: TemplateRecord = read_toml(tree, &loc.record_path)?.ok_or_else(no_template)?;
        let member = record.members.iter().find(|m| m.id == r.member).cloned();
        walk.push_member(tree, &loc, &record, member.as_ref())?;
    }
    for app_id in &seat.applications {
        let no_app = || unresolved(&seat.id, "applications", app_id);
        let app_loc = layout::locate(tree, &app_id.to_any())?.ok_or_else(no_app)?;
        let app: ApplicationRecord = read_toml(tree, &app_loc.record_path)?.ok_or_else(no_app)?;
        let no_template = || unresolved(&app.id, "template", &app.template);
        let loc = layout::locate(tree, &app.template.to_any())?.ok_or_else(no_template)?;
        let record: TemplateRecord = read_toml(tree, &loc.record_path)?.ok_or_else(no_template)?;
        walk.push(&loc, &record, None, false);
        for member in record
            .members
            .iter()
            .filter(|m| app.member_map.get(&m.id) == Some(&seat.id))
        {
            walk.push_member(tree, &loc, &record, Some(member))?;
        }
    }
    Ok(walk.out)
}

/// Repo path of a member's specialization file.
pub fn member_agents_path(p: &Participation, member: &TemplateMember) -> RepoPath {
    layout::member_agents_md(&p.template.folder, &slugify(&member.name))
}

fn instruction_err(e: InstructionError) -> StoreError {
    match e {
        InstructionError::Store(s) => s,
        other => StoreError::Corrupt {
            path: "instructions".into(),
            reason: other.to_string(),
        },
    }
}

fn placeholder(path: &str) -> String {
    format!("({path}: skipped, not an admissible instruction file — see herdr-graph doctor)\n")
}

fn newline_terminated(mut body: String) -> String {
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body
}

/// One part (or part of a part) the renderer replaced with the placeholder, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// The path the placeholder names.
    pub path: String,
    pub reason: String,
}

/// A seat's record, its ordered render parts and every placeholder substitution made while building them.
#[derive(Debug, Clone)]
pub struct SeatParts {
    pub rec: SeatRecord,
    pub parts: Vec<Part>,
    pub findings: Vec<Finding>,
}

/// The §2.2a verdict on one listed scope file: name clause, then content clause. `None` when the file is
/// admissible or absent.
pub fn listed_finding(tree: &dyn TreeRead, f: &ListedFile) -> Result<Option<Finding>, StoreError> {
    let path = f.path.as_str().to_owned();
    if let Err(e) = &f.name {
        return Ok(Some(Finding {
            path,
            reason: e.to_string(),
        }));
    }
    Ok(tree
        .read_file(&f.path)?
        .and_then(|bytes| check_content(&bytes).err())
        .map(|e| Finding {
            path,
            reason: e.to_string(),
        }))
}

struct Collector {
    parts: Vec<Part>,
    findings: Vec<Finding>,
    build_parts: bool,
}

impl Collector {
    fn skip(&mut self, path: &str, reason: String) -> String {
        self.findings.push(Finding {
            path: path.to_owned(),
            reason,
        });
        if self.build_parts {
            placeholder(path)
        } else {
            String::new()
        }
    }

    /// Admissible UTF-8 text or the placeholder; `None` when the file is absent.
    fn read_text(
        &mut self,
        tree: &dyn TreeRead,
        path: &RepoPath,
    ) -> Result<Option<String>, StoreError> {
        Ok(tree
            .read_file(path)?
            .map(|bytes| match check_content(&bytes) {
                Ok(text) => {
                    if self.build_parts {
                        text.to_owned()
                    } else {
                        String::new()
                    }
                }
                Err(e) => self.skip(path.as_str(), e.to_string()),
            }))
    }

    fn add(&mut self, label: String, path: &str, body: String) {
        if !self.build_parts || body.trim().is_empty() {
            return;
        }
        let body = newline_terminated(body);
        self.parts.push(Part {
            label,
            path: path.to_owned(),
            bytes: body.len(),
            digest: part_digest(&body),
            body,
        });
    }

    fn listed(
        &mut self,
        tree: &dyn TreeRead,
        scope_word: &str,
        f: &ListedFile,
    ) -> Result<(), StoreError> {
        let path = f.path.as_str();
        let body = match listed_finding(tree, f)? {
            Some(finding) => Some(self.skip(path, finding.reason)),
            None if self.build_parts => tree
                .read_file(&f.path)?
                .map(|b| String::from_utf8_lossy(&b).into_owned()),
            None => None,
        };
        if let Some(body) = body {
            self.add(format!("{scope_word} {}", f.rel), path, body);
        }
        Ok(())
    }

    fn collect_seat_specific(
        &mut self,
        tree: &dyn TreeRead,
        seat_loc: &ObjectLocation,
        rec: &SeatRecord,
    ) -> Result<(), StoreError> {
        let mut roots = BTreeSet::new();
        let mut members = BTreeSet::new();
        for p in template_participation(tree, rec)? {
            let tpl = &p.record.name;
            if roots.insert(p.record.id.to_string()) {
                let path = p.template.folder.join(AGENTS_MD)?;
                if let Some(body) = self.read_text(tree, &path)? {
                    let kind = if p.shared {
                        "seat template"
                    } else {
                        "template"
                    };
                    self.add(format!("{kind} {tpl}"), path.as_str(), body);
                }
            }
            let Some(member) = &p.member else { continue };
            if !members.insert(member.id.to_string()) {
                continue;
            }
            let md = member_agents_path(&p, member);
            let mut body = self.read_text(tree, &md)?;
            let path = if body.is_some() {
                md
            } else {
                p.template.record_path.clone()
            };
            if let Some(resp) = &member.responsibility {
                let line = match check_content(resp.as_bytes()) {
                    Ok(_) => format!("responsibility: {resp}\n"),
                    Err(e) => self.skip(
                        path.as_str(),
                        format!("responsibility of member {}: {e}", member.name),
                    ),
                };
                if self.build_parts {
                    let mut text = newline_terminated(body.take().unwrap_or_default());
                    if text.trim().is_empty() {
                        text.clear();
                    }
                    body = Some(text + &line);
                }
            }
            if let Some(body) = body {
                self.add(
                    format!("template {tpl} member {}", member.name),
                    path.as_str(),
                    body,
                );
            }
        }

        if !rec.overrides.instructions_sections.is_empty() {
            let composed: String = rec
                .overrides
                .instructions_sections
                .iter()
                .map(|s| newline_terminated(format!("### {}\n{}", s.name, s.body)))
                .collect();
            let body = match check_content(composed.as_bytes()) {
                Ok(_) => composed,
                Err(e) => self.skip(
                    seat_loc.record_path.as_str(),
                    format!("instructions_sections: {e}"),
                ),
            };
            self.add("seat sections".into(), seat_loc.record_path.as_str(), body);
        }

        let own = source::list_files(tree, &InstructionScope::Seat(rec.id.clone()))
            .map_err(instruction_err)?;
        for f in own.iter().filter(|f| f.rel != AGENTS_MD) {
            self.listed(tree, "seat", f)?;
        }
        for f in own.iter().filter(|f| f.rel == AGENTS_MD) {
            self.listed(tree, "seat", f)?;
        }
        Ok(())
    }
}

fn block(p: &Part) -> String {
    format!("## {} — {}\n{}", p.label, p.path, p.body)
}

pub fn short_rev(at: &str) -> &str {
    at.get(..12).unwrap_or(at)
}

pub fn revision_line(name: &str, seat: &SeatId, short_rev: &str) -> String {
    format!(
        "Instructions for seat {name} ({seat}) at graph revision {short_rev}. This replaces any earlier herdr-graph instruction render in this conversation. Sections are ordered general to specific; on conflict the later section wins."
    )
}

/// Seat-specific and template instruction findings for `rec`, excluding global and teamspace files.
pub(crate) fn seat_specific_findings(
    tree: &dyn TreeRead,
    seat_loc: &ObjectLocation,
    rec: &SeatRecord,
) -> Result<Vec<Finding>, StoreError> {
    let mut c = Collector {
        parts: Vec::new(),
        findings: Vec::new(),
        build_parts: false,
    };
    c.collect_seat_specific(tree, seat_loc, rec)?;
    Ok(c.findings)
}

/// The seat's ordered render parts (spec §4.1) and the substitutions made, from the committed `tree` only.
/// The one part list shared by the renderer and doctor.
pub fn seat_parts(tree: &dyn TreeRead, seat: &SeatId) -> Result<SeatParts, StoreError> {
    let no_seat = || unresolved(seat, "record", seat);
    let seat_loc = layout::locate(tree, &seat.to_any())?.ok_or_else(no_seat)?;
    let rec: SeatRecord = read_toml(tree, &seat_loc.record_path)?.ok_or_else(no_seat)?;
    let mut c = Collector {
        parts: Vec::new(),
        findings: Vec::new(),
        build_parts: true,
    };

    for f in source::list_files(tree, &InstructionScope::Global).map_err(instruction_err)? {
        c.listed(tree, "global", &f)?;
    }
    let team = InstructionScope::Teamspace(rec.teamspace.clone());
    for f in source::list_files(tree, &team).map_err(instruction_err)? {
        c.listed(tree, "teamspace", &f)?;
    }
    c.collect_seat_specific(tree, &seat_loc, &rec)?;

    Ok(SeatParts {
        rec,
        parts: c.parts,
        findings: c.findings,
    })
}

/// The seat's full instruction stack at `at`, read from the committed `tree` only.
pub fn render_instructions(
    tree: &dyn TreeRead,
    at: &CommitId,
    seat: &SeatId,
) -> Result<RenderedInstructions, StoreError> {
    let SeatParts { rec, parts, .. } = seat_parts(tree, seat)?;
    let rev = at.0.clone();
    let mut text = revision_line(&rec.name, seat, short_rev(&rev));
    text.push('\n');
    for p in &parts {
        text.push('\n');
        text.push_str(&block(p));
    }
    Ok(RenderedInstructions {
        rev,
        seat: seat.clone(),
        seat_name: rec.name,
        parts,
        text,
    })
}

/// The hook's first line (spec §4.4).
pub fn hook_header(r: &RenderedInstructions) -> String {
    format!(
        "herdr-graph: this pane is graph seat {}. Your instructions follow (graph revision {}); follow them. Also run /seat now for pending invitations, proposals, operations and Beads work.",
        r.seat_name,
        short_rev(&r.rev)
    )
}

/// Untruncated hook output size in bytes: header, newline, render.
pub fn hook_size(r: &RenderedInstructions) -> usize {
    hook_header(r).len() + 1 + r.text.len()
}

#[derive(Debug, Clone)]
pub struct HookFit {
    pub text: String,
    pub full_size: usize,
    /// Labels of the parts left out (general ones first), in render order.
    pub omitted: Vec<String>,
    /// Label of the single most specific part when it alone had to be cut: set only when its whole header and
    /// at least one body byte were delivered; otherwise the part is in `omitted`.
    pub cut: Option<String>,
    /// Bytes of the cut part's `body` the hook delivered (its block header excluded); None when no part was cut.
    pub cut_body_bytes: Option<usize>,
}

fn marker(labels: &[String]) -> String {
    format!(
        "[truncated: omitted {}; run herdr-graph seat --instructions for the full text]",
        labels.join(", ")
    )
}

/// Hook output within `cap` bytes (spec §4.4): the most specific parts that fit, in render order.
pub fn fit_hook(r: &RenderedInstructions, cap: usize) -> HookFit {
    let full_size = hook_size(r);
    let head = format!(
        "{}\n{}\n",
        hook_header(r),
        revision_line(&r.seat_name, &r.seat, short_rev(&r.rev))
    );
    let blocks: Vec<String> = r.parts.iter().map(|p| format!("\n{}", block(p))).collect();
    let labels: Vec<String> = r.parts.iter().map(|p| p.label.clone()).collect();
    if full_size <= cap || r.parts.is_empty() {
        return HookFit {
            text: format!("{}\n{}", hook_header(r), r.text),
            full_size,
            omitted: vec![],
            cut: None,
            cut_body_bytes: None,
        };
    }
    let tail_len = |omitted: &[String]| 2 + marker(omitted).len();
    let mut start = blocks.len();
    let mut used = head.len();
    while start > 0 {
        let i = start - 1;
        let need = used + blocks[i].len() + if i > 0 { tail_len(&labels[..i]) } else { 0 };
        if need > cap {
            break;
        }
        used += blocks[i].len();
        start = i;
    }
    if start < blocks.len() {
        let omitted = labels[..start].to_vec();
        let mut text = head + &blocks[start..].concat();
        text.push('\n');
        text.push_str(&marker(&omitted));
        text.push('\n');
        return HookFit {
            text,
            full_size,
            omitted,
            cut: None,
            cut_body_bytes: None,
        };
    }
    let last = blocks.len() - 1;
    let mut named = labels[..last].to_vec();
    named.push(format!("{} (cut)", labels[last]));
    let budget = cap.saturating_sub(head.len() + tail_len(&named));
    let mut end = budget.min(blocks[last].len());
    while !blocks[last].is_char_boundary(end) {
        end -= 1;
    }
    let kept = &blocks[last][..end];
    let kept = kept.rfind('\n').map_or("", |i| &kept[..=i]);
    let header_len = format!("\n## {} — {}\n", r.parts[last].label, r.parts[last].path).len();
    if kept.len() <= header_len {
        // No body byte reached the session: the part is omitted like the others, and no partial header is printed.
        let mut text = head;
        text.push('\n');
        text.push_str(&marker(&labels));
        text.push('\n');
        return HookFit {
            text,
            full_size,
            omitted: labels,
            cut: None,
            cut_body_bytes: None,
        };
    }
    let cut_body_bytes = Some(kept.len() - header_len);
    let mut text = head + kept;
    text.push('\n');
    text.push_str(&marker(&named));
    text.push('\n');
    HookFit {
        text,
        full_size,
        omitted: labels[..last].to_vec(),
        cut: Some(labels[last].clone()),
        cut_body_bytes,
    }
}

/// The §4.4 plan warning for one seat when its hook output on `tree` (already patched) exceeds the cap. A seat
/// whose stack does not resolve (an integrity error) is reported as a warning instead: sizing is advisory, and
/// failing here would block unrelated plans, including the one that repairs the reference.
pub fn cap_warning(
    tree: &dyn TreeRead,
    at: &CommitId,
    seat: &SeatId,
) -> Result<Option<String>, StoreError> {
    let r = match render_instructions(tree, at, seat) {
        Ok(r) => r,
        Err(e @ StoreError::Integrity { .. }) => return Ok(Some(unsized_warning(seat, &e))),
        Err(e) => return Err(e),
    };
    let fit = fit_hook(&r, HOOK_RENDER_CAP);
    if fit.full_size <= HOOK_RENDER_CAP {
        return Ok(None);
    }
    let head = format!(
        "hook output for {} would exceed the cap ({} > {HOOK_RENDER_CAP} bytes)",
        r.seat_name, fit.full_size
    );
    let omitted = (!fit.omitted.is_empty()).then(|| {
        format!(
            "at session start these parts will be omitted: {}",
            fit.omitted.join(", ")
        )
    });
    let cut = fit.cut.map(|l| format!("at session start {l} will be cut"));
    let tail = [omitted, cut]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("; ");
    Ok(Some(format!("{head}; {tail}")))
}

/// A committed tree with pending file edits laid over it (reads only; used to size hooks before a plan applies).
pub struct PatchedTree<'a> {
    base: &'a dyn TreeRead,
    patches: BTreeMap<RepoPath, Option<Vec<u8>>>,
}

impl<'a> PatchedTree<'a> {
    pub fn new(base: &'a dyn TreeRead) -> Self {
        Self {
            base,
            patches: BTreeMap::new(),
        }
    }
    pub fn put(&mut self, p: RepoPath, b: Vec<u8>) {
        self.patches.insert(p, Some(b));
    }
    pub fn delete(&mut self, p: RepoPath) {
        self.patches.insert(p, None);
    }
}

impl TreeRead for PatchedTree<'_> {
    fn read_file(&self, p: &RepoPath) -> Result<Option<Vec<u8>>, StoreError> {
        match self.patches.get(p) {
            Some(patch) => Ok(patch.clone()),
            None => self.base.read_file(p),
        }
    }

    fn list_dir(&self, p: &RepoPath) -> Result<Vec<DirEntry>, StoreError> {
        let mut entries: BTreeMap<String, EntryKind> = self
            .base
            .list_dir(p)?
            .into_iter()
            .map(|e| (e.name, e.kind))
            .collect();
        let prefix = if p.as_str().is_empty() {
            String::new()
        } else {
            format!("{}/", p.as_str())
        };
        for (path, patch) in &self.patches {
            let Some(rest) = path.as_str().strip_prefix(&prefix) else {
                continue;
            };
            match (rest.split_once('/'), patch) {
                (None, Some(_)) => {
                    entries.insert(rest.to_owned(), EntryKind::File);
                }
                (None, None) => {
                    entries.remove(rest);
                }
                (Some((dir, _)), Some(_)) => {
                    entries.entry(dir.to_owned()).or_insert(EntryKind::Dir);
                }
                (Some(_), None) => {}
            }
        }
        Ok(entries
            .into_iter()
            .map(|(name, kind)| DirEntry { name, kind })
            .collect())
    }
}

/// The plan warning for a seat whose hook output cannot be sized because a reference does not resolve.
pub fn unsized_warning(seat: &SeatId, e: &StoreError) -> String {
    format!("hook output for seat {seat} cannot be sized: graph integrity error: {e}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_digest_and_bytes() {
        // sha256("abc") is a published test vector.
        assert_eq!(
            part_digest("abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut c = Collector {
            parts: Vec::new(),
            findings: Vec::new(),
            build_parts: true,
        };
        c.add("l".into(), "p.md", "héllo".into());
        c.add("blank".into(), "q.md", "  \n".into());
        assert_eq!(c.parts.len(), 1);
        let p = &c.parts[0];
        assert_eq!(p.body, "héllo\n");
        assert_eq!(p.bytes, 7);
        assert_eq!(p.digest, part_digest("héllo\n"));
    }

    fn rendered(parts: &[(&str, &str)]) -> RenderedInstructions {
        let seat = SeatId::new();
        let mut c = Collector {
            parts: Vec::new(),
            findings: Vec::new(),
            build_parts: true,
        };
        for (label, body) in parts {
            c.add((*label).into(), &format!("{label}.md"), (*body).into());
        }
        let mut text = revision_line("s", &seat, "abc");
        text.push('\n');
        for p in &c.parts {
            text.push('\n');
            text.push_str(&block(p));
        }
        RenderedInstructions {
            rev: "abc".into(),
            seat,
            seat_name: "s".into(),
            parts: c.parts,
            text,
        }
    }

    #[test]
    fn cut_body_bytes_is_prefix() {
        let big: String = (0..500).map(|i| format!("line {i:04}\n")).collect();
        let r = rendered(&[("a", "small\n"), ("c", &big)]);
        let fit = fit_hook(&r, 1000);
        let n = fit.cut_body_bytes.expect("c is cut");
        assert!(n > 0 && n < big.len());
        let delivered = format!("## c — c.md\n{}", &r.parts[1].body[..n]);
        assert!(fit.text.contains(&delivered), "{}", fit.text);
        // the next line does not appear: the prefix is exactly what was delivered
        assert!(!fit.text.contains(&r.parts[1].body[..n + 1]));
        assert_eq!(fit_hook(&r, 1_000_000).cut_body_bytes, None);
    }

    /// Head, the cut block's header and the marker tail for the `("a", small), ("c", big)` fixture.
    fn boundary_parts(r: &RenderedInstructions) -> (usize, usize, usize) {
        let head = format!(
            "{}\n{}\n",
            hook_header(r),
            revision_line(&r.seat_name, &r.seat, short_rev(&r.rev))
        );
        let block_header = "\n## c — c.md\n";
        let tail = 2 + marker(&["a".to_owned(), "c (cut)".to_owned()]).len();
        (head.len(), block_header.len(), tail)
    }

    #[test]
    fn partial_header_budget_omits_the_last_part() {
        let big: String = (0..500).map(|i| format!("line {i:04}\n")).collect();
        let r = rendered(&[("a", "small\n"), ("c", &big)]);
        let (head, block_header, tail) = boundary_parts(&r);
        // Room for part of the cut part's block header, not all of it.
        let cap = head + tail + 5;
        assert!(5 < block_header);
        let fit = fit_hook(&r, cap);
        assert_eq!(fit.cut, None);
        assert_eq!(fit.cut_body_bytes, None);
        assert_eq!(fit.omitted, ["a", "c"]);
        assert!(fit.text.len() <= cap, "{} > {cap}", fit.text.len());
        assert!(
            fit.text.contains("[truncated: omitted a, c;"),
            "{}",
            fit.text
        );
        assert!(!fit.text.contains("## c"), "{}", fit.text);
        assert!(!fit.text.contains("(cut)"), "{}", fit.text);
    }

    #[test]
    fn header_only_budget_omits_the_last_part() {
        let big: String = (0..500).map(|i| format!("line {i:04}\n")).collect();
        let r = rendered(&[("a", "small\n"), ("c", &big)]);
        let (head, block_header, tail) = boundary_parts(&r);
        // Room for the cut part's whole block header and the marker, and for none of its body.
        let cap = head + block_header + tail;
        let fit = fit_hook(&r, cap);
        assert_eq!(fit.cut, None);
        assert_eq!(fit.cut_body_bytes, None);
        assert_eq!(fit.omitted, ["a", "c"]);
        assert!(fit.text.len() <= cap, "{} > {cap}", fit.text.len());
        assert!(
            fit.text.contains("[truncated: omitted a, c;"),
            "{}",
            fit.text
        );
        assert!(!fit.text.contains("## c"), "{}", fit.text);
        assert!(!fit.text.contains("line 0000"), "{}", fit.text);
    }

    #[test]
    fn one_body_line_past_the_header_is_a_cut() {
        let big: String = (0..500).map(|i| format!("line {i:04}\n")).collect();
        let r = rendered(&[("a", "small\n"), ("c", &big)]);
        let (head, block_header, tail) = boundary_parts(&r);
        let cap = head + block_header + "line 0000\n".len() + tail;
        let fit = fit_hook(&r, cap);
        assert_eq!(fit.cut.as_deref(), Some("c"));
        assert_eq!(fit.cut_body_bytes, Some(10));
        assert_eq!(fit.omitted, ["a"]);
        assert!(fit.text.len() <= cap, "{} > {cap}", fit.text.len());
        assert!(
            fit.text.contains("## c — c.md\nline 0000\n"),
            "{}",
            fit.text
        );
    }
}
