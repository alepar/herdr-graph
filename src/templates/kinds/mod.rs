//! Template and application mutation kinds (spec §5): template create/edit/copy, application apply (hydrate)
//! and retire. Live propagation of a template edit, exclusivity withdrawal and re-addition share one
//! computation (`compute_edit`) between the plan and the writer-side mutation.
mod apply;
mod common;
mod crud;
mod edit;

pub(crate) use edit::{AppEdit, EditPlan, Outcome, doc_with_agents};

use crate::plan::kind::KindRegistry;
use std::sync::Arc;

/// Registers the five template/application kinds.
pub fn register_kinds(reg: &mut KindRegistry) {
    reg.register(Arc::new(crud::TemplateCreate));
    reg.register(Arc::new(edit::TemplateEdit));
    reg.register(Arc::new(crud::TemplateCopy));
    reg.register(Arc::new(apply::ApplicationApply));
    reg.register(Arc::new(apply::ApplicationRetire));
}
