//! The TOML document format of a template (`template create/edit --from <file>`; also the shipped
//! `templates/*/template.toml` content): a `TemplateRecord` without the writer-owned bookkeeping.
use crate::model::common::SystemDuty;
use crate::model::template::{
    MemberDefaults, MemberSelector, Relationship, Startup, TemplateKind, TemplateMember,
    TemplateRecord,
};
use crate::model::{MemberId, SCHEMA_VERSION, TemplateId};
use crate::plan::types::Reserved;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TemplateDocument {
    pub name: String,
    #[serde(default)]
    pub kind: TemplateKind,
    /// Reusable instructions, stored as this template folder's AGENTS.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_md: Option<String>,
    #[serde(default)]
    pub defaults: MemberDefaults,
    #[serde(default)]
    pub members: Vec<DocumentMember>,
    #[serde(default)]
    pub relationships: Vec<Relationship>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocumentMember {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<MemberId>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_template: Option<TemplateId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responsibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(alias = "role")]
    pub system_duty: Option<SystemDuty>,
    pub startup: Startup,
    #[serde(default)]
    pub defaults: MemberDefaults,
    /// Written to `templates/<slug>/members/<member-slug>/AGENTS.md`; `None` retains the stable
    /// member's current bytes, including across a rename. An empty string clears the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_md: Option<String>,
}

/// One changed field of a template: `before`/`after` are `None` when the field was added/removed.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldChange {
    pub path: String,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

impl TemplateDocument {
    /// `(field path, text)` for every instruction text the document sets: the root `agents_md`, and each
    /// member's `agents_md` and `responsibility` that is `Some`.
    pub fn instruction_texts(&self) -> Vec<(String, &str)> {
        let mut out = Vec::new();
        if let Some(t) = &self.agents_md {
            out.push(("agents_md".to_owned(), t.as_str()));
        }
        for m in &self.members {
            if let Some(t) = &m.agents_md {
                out.push((format!("members.{}.agents_md", m.name), t.as_str()));
            }
            if let Some(t) = &m.responsibility {
                out.push((format!("members.{}.responsibility", m.name), t.as_str()));
            }
        }
        out
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let doc: Self = toml::from_str(text).map_err(|e| format!("template document: {e}"))?;
        doc.validate()?;
        Ok(doc)
    }

    /// Member names are unique and non-empty; explicit member ids are unique.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("template name is empty".into());
        }
        if self.kind == TemplateKind::Seat
            && (!self.members.is_empty() || !self.relationships.is_empty())
        {
            return Err("a seat template cannot contain members or relationships".into());
        }
        let mut names = std::collections::BTreeSet::new();
        let mut instruction_paths = BTreeMap::new();
        let mut ids = std::collections::BTreeSet::new();
        for m in &self.members {
            if m.name.trim().is_empty() {
                return Err("a template member has an empty name".into());
            }
            if !names.insert(m.name.as_str()) {
                return Err(format!("duplicate member name {:?}", m.name));
            }
            let slug = crate::store::slug::slugify(&m.name);
            if let Some(other) = instruction_paths.insert(slug.clone(), &m.name) {
                return Err(format!(
                    "members {other:?} and {:?} share instruction path members/{slug}/AGENTS.md; rename one member to use a distinct path",
                    m.name
                ));
            }
            if let Some(id) = &m.id
                && !ids.insert(id.clone())
            {
                return Err(format!("duplicate member id {id}"));
            }
        }
        Ok(())
    }

    /// A record for this document. Members without an id take `member_ids[name]` when given (edit keeps
    /// the id of a same-named existing member), else an id minted/resolved via `mint` for `member:<name>`.
    pub fn try_to_record<E>(
        &self,
        id: TemplateId,
        rev: u64,
        member_ids: &BTreeMap<String, MemberId>,
        mut mint: impl FnMut(&str) -> Result<MemberId, E>,
    ) -> Result<TemplateRecord, E> {
        let mut members = Vec::with_capacity(self.members.len());
        for m in &self.members {
            let member_id = match m.id.clone().or_else(|| member_ids.get(&m.name).cloned()) {
                Some(id) => id,
                None => mint(&format!("member:{}", m.name))?,
            };
            members.push(TemplateMember {
                id: member_id,
                name: m.name.clone(),
                seat_template: m.seat_template.clone(),
                responsibility: m.responsibility.clone(),
                system_duty: m.system_duty,
                startup: m.startup,
                defaults: m.defaults.clone(),
            });
        }
        Ok(TemplateRecord {
            schema: SCHEMA_VERSION,
            id,
            rev,
            name: self.name.clone(),
            kind: self.kind,
            name_history: vec![],
            defaults: self.defaults.clone(),
            members,
            relationships: self.relationships.clone(),
            copied_from: None,
        })
    }

    /// A record for this document. Members without an id take `member_ids[name]` when given (edit keeps
    /// the id of a same-named existing member), else a reserved id in slot `member:<name>`.
    pub fn to_record(
        &self,
        id: TemplateId,
        rev: u64,
        member_ids: &BTreeMap<String, MemberId>,
        reserved: &mut Reserved,
    ) -> TemplateRecord {
        self.try_to_record(id, rev, member_ids, |slot| {
            Ok::<_, std::convert::Infallible>(reserved.get_or_mint(slot))
        })
        .expect("infallible")
    }

    pub fn from_record(rec: &TemplateRecord) -> Self {
        Self {
            name: rec.name.clone(),
            kind: rec.kind,
            agents_md: None,
            defaults: rec.defaults.clone(),
            members: rec
                .members
                .iter()
                .map(|m| DocumentMember {
                    id: Some(m.id.clone()),
                    name: m.name.clone(),
                    seat_template: m.seat_template.clone(),
                    responsibility: m.responsibility.clone(),
                    system_duty: m.system_duty,
                    startup: m.startup,
                    defaults: m.defaults.clone(),
                    agents_md: None,
                })
                .collect(),
            relationships: rec.relationships.clone(),
        }
    }

    pub fn to_table(&self) -> toml::Table {
        toml::Table::try_from(self).expect("a template document serializes to a TOML table")
    }

    /// Field-level differences, in a stable order. Paths: `name`, `defaults.<key>`, `members.<id>` (added or
    /// removed), `members.<id>.<field>`, `members.<id>.defaults.<key>`, `relationships`. Members are keyed by
    /// id (name when a side has no id); `agents_md` is compared only when the new side sets it.
    pub fn diff(old: &Self, new: &Self) -> Vec<FieldChange> {
        if old == new {
            return Vec::new();
        }
        let mut out = Vec::new();
        if old.name != new.name {
            field(
                &mut out,
                "name",
                Some(json!(old.name)),
                Some(json!(new.name)),
            );
        }
        if old.kind != new.kind {
            field(
                &mut out,
                "kind",
                Some(json!(old.kind)),
                Some(json!(new.kind)),
            );
        }
        if new.agents_md.is_some() && old.agents_md != new.agents_md {
            field(
                &mut out,
                "agents_md",
                json_opt(&old.agents_md),
                json_opt(&new.agents_md),
            );
        }
        defaults_diff(&mut out, "defaults", &old.defaults, &new.defaults);
        let key = |m: &DocumentMember| {
            m.id.as_ref()
                .map_or_else(|| m.name.clone(), |i| i.to_string())
        };
        let olds: BTreeMap<String, &DocumentMember> =
            old.members.iter().map(|m| (key(m), m)).collect();
        let news: BTreeMap<String, &DocumentMember> =
            new.members.iter().map(|m| (key(m), m)).collect();
        for (k, o) in &olds {
            match news.get(k) {
                None => field(&mut out, &format!("members.{k}"), Some(json!(o.name)), None),
                Some(n) => {
                    if o == n {
                        continue;
                    }
                    let p = format!("members.{k}");
                    if o.name != n.name {
                        field(
                            &mut out,
                            &format!("{p}.name"),
                            Some(json!(o.name)),
                            Some(json!(n.name)),
                        );
                    }
                    if o.seat_template != n.seat_template {
                        field(
                            &mut out,
                            &format!("{p}.seat_template"),
                            json_opt(&o.seat_template),
                            json_opt(&n.seat_template),
                        );
                    }
                    if o.responsibility != n.responsibility {
                        field(
                            &mut out,
                            &format!("{p}.responsibility"),
                            json_opt(&o.responsibility),
                            json_opt(&n.responsibility),
                        );
                    }
                    if o.system_duty != n.system_duty {
                        field(
                            &mut out,
                            &format!("{p}.system_duty"),
                            json_opt(&o.system_duty),
                            json_opt(&n.system_duty),
                        );
                    }
                    if o.startup != n.startup {
                        field(
                            &mut out,
                            &format!("{p}.startup"),
                            json_opt(&Some(o.startup)),
                            json_opt(&Some(n.startup)),
                        );
                    }
                    defaults_diff(&mut out, &format!("{p}.defaults"), &o.defaults, &n.defaults);
                    if n.agents_md.is_some() && o.agents_md != n.agents_md {
                        field(
                            &mut out,
                            &format!("{p}.agents_md"),
                            json_opt(&o.agents_md),
                            json_opt(&n.agents_md),
                        );
                    }
                }
            }
        }
        for (k, n) in &news {
            if !olds.contains_key(k) {
                field(&mut out, &format!("members.{k}"), None, Some(json!(n.name)));
            }
        }
        if old.relationships != new.relationships {
            field(
                &mut out,
                "relationships",
                serde_json::to_value(&old.relationships).ok(),
                serde_json::to_value(&new.relationships).ok(),
            );
        }
        out
    }
}

/// Reads and validates a template document (`--from <file.toml>`). The daemon calls this: it runs on the same
/// machine as the user, and the stored plan carries the parsed document so it stays self-contained.
pub fn read_document(path: &Path) -> anyhow::Result<TemplateDocument> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
    TemplateDocument::parse(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

/// Human-readable template summary (used by `show`).
pub fn render_template(rec: &TemplateRecord) -> String {
    let mut out = format!("template {} ({}) rev {}\n", rec.name, rec.id, rec.rev);
    out.push_str(&format!("  kind: {:?}\n", rec.kind).to_lowercase());
    if let Some(c) = &rec.copied_from {
        out.push_str(&format!(
            "  copied from {} at {}\n",
            c.template,
            c.at.to_rfc3339()
        ));
    }
    let d = &rec.defaults;
    if d.harness.is_some() || d.model.is_some() || d.args.is_some() || d.summaries.is_some() {
        out.push_str(&format!(
            "  defaults: harness={} model={} args={} summaries={}\n",
            d.harness
                .map_or("-".to_owned(), |h| format!("{h:?}").to_lowercase()),
            d.model.as_deref().unwrap_or("-"),
            d.args.as_ref().map_or("-".to_owned(), |a| a.join(" ")),
            d.summaries.map_or("-".to_owned(), |s| s.to_string()),
        ));
    }
    out.push_str("  members:\n");
    for m in &rec.members {
        let startup = if m.startup == Startup::Active {
            "active"
        } else {
            "deferred"
        };
        out.push_str(&format!("    {} {} ({startup})\n", m.id, m.name));
        if let Some(id) = &m.seat_template {
            out.push_str(&format!("      seat template: {id}\n"));
        }
        if let Some(text) = &m.responsibility {
            out.push_str(&format!("      responsibility: {text}\n"));
        }
        if let Some(duty) = &m.system_duty {
            out.push_str(&format!("      system duty: {duty:?}\n"));
        }
    }
    if !rec.relationships.is_empty() {
        out.push_str("  relationships:\n");
        for r in &rec.relationships {
            let who = match &r.members {
                MemberSelector::All => "all members".to_owned(),
                MemberSelector::Ids(ids) => ids
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            out.push_str(&format!("    thread {} <- {who}\n", r.thread));
        }
    }
    out
}

fn json_opt<T: Serialize>(v: &Option<T>) -> Option<Value> {
    v.as_ref().and_then(|x| serde_json::to_value(x).ok())
}

fn field(out: &mut Vec<FieldChange>, path: &str, before: Option<Value>, after: Option<Value>) {
    if before != after {
        out.push(FieldChange {
            path: path.to_owned(),
            before,
            after,
        });
    }
}

fn defaults_diff(out: &mut Vec<FieldChange>, p: &str, old: &MemberDefaults, new: &MemberDefaults) {
    if old == new {
        return;
    }
    if old.harness != new.harness {
        field(
            out,
            &format!("{p}.harness"),
            json_opt(&old.harness),
            json_opt(&new.harness),
        );
    }
    if old.model != new.model {
        field(
            out,
            &format!("{p}.model"),
            json_opt(&old.model),
            json_opt(&new.model),
        );
    }
    if old.args != new.args {
        field(
            out,
            &format!("{p}.args"),
            json_opt(&old.args),
            json_opt(&new.args),
        );
    }
    if old.summaries != new.summaries {
        field(
            out,
            &format!("{p}.summaries"),
            json_opt(&old.summaries),
            json_opt(&new.summaries),
        );
    }
}
