use super::common::{
    copy_template_agents, invalid, read_json_arg, reserved_id, resolve_template, templates_root,
    write_agents,
};
use crate::daemon::registry::CallerInfo;
use crate::model::TemplateId;
use crate::model::change::RequestKind;
use crate::model::template::CopiedFrom;
use crate::plan::core_kinds::{mm, parse_args, rev_of};
use crate::plan::grammar::positional;
use crate::plan::kind::{OrgKind, PlanBody, PlanCx, PlanError};
use crate::plan::types::{Plan, PlanEffect, Reserved};
use crate::store::layout;
use crate::store::slug::unique_slug;
use crate::templates::document::TemplateDocument;
use crate::templates::seat_definitions::template_dependencies;
use crate::writer::{Applied, MutationCx, MutationError};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct CreateArgs {
    name: String,
    document: TemplateDocument,
}

pub(super) struct TemplateCreate;
impl OrgKind for TemplateCreate {
    fn kind(&self) -> RequestKind {
        RequestKind::TemplateCreate
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("template", "create")]
    }
    fn parse(&self, words: &[String], caller: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let usage = "template create <name> --from <file.toml>";
        let name = positional(words, 0).ok_or_else(|| PlanError::Usage(usage.into()))?;
        let document = read_json_arg(words, caller, usage)?;
        Ok(json!({ "name": name, "document": document }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: CreateArgs = parse_args(args)?;
        let mut doc = a.document;
        doc.name = a.name.clone();
        doc.validate().map_err(invalid)?;
        if layout::list_templates(cx.tree)?
            .iter()
            .any(|(_, t)| t.name == a.name)
        {
            return Err(PlanError::Invalid(format!(
                "a template named {:?} already exists",
                a.name
            )));
        }
        let id: TemplateId = reserved.get_or_mint("template");
        let rec = doc.to_record(id.clone(), 0, &BTreeMap::new(), reserved);
        let dependencies = template_dependencies(cx.tree, &rec)?;
        let slug = unique_slug(
            &a.name,
            id.suffix6(),
            &layout::taken_slugs(cx.tree, &templates_root())?,
        );
        Ok(PlanBody {
            effects: vec![PlanEffect::new(
                "template.create",
                id,
                json!({
                    "name": a.name, "kind": rec.kind, "path": layout::template_dir(&slug).as_str(),
                    "seat_templates": dependencies,
                    "members": rec.members.iter().map(|m| json!({ "id": m.id, "name": m.name })).collect::<Vec<_>>(),
                    "relationships": rec.relationships.len(),
                }),
            )],
            relied_on: dependencies,
            warnings: vec![],
            repair_required: None,
            summary: format!("create template {}", a.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: CreateArgs = parse_args(args).map_err(mm)?;
        let mut doc = a.document;
        doc.name = a.name.clone();
        let id: TemplateId = reserved_id(plan, "template")?;
        let mut rec = doc.try_to_record(id.clone(), 0, &BTreeMap::new(), |slot| {
            reserved_id(plan, slot)
        })?;
        let slug = unique_slug(
            &a.name,
            id.suffix6(),
            &layout::taken_slugs(&cx.tree, &templates_root())?,
        );
        let dir = layout::template_dir(&slug);
        cx.tree
            .put_record(layout::template_record(&dir), &mut rec)?;
        write_agents(cx, &dir, &doc, None)?;
        Ok(Applied {
            summary: format!("create template {}", a.name),
            action: None,
        })
    }
}

#[derive(Deserialize)]
struct CopyArgs {
    template: String,
    name: String,
}

pub(super) struct TemplateCopy;
impl OrgKind for TemplateCopy {
    fn kind(&self) -> RequestKind {
        RequestKind::TemplateCopy
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("template", "copy")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let usage = || PlanError::Usage("template copy <template> <new-name>".into());
        Ok(
            json!({ "template": positional(words, 0).ok_or_else(usage)?, "name": positional(words, 1).ok_or_else(usage)? }),
        )
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: CopyArgs = parse_args(args)?;
        let (_, src) = resolve_template(cx.tree, &a.template)?;
        if layout::list_templates(cx.tree)?
            .iter()
            .any(|(_, t)| t.name == a.name)
        {
            return Err(PlanError::Invalid(format!(
                "a template named {:?} already exists",
                a.name
            )));
        }
        let id: TemplateId = reserved.get_or_mint("template");
        Ok(PlanBody {
            effects: vec![PlanEffect::new(
                "template.copy",
                id,
                json!({
                    "name": a.name, "from": src.id, "kind": src.kind,
                    "seat_templates": template_dependencies(cx.tree, &src)?,
                    "members": src.members.iter().map(|m| json!({ "id": m.id, "name": m.name })).collect::<Vec<_>>(),
                }),
            )],
            relied_on: vec![rev_of(src.id.clone(), src.rev)],
            warnings: vec![],
            repair_required: None,
            summary: format!("copy template {} to {}", src.name, a.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: CopyArgs = parse_args(args).map_err(mm)?;
        let (src_loc, src) = resolve_template(&cx.tree, &a.template).map_err(mm)?;
        let id: TemplateId = reserved_id(plan, "template")?;
        let mut rec = src.clone();
        rec.id = id.clone();
        rec.name = a.name.clone();
        rec.name_history = vec![];
        rec.copied_from = Some(CopiedFrom {
            template: src.id.clone(),
            at: cx.now,
        });
        let slug = unique_slug(
            &a.name,
            id.suffix6(),
            &layout::taken_slugs(&cx.tree, &templates_root())?,
        );
        let dir = layout::template_dir(&slug);
        cx.tree
            .put_record(layout::template_record(&dir), &mut rec)?;
        copy_template_agents(cx, &src_loc.folder, &dir, &src.members)?;
        Ok(Applied {
            summary: format!("copy template {} to {}", src.name, a.name),
            action: None,
        })
    }
}
