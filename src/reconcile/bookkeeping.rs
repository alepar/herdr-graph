//! Binding and runtime write-back as bookkeeping mutations (no confirmation, spec §3.2). The reconciler
//! writes bindings it learned from creates; the observer remains the authority on availability.
use crate::model::change::{ChangeRequest, RequestKind, Requester};
use crate::model::clone::CloneRecord;
use crate::model::common::{Availability, Binding, Runtime};
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::{AnyId, IdKind};
use crate::ports::writer::{Writer, WriterError};
use crate::store::Record;
use crate::writer::{Applied, Mutation, MutationCx, MutationError, MutationRegistry, Reject};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const BINDING_KEY: &str = "bookkeeping.binding";
pub const RUNTIME_KEY: &str = "bookkeeping.runtime";

#[derive(Serialize, Deserialize)]
struct BindingArgs {
    object: AnyId,
    binding: Binding,
    availability: Availability,
}

#[derive(Serialize, Deserialize)]
struct RuntimeArgs {
    object: AnyId,
    availability: Availability,
    #[serde(default)]
    moved_out: Option<bool>,
}

fn bug(e: impl std::fmt::Display) -> MutationError {
    MutationError::Bug(e.to_string())
}

pub(crate) fn parse<T: DeserializeOwned>(cx: &MutationCx<'_>) -> Result<T, MutationError> {
    serde_json::from_value(cx.request.args.clone()).map_err(bug)
}

pub(crate) fn gone(object: &AnyId) -> MutationError {
    MutationError::Reject(Reject {
        reason: "object_missing".into(),
        explanation: format!("{object} does not exist at the committed head"),
        current_revs: vec![],
    })
}

/// Read the record of `object`, let `f` inspect/edit it, and write it back only when `f` returns `Ok(true)`.
pub(crate) fn edit_if<R: Record>(
    cx: &mut MutationCx<'_>,
    object: &AnyId,
    f: impl FnOnce(&mut R, &mut MutationCx<'_>) -> Result<bool, MutationError>,
) -> Result<(), MutationError> {
    let loc = cx.tree.locate(object)?.ok_or_else(|| gone(object))?;
    let mut rec: R = cx
        .tree
        .read_record(&loc.record_path)?
        .ok_or_else(|| gone(object))?;
    if f(&mut rec, cx)? {
        cx.tree.put_record(loc.record_path, &mut rec)?;
    }
    Ok(())
}

/// Read the record of `object`, let `f` edit it, write it back (rev bumped by the overlay).
pub(crate) fn edit<R: Record>(
    cx: &mut MutationCx<'_>,
    object: &AnyId,
    f: impl FnOnce(&mut R, &mut MutationCx<'_>) -> Result<(), MutationError>,
) -> Result<(), MutationError> {
    edit_if(cx, object, |rec, cx| {
        f(rec, cx)?;
        Ok(true)
    })
}

/// Apply `f` to the `runtime` of a teamspace, seat or clone (the seat flag hook gets the seat record).
pub(crate) fn with_runtime(
    cx: &mut MutationCx<'_>,
    object: &AnyId,
    moved_out: Option<bool>,
    f: impl Fn(&mut Runtime, &MutationCx<'_>),
) -> Result<(), MutationError> {
    match object.kind() {
        IdKind::Teamspace => edit::<TeamspaceRecord>(cx, object, |r, cx| {
            f(&mut r.runtime, cx);
            Ok(())
        }),
        IdKind::Seat => edit::<SeatRecord>(cx, object, |r, cx| {
            f(&mut r.runtime, cx);
            if let Some(m) = moved_out {
                r.moved_out = m;
            }
            Ok(())
        }),
        IdKind::Clone => edit::<CloneRecord>(cx, object, |r, cx| {
            f(&mut r.runtime, cx);
            Ok(())
        }),
        other => Err(bug(format!("{other:?} objects have no runtime"))),
    }
}

struct SetBinding;
impl Mutation for SetBinding {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let a: BindingArgs = parse(cx)?;
        with_runtime(cx, &a.object, None, |rt, cx| {
            rt.bound = Some(a.binding.clone());
            rt.availability = a.availability;
            rt.observed_at = Some(cx.now);
        })?;
        Ok(Applied {
            summary: format!("bind {}", a.object),
            action: None,
        })
    }
}

struct SetRuntime;
impl Mutation for SetRuntime {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let a: RuntimeArgs = parse(cx)?;
        with_runtime(cx, &a.object, a.moved_out, |rt, cx| {
            rt.availability = a.availability;
            rt.observed_at = Some(cx.now);
        })?;
        Ok(Applied {
            summary: format!("runtime {}", a.object),
            action: None,
        })
    }
}

/// Registers `bookkeeping.binding` and `bookkeeping.runtime`.
pub fn register_mutations(reg: &mut MutationRegistry) {
    reg.register(BINDING_KEY, Arc::new(SetBinding));
    reg.register(RUNTIME_KEY, Arc::new(SetRuntime));
}

pub(crate) fn serialize_args<T: Serialize>(sub: &str, args: &T) -> serde_json::Value {
    let mut v = serde_json::to_value(args).expect("mutation args serialize to JSON");
    v.as_object_mut()
        .expect("mutation args serialize to JSON object")
        .insert("sub".to_owned(), serde_json::Value::String(sub.to_owned()));
    v
}

pub(crate) fn bookkeeping_request(args: serde_json::Value) -> ChangeRequest {
    ChangeRequest {
        kind: RequestKind::Bookkeeping,
        args,
        relied_on: vec![],
        requester: Requester::default(),
        supersedes: None,
        confirmed: None,
    }
}

pub(crate) fn binding_request(
    object: &AnyId,
    binding: &Binding,
    availability: Availability,
) -> ChangeRequest {
    bookkeeping_request(serialize_args(
        "binding",
        &BindingArgs {
            object: object.clone(),
            binding: binding.clone(),
            availability,
        },
    ))
}

/// Admit a binding write-back for `object`.
pub fn admit_binding(
    writer: &dyn Writer,
    object: &AnyId,
    binding: &Binding,
    availability: Availability,
) -> Result<(), WriterError> {
    writer
        .admit(binding_request(object, binding, availability))
        .map(|_| ())
}

/// Admit a runtime (availability, optionally `moved_out`) write-back for `object`.
pub fn admit_runtime(
    writer: &dyn Writer,
    object: &AnyId,
    availability: Availability,
    moved_out: Option<bool>,
) -> Result<(), WriterError> {
    writer
        .admit(bookkeeping_request(serialize_args(
            "runtime",
            &RuntimeArgs {
                object: object.clone(),
                availability,
                moved_out,
            },
        )))
        .map(|_| ())
}
