//! **Source** (generator) aggregation stage: parses `{$stageName: <args>}` and emits documents from
//! Rust without requiring an upstream executable stage (e.g. `aggregate: 1` with only this stage).
//!
//! Input-requiring stages forward a nonempty upstream unchanged (passthrough).
//! Stages declaring `requiresInputDocSource: false` always generate their own results,
//! even when the host attaches an upstream stage such as `$mergeCursors`.
//!
//! Use [`export_source_stage!`](crate::export_source_stage) from the crate root.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::OnceLock;

use bson::Document;

use crate::byte_buf;
use crate::error::ExtensionError;
use crate::expansion::{expanded_multi, expanded_single, Expansion};
use crate::host;

use crate::operation_metrics::{exec_create_metrics, exec_explain};
use crate::panics::ffi_boundary;
use crate::stage_context::{CatalogContext, StageContext};
use crate::stage_model::StagePlan;
use crate::stage_output::Next;
use crate::stage_properties::{HostTypeRequirement, StageProperties};
use crate::status;
use crate::sys::{
    MongoExtension, MongoExtensionAggStageAstNode, MongoExtensionAggStageAstNodeVTable,
    MongoExtensionAggStageDescriptor, MongoExtensionAggStageDescriptorVTable,
    MongoExtensionAggStageParseNode, MongoExtensionAggStageParseNodeVTable,
    MongoExtensionByteContainer, MongoExtensionByteContainerBytes, MongoExtensionByteContainerType,
    MongoExtensionByteView, MongoExtensionCatalogContext, MongoExtensionClientType,
    MongoExtensionDistributedPlanLogic, MongoExtensionExecAggStage,
    MongoExtensionExecAggStageVTable, MongoExtensionExpandedArrayContainer,
    MongoExtensionExplainVerbosity, MongoExtensionFirstStageViewApplicationPolicy,
    MongoExtensionGetNextResult, MongoExtensionGetNextResultCode, MongoExtensionLogicalAggStage,
    MongoExtensionLogicalAggStageVTable, MongoExtensionPipelineDependencies,
    MongoExtensionPipelineRewriteContext, MongoExtensionQueryExecutionContext,
    MongoExtensionResolvedNamespace, MongoExtensionStatus, MongoExtensionStreamType,
    MongoExtensionVTable,
};
use crate::version::{supports_selected_version, EXTENSION_API_VERSION};

/// Builds the merger suffix from source arguments and the bound namespace.
pub type MergingPipeline =
    fn(Document, Option<&CatalogContext>) -> crate::error::Result<Option<Vec<Document>>>;

/// Erased hooks for a concrete [`SourceStage`], installed once per extension via
/// [`export_source_stage!`](crate::export_source_stage).
pub struct SourceOps {
    /// Stage key including `$`, e.g. `"$fibonacci"`.
    pub name: &'static str,
    /// When true, the inner args object must be `{}`.
    pub expect_empty: bool,
    /// Parses args from BSON and allocates opaque state (`Box<State>` as `*mut c_void`).
    pub open_from_doc: fn(Document, &mut StageContext) -> crate::error::Result<*mut c_void>,
    /// Drops state allocated by [`SourceOps::open_from_doc`](SourceOps::open_from_doc).
    pub drop_state: unsafe fn(*mut c_void),
    /// Produces the next output row ([`Next::Advanced`](Next::Advanced)) or end-of-stream ([`Next::Eof`](Next::Eof)).
    pub next: unsafe fn(*mut c_void, &mut StageContext) -> crate::error::Result<Next>,
    /// Optional hook during extension `initialize` (portal valid for extension options).
    pub on_extension_initialized:
        Option<unsafe fn(*const crate::sys::MongoExtensionHostPortal) -> crate::error::Result<()>>,
    /// BSON for `get_properties` on the AST node (planner static properties).
    pub static_properties_doc: fn() -> Document,
    /// Parse-time expansion from the inner args document (after BSON decode from the parse node).
    pub expand_inner: fn(Document) -> crate::error::Result<Expansion>,
    /// Optional post-bind merger suffix; the SDK prepends a clone of this source.
    pub merging_pipeline: Option<MergingPipeline>,
    /// Planner callbacks for this descriptor.
    pub hooks: crate::planner::StageHooks,
}

fn name_view(ops: &SourceOps) -> MongoExtensionByteView {
    let b = ops.name.as_bytes();
    MongoExtensionByteView {
        data: b.as_ptr(),
        len: b.len() as u64,
    }
}

/// Implement this trait for a generator stage, then export it with [`export_source_stage!`](crate::export_source_stage).
pub trait SourceStage: Sized + Send + 'static {
    /// Optional query shape, dependency and rewrite callbacks.
    const HOOKS: crate::planner::StageHooks = crate::planner::StageHooks::DEFAULT;
    /// Stage key including leading `$`, must match BSON (`{ $name: <args> }`).
    const NAME: &'static str;
    /// Parsed stage arguments (from the inner object of `{ Self::NAME: <args> }`).
    type Args;
    /// Per-cursor mutable state between [`SourceStage::next`](SourceStage::next) calls.
    type State;

    /// Validates and decodes `args` into [`SourceStage::Args`](SourceStage::Args).
    fn parse(args: Document) -> crate::error::Result<Self::Args>;
    /// Called once before the first [`SourceStage::next`](SourceStage::next).
    fn open(args: Self::Args, ctx: &mut StageContext) -> crate::error::Result<Self::State>;
    /// Returns the next output row or end-of-stream.
    fn next(state: &mut Self::State, ctx: &mut StageContext) -> crate::error::Result<Next>;

    /// Lower this stage to itself or to a linear pipeline (parse-time expansion).
    ///
    /// Default: no expansion ([`Expansion::SelfStage`]).
    fn expand(_args: &Self::Args) -> Expansion {
        Expansion::SelfStage
    }

    /// Static planner properties (`MongoExtensionStaticProperties` on the host).
    ///
    /// Default: [`StagePlan::source_default`](crate::stage_model::StagePlan::source_default) (streaming
    /// pull / generator, first in pipeline, document source when present).
    fn properties() -> StageProperties {
        StagePlan::source_default().properties
    }

    /// Placement in a sharded pipeline; override to pin this source to `mongos`.
    fn host_type() -> HostTypeRequirement {
        HostTypeRequirement::None
    }

    /// Optional native stage suffix for a distributed plan's merging pipeline.
    ///
    /// Runs after bind, so the namespace is available. The SDK prepends this source
    /// and suppresses shard input for stages with `requiresInputDocSource: false`.
    /// Input-requiring stages retain the empty shard pipeline. This is not an unconditional rewrite:
    /// the host must actually apply distributed planning for the suffix to execute.
    fn merging_pipeline(
        _args: &Self::Args,
        _catalog: Option<&CatalogContext>,
    ) -> crate::error::Result<Option<Vec<Document>>> {
        Ok(None)
    }
}

// --- Descriptor ---

#[repr(C)]
struct DescriptorObj {
    base: MongoExtensionAggStageDescriptor,
    ops: &'static SourceOps,
}

unsafe extern "C" fn desc_get_name(
    d: *const MongoExtensionAggStageDescriptor,
) -> MongoExtensionByteView {
    let this = d.cast::<DescriptorObj>();
    name_view((*this).ops)
}

unsafe extern "C" fn desc_get_client_type(
    _: *const MongoExtensionAggStageDescriptor,
) -> MongoExtensionClientType {
    MongoExtensionClientType::kMongoExtensionClientTypeAny
}

unsafe extern "C" fn desc_parse(
    descriptor: *const MongoExtensionAggStageDescriptor,
    stage_bson: MongoExtensionByteView,
    out_parse: *mut *mut MongoExtensionAggStageParseNode,
) -> *mut MongoExtensionStatus {
    *out_parse = std::ptr::null_mut();
    let parsed = ffi_boundary(
        || -> crate::error::Result<*mut MongoExtensionAggStageParseNode> {
            let bytes = crate::byte_buf::bytes(&stage_bson)?;
            let doc = Document::from_reader(bytes)
                .map_err(|e| ExtensionError::FailedToParse(format!("parse bson: {e}")))?;
            let this = descriptor.cast::<DescriptorObj>();
            let g = (*this).ops;
            if doc.len() != 1 {
                return Err(ExtensionError::BadValue(
                    "stage document must have exactly one field".into(),
                ));
            }
            let key = doc.keys().next().unwrap();
            if key != g.name {
                return Err(ExtensionError::BadValue(format!(
                    "expected stage {}, got {key}",
                    g.name
                )));
            }
            let args = doc
                .get_document(key)
                .map_err(|e| ExtensionError::BadValue(e.to_string()))?;
            if g.expect_empty && !args.is_empty() {
                return Err(ExtensionError::BadValue(
                    "stage definition must be an empty object".into(),
                ));
            }
            let mut arg_bytes = Vec::new();
            args.to_writer(&mut arg_bytes)
                .map_err(|e| ExtensionError::FailedToParse(e.to_string()))?;
            let p = Box::into_raw(Box::new(parse_alloc(arg_bytes, g)))
                .cast::<MongoExtensionAggStageParseNode>();
            Ok(p)
        },
    );
    match parsed {
        None => ExtensionError::Runtime("extension panic during parse".into()).into_raw_status(),
        Some(Err(e)) => e.into_raw_status(),
        Some(Ok(p)) => {
            *out_parse = p;
            status::status_ok()
        }
    }
}

static DESCRIPTOR_VTABLE: MongoExtensionAggStageDescriptorVTable =
    MongoExtensionAggStageDescriptorVTable {
        get_name: desc_get_name,
        get_client_type: desc_get_client_type,
        parse: desc_parse,
    };

// --- Parse node ---

#[repr(C)]
struct ParseObj {
    base: MongoExtensionAggStageParseNode,
    args: Vec<u8>,
    ops: &'static SourceOps,
}

fn parse_alloc(args: Vec<u8>, ops: &'static SourceOps) -> ParseObj {
    ParseObj {
        base: MongoExtensionAggStageParseNode {
            vtable: &PARSE_VTABLE,
        },
        args,
        ops,
    }
}

unsafe extern "C" fn parse_destroy(p: *mut MongoExtensionAggStageParseNode) {
    if p.is_null() {
        return;
    }
    drop(Box::from_raw(p.cast::<ParseObj>()));
}

unsafe extern "C" fn parse_get_name(
    p: *const MongoExtensionAggStageParseNode,
) -> MongoExtensionByteView {
    let this = p.cast::<ParseObj>();
    name_view((*this).ops)
}

unsafe extern "C" fn parse_get_query_shape(
    p: *const MongoExtensionAggStageParseNode,
    _ctx: *const crate::sys::MongoExtensionHostQueryShapeOpts,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<ParseObj>();
    crate::planner::shape(
        (*this).ops.name,
        &(*this).args,
        (*this).ops.hooks,
        _ctx,
        out,
    )
}

unsafe extern "C" fn parse_expand(
    p: *const MongoExtensionAggStageParseNode,
    out: *mut *mut MongoExtensionExpandedArrayContainer,
) -> *mut MongoExtensionStatus {
    *out = std::ptr::null_mut();
    let r = ffi_boundary(
        || -> crate::error::Result<*mut MongoExtensionExpandedArrayContainer> {
            let this = p.cast::<ParseObj>();
            let args_bytes = (*this).args.clone();
            let args_doc = Document::from_reader(args_bytes.as_slice())
                .map_err(|e| ExtensionError::FailedToParse(e.to_string()))?;
            let g = (*this).ops;
            let ex = (g.expand_inner)(args_doc)?;
            match ex {
                Expansion::SelfStage => {
                    let ast = Box::into_raw(Box::new(ast_alloc(args_bytes, g)))
                        .cast::<MongoExtensionAggStageAstNode>();
                    let c = Box::new(expanded_single(ast));
                    Ok(Box::into_raw(c).cast::<MongoExtensionExpandedArrayContainer>())
                }
                Expansion::Pipeline(docs) => {
                    let blobs = Expansion::pipeline_stage_arg_blobs(g.name, &docs)?;
                    let mut asts: Vec<*mut MongoExtensionAggStageAstNode> =
                        Vec::with_capacity(blobs.len());
                    for b in blobs {
                        asts.push(
                            Box::into_raw(Box::new(ast_alloc(b, g)))
                                .cast::<MongoExtensionAggStageAstNode>(),
                        );
                    }
                    let c = Box::new(expanded_multi(asts));
                    Ok(Box::into_raw(c).cast::<MongoExtensionExpandedArrayContainer>())
                }
                Expansion::WithHostIdLookup {
                    extension_stage,
                    id_lookup,
                } => {
                    let blobs = Expansion::pipeline_stage_arg_blobs(g.name, &[extension_stage])?;
                    let extension_ast = Box::new(ast_alloc(
                        blobs.into_iter().next().ok_or_else(|| {
                            ExtensionError::BadValue("missing extension stage".into())
                        })?,
                        g,
                    ));
                    let id_lookup_ast = host::create_id_lookup_ast(&id_lookup)?;
                    let extension_ast = Box::into_raw(extension_ast).cast();
                    let c = Box::new(expanded_multi(vec![extension_ast, id_lookup_ast]));
                    Ok(Box::into_raw(c).cast::<MongoExtensionExpandedArrayContainer>())
                }
            }
        },
    );
    match r {
        None => ExtensionError::Runtime("panic during expand".into()).into_raw_status(),
        Some(Err(e)) => e.into_raw_status(),
        Some(Ok(c)) => {
            *out = c;
            status::status_ok()
        }
    }
}

unsafe extern "C" fn parse_clone(
    p: *const MongoExtensionAggStageParseNode,
    out: *mut *mut MongoExtensionAggStageParseNode,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<ParseObj>();
    let c = Box::into_raw(Box::new(parse_alloc((*this).args.clone(), (*this).ops)))
        .cast::<MongoExtensionAggStageParseNode>();
    *out = c;
    status::status_ok()
}

unsafe extern "C" fn parse_to_bson_for_log(
    p: *const MongoExtensionAggStageParseNode,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<ParseObj>();
    let g = (*this).ops;
    let args_bytes: &[u8] = unsafe { &(*this).args };
    let args = match Document::from_reader(args_bytes) {
        Ok(d) => d,
        Err(_) => {
            *out = std::ptr::null_mut();
            return ExtensionError::FailedToParse("log bson".into()).into_raw_status();
        }
    };
    let d = bson::doc! { g.name: args };
    match byte_buf::from_bson(&d) {
        Ok(b) => {
            *out = b;
            status::status_ok()
        }
        Err(e) => {
            *out = std::ptr::null_mut();
            ExtensionError::FailedToParse(e.to_string()).into_raw_status()
        }
    }
}

static PARSE_VTABLE: MongoExtensionAggStageParseNodeVTable =
    MongoExtensionAggStageParseNodeVTable {
        destroy: parse_destroy,
        get_name: parse_get_name,
        get_query_shape: parse_get_query_shape,
        expand: parse_expand,
        clone: parse_clone,
        to_bson_for_log: parse_to_bson_for_log,
    };

// --- AST ---

#[repr(C)]
struct AstObj {
    base: MongoExtensionAggStageAstNode,
    args: Vec<u8>,
    ops: &'static SourceOps,
}

fn ast_alloc(args: Vec<u8>, ops: &'static SourceOps) -> AstObj {
    AstObj {
        base: MongoExtensionAggStageAstNode {
            vtable: &AST_VTABLE,
        },
        args,
        ops,
    }
}

unsafe extern "C" fn ast_ext_destroy(p: *mut MongoExtensionAggStageAstNode) {
    if !p.is_null() {
        drop(Box::from_raw(p.cast::<AstObj>()));
    }
}

unsafe extern "C" fn ast_get_name(
    p: *const MongoExtensionAggStageAstNode,
) -> MongoExtensionByteView {
    let this = p.cast::<AstObj>();
    name_view((*this).ops)
}

unsafe extern "C" fn ast_get_properties(
    p: *const MongoExtensionAggStageAstNode,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<AstObj>();
    crate::stage_properties::write_properties((*this).ops.static_properties_doc, out)
}

unsafe extern "C" fn ast_bind(
    p: *const MongoExtensionAggStageAstNode,
    ctx: *const MongoExtensionCatalogContext,
    out: *mut *mut MongoExtensionLogicalAggStage,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<AstObj>();
    let logical = Box::into_raw(Box::new(logical_alloc(
        (*this).args.clone(),
        catalog_context_from_raw(ctx),
        (*this).ops,
    )))
    .cast::<MongoExtensionLogicalAggStage>();
    *out = logical;
    status::status_ok()
}

unsafe extern "C" fn ast_clone(
    p: *const MongoExtensionAggStageAstNode,
    out: *mut *mut MongoExtensionAggStageAstNode,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<AstObj>();
    let n = Box::into_raw(Box::new(ast_alloc((*this).args.clone(), (*this).ops)))
        .cast::<MongoExtensionAggStageAstNode>();
    *out = n;
    status::status_ok()
}

unsafe extern "C" fn ast_view_policy(
    _: *const MongoExtensionAggStageAstNode,
    out: *mut MongoExtensionFirstStageViewApplicationPolicy,
) -> *mut MongoExtensionStatus {
    *out = MongoExtensionFirstStageViewApplicationPolicy::kDefaultPrepend;
    status::status_ok()
}

unsafe extern "C" fn ast_bind_view(
    _: *mut MongoExtensionAggStageAstNode,
    _: *const MongoExtensionResolvedNamespace,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

static AST_VTABLE: MongoExtensionAggStageAstNodeVTable = MongoExtensionAggStageAstNodeVTable {
    destroy: ast_ext_destroy,
    get_name: ast_get_name,
    get_properties: ast_get_properties,
    promote: ast_bind,
    clone: ast_clone,
    get_first_stage_view_application_policy: ast_view_policy,
    bind_resolved_namespace: ast_bind_view,
};

// --- Logical ---

#[repr(C)]
struct LogicalObj {
    base: MongoExtensionLogicalAggStage,
    args: Vec<u8>,
    catalog: Option<CatalogContext>,
    ops: &'static SourceOps,
    plan_applied: bool,
}

fn logical_alloc(
    args: Vec<u8>,
    catalog: Option<CatalogContext>,
    ops: &'static SourceOps,
) -> LogicalObj {
    LogicalObj {
        base: MongoExtensionLogicalAggStage {
            vtable: &LOGICAL_VTABLE,
        },
        args,
        catalog,
        ops,
        plan_applied: false,
    }
}

unsafe fn string_from_view(view: MongoExtensionByteView) -> Option<String> {
    if view.data.is_null() || view.len == 0 {
        return None;
    }
    let bytes = byte_buf::bytes(&view).ok()?;
    Some(String::from_utf8_lossy(bytes).into_owned())
}

pub(crate) unsafe fn catalog_context_from_raw(
    ctx: *const MongoExtensionCatalogContext,
) -> Option<CatalogContext> {
    if ctx.is_null() {
        return None;
    }
    let db = string_from_view((*ctx).namespace_string.database_name)?;
    let coll = string_from_view((*ctx).namespace_string.collection_name)?;
    Some(CatalogContext {
        shard_id: string_from_view((*ctx).shard_id),
        will_be_merged: (*ctx).will_be_merged != 0,
        database_name: db,
        collection_name: coll,
        uuid: string_from_view((*ctx).uuid_string),
        in_router: (*ctx).in_router != 0,
        verbosity: (*ctx).verbosity as u32,
    })
}

unsafe extern "C" fn log_destroy(p: *mut MongoExtensionLogicalAggStage) {
    if p.is_null() {
        return;
    }
    drop(Box::from_raw(p.cast::<LogicalObj>()));
}

unsafe extern "C" fn log_get_name(
    p: *const MongoExtensionLogicalAggStage,
) -> MongoExtensionByteView {
    let this = p.cast::<LogicalObj>();
    name_view((*this).ops)
}

unsafe extern "C" fn log_serialize(
    p: *const MongoExtensionLogicalAggStage,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let g = (*this).ops;
    let args_bytes: &[u8] = unsafe { &(*this).args };
    let args = match Document::from_reader(args_bytes) {
        Ok(d) => d,
        Err(_) => {
            *out = std::ptr::null_mut();
            return ExtensionError::FailedToParse("serialize".into()).into_raw_status();
        }
    };
    let d = bson::doc! { g.name: args };
    match byte_buf::from_bson(&d) {
        Ok(b) => {
            *out = b;
            status::status_ok()
        }
        Err(e) => {
            *out = std::ptr::null_mut();
            ExtensionError::FailedToParse(e.to_string()).into_raw_status()
        }
    }
}

unsafe extern "C" fn log_explain(
    p: *const MongoExtensionLogicalAggStage,
    _ctx: *mut MongoExtensionQueryExecutionContext,
    _v: MongoExtensionExplainVerbosity,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    log_serialize(p, out)
}

unsafe extern "C" fn log_compile(
    p: *const MongoExtensionLogicalAggStage,
    out: *mut *mut MongoExtensionExecAggStage,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let e = Box::into_raw(Box::new(exec_alloc(
        (*this).args.clone(),
        (*this).catalog.clone(),
        (*this).ops,
    )))
    .cast::<MongoExtensionExecAggStage>();
    *out = e;
    status::status_ok()
}

unsafe extern "C" fn log_dpl(
    p: *const MongoExtensionLogicalAggStage,
    out: *mut *mut MongoExtensionDistributedPlanLogic,
) -> *mut MongoExtensionStatus {
    *out = std::ptr::null_mut();
    let result = ffi_boundary(
        || -> crate::error::Result<Option<*mut MongoExtensionDistributedPlanLogic>> {
            let this = &*p.cast::<LogicalObj>();
            if this.plan_applied {
                return Ok(None);
            }
            let Some(hook) = this.ops.merging_pipeline else {
                return Ok(None);
            };
            let args = Document::from_reader(this.args.as_slice())
                .map_err(|e| ExtensionError::FailedToParse(e.to_string()))?;
            let Some(suffix) = hook(args, this.catalog.as_ref())? else {
                return Ok(None);
            };
            let mut cloned = logical_alloc(this.args.clone(), this.catalog.clone(), this.ops);
            cloned.plan_applied = true;
            let source = crate::distributed_plan::OwnedStage::logical(
                Box::into_raw(Box::new(cloned)).cast(),
            );
            let suppress_input = !(this.ops.static_properties_doc)()
                .get_bool("requiresInputDocSource")
                .unwrap_or(true);
            crate::distributed_plan::build_merger(source, suffix, suppress_input).map(Some)
        },
    );
    match result {
        Some(Ok(plan)) => {
            *out = plan.unwrap_or(std::ptr::null_mut());
            status::status_ok()
        }
        Some(Err(e)) => e.into_raw_status(),
        None => {
            ExtensionError::Runtime("panic during distributed planning".into()).into_raw_status()
        }
    }
}

unsafe extern "C" fn log_clone(
    p: *const MongoExtensionLogicalAggStage,
    out: *mut *mut MongoExtensionLogicalAggStage,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let n = Box::into_raw(Box::new(logical_alloc(
        (*this).args.clone(),
        (*this).catalog.clone(),
        (*this).ops,
    )))
    .cast::<MongoExtensionLogicalAggStage>();
    (*n.cast::<LogicalObj>()).plan_applied = (*this).plan_applied;
    *out = n;
    status::status_ok()
}

unsafe extern "C" fn log_vec_limit(
    _: *mut MongoExtensionLogicalAggStage,
    _: *mut i64,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

unsafe extern "C" fn log_rewrite_precondition(
    p: *const MongoExtensionLogicalAggStage,
    name: MongoExtensionByteView,
    ctx: *const MongoExtensionPipelineRewriteContext,
    result: *mut bool,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let hooks = (*this).ops.hooks;
    crate::planner::precondition(&(*this).args, hooks, name, ctx, result)
}

unsafe extern "C" fn log_rewrite_transform(
    p: *mut MongoExtensionLogicalAggStage,
    name: MongoExtensionByteView,
    ctx: *mut MongoExtensionPipelineRewriteContext,
    result: *mut bool,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let hooks = (*this).ops.hooks;
    crate::planner::transform(&mut (*this).args, hooks, name, ctx, result)
}

unsafe extern "C" fn log_null_byte_buf(
    _: *const MongoExtensionLogicalAggStage,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    *out = std::ptr::null_mut();
    status::status_ok()
}

unsafe extern "C" fn log_apply_suffix_deps(
    p: *mut MongoExtensionLogicalAggStage,
    ctx: *const MongoExtensionPipelineDependencies,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let hooks = (*this).ops.hooks;
    crate::planner::apply_dependencies(&mut (*this).args, hooks, ctx)
}

unsafe extern "C" fn log_skip_stream(
    _: *mut MongoExtensionLogicalAggStage,
    _: MongoExtensionStreamType,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

static LOGICAL_VTABLE: MongoExtensionLogicalAggStageVTable = MongoExtensionLogicalAggStageVTable {
    destroy: log_destroy,
    get_name: log_get_name,
    serialize: log_serialize,
    explain: log_explain,
    compile: log_compile,
    get_distributed_plan_logic: log_dpl,
    clone: log_clone,
    set_vector_search_limit_for_optimization_deprecated: log_vec_limit,
    evaluate_pipeline_rewrite_rule_precondition: log_rewrite_precondition,
    evaluate_pipeline_rewrite_rule_transform: log_rewrite_transform,
    get_filter: log_null_byte_buf,
    apply_pipeline_suffix_dependencies: log_apply_suffix_deps,
    get_sort_pattern: log_null_byte_buf,
    skip_stream: log_skip_stream,
    get_docs_needed_bounds: log_null_byte_buf,
};

// --- Exec ---

fn empty_view() -> MongoExtensionByteView {
    MongoExtensionByteView {
        data: std::ptr::null(),
        len: 0,
    }
}

fn set_eof_empty(res: *mut MongoExtensionGetNextResult) {
    unsafe {
        (*res).code = MongoExtensionGetNextResultCode::kEOF;
        (*res).result_document = MongoExtensionByteContainer {
            type_: MongoExtensionByteContainerType::kByteView,
            bytes: MongoExtensionByteContainerBytes { view: empty_view() },
        };
        (*res).result_metadata = MongoExtensionByteContainer {
            type_: MongoExtensionByteContainerType::kByteView,
            bytes: MongoExtensionByteContainerBytes { view: empty_view() },
        };
    }
}

/// `0` = not yet decided; `1` = passthrough upstream only; `2` = generator (`SourceStage`).
const MODE_INIT: u8 = 0;
const MODE_PASSTHROUGH: u8 = 1;
const MODE_GENERATOR: u8 = 2;

#[repr(C)]
struct ExecObj {
    base: MongoExtensionExecAggStage,
    args: Vec<u8>,
    catalog: Option<CatalogContext>,
    ops: &'static SourceOps,
    source: *mut MongoExtensionExecAggStage,
    state: *mut c_void,
    generator_done: Cell<bool>,
    /// See [`MODE_INIT`] / [`MODE_PASSTHROUGH`] / [`MODE_GENERATOR`].
    mode: Cell<u8>,
}

fn exec_alloc(args: Vec<u8>, catalog: Option<CatalogContext>, ops: &'static SourceOps) -> ExecObj {
    ExecObj {
        base: MongoExtensionExecAggStage {
            vtable: &EXEC_VTABLE,
        },
        args,
        catalog,
        ops,
        source: std::ptr::null_mut(),
        state: std::ptr::null_mut(),
        generator_done: Cell::new(false),
        mode: Cell::new(MODE_INIT),
    }
}

unsafe extern "C" fn exec_destroy(p: *mut MongoExtensionExecAggStage) {
    if p.is_null() {
        return;
    }
    let mut exec = Box::from_raw(p.cast::<ExecObj>());
    let _ = ffi_boundary(|| release_state(&mut exec));
}

unsafe fn release_state(exec: &mut ExecObj) {
    // Detach first so a panicking destructor cannot leave a dangling cursor.
    let state = std::mem::replace(&mut exec.state, std::ptr::null_mut());
    if !state.is_null() {
        (exec.ops.drop_state)(state);
    }
}

unsafe extern "C" fn exec_get_next(
    p: *mut MongoExtensionExecAggStage,
    ctx: *mut MongoExtensionQueryExecutionContext,
    res: *mut MongoExtensionGetNextResult,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<ExecObj>();
    let src = (*this).source;

    if (*this).mode.get() == MODE_INIT {
        let requires_input = ffi_boundary(|| {
            ((*this).ops.static_properties_doc)()
                .get_bool("requiresInputDocSource")
                .unwrap_or(true)
        });
        match requires_input {
            Some(false) => (*this).mode.set(MODE_GENERATOR),
            Some(true) => {}
            None => {
                return ExtensionError::Runtime("panic during source properties".into())
                    .into_raw_status()
            }
        }
    }

    if (*this).mode.get() != MODE_GENERATOR && !src.is_null() {
        let vt = (*src).vtable;
        let st = ((*vt).get_next)(src, ctx, res);
        if let Err(st) = status::check_upstream(st) {
            return st;
        }
        if (*this).mode.get() == MODE_PASSTHROUGH {
            return status::status_ok();
        }
        match (*res).code {
            MongoExtensionGetNextResultCode::kAdvanced => {
                (*this).mode.set(MODE_PASSTHROUGH);
                return status::status_ok();
            }
            MongoExtensionGetNextResultCode::kPauseExecution => return status::status_ok(),
            MongoExtensionGetNextResultCode::kEOF => (*this).mode.set(MODE_GENERATOR),
        }
    }

    if (*this).mode.get() == MODE_INIT && src.is_null() {
        (*this).mode.set(MODE_GENERATOR);
    }

    if (*this).mode.get() != MODE_GENERATOR {
        return status::status_ok();
    }

    if (*this).generator_done.get() {
        set_eof_empty(res);
        return status::status_ok();
    }

    let ops = (*this).ops;
    let gen = ffi_boundary(|| -> crate::error::Result<()> {
        let mut sctx = StageContext::for_exec(&ctx, p, (*this).catalog.as_ref())?;
        if (*this).state.is_null() {
            let args_doc = Document::from_reader((*this).args.as_slice())
                .map_err(|e| ExtensionError::FailedToParse(e.to_string()))?;
            let st = (ops.open_from_doc)(args_doc, &mut sctx)?;
            (*this).state = st;
        }
        let out = (ops.next)((*this).state, &mut sctx)?;
        match out {
            Next::Eof => {
                (*this).generator_done.set(true);
                release_state(&mut *this);
                unsafe {
                    (*res).code = MongoExtensionGetNextResultCode::kEOF;
                    (*res).result_document = MongoExtensionByteContainer {
                        type_: MongoExtensionByteContainerType::kByteView,
                        bytes: MongoExtensionByteContainerBytes { view: empty_view() },
                    };
                    (*res).result_metadata = MongoExtensionByteContainer {
                        type_: MongoExtensionByteContainerType::kByteView,
                        bytes: MongoExtensionByteContainerBytes { view: empty_view() },
                    };
                }
            }
            Next::Advanced { document, metadata } => {
                // Keep both payloads owned by Rust until all serialization succeeds.
                let encode = |doc: &Document| {
                    bson::to_vec(doc).map_err(|e| ExtensionError::FailedToParse(e.to_string()))
                };
                let bytes = encode(&document)?;
                let meta = metadata.as_ref().map(encode).transpose()?;
                let raw = byte_buf::into_raw_byte_buf(bytes);
                let meta_container = match meta {
                    None => crate::map_transform::empty_byte_container(),
                    Some(bytes) => MongoExtensionByteContainer {
                        type_: MongoExtensionByteContainerType::kByteBuf,
                        bytes: MongoExtensionByteContainerBytes {
                            buf: byte_buf::into_raw_byte_buf(bytes),
                        },
                    },
                };
                unsafe {
                    (*res).code = MongoExtensionGetNextResultCode::kAdvanced;
                    (*res).result_document = MongoExtensionByteContainer {
                        type_: MongoExtensionByteContainerType::kByteBuf,
                        bytes: MongoExtensionByteContainerBytes { buf: raw },
                    };
                    (*res).result_metadata = meta_container;
                }
            }
        }
        Ok(())
    });
    match gen {
        None => {
            ExtensionError::Runtime("panic during source stage get_next".into()).into_raw_status()
        }
        Some(Err(e)) => e.into_raw_status(),
        Some(Ok(())) => status::status_ok(),
    }
}

unsafe extern "C" fn exec_get_name(p: *const MongoExtensionExecAggStage) -> MongoExtensionByteView {
    let this = p.cast::<ExecObj>();
    name_view((*this).ops)
}

unsafe extern "C" fn exec_set_source(
    p: *mut MongoExtensionExecAggStage,
    src: *mut MongoExtensionExecAggStage,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<ExecObj>();
    (*this).source = src;
    status::status_ok()
}

unsafe extern "C" fn exec_reset(p: *mut MongoExtensionExecAggStage) -> *mut MongoExtensionStatus {
    let exec = &mut *p.cast::<ExecObj>();
    exec.mode.set(MODE_INIT);
    exec.generator_done.set(false);
    if ffi_boundary(|| release_state(exec)).is_none() {
        return ExtensionError::Runtime("panic during source cleanup".into()).into_raw_status();
    }
    status::status_ok()
}

static EXEC_VTABLE: MongoExtensionExecAggStageVTable = MongoExtensionExecAggStageVTable {
    destroy: exec_destroy,
    get_next: exec_get_next,
    get_name: exec_get_name,
    create_metrics: exec_create_metrics,
    set_source: exec_set_source,
    open: exec_reset,
    reopen: exec_reset,
    close: exec_reset,
    explain: exec_explain,
};

// --- Root extension ---

#[repr(C)]
struct ExtensionObj {
    base: MongoExtension,
    descriptors: Vec<DescriptorObj>,
}

static EXTENSION_OBJ_ADDR: OnceLock<usize> = OnceLock::new();

unsafe extern "C" fn ext_init(
    _: *const MongoExtension,
    portal: *const crate::sys::MongoExtensionHostPortal,
) -> *mut MongoExtensionStatus {
    let r = ffi_boundary(|| -> crate::error::Result<()> {
        unsafe {
            host::cache_extension_options_from_portal(portal);
        }
        let ext = EXTENSION_OBJ_ADDR
            .get()
            .copied()
            .ok_or_else(|| ExtensionError::Runtime("extension object not installed".into()))?
            as *const ExtensionObj;
        for descriptor in &(*ext).descriptors {
            if let Some(init) = descriptor.ops.on_extension_initialized {
                unsafe { init(portal)? };
            }
            descriptor.ops.hooks.register(
                portal,
                descriptor.ops.name,
                std::ptr::addr_of!(descriptor.base),
            )?;
        }
        Ok(())
    });
    match r {
        None => {
            ExtensionError::Runtime("panic during extension initialize".into()).into_raw_status()
        }
        Some(Err(e)) => e.into_raw_status(),
        Some(Ok(())) => status::status_ok(),
    }
}

static EXTENSION_VTABLE: MongoExtensionVTable = MongoExtensionVTable {
    initialize: ext_init,
};

/// Called from `export_source_stage!` with a static [`SourceOps`] table for the concrete stage.
///
/// # Safety
/// Host services and the output pointer must satisfy the requirements of
/// [`get_multi_source_extension_impl`]. The stage hooks must honor their state contracts.
pub unsafe fn get_source_extension_impl(
    ops: &'static SourceOps,
    version: crate::sys::MongoExtensionAPIVersion,
    host_services: *const crate::sys::MongoExtensionHostServices,
    extension_out: *mut *const MongoExtension,
) -> *mut MongoExtensionStatus {
    get_multi_source_extension_impl(&[ops], version, host_services, extension_out)
}

/// Called from multi-source export helpers with static [`SourceOps`] tables for every concrete stage.
///
/// # Safety
/// Non-null host services must satisfy the MongoDB lifetime/callback contract;
/// non-null `extension_out` must be aligned and writable for one pointer.
/// Stage hooks must honor their allocation, state, and callback contracts.
pub unsafe fn get_multi_source_extension_impl(
    ops: &[&'static SourceOps],
    version: crate::sys::MongoExtensionAPIVersion,
    host_services: *const crate::sys::MongoExtensionHostServices,
    extension_out: *mut *const MongoExtension,
) -> *mut MongoExtensionStatus {
    if host_services.is_null() || extension_out.is_null() {
        return status::new_error_status(-1, "null parameter to get_mongodb_extension");
    }
    if ops.is_empty() {
        return status::new_error_status(-1, "source extension must register at least one stage");
    }
    for (idx, lhs) in ops.iter().enumerate() {
        if lhs.name.is_empty() {
            return status::new_error_status(-1, "source stage name must not be empty");
        }
        for rhs in &ops[idx + 1..] {
            if lhs.name == rhs.name {
                return status::new_error_status(
                    -1,
                    format!("duplicate source stage name {}", lhs.name),
                );
            }
        }
    }
    if !supports_selected_version(version) {
        return status::new_error_status(-1, "incompatible extension API version");
    }
    host::set_host_services(host_services);
    let addr = *EXTENSION_OBJ_ADDR.get_or_init(|| {
        let descriptors = ops
            .iter()
            .map(|ops| DescriptorObj {
                base: MongoExtensionAggStageDescriptor {
                    vtable: &DESCRIPTOR_VTABLE,
                },
                ops,
            })
            .collect();
        let p = Box::into_raw(Box::new(ExtensionObj {
            base: MongoExtension {
                vtable: &EXTENSION_VTABLE,
                version: EXTENSION_API_VERSION,
            },
            descriptors,
        }));
        p as usize
    });
    let obj = addr as *const ExtensionObj;
    unsafe {
        *extension_out = std::ptr::addr_of!((*obj).base);
    }
    status::status_ok()
}

#[cfg(test)]
mod catalog_tests {
    use super::*;
    use crate::sys::MongoExtensionOperationMetrics;
    use crate::sys::{MongoExtensionNamespaceString, MONGO_EXTENSION_STATUS_OK};
    use bson::doc;
    use std::cell::RefCell;

    thread_local! {
        static OBSERVED: RefCell<Vec<Option<CatalogContext>>> = const { RefCell::new(Vec::new()) };
    }

    fn observe(ctx: &StageContext) {
        OBSERVED.with(|observed| observed.borrow_mut().push(ctx.catalog().cloned()));
    }

    fn open(_: Document, ctx: &mut StageContext) -> crate::error::Result<*mut c_void> {
        observe(ctx);
        Ok(Box::into_raw(Box::new(0i32)).cast())
    }

    unsafe fn next(state: *mut c_void, ctx: &mut StageContext) -> crate::error::Result<Next> {
        observe(ctx);
        let count = &mut *state.cast::<i32>();
        if *count == 2 {
            return Ok(Next::Eof);
        }
        let document = doc! { "sequence": *count };
        *count += 1;
        Ok(Next::Advanced {
            document,
            metadata: None,
        })
    }

    unsafe fn drop_state(state: *mut c_void) {
        drop(Box::from_raw(state.cast::<i32>()));
    }

    fn properties() -> Document {
        StageProperties::source_stage_default().to_document()
    }

    fn expand(_: Document) -> crate::error::Result<Expansion> {
        Ok(Expansion::SelfStage)
    }

    static OPS: SourceOps = SourceOps {
        name: "$catalogProbe",
        expect_empty: false,
        open_from_doc: open,
        next,
        drop_state,
        on_extension_initialized: None,
        static_properties_doc: properties,
        expand_inner: expand,
        hooks: crate::planner::StageHooks::DEFAULT,
        merging_pipeline: None,
    };

    fn generator_properties() -> Document {
        let mut properties = properties();
        properties.insert("requiresInputDocSource", false);
        properties
    }

    static GENERATOR_OPS: SourceOps = SourceOps {
        static_properties_doc: generator_properties,
        ..OPS
    };

    fn view(bytes: &[u8]) -> MongoExtensionByteView {
        MongoExtensionByteView {
            data: bytes.as_ptr(),
            len: bytes.len() as u64,
        }
    }

    fn raw_catalog(
        db: &[u8],
        collection: &[u8],
        uuid: &[u8],
        router: u8,
    ) -> MongoExtensionCatalogContext {
        MongoExtensionCatalogContext {
            namespace_string: MongoExtensionNamespaceString {
                database_name: view(db),
                collection_name: view(collection),
            },
            uuid_string: view(uuid),
            in_router: router,
            verbosity: MongoExtensionExplainVerbosity::kQueryPlanner,
            shard_id: view(b""),
            will_be_merged: 0,
        }
    }

    unsafe fn assert_ok(st: *mut MongoExtensionStatus) {
        assert!(!st.is_null());
        let code = ((*(*st).vtable).get_code)(st);
        ((*(*st).vtable).destroy)(st);
        assert_eq!(code, MONGO_EXTENSION_STATUS_OK);
    }

    unsafe fn compile(ctx: *const MongoExtensionCatalogContext) -> *mut MongoExtensionExecAggStage {
        let mut bytes = Vec::new();
        Document::new().to_writer(&mut bytes).unwrap();
        let ast = Box::into_raw(Box::new(ast_alloc(bytes, &OPS))).cast();
        let mut logical = std::ptr::null_mut();
        assert_ok(ast_bind(ast, ctx, &mut logical));
        ast_ext_destroy(ast);
        let mut clone = std::ptr::null_mut();
        assert_ok(log_clone(logical, &mut clone));
        log_destroy(logical);
        let mut exec = std::ptr::null_mut();
        assert_ok(log_compile(clone, &mut exec));
        log_destroy(clone);
        exec
    }

    unsafe fn run(exec: *mut MongoExtensionExecAggStage) -> Vec<Option<CatalogContext>> {
        OBSERVED.with(|observed| observed.borrow_mut().clear());
        let mut documents = Vec::new();
        for _ in 0..4 {
            let mut result = std::mem::MaybeUninit::<MongoExtensionGetNextResult>::uninit();
            assert_ok(exec_get_next(
                exec,
                std::ptr::null_mut(),
                result.as_mut_ptr(),
            ));
            let result = result.assume_init();
            if result.code == MongoExtensionGetNextResultCode::kAdvanced {
                assert_eq!(
                    result.result_document.type_ as u32,
                    MongoExtensionByteContainerType::kByteBuf as u32
                );
                let buffer = result.result_document.bytes.buf;
                let view = ((*(*buffer).vtable).get_view)(buffer);
                documents.push(
                    Document::from_reader(std::slice::from_raw_parts(view.data, view.len as usize))
                        .unwrap(),
                );
                ((*(*buffer).vtable).destroy)(buffer);
            } else {
                assert!(result.code == MongoExtensionGetNextResultCode::kEOF);
            }
        }
        exec_destroy(exec);
        assert_eq!(
            documents,
            vec![doc! {"sequence": 0i32}, doc! {"sequence": 1i32}]
        );
        OBSERVED.with(|observed| observed.borrow().clone())
    }

    #[test]
    fn explicit_generator_ignores_nonempty_upstream_on_router_and_replica_set() {
        for in_router in [false, true] {
            let catalog = CatalogContext {
                shard_id: None,
                will_be_merged: false,
                database_name: "shop".into(),
                collection_name: "products".into(),
                uuid: None,
                in_router,
                verbosity: 0,
            };
            let observed = unsafe {
                let args = bson::to_vec(&doc! {}).unwrap();
                let upstream = Box::into_raw(Box::new(exec_alloc(args.clone(), None, &OPS))).cast();
                let exec = Box::into_raw(Box::new(exec_alloc(
                    args,
                    Some(catalog.clone()),
                    &GENERATOR_OPS,
                )))
                .cast();
                assert_ok(exec_set_source(exec, upstream));
                let observed = run(exec);
                exec_destroy(upstream);
                observed
            };
            assert_eq!(
                observed,
                vec![Some(catalog); 4],
                "generator must not open or read upstream"
            );
        }
    }

    #[test]
    fn input_requiring_source_preserves_nonempty_upstream_passthrough() {
        let observed = unsafe {
            let args = bson::to_vec(&doc! {}).unwrap();
            let upstream = Box::into_raw(Box::new(exec_alloc(args.clone(), None, &OPS))).cast();
            let catalog = CatalogContext {
                shard_id: None,
                will_be_merged: false,
                database_name: "shop".into(),
                collection_name: "products".into(),
                uuid: None,
                in_router: false,
                verbosity: 0,
            };
            let exec = Box::into_raw(Box::new(exec_alloc(args, Some(catalog), &OPS))).cast();
            assert_ok(exec_set_source(exec, upstream));
            let observed = run(exec);
            exec_destroy(upstream);
            observed
        };
        assert_eq!(
            observed,
            vec![None; 4],
            "legacy source must forward the upstream sequence"
        );
    }

    unsafe fn upstream_error(_: *mut c_void, _: &mut StageContext) -> crate::error::Result<Next> {
        Err(ExtensionError::Runtime("upstream must not be read".into()))
    }
    static ERROR_UPSTREAM_OPS: SourceOps = SourceOps {
        next: upstream_error,
        ..OPS
    };

    #[test]
    fn explicit_generator_does_not_read_upstream_errors() {
        let catalog = CatalogContext {
            shard_id: None,
            will_be_merged: false,
            database_name: "shop".into(),
            collection_name: "products".into(),
            uuid: None,
            in_router: true,
            verbosity: 0,
        };
        let observed = unsafe {
            let args = bson::to_vec(&doc! {}).unwrap();
            let upstream = Box::into_raw(Box::new(exec_alloc(
                args.clone(),
                None,
                &ERROR_UPSTREAM_OPS,
            )))
            .cast();
            let exec = Box::into_raw(Box::new(exec_alloc(
                args,
                Some(catalog.clone()),
                &GENERATOR_OPS,
            )))
            .cast();
            assert_ok(exec_set_source(exec, upstream));
            let observed = run(exec);
            exec_destroy(upstream);
            observed
        };
        assert_eq!(observed, vec![Some(catalog); 4]);
    }

    unsafe fn upstream_eof(_: *mut c_void, ctx: &mut StageContext) -> crate::error::Result<Next> {
        observe(ctx);
        Ok(Next::Eof)
    }
    static EMPTY_UPSTREAM_OPS: SourceOps = SourceOps {
        next: upstream_eof,
        ..OPS
    };

    #[test]
    fn input_requiring_source_keeps_generator_fallback_after_empty_upstream() {
        let catalog = CatalogContext {
            shard_id: None,
            will_be_merged: false,
            database_name: "shop".into(),
            collection_name: "products".into(),
            uuid: None,
            in_router: false,
            verbosity: 0,
        };
        let observed = unsafe {
            let args = bson::to_vec(&doc! {}).unwrap();
            let upstream = Box::into_raw(Box::new(exec_alloc(
                args.clone(),
                None,
                &EMPTY_UPSTREAM_OPS,
            )))
            .cast();
            let exec =
                Box::into_raw(Box::new(exec_alloc(args, Some(catalog.clone()), &OPS))).cast();
            assert_ok(exec_set_source(exec, upstream));
            let observed = run(exec);
            exec_destroy(upstream);
            observed
        };
        let mut expected = vec![None, None];
        expected.extend(vec![Some(catalog); 4]);
        assert_eq!(observed, expected);
    }

    unsafe fn counting_next(
        state: *mut c_void,
        ctx: &mut StageContext,
    ) -> crate::error::Result<Next> {
        ctx.metrics().inc("rows", 1);
        next(state, ctx)
    }
    static METRICS_OPS: SourceOps = SourceOps {
        next: counting_next,
        ..OPS
    };

    unsafe fn pull_and_release(exec: *mut MongoExtensionExecAggStage) {
        let mut result = std::mem::MaybeUninit::<MongoExtensionGetNextResult>::uninit();
        assert_ok(exec_get_next(
            exec,
            std::ptr::null_mut(),
            result.as_mut_ptr(),
        ));
        let result = result.assume_init();
        if result.code == MongoExtensionGetNextResultCode::kAdvanced {
            let buffer = result.result_document.bytes.buf;
            ((*(*buffer).vtable).destroy)(buffer);
        }
    }

    unsafe fn serialized_metrics(m: *mut MongoExtensionOperationMetrics) -> Document {
        let mut out = std::ptr::null_mut();
        assert_ok(((*(*m).vtable).serialize)(m, &mut out));
        let view = ((*(*out).vtable).get_view)(out);
        let doc = Document::from_reader(std::slice::from_raw_parts(view.data, view.len as usize))
            .unwrap();
        ((*(*out).vtable).destroy)(out);
        doc
    }

    fn metrics_exec() -> *mut MongoExtensionExecAggStage {
        Box::into_raw(Box::new(exec_alloc(
            bson::to_vec(&doc! {}).unwrap(),
            None,
            &METRICS_OPS,
        )))
        .cast()
    }

    #[test]
    fn host_owned_metrics_outlive_exec_stage() {
        unsafe {
            let exec = metrics_exec();
            let mut q = crate::operation_metrics::TestQuery::new(exec);
            pull_query(exec, &mut q);
            exec_destroy(exec);
            assert_eq!(serialized_metrics(q.metrics).get_i64("rows"), Ok(1));
        }
    }

    #[test]
    fn exec_stage_survives_host_destroying_metrics_first() {
        unsafe {
            let exec = metrics_exec();
            drop(crate::operation_metrics::TestQuery::new(exec));
            pull_and_release(exec);
            pull_and_release(exec);
            exec_destroy(exec);
        }
    }

    fn panic_properties() -> Document {
        panic!("properties test panic");
    }
    static PANIC_PROPERTIES_OPS: SourceOps = SourceOps {
        static_properties_doc: panic_properties,
        ..OPS
    };

    #[test]
    fn generator_property_panic_does_not_cross_execution_ffi() {
        unsafe {
            let exec = Box::into_raw(Box::new(exec_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &PANIC_PROPERTIES_OPS,
            )))
            .cast();
            let mut result = std::mem::MaybeUninit::<MongoExtensionGetNextResult>::uninit();
            assert_error(exec_get_next(
                exec,
                std::ptr::null_mut(),
                result.as_mut_ptr(),
            ));
            exec_destroy(exec);
        }
    }

    #[test]
    fn generator_next_sees_router_catalog_bound_at_ast_bind() {
        let raw = raw_catalog(b"catalog", b"articles", b"", 1);
        let expected = unsafe { catalog_context_from_raw(&raw) }.unwrap();
        assert!(expected.in_router);
        assert_eq!(expected.namespace(), "catalog.articles");
        assert_eq!(expected.uuid, None);
        let observed = unsafe { run(compile(&raw)) };
        assert_eq!(
            observed,
            vec![Some(expected); 4],
            "open, both rows and EOF must see router catalog"
        );
    }

    #[test]
    fn catalog_snapshot_survives_logical_clone_and_host_buffer_release() {
        let (exec, expected) = {
            let db = b"search_demo".to_vec();
            let collection = b"products".to_vec();
            let uuid = b"11111111-1111-1111-1111-111111111111".to_vec();
            let raw = raw_catalog(&db, &collection, &uuid, 0);
            (
                unsafe { compile(&raw) },
                unsafe { catalog_context_from_raw(&raw) }.unwrap(),
            )
        };
        assert!(!expected.in_router);
        assert_eq!(unsafe { run(exec) }, vec![Some(expected); 4]);
    }

    #[test]
    fn absent_catalog_is_safe_through_bind_compile_and_execution() {
        assert_eq!(unsafe { run(compile(std::ptr::null())) }, vec![None; 4]);
    }

    #[test]
    fn incomplete_catalog_namespace_is_not_exposed() {
        for raw in [
            raw_catalog(b"", b"articles", b"", 1),
            raw_catalog(b"catalog", b"", b"", 1),
        ] {
            assert_eq!(unsafe { catalog_context_from_raw(&raw) }, None);
        }
        assert_eq!(unsafe { catalog_context_from_raw(std::ptr::null()) }, None);
    }

    fn merger(
        _: Document,
        catalog: Option<&CatalogContext>,
    ) -> crate::error::Result<Option<Vec<Document>>> {
        Ok(catalog.filter(|c| c.in_router).map(|_| Vec::new()))
    }

    static ROUTER_OPS: SourceOps = SourceOps {
        merging_pipeline: Some(merger),
        ..OPS
    };

    #[test]
    fn bound_router_returns_merger_plan_with_owned_source_clone() {
        unsafe {
            let catalog = CatalogContext {
                shard_id: None,
                will_be_merged: false,
                database_name: "shop".into(),
                collection_name: "products".into(),
                uuid: None,
                in_router: true,
                verbosity: 0,
            };
            let args = bson::to_vec(&doc! {}).unwrap();
            let logical = Box::into_raw(Box::new(logical_alloc(
                args,
                Some(catalog.clone()),
                &ROUTER_OPS,
            )))
            .cast();
            let mut plan = std::ptr::null_mut();
            assert_ok(log_dpl(logical, &mut plan));
            assert!(
                !plan.is_null(),
                "router merger hook must produce a DPL object"
            );
            log_destroy(logical);
            let vt = &*(*plan).vtable;
            let mut shards = std::ptr::null_mut();
            assert_ok((vt.extract_shards_pipeline)(plan, &mut shards));
            assert!(shards.is_null());
            let mut merging = std::ptr::null_mut();
            assert_ok((vt.extract_merging_pipeline)(plan, &mut merging));
            (vt.destroy)(plan);
            let cvt = &*(*merging).vtable;
            assert_eq!((cvt.size)(merging), 1);
            let mut elements = Vec::<crate::sys::MongoExtensionDPLArrayElement>::with_capacity(1);
            let mut array = crate::sys::MongoExtensionDPLArray {
                size: 1,
                elements: elements.as_mut_ptr(),
            };
            assert_ok((cvt.transfer)(merging, &mut array));
            elements.set_len(1);
            (cvt.destroy)(merging);
            let cloned = elements[0].element.logical_stage;
            assert_eq!((*cloned.cast::<LogicalObj>()).catalog, Some(catalog));
            let mut nested_plan = std::ptr::null_mut();
            assert_ok(log_dpl(cloned, &mut nested_plan));
            assert!(
                nested_plan.is_null(),
                "merger clone must not expand recursively"
            );
            log_destroy(cloned);
        }
    }

    #[test]
    fn default_source_has_no_distributed_plan() {
        unsafe {
            let logical = Box::into_raw(Box::new(logical_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &OPS,
            )))
            .cast();
            let mut plan = std::ptr::null_mut();
            assert_ok(log_dpl(logical, &mut plan));
            assert!(plan.is_null());
            log_destroy(logical);
        }
    }

    unsafe fn make_merger_plan() -> *mut MongoExtensionDistributedPlanLogic {
        let catalog = CatalogContext {
            shard_id: None,
            will_be_merged: false,
            database_name: "shop".into(),
            collection_name: "products".into(),
            uuid: None,
            in_router: true,
            verbosity: 0,
        };
        let logical = Box::into_raw(Box::new(logical_alloc(
            bson::to_vec(&doc! {}).unwrap(),
            Some(catalog),
            &ROUTER_OPS,
        )))
        .cast();
        let mut plan = std::ptr::null_mut();
        assert_ok(log_dpl(logical, &mut plan));
        log_destroy(logical);
        assert!(!plan.is_null());
        plan
    }

    unsafe fn assert_error(st: *mut MongoExtensionStatus) {
        assert!(!st.is_null());
        let code = ((*(*st).vtable).get_code)(st);
        ((*(*st).vtable).destroy)(st);
        assert_ne!(code, MONGO_EXTENSION_STATUS_OK);
    }

    #[test]
    fn dpl_extraction_is_single_use_and_does_not_require_sort_metadata() {
        unsafe {
            let plan = make_merger_plan();
            let vt = &*(*plan).vtable;
            let mut sort = std::ptr::null_mut();
            assert_ok((vt.get_sort_pattern)(plan, &mut sort));
            assert!(sort.is_null());
            let mut shards = std::ptr::null_mut();
            assert_ok((vt.extract_shards_pipeline)(plan, &mut shards));
            assert_error((vt.extract_shards_pipeline)(plan, &mut shards));
            let mut merging = std::ptr::null_mut();
            assert_ok((vt.extract_merging_pipeline)(plan, &mut merging));
            let mut again = std::ptr::null_mut();
            assert_error((vt.extract_merging_pipeline)(plan, &mut again));
            assert!(again.is_null());
            ((*(*merging).vtable).destroy)(merging);
            (vt.destroy)(plan);
        }
    }

    #[test]
    fn dpl_rejects_invalid_transfer_without_consuming_owned_stages() {
        unsafe {
            let plan = make_merger_plan();
            let mut merging = std::ptr::null_mut();
            assert_ok(((*(*plan).vtable).extract_merging_pipeline)(
                plan,
                &mut merging,
            ));
            ((*(*plan).vtable).destroy)(plan);
            let vt = &*(*merging).vtable;
            assert_error((vt.transfer)(merging, std::ptr::null_mut()));
            let mut array = crate::sys::MongoExtensionDPLArray {
                size: 0,
                elements: std::ptr::null_mut(),
            };
            assert_error((vt.transfer)(merging, &mut array));
            array.size = 1;
            assert_error((vt.transfer)(merging, &mut array));
            assert_eq!((vt.size)(merging), 1);
            let mut elements = Vec::<crate::sys::MongoExtensionDPLArrayElement>::with_capacity(1);
            array.elements = elements.as_mut_ptr();
            assert_ok((vt.transfer)(merging, &mut array));
            elements.set_len(1);
            assert_eq!((vt.size)(merging), 0);
            assert_error((vt.transfer)(merging, &mut array));
            (vt.destroy)(merging);
            log_destroy(elements[0].element.logical_stage);
        }
    }

    #[test]
    fn dpl_plan_can_be_destroyed_without_extracting_owned_merger() {
        unsafe {
            let plan = make_merger_plan();
            ((*(*plan).vtable).destroy)(plan);
        }
    }

    fn panic_merger(
        _: Document,
        _: Option<&CatalogContext>,
    ) -> crate::error::Result<Option<Vec<Document>>> {
        panic!("DPL test panic");
    }
    static PANIC_OPS: SourceOps = SourceOps {
        merging_pipeline: Some(panic_merger),
        ..OPS
    };

    #[test]
    fn dpl_hook_panic_is_contained_at_ffi_boundary() {
        unsafe {
            let logical = Box::into_raw(Box::new(logical_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &PANIC_OPS,
            )))
            .cast();
            let mut plan = std::ptr::null_mut();
            assert_error(log_dpl(logical, &mut plan));
            assert!(plan.is_null());
            log_destroy(logical);
        }
    }

    #[test]
    fn dpl_invalid_bson_is_reported_without_a_plan() {
        unsafe {
            let logical = Box::into_raw(Box::new(logical_alloc(vec![0], None, &ROUTER_OPS))).cast();
            let mut plan = std::ptr::null_mut();
            assert_error(log_dpl(logical, &mut plan));
            assert!(plan.is_null());
            log_destroy(logical);
        }
    }

    #[test]
    fn dpl_hook_can_decline_missing_and_shard_catalogs() {
        for catalog in [
            None,
            Some(CatalogContext {
                shard_id: None,
                will_be_merged: false,
                database_name: "shop".into(),
                collection_name: "products".into(),
                uuid: None,
                in_router: false,
                verbosity: 0,
            }),
        ] {
            unsafe {
                let logical = Box::into_raw(Box::new(logical_alloc(
                    bson::to_vec(&doc! {}).unwrap(),
                    catalog,
                    &ROUTER_OPS,
                )))
                .cast();
                let mut plan = std::ptr::null_mut();
                assert_ok(log_dpl(logical, &mut plan));
                assert!(plan.is_null());
                log_destroy(logical);
            }
        }
    }

    #[test]
    fn reopen_restarts_after_eof() {
        unsafe {
            let exec = compile(std::ptr::null());
            for _ in 0..3 {
                pull_and_release(exec);
            }
            assert_ok(((*(*exec).vtable).reopen)(exec));
            run(exec);
        }
    }

    #[test]
    fn reopen_restarts_partial_source() {
        unsafe {
            let exec = compile(std::ptr::null());
            pull_and_release(exec);
            assert_ok(((*(*exec).vtable).reopen)(exec));
            run(exec);
        }
    }

    #[test]
    fn close_releases_state_and_is_idempotent() {
        unsafe {
            let exec = compile(std::ptr::null());
            pull_and_release(exec);
            assert_ok(((*(*exec).vtable).close)(exec));
            assert_ok(((*(*exec).vtable).close)(exec));
            let released = (*exec.cast::<ExecObj>()).state.is_null();
            exec_destroy(exec);
            assert!(released);
        }
    }

    unsafe fn panic_drop(p: *mut c_void) {
        drop_state(p);
        panic!("drop failed");
    }
    static DROP_OPS: SourceOps = SourceOps {
        drop_state: panic_drop,
        ..OPS
    };

    #[test]
    fn eof_drop_panic_detaches_state() {
        unsafe {
            let exec = Box::into_raw(Box::new(exec_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &DROP_OPS,
            )))
            .cast();
            pull_and_release(exec);
            pull_and_release(exec);
            let mut out = std::mem::MaybeUninit::uninit();
            assert_error(exec_get_next(exec, std::ptr::null_mut(), out.as_mut_ptr()));
            assert!((*exec.cast::<ExecObj>()).state.is_null());
            exec_destroy(exec);
        }
    }

    #[test]
    fn planner_properties_panic_returns_error() {
        unsafe {
            let ast = Box::into_raw(Box::new(ast_alloc(Vec::new(), &PANIC_PROPERTIES_OPS))).cast();
            let mut out = std::ptr::null_mut();
            assert_error(ast_get_properties(ast, &mut out));
            assert!(out.is_null());
            ast_ext_destroy(ast);
        }
    }

    #[test]
    fn source_rejects_extra_fields() {
        unsafe {
            reject_source_bytes(&bson::to_vec(&doc! {"$catalogProbe": {}, "extra": {}}).unwrap())
        }
    }

    #[test]
    fn close_panic_releases_only_once() {
        unsafe {
            let exec = Box::into_raw(Box::new(exec_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &DROP_OPS,
            )))
            .cast();
            pull_and_release(exec);
            assert_error(((*(*exec).vtable).close)(exec));
            assert_ok(((*(*exec).vtable).close)(exec));
            exec_destroy(exec);
        }
    }
    #[test]
    fn destroy_contains_state_panic() {
        unsafe {
            let exec = Box::into_raw(Box::new(exec_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &DROP_OPS,
            )))
            .cast();
            pull_and_release(exec);
            exec_destroy(exec);
        }
    }
    #[test]
    fn lookup_failure_returns_no_expansion() {
        static LOOKUP: SourceOps = SourceOps {
            expand_inner: |_| {
                Ok(Expansion::WithHostIdLookup {
                    extension_stage: doc! {"$catalogProbe":{}},
                    id_lookup: doc! {"$_internalSearchIdLookup":{}},
                })
            },
            ..OPS
        };
        unsafe {
            let parse = Box::into_raw(Box::new(parse_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                &LOOKUP,
            )))
            .cast();
            let mut out = std::ptr::null_mut();
            assert_error(parse_expand(parse, &mut out));
            assert!(out.is_null());
            parse_destroy(parse);
        }
    }
    #[test]
    fn invalid_metadata_fails_without_publishing_buffers() {
        static INVALID: SourceOps = SourceOps {
            next: |_, _| {
                Ok(Next::Advanced {
                    document: doc! {"x":1},
                    metadata: Some(doc! {"bad\0key":1}),
                })
            },
            ..OPS
        };
        unsafe {
            let exec = Box::into_raw(Box::new(exec_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &INVALID,
            )))
            .cast();
            let mut result = std::mem::MaybeUninit::uninit();
            set_eof_empty(result.as_mut_ptr());
            assert_error(exec_get_next(
                exec,
                std::ptr::null_mut(),
                result.as_mut_ptr(),
            ));
            assert!(result.assume_init().code == MongoExtensionGetNextResultCode::kEOF);
            exec_destroy(exec);
        }
    }

    unsafe fn reject_source_bytes(bytes: &[u8]) {
        let descriptor = DescriptorObj {
            base: MongoExtensionAggStageDescriptor {
                vtable: &DESCRIPTOR_VTABLE,
            },
            ops: &OPS,
        };
        let mut out = std::ptr::null_mut();
        assert_error(desc_parse(
            std::ptr::from_ref(&descriptor).cast(),
            view(bytes),
            &mut out,
        ));
        assert!(out.is_null());
    }
    #[test]
    fn rejects_empty_stage_document() {
        unsafe { reject_source_bytes(&bson::to_vec(&doc! {}).unwrap()) }
    }
    #[test]
    fn rejects_wrong_source_name() {
        unsafe { reject_source_bytes(&bson::to_vec(&doc! {"$other":{}}).unwrap()) }
    }
    #[test]
    fn rejects_scalar_source_arguments() {
        unsafe { reject_source_bytes(&bson::to_vec(&doc! {"$catalogProbe":3}).unwrap()) }
    }
    #[test]
    fn rejects_truncated_source_document() {
        let bytes = bson::to_vec(&doc! {"$catalogProbe":{}}).unwrap();
        unsafe { reject_source_bytes(&bytes[..bytes.len() - 1]) }
    }
    #[test]
    fn close_then_open_restarts_at_first_document() {
        unsafe {
            let exec = compile(std::ptr::null());
            pull_and_release(exec);
            let vt = &*(*exec).vtable;
            assert_ok((vt.close)(exec));
            assert_ok((vt.open)(exec));
            run(exec);
        }
    }
    #[test]
    fn open_panic_returns_error_without_state() {
        static PANIC_OPEN: SourceOps = SourceOps {
            open_from_doc: |_, _| panic!("open failed"),
            ..OPS
        };
        unsafe {
            let exec = Box::into_raw(Box::new(exec_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &PANIC_OPEN,
            )))
            .cast();
            let mut out = std::mem::MaybeUninit::uninit();
            assert_error(exec_get_next(exec, std::ptr::null_mut(), out.as_mut_ptr()));
            assert!((*exec.cast::<ExecObj>()).state.is_null());
            exec_destroy(exec);
        }
    }
    #[test]
    fn next_panic_allows_close() {
        static PANIC_NEXT: SourceOps = SourceOps {
            next: |_, _| panic!("next failed"),
            ..OPS
        };
        unsafe {
            let exec = Box::into_raw(Box::new(exec_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &PANIC_NEXT,
            )))
            .cast();
            let mut out = std::mem::MaybeUninit::uninit();
            assert_error(exec_get_next(exec, std::ptr::null_mut(), out.as_mut_ptr()));
            assert_ok(((*(*exec).vtable).close)(exec));
            exec_destroy(exec);
        }
    }
    unsafe fn reject_merger_suffix(suffix: Document) {
        let logical = Box::into_raw(Box::new(logical_alloc(Vec::new(), None, &OPS))).cast();
        let owned = crate::distributed_plan::OwnedStage::logical(logical);
        assert!(crate::distributed_plan::build_merger(owned, vec![suffix], false).is_err());
    }
    #[test]
    fn dpl_rejects_multiple_operators() {
        unsafe { reject_merger_suffix(doc! {"$limit":2,"$skip":1}) }
    }
    #[test]
    fn dpl_rejects_missing_operator_prefix() {
        unsafe { reject_merger_suffix(doc! {"limit":2}) }
    }
    #[test]
    fn dpl_releases_source_if_host_parse_is_unavailable() {
        unsafe { reject_merger_suffix(doc! {"$limit":2}) }
    }

    unsafe fn expansion_fixture(n: usize) -> *mut MongoExtensionExpandedArrayContainer {
        let nodes = (0..n)
            .map(|_| Box::into_raw(Box::new(ast_alloc(vec![], &OPS))).cast())
            .collect();
        Box::into_raw(Box::new(expanded_multi(nodes))).cast()
    }
    unsafe fn transfer_once(n: usize) {
        let p = expansion_fixture(n);
        let vt = &*(*p).vtable;
        let mut elements = Vec::<crate::sys::MongoExtensionExpandedArrayElement>::with_capacity(n);
        let mut arr = crate::sys::MongoExtensionExpandedArray {
            size: n,
            elements: elements.as_mut_ptr(),
        };
        assert_ok((vt.transfer)(p, &mut arr));
        elements.set_len(n);
        assert_eq!((vt.size)(p), 0);
        assert_error((vt.transfer)(p, &mut arr));
        (vt.destroy)(p);
        for el in elements {
            ast_ext_destroy(el.parse_or_ast.ast);
        }
    }
    #[test]
    fn single_ast_transfers_once() {
        unsafe { transfer_once(1) }
    }
    #[test]
    fn multiple_asts_transfer_once() {
        unsafe { transfer_once(2) }
    }
    #[test]
    fn null_expansion_target_preserves_nodes() {
        unsafe {
            let p = expansion_fixture(1);
            let vt = &*(*p).vtable;
            assert_error((vt.transfer)(p, std::ptr::null_mut()));
            assert_eq!((vt.size)(p), 1);
            (vt.destroy)(p);
        }
    }
    #[test]
    fn null_expansion_elements_preserve_nodes() {
        unsafe {
            let p = expansion_fixture(2);
            let vt = &*(*p).vtable;
            let mut arr = crate::sys::MongoExtensionExpandedArray {
                size: 2,
                elements: std::ptr::null_mut(),
            };
            assert_error((vt.transfer)(p, &mut arr));
            assert_eq!((vt.size)(p), 2);
            (vt.destroy)(p);
        }
    }
    #[test]
    fn shard_context_owns_id() {
        let mut raw = raw_catalog(b"db", b"coll", b"", 0);
        let id = String::from("shard1");
        raw.shard_id = view(id.as_bytes());
        raw.will_be_merged = 1;
        let catalog = unsafe { catalog_context_from_raw(&raw) }.unwrap();
        drop(id);
        assert_eq!(catalog.shard_id.as_deref(), Some("shard1"));
        assert!(catalog.will_be_merged);
    }
    #[test]
    fn standalone_has_no_shard() {
        let raw = raw_catalog(b"db", b"coll", b"", 0);
        let c = unsafe { catalog_context_from_raw(&raw) }.unwrap();
        assert_eq!(c.shard_id, None);
        assert!(!c.will_be_merged);
    }
    unsafe fn pull_query(
        exec: *mut MongoExtensionExecAggStage,
        q: &mut crate::operation_metrics::TestQuery,
    ) {
        let mut result = std::mem::MaybeUninit::uninit();
        assert_ok(exec_get_next(exec, q.ptr(), result.as_mut_ptr()));
        let result = result.assume_init();
        assert!(result.code == MongoExtensionGetNextResultCode::kAdvanced);
        let buf = result.result_document.bytes.buf;
        ((*(*buf).vtable).destroy)(buf);
    }
    #[test]
    fn get_more_uses_new_operation_metrics() {
        unsafe {
            let exec = metrics_exec();
            let mut first = crate::operation_metrics::TestQuery::new(exec);
            let mut second = crate::operation_metrics::TestQuery::new(exec);
            pull_query(exec, &mut first);
            pull_query(exec, &mut second);
            assert_eq!(serialized_metrics(first.metrics), doc! {"rows":1i64});
            assert_eq!(serialized_metrics(second.metrics), doc! {"rows":1i64});
            exec_destroy(exec);
        }
    }
    #[test]
    fn stages_share_host_operation_metrics() {
        unsafe {
            let a = metrics_exec();
            let b = metrics_exec();
            let mut q = crate::operation_metrics::TestQuery::new(a);
            pull_query(a, &mut q);
            pull_query(b, &mut q);
            assert_eq!(serialized_metrics(q.metrics), doc! {"rows":2i64});
            exec_destroy(a);
            exec_destroy(b);
        }
    }
    #[test]
    fn open_receives_execution_context() {
        unsafe {
            static OPEN: SourceOps = SourceOps {
                open_from_doc: |args, ctx| {
                    assert_eq!(ctx.deadline_timestamp_ms()?, Some(42));
                    ctx.metrics().inc("opened", 1);
                    open(args, ctx)
                },
                ..OPS
            };
            let exec = Box::into_raw(Box::new(exec_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &OPEN,
            )))
            .cast();
            let mut q = crate::operation_metrics::TestQuery::new(exec);
            pull_query(exec, &mut q);
            assert_eq!(serialized_metrics(q.metrics), doc! {"opened":1i64});
            exec_destroy(exec);
        }
    }
    #[test]
    fn explain_reads_current_operation() {
        unsafe {
            let exec = metrics_exec();
            let mut q = crate::operation_metrics::TestQuery::new(exec);
            pull_query(exec, &mut q);
            let mut out = std::ptr::null_mut();
            assert_ok(((*(*exec).vtable).explain)(
                exec,
                q.ptr(),
                MongoExtensionExplainVerbosity::kExecStats,
                &mut out,
            ));
            assert_eq!(
                crate::byte_buf::take_document(out).unwrap(),
                doc! {"rows":1i64}
            );
            exec_destroy(exec);
        }
    }

    #[test]
    fn planner_edits_survive_logical_clone_and_reach_open() {
        use crate::planner::{RewriteRule, RuleKind, StageHooks};
        static PLANNED: SourceOps = SourceOps {
            hooks: StageHooks {
                dependencies: Some(|args, _| {
                    args.insert("required", true);
                    Ok(())
                }),
                rules: &[RewriteRule {
                    name: "start",
                    kind: RuleKind::InPlace,
                    precondition: |args, _| {
                        Ok(args.get_bool("required") == Ok(true) && !args.contains_key("start"))
                    },
                    transform: |args, _| {
                        args.insert("start", 1);
                        Ok(true)
                    },
                }],
                ..StageHooks::DEFAULT
            },
            open_from_doc: |args, _| {
                let first = args
                    .get_i32("start")
                    .map_err(|e| ExtensionError::BadValue(e.to_string()))?;
                Ok(Box::into_raw(Box::new(first)).cast())
            },
            ..OPS
        };
        unsafe {
            let logical = Box::into_raw(Box::new(logical_alloc(
                bson::to_vec(&doc! {}).unwrap(),
                None,
                &PLANNED,
            )))
            .cast::<MongoExtensionLogicalAggStage>();
            let vt = &*(*logical).vtable;
            let mut ctx = MongoExtensionPipelineRewriteContext {
                vtable: std::ptr::null(),
            };
            let deps = MongoExtensionPipelineDependencies {
                vtable: std::ptr::null(),
            };
            let name = view(b"start");
            let mut result = true;
            let eligible = vt.evaluate_pipeline_rewrite_rule_precondition;
            assert_ok(eligible(logical, name, &ctx, &mut result));
            assert!(!result);
            assert_ok((vt.apply_pipeline_suffix_dependencies)(logical, &deps));
            assert_ok(eligible(logical, name, &ctx, &mut result));
            assert!(result);
            assert_ok((vt.evaluate_pipeline_rewrite_rule_transform)(
                logical,
                name,
                &mut ctx,
                &mut result,
            ));
            assert!(result);
            assert_ok(eligible(logical, name, &ctx, &mut result));
            assert!(!result);
            let mut clone = std::ptr::null_mut();
            assert_ok((vt.clone)(logical, &mut clone));
            (vt.destroy)(logical);
            let mut exec = std::ptr::null_mut();
            assert_ok((vt.compile)(clone, &mut exec));
            (vt.destroy)(clone);
            let mut row = std::mem::MaybeUninit::uninit();
            assert_ok(exec_get_next(exec, std::ptr::null_mut(), row.as_mut_ptr()));
            let first = row.assume_init();
            assert!(first.code == MongoExtensionGetNextResultCode::kAdvanced);
            assert!(matches!(
                first.result_document.type_,
                MongoExtensionByteContainerType::kByteBuf
            ));
            assert_eq!(
                byte_buf::take_document(first.result_document.bytes.buf).unwrap(),
                doc! {"sequence":1}
            );
            let mut row = std::mem::MaybeUninit::uninit();
            assert_ok(exec_get_next(exec, std::ptr::null_mut(), row.as_mut_ptr()));
            assert!(row.assume_init().code == MongoExtensionGetNextResultCode::kEOF);
            exec_destroy(exec);
        }
    }
}
