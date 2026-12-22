//! **Map transform** stage: parses `{$stageName: <args>}`, pulls documents from the upstream
//! executable stage, then applies a Rust `fn(&Document, &Document) -> Result<Document, String>` where
//! the second document is the stage argument object.
//!
//! Optionally, `MapStageGlobals.on_eof_no_rows` supplies a `fn(&Document) -> Result<Document, String>`
//! invoked once when upstream hits EOF before any row (empty collection), so the stage can emit
//! output from arguments alone.
//!
//! Use [`export_map_transform_stage!`](crate::export_map_transform_stage) from the crate root.

use std::cell::Cell;
use std::sync::OnceLock;

use bson::Document;

use crate::byte_buf;
use crate::expansion::{expanded_multi, expanded_single, Expansion};
use crate::host;
use crate::operation_metrics::{exec_create_metrics, exec_explain};
use crate::panics::ffi_boundary;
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
#[cfg(test)]
use crate::window::WindowSpec;
use crate::window::{WindowExec, WindowFactory};

/// Transform used when the upstream produces no documents.
pub type EmptyInputTransform = fn(&Document) -> Result<Document, String>;
/// Initialization callback; the host portal is valid only during the call.
pub type ExtensionInitializer =
    unsafe fn(*const crate::sys::MongoExtensionHostPortal) -> Result<(), String>;

type MapRow = fn(&Document, &Document) -> Result<Document, String>;

/// Stage name, parse options, and per-document callback for `export_map_transform_stage!`.
pub type MapStageGlobals = StageConfig<MapRow>;

/// Configuration shared by map, typed transform and window stages.
#[derive(Clone, Copy)]
pub struct StageConfig<T> {
    /// Stage key including the leading `$`.
    pub name: &'static str,
    /// Require an empty argument document.
    pub expect_empty: bool,
    /// Row callback or window constructor.
    pub transform: T,
    /// Emit one synthetic document if upstream reaches EOF without a row.
    pub on_eof_no_rows: Option<EmptyInputTransform>,
    /// Runs before the stage descriptor is registered.
    pub on_extension_initialized: Option<ExtensionInitializer>,
    /// Planner properties returned by the AST node.
    pub static_properties_doc: fn() -> Document,
    /// Optional expansion of the inner stage arguments.
    pub expand_from_args_doc: Option<fn(Document) -> Result<Expansion, String>>,
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum RowTransform {
    Map(MapRow),
    Typed(
        fn(Document, Document, &mut crate::StageContext) -> crate::ExtensionResult<Document>,
        crate::planner::StageHooks,
    ),
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum Transform<W> {
    Row(RowTransform),
    Window(W),
}

impl<W> Transform<W> {
    pub fn map(callback: MapRow) -> Self {
        Self::Row(RowTransform::Map(callback))
    }

    pub fn typed<T: crate::TransformStage>() -> Self {
        Self::Row(RowTransform::Typed(
            |row, args, ctx| T::transform(row, &T::parse(args)?, ctx),
            T::HOOKS,
        ))
    }
}

fn map_hooks() -> crate::planner::StageHooks {
    match map_globals().transform {
        Transform::Row(RowTransform::Typed(_, hooks)) => hooks,
        _ => crate::planner::StageHooks::DEFAULT,
    }
}

#[doc(hidden)]
pub type ExtensionConfig = StageConfig<Transform<WindowFactory>>;

static MAP_ACTIVE_STAGE: OnceLock<ExtensionConfig> = OnceLock::new();

fn map_globals() -> ExtensionConfig {
    *MAP_ACTIVE_STAGE
        .get()
        .expect("map extension globals not installed")
}

fn name_bytes() -> &'static [u8] {
    map_globals().name.as_bytes()
}

fn name_view() -> MongoExtensionByteView {
    let b = name_bytes();
    MongoExtensionByteView {
        data: b.as_ptr(),
        len: b.len() as u64,
    }
}

// --- Descriptor ---

#[repr(C)]
struct DescriptorObj {
    base: MongoExtensionAggStageDescriptor,
}

unsafe extern "C" fn desc_get_name(
    _: *const MongoExtensionAggStageDescriptor,
) -> MongoExtensionByteView {
    name_view()
}

unsafe extern "C" fn desc_get_client_type(
    _: *const MongoExtensionAggStageDescriptor,
) -> MongoExtensionClientType {
    MongoExtensionClientType::kMongoExtensionClientTypeAny
}

unsafe extern "C" fn desc_parse(
    _: *const MongoExtensionAggStageDescriptor,
    stage_bson: MongoExtensionByteView,
    out_parse: *mut *mut MongoExtensionAggStageParseNode,
) -> *mut MongoExtensionStatus {
    *out_parse = std::ptr::null_mut();
    let parsed = ffi_boundary(|| -> Result<*mut MongoExtensionAggStageParseNode, String> {
        let bytes = crate::byte_buf::bytes(&stage_bson).map_err(|e| e.to_string())?;
        let doc = Document::from_reader(bytes).map_err(|e| format!("parse bson: {e}"))?;
        let g = map_globals();
        if doc.len() != 1 {
            return Err("stage document must have exactly one field".into());
        }
        let key = doc.keys().next().unwrap();
        if key != g.name {
            return Err(format!("expected stage {}, got {key}", g.name));
        }
        let args = doc.get_document(key).map_err(|e| e.to_string())?;
        if g.expect_empty && !args.is_empty() {
            return Err("stage definition must be an empty object".into());
        }
        let mut arg_bytes = Vec::new();
        args.to_writer(&mut arg_bytes).map_err(|e| e.to_string())?;
        let p = Box::into_raw(Box::new(parse_alloc(arg_bytes)));
        Ok(p.cast::<MongoExtensionAggStageParseNode>())
    });
    match parsed {
        None => status::new_error_status(-1, "extension panic during parse"),
        Some(Err(e)) => status::new_error_status(-1, e),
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
}

fn parse_alloc(args: Vec<u8>) -> ParseObj {
    ParseObj {
        base: MongoExtensionAggStageParseNode {
            vtable: &PARSE_VTABLE,
        },
        args,
    }
}

unsafe extern "C" fn parse_destroy(p: *mut MongoExtensionAggStageParseNode) {
    if p.is_null() {
        return;
    }
    drop(Box::from_raw(p.cast::<ParseObj>()));
}

unsafe extern "C" fn parse_get_name(
    _: *const MongoExtensionAggStageParseNode,
) -> MongoExtensionByteView {
    name_view()
}

unsafe extern "C" fn parse_get_query_shape(
    p: *const MongoExtensionAggStageParseNode,
    _ctx: *const crate::sys::MongoExtensionHostQueryShapeOpts,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<ParseObj>();
    crate::planner::shape(map_globals().name, &(*this).args, map_hooks(), _ctx, out)
}

unsafe extern "C" fn parse_expand(
    p: *const MongoExtensionAggStageParseNode,
    out: *mut *mut MongoExtensionExpandedArrayContainer,
) -> *mut MongoExtensionStatus {
    *out = std::ptr::null_mut();
    let r = ffi_boundary(
        || -> Result<*mut MongoExtensionExpandedArrayContainer, String> {
            let this = p.cast::<ParseObj>();
            let args_bytes = (*this).args.clone();
            let args_doc =
                Document::from_reader(args_bytes.as_slice()).map_err(|e| e.to_string())?;
            let g = map_globals();
            if let Some(expand_fn) = g.expand_from_args_doc {
                match expand_fn(args_doc)? {
                    Expansion::SelfStage => {
                        let ast = Box::into_raw(Box::new(ast_alloc(args_bytes)))
                            .cast::<MongoExtensionAggStageAstNode>();
                        let c = Box::new(expanded_single(ast));
                        Ok(Box::into_raw(c).cast::<MongoExtensionExpandedArrayContainer>())
                    }
                    Expansion::Pipeline(docs) => {
                        let blobs = Expansion::pipeline_stage_arg_blobs(g.name, &docs)
                            .map_err(|e| e.to_string())?;
                        let mut asts: Vec<*mut MongoExtensionAggStageAstNode> =
                            Vec::with_capacity(blobs.len());
                        for b in blobs {
                            asts.push(
                                Box::into_raw(Box::new(ast_alloc(b)))
                                    .cast::<MongoExtensionAggStageAstNode>(),
                            );
                        }
                        let c = Box::new(expanded_multi(asts));
                        Ok(Box::into_raw(c).cast::<MongoExtensionExpandedArrayContainer>())
                    }
                    Expansion::WithHostIdLookup { .. } => Err(
                        "WithHostIdLookup expansion is only supported by source stages".to_string(),
                    ),
                }
            } else {
                let ast = Box::into_raw(Box::new(ast_alloc(args_bytes)))
                    .cast::<MongoExtensionAggStageAstNode>();
                let c = Box::new(expanded_single(ast));
                Ok(Box::into_raw(c).cast::<MongoExtensionExpandedArrayContainer>())
            }
        },
    );
    match r {
        None => status::new_error_status(-1, "panic during expand"),
        Some(Err(e)) => status::new_error_status(-1, e),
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
    let c = Box::into_raw(Box::new(parse_alloc((*this).args.clone())))
        .cast::<MongoExtensionAggStageParseNode>();
    *out = c;
    status::status_ok()
}

unsafe extern "C" fn parse_to_bson_for_log(
    p: *const MongoExtensionAggStageParseNode,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<ParseObj>();
    let g = map_globals();
    let args_bytes: &[u8] = unsafe { &(*this).args };
    let args = match Document::from_reader(args_bytes) {
        Ok(d) => d,
        Err(_) => {
            *out = std::ptr::null_mut();
            return status::new_error_status(-1, "log bson");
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
            status::new_error_status(-1, e.to_string())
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
}

fn ast_alloc(args: Vec<u8>) -> AstObj {
    AstObj {
        base: MongoExtensionAggStageAstNode {
            vtable: &AST_VTABLE,
        },
        args,
    }
}

unsafe extern "C" fn ast_ext_destroy(p: *mut MongoExtensionAggStageAstNode) {
    if !p.is_null() {
        drop(Box::from_raw(p.cast::<AstObj>()));
    }
}

unsafe extern "C" fn ast_get_name(
    _: *const MongoExtensionAggStageAstNode,
) -> MongoExtensionByteView {
    name_view()
}

unsafe extern "C" fn ast_get_properties(
    _: *const MongoExtensionAggStageAstNode,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    crate::stage_properties::write_properties(map_globals().static_properties_doc, out)
}

unsafe extern "C" fn ast_bind(
    p: *const MongoExtensionAggStageAstNode,
    _ctx: *const MongoExtensionCatalogContext,
    out: *mut *mut MongoExtensionLogicalAggStage,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<AstObj>();
    let logical = Box::into_raw(Box::new(logical_alloc(
        (*this).args.clone(),
        crate::source_stage::catalog_context_from_raw(_ctx),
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
    let n = Box::into_raw(Box::new(ast_alloc((*this).args.clone())))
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
    catalog: Option<crate::CatalogContext>,
    args: Vec<u8>,
}

fn logical_alloc(args: Vec<u8>, catalog: Option<crate::CatalogContext>) -> LogicalObj {
    LogicalObj {
        catalog,
        base: MongoExtensionLogicalAggStage {
            vtable: &LOGICAL_VTABLE,
        },
        args,
    }
}

unsafe extern "C" fn log_destroy(p: *mut MongoExtensionLogicalAggStage) {
    if p.is_null() {
        return;
    }
    drop(Box::from_raw(p.cast::<LogicalObj>()));
}

unsafe extern "C" fn log_get_name(
    _: *const MongoExtensionLogicalAggStage,
) -> MongoExtensionByteView {
    name_view()
}

unsafe extern "C" fn log_serialize(
    p: *const MongoExtensionLogicalAggStage,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let g = map_globals();
    let args_bytes: &[u8] = unsafe { &(*this).args };
    let args = match Document::from_reader(args_bytes) {
        Ok(d) => d,
        Err(_) => {
            *out = std::ptr::null_mut();
            return status::new_error_status(-1, "serialize");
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
            status::new_error_status(-1, e.to_string())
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
    *out = std::ptr::null_mut();
    let mut exec = match map_globals().transform {
        Transform::Row(callback) => exec_alloc((*this).args.clone(), Transform::Row(callback)),
        Transform::Window(factory) => match ffi_boundary(|| {
            let args = Document::from_reader((*this).args.as_slice()).map_err(|e| e.to_string())?;
            factory(args)
        }) {
            Some(Ok(spec)) => exec_alloc(Vec::new(), Transform::Window(WindowExec::new(spec))),
            Some(Err(e)) => return status::new_error_status(-1, e),
            None => return status::new_error_status(-1, "panic during window initialization"),
        },
    };
    exec.catalog = (*this).catalog.clone();
    *out = Box::into_raw(Box::new(exec)).cast();
    status::status_ok()
}

unsafe extern "C" fn log_dpl(
    _: *const MongoExtensionLogicalAggStage,
    out: *mut *mut MongoExtensionDistributedPlanLogic,
) -> *mut MongoExtensionStatus {
    *out = std::ptr::null_mut();
    status::status_ok()
}

unsafe extern "C" fn log_clone(
    p: *const MongoExtensionLogicalAggStage,
    out: *mut *mut MongoExtensionLogicalAggStage,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let n = Box::into_raw(Box::new(logical_alloc(
        (*this).args.clone(),
        (*this).catalog.clone(),
    )))
    .cast::<MongoExtensionLogicalAggStage>();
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
    let hooks = map_hooks();
    crate::planner::precondition(&(*this).args, hooks, name, ctx, result)
}

unsafe extern "C" fn log_rewrite_transform(
    p: *mut MongoExtensionLogicalAggStage,
    name: MongoExtensionByteView,
    ctx: *mut MongoExtensionPipelineRewriteContext,
    result: *mut bool,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<LogicalObj>();
    let hooks = map_hooks();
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
    let hooks = map_hooks();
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

// --- Exec (map over upstream) ---

unsafe fn document_from_byte_container(
    c: &MongoExtensionByteContainer,
) -> Result<Document, String> {
    let view = match c.type_ {
        MongoExtensionByteContainerType::kByteView => c.bytes.view,
        MongoExtensionByteContainerType::kByteBuf => {
            let buf = c.bytes.buf;
            if buf.is_null() {
                return Err("null bytebuf in result_document".into());
            }
            ((*(*buf).vtable).get_view)(buf)
        }
    };
    let bytes = byte_buf::bytes(&view).map_err(|e| e.to_string())?;
    Document::from_reader(bytes).map_err(|e| format!("decode result_document: {e}"))
}

pub(crate) fn empty_byte_container() -> MongoExtensionByteContainer {
    MongoExtensionByteContainer {
        type_: MongoExtensionByteContainerType::kByteView,
        bytes: MongoExtensionByteContainerBytes {
            view: MongoExtensionByteView {
                data: std::ptr::null(),
                len: 0,
            },
        },
    }
}

/// Destroys a `kByteBuf` whose ownership the upstream stage transferred to this stage.
fn release_byte_container(c: MongoExtensionByteContainer) {
    if c.type_ == MongoExtensionByteContainerType::kByteBuf {
        unsafe {
            let buf = c.bytes.buf;
            if !buf.is_null() {
                ((*(*buf).vtable).destroy)(buf);
            }
        }
    }
}

/// Destroys upstream-owned `kByteBuf` metadata and clears it; borrowed views stay untouched.
unsafe fn release_owned_metadata(res: *mut MongoExtensionGetNextResult) {
    if (*res).result_metadata.type_ == MongoExtensionByteContainerType::kByteBuf {
        release_byte_container(std::mem::replace(
            &mut (*res).result_metadata,
            empty_byte_container(),
        ));
    }
}

#[repr(C)]
struct ExecObj {
    base: MongoExtensionExecAggStage,
    args: Vec<u8>,
    source: *mut MongoExtensionExecAggStage,
    transform: Transform<WindowExec>,
    catalog: Option<crate::CatalogContext>,
    saw_upstream_advanced: Cell<bool>,
    emitted_eof_synthetic: Cell<bool>,
}

fn exec_alloc(args: Vec<u8>, transform: Transform<WindowExec>) -> ExecObj {
    ExecObj {
        base: MongoExtensionExecAggStage {
            vtable: &EXEC_VTABLE,
        },
        args,
        source: std::ptr::null_mut(),
        transform,
        catalog: None,
        saw_upstream_advanced: Cell::new(false),
        emitted_eof_synthetic: Cell::new(false),
    }
}

unsafe extern "C" fn exec_destroy(p: *mut MongoExtensionExecAggStage) {
    if p.is_null() {
        return;
    }
    drop(Box::from_raw(p.cast::<ExecObj>()));
}

unsafe extern "C" fn exec_get_next(
    p: *mut MongoExtensionExecAggStage,
    ctx: *mut MongoExtensionQueryExecutionContext,
    res: *mut MongoExtensionGetNextResult,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<ExecObj>();
    let src = (*this).source;
    let callback = match &mut (*this).transform {
        Transform::Row(callback) => *callback,
        Transform::Window(window) => {
            return match ffi_boundary(|| window.next(src, ctx, res, p, &(*this).catalog)) {
                Some(Ok(st)) => st,
                Some(Err(e)) => {
                    window.stop();
                    e.into_raw_status()
                }
                None => {
                    window.stop();
                    status::new_error_status(-1, "panic during bounded window execution")
                }
            }
        }
    };
    if src.is_null() {
        (*res).code = MongoExtensionGetNextResultCode::kEOF;
        let empty_view = MongoExtensionByteView {
            data: std::ptr::null(),
            len: 0,
        };
        (*res).result_document = MongoExtensionByteContainer {
            type_: MongoExtensionByteContainerType::kByteView,
            bytes: MongoExtensionByteContainerBytes { view: empty_view },
        };
        (*res).result_metadata = MongoExtensionByteContainer {
            type_: MongoExtensionByteContainerType::kByteView,
            bytes: MongoExtensionByteContainerBytes { view: empty_view },
        };
        return status::status_ok();
    }
    let vt = (*src).vtable;
    let st = ((*vt).get_next)(src, ctx, res);
    if let Err(st) = status::check_upstream(st) {
        return st;
    }

    if (*res).code == MongoExtensionGetNextResultCode::kAdvanced {
        (*this).saw_upstream_advanced.set(true);
        let upstream_doc = std::mem::replace(&mut (*res).result_document, empty_byte_container());
        let row = document_from_byte_container(&upstream_doc);
        release_byte_container(upstream_doc);
        let mapped = ffi_boundary(|| -> crate::ExtensionResult<()> {
            let row = row.map_err(crate::ExtensionError::FailedToParse)?;
            let args_bytes: &[u8] = &(*this).args;
            let args = Document::from_reader(args_bytes)
                .map_err(|e| crate::ExtensionError::FailedToParse(e.to_string()))?;
            let out = match callback {
                RowTransform::Map(transform) => {
                    transform(&row, &args).map_err(crate::ExtensionError::Runtime)?
                }
                RowTransform::Typed(transform, _) => {
                    let mut context =
                        crate::StageContext::for_exec(&ctx, p, (*this).catalog.as_ref())?;
                    transform(row, args, &mut context)?
                }
            };
            let raw = byte_buf::from_bson(&out)
                .map_err(|e| crate::ExtensionError::Runtime(e.to_string()))?;
            (*res).result_document = MongoExtensionByteContainer {
                type_: MongoExtensionByteContainerType::kByteBuf,
                bytes: MongoExtensionByteContainerBytes { buf: raw },
            };
            Ok(())
        });
        if !matches!(mapped, Some(Ok(()))) {
            release_owned_metadata(res);
        }
        return match mapped {
            None => status::new_error_status(-1, "panic during map transform"),
            Some(Err(e)) => e.into_raw_status(),
            Some(Ok(())) => status::status_ok(),
        };
    }

    if (*res).code == MongoExtensionGetNextResultCode::kEOF
        && !(*this).saw_upstream_advanced.get()
        && !(*this).emitted_eof_synthetic.get()
    {
        if let Some(on_eof) = map_globals().on_eof_no_rows {
            let synth = ffi_boundary(
                || -> Result<*mut crate::sys::MongoExtensionByteBuf, String> {
                    let args_bytes: &[u8] = &(*this).args;
                    let args = Document::from_reader(args_bytes).map_err(|e| e.to_string())?;
                    let out = on_eof(&args)?;
                    byte_buf::from_bson(&out).map_err(|e| e.to_string())
                },
            );
            release_owned_metadata(res);
            return match synth {
                None => status::new_error_status(-1, "panic during on_eof_no_rows"),
                Some(Err(e)) => status::new_error_status(-1, e),
                Some(Ok(raw)) => {
                    (*this).emitted_eof_synthetic.set(true);
                    (*res).code = MongoExtensionGetNextResultCode::kAdvanced;
                    (*res).result_document = MongoExtensionByteContainer {
                        type_: MongoExtensionByteContainerType::kByteBuf,
                        bytes: MongoExtensionByteContainerBytes { buf: raw },
                    };
                    (*res).result_metadata = empty_byte_container();
                    status::status_ok()
                }
            };
        }
    }

    status::status_ok()
}

unsafe extern "C" fn exec_get_name(_: *const MongoExtensionExecAggStage) -> MongoExtensionByteView {
    name_view()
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
    exec.saw_upstream_advanced.set(false);
    exec.emitted_eof_synthetic.set(false);
    if let Transform::Window(window) = &mut exec.transform {
        window.reset();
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
    descriptor: DescriptorObj,
}

static EXTENSION_OBJ_ADDR: OnceLock<usize> = OnceLock::new();

unsafe extern "C" fn ext_init(
    _: *const MongoExtension,
    portal: *const crate::sys::MongoExtensionHostPortal,
) -> *mut MongoExtensionStatus {
    let r = ffi_boundary(|| -> crate::ExtensionResult<()> {
        unsafe {
            host::cache_extension_options_from_portal(portal);
        }
        let mg = map_globals();
        if let Some(init) = mg.on_extension_initialized {
            unsafe { init(portal).map_err(crate::ExtensionError::Runtime)? };
        }
        let ext = EXTENSION_OBJ_ADDR.get().copied().ok_or_else(|| {
            crate::ExtensionError::Runtime("extension object not installed".into())
        })? as *const ExtensionObj;
        map_hooks().register(portal, mg.name, std::ptr::addr_of!((*ext).descriptor.base))
    });
    match r {
        None => status::new_error_status(-1, "panic during extension initialize"),
        Some(Err(e)) => e.into_raw_status(),
        Some(Ok(())) => status::status_ok(),
    }
}

static EXTENSION_VTABLE: MongoExtensionVTable = MongoExtensionVTable {
    initialize: ext_init,
};

/// Register a plain per-document map stage through the extension entry point.
///
/// # Safety
/// Non-null host services must satisfy the MongoDB lifetime/callback contract;
/// non-null `extension_out` must be aligned and writable for one pointer.
pub unsafe fn get_map_extension_impl(
    globals: MapStageGlobals,
    version: crate::sys::MongoExtensionAPIVersion,
    host_services: *const crate::sys::MongoExtensionHostServices,
    extension_out: *mut *const MongoExtension,
) -> *mut MongoExtensionStatus {
    let config = StageConfig {
        name: globals.name,
        expect_empty: globals.expect_empty,
        transform: Transform::map(globals.transform),
        on_eof_no_rows: globals.on_eof_no_rows,
        on_extension_initialized: globals.on_extension_initialized,
        static_properties_doc: globals.static_properties_doc,
        expand_from_args_doc: globals.expand_from_args_doc,
    };
    get_configured_extension(config, version, host_services, extension_out)
}

/// # Safety
/// The host pointers must satisfy the contract of [`get_map_extension_impl`].
#[doc(hidden)]
pub unsafe fn get_configured_extension(
    globals: ExtensionConfig,
    version: crate::sys::MongoExtensionAPIVersion,
    host_services: *const crate::sys::MongoExtensionHostServices,
    extension_out: *mut *const MongoExtension,
) -> *mut MongoExtensionStatus {
    if host_services.is_null() || extension_out.is_null() {
        return status::new_error_status(-1, "null parameter to get_mongodb_extension");
    }
    if !supports_selected_version(version) {
        return status::new_error_status(-1, "incompatible extension API version");
    }
    host::set_host_services(host_services);
    let _ = MAP_ACTIVE_STAGE.get_or_init(|| globals);
    let addr = *EXTENSION_OBJ_ADDR.get_or_init(|| {
        let p = Box::into_raw(Box::new(ExtensionObj {
            base: MongoExtension {
                vtable: &EXTENSION_VTABLE,
                version: EXTENSION_API_VERSION,
            },
            descriptor: DescriptorObj {
                base: MongoExtensionAggStageDescriptor {
                    vtable: &DESCRIPTOR_VTABLE,
                },
            },
        }));
        p as usize
    });
    let obj = addr as *const ExtensionObj;
    *extension_out = std::ptr::addr_of!((*obj).base);
    status::status_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{
        MongoExtensionByteBuf, MongoExtensionByteBufVTable, MONGO_EXTENSION_STATUS_OK,
    };
    use bson::doc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn tag_row(row: &Document, _: &Document) -> Result<Document, String> {
        if row.get_bool("fail").unwrap_or(false) {
            return Err("transform rejected row".into());
        }
        if row.get_bool("panic").unwrap_or(false) {
            panic!("transform panicked");
        }
        let mut out = row.clone();
        out.insert("mapped", true);
        Ok(out)
    }

    fn generate_from_args(args: &Document) -> Result<Document, String> {
        if args.get_bool("fail").unwrap_or(false) {
            return Err("generator rejected args".into());
        }
        Ok(doc! { "generated": true })
    }

    fn install_globals() {
        let _ = MAP_ACTIVE_STAGE.get_or_init(|| StageConfig {
            name: "$leakProbe",
            expect_empty: false,
            transform: Transform::map(tag_row),
            on_eof_no_rows: Some(generate_from_args),
            on_extension_initialized: None,
            static_properties_doc: crate::stage_properties::default_map_stage_static_properties,
            expand_from_args_doc: None,
        });
    }

    #[repr(C)]
    struct CountedBuf {
        base: MongoExtensionByteBuf,
        data: Vec<u8>,
        destroyed: Arc<AtomicUsize>,
    }

    unsafe extern "C" fn counted_destroy(p: *mut MongoExtensionByteBuf) {
        let b = Box::from_raw(p.cast::<CountedBuf>());
        b.destroyed.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn counted_view(p: *const MongoExtensionByteBuf) -> MongoExtensionByteView {
        let d = &(*p.cast::<CountedBuf>()).data;
        MongoExtensionByteView {
            data: d.as_ptr(),
            len: d.len() as u64,
        }
    }

    static COUNTED_VTABLE: MongoExtensionByteBufVTable = MongoExtensionByteBufVTable {
        destroy: counted_destroy,
        get_view: counted_view,
    };

    fn counted_buf(data: Vec<u8>, destroyed: &Arc<AtomicUsize>) -> *mut MongoExtensionByteBuf {
        Box::into_raw(Box::new(CountedBuf {
            base: MongoExtensionByteBuf {
                vtable: &COUNTED_VTABLE,
            },
            data,
            destroyed: Arc::clone(destroyed),
        }))
        .cast()
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Meta {
        Owned,
        Borrowed,
    }

    /// Upstream that emits one result: `row` bytes as an owned `kByteBuf` (or `kEOF` when
    /// `None`), plus `$vectorSearchScore` metadata that is either owned or borrowed.
    #[repr(C)]
    struct FakeUpstream {
        base: MongoExtensionExecAggStage,
        events: std::collections::VecDeque<MongoExtensionGetNextResultCode>,
        row: Option<Vec<u8>>,
        meta: Meta,
        meta_bytes: Vec<u8>,
        doc_frees: Arc<AtomicUsize>,
        meta_frees: Arc<AtomicUsize>,
    }

    fn meta_doc() -> Document {
        doc! { "$vectorSearchScore": 0.5 }
    }

    unsafe extern "C" fn upstream_get_next(
        p: *mut MongoExtensionExecAggStage,
        _: *mut MongoExtensionQueryExecutionContext,
        res: *mut MongoExtensionGetNextResult,
    ) -> *mut MongoExtensionStatus {
        let this = &mut *p.cast::<FakeUpstream>();
        if let Some(code) = this.events.pop_front() {
            if code != MongoExtensionGetNextResultCode::kAdvanced {
                res.write(MongoExtensionGetNextResult {
                    code,
                    result_document: empty_byte_container(),
                    result_metadata: empty_byte_container(),
                });
                return status::status_ok();
            }
        }
        match &this.row {
            Some(bytes) => {
                (*res).code = MongoExtensionGetNextResultCode::kAdvanced;
                (*res).result_document = MongoExtensionByteContainer {
                    type_: MongoExtensionByteContainerType::kByteBuf,
                    bytes: MongoExtensionByteContainerBytes {
                        buf: counted_buf(bytes.clone(), &this.doc_frees),
                    },
                };
            }
            None => {
                (*res).code = MongoExtensionGetNextResultCode::kEOF;
                (*res).result_document = empty_byte_container();
            }
        }
        (*res).result_metadata = match this.meta {
            Meta::Owned => MongoExtensionByteContainer {
                type_: MongoExtensionByteContainerType::kByteBuf,
                bytes: MongoExtensionByteContainerBytes {
                    buf: counted_buf(this.meta_bytes.clone(), &this.meta_frees),
                },
            },
            Meta::Borrowed => MongoExtensionByteContainer {
                type_: MongoExtensionByteContainerType::kByteView,
                bytes: MongoExtensionByteContainerBytes {
                    view: MongoExtensionByteView {
                        data: this.meta_bytes.as_ptr(),
                        len: this.meta_bytes.len() as u64,
                    },
                },
            },
        };
        status::status_ok()
    }

    static UPSTREAM_VTABLE: MongoExtensionExecAggStageVTable = MongoExtensionExecAggStageVTable {
        get_next: upstream_get_next,
        ..EXEC_VTABLE
    };

    struct Pulled {
        code: i32,
        document: Option<Document>,
        metadata: Option<Document>,
        doc_frees: usize,
        /// Metadata buffers destroyed by the stage, before the caller releases what it received.
        meta_frees: usize,
    }

    /// Reads the container as a caller would, destroying it when the caller owns it.
    unsafe fn take_container(c: &MongoExtensionByteContainer) -> Option<Document> {
        let doc = match c.type_ {
            MongoExtensionByteContainerType::kByteBuf => {
                let buf = c.bytes.buf;
                let view = ((*(*buf).vtable).get_view)(buf);
                let d =
                    Document::from_reader(std::slice::from_raw_parts(view.data, view.len as usize))
                        .unwrap();
                ((*(*buf).vtable).destroy)(buf);
                d
            }
            MongoExtensionByteContainerType::kByteView => {
                let view = c.bytes.view;
                if view.data.is_null() || view.len == 0 {
                    return None;
                }
                Document::from_reader(std::slice::from_raw_parts(view.data, view.len as usize))
                    .unwrap()
            }
        };
        Some(doc)
    }

    /// Pulls one result through the map stage built with `args` on top of a fake upstream.
    unsafe fn pull(row: Option<Vec<u8>>, meta: Meta, args: Document) -> Pulled {
        install_globals();
        let doc_frees = Arc::new(AtomicUsize::new(0));
        let meta_frees = Arc::new(AtomicUsize::new(0));
        let mut upstream = FakeUpstream {
            base: MongoExtensionExecAggStage {
                vtable: &UPSTREAM_VTABLE,
            },
            events: Default::default(),
            row,
            meta,
            meta_bytes: bson::to_vec(&meta_doc()).unwrap(),
            doc_frees: Arc::clone(&doc_frees),
            meta_frees: Arc::clone(&meta_frees),
        };
        let exec = Box::into_raw(Box::new(exec_alloc(
            bson::to_vec(&args).unwrap(),
            Transform::map(tag_row),
        )))
        .cast::<MongoExtensionExecAggStage>();
        let st = exec_set_source(exec, std::ptr::addr_of_mut!(upstream).cast());
        ((*(*st).vtable).destroy)(st);
        let mut res = std::mem::MaybeUninit::<MongoExtensionGetNextResult>::uninit();
        let st = exec_get_next(exec, std::ptr::null_mut(), res.as_mut_ptr());
        let code = ((*(*st).vtable).get_code)(st);
        ((*(*st).vtable).destroy)(st);
        let res = res.assume_init();
        let stage_meta_frees = meta_frees.load(Ordering::SeqCst);
        let document = if code == MONGO_EXTENSION_STATUS_OK {
            take_container(&res.result_document)
        } else {
            None
        };
        let metadata = take_container(&res.result_metadata);
        exec_destroy(exec);
        Pulled {
            code,
            document,
            metadata,
            doc_frees: doc_frees.load(Ordering::SeqCst),
            meta_frees: stage_meta_frees,
        }
    }

    unsafe fn pull_row(row: Document, meta: Meta) -> Pulled {
        pull(Some(bson::to_vec(&row).unwrap()), meta, doc! {})
    }

    unsafe fn window_pull(
        exec: *mut MongoExtensionExecAggStage,
    ) -> (i32, MongoExtensionGetNextResultCode, Option<Document>) {
        window_pull_with_ctx(exec, std::ptr::null_mut())
    }

    unsafe fn window_pull_with_ctx(
        exec: *mut MongoExtensionExecAggStage,
        ctx: *mut MongoExtensionQueryExecutionContext,
    ) -> (i32, MongoExtensionGetNextResultCode, Option<Document>) {
        let mut res = std::mem::MaybeUninit::uninit();
        let st = exec_get_next(exec, ctx, res.as_mut_ptr());
        let code = ((*(*st).vtable).get_code)(st);
        ((*(*st).vtable).destroy)(st);
        let res = res.assume_init();
        take_container(&res.result_metadata);
        (code, res.code, take_container(&res.result_document))
    }

    #[test]
    fn window_finish_receives_bound_stage_context_and_propagates_host_error_code() {
        use crate::sys::{MongoExtensionQueryExecutionContextVTable, MongoExtensionStatus};
        const INTERRUPTED: i32 = 11601;
        const DEADLINE_MS: i64 = 123_456_789;

        unsafe extern "C" fn killed(
            _: *const MongoExtensionQueryExecutionContext,
            query_status: *mut MongoExtensionStatus,
        ) -> *mut MongoExtensionStatus {
            let vt = (*query_status).vtable;
            ((*vt).set_code)(query_status, INTERRUPTED);
            let reason = b"operation was interrupted";
            let ret = ((*vt).set_reason)(
                query_status,
                MongoExtensionByteView {
                    data: reason.as_ptr(),
                    len: reason.len() as u64,
                },
            );
            ((*(*ret).vtable).destroy)(ret);
            status::status_ok()
        }

        unsafe extern "C" fn fixed_deadline(
            _: *const MongoExtensionQueryExecutionContext,
            out: *mut i64,
        ) -> *mut MongoExtensionStatus {
            *out = DEADLINE_MS;
            status::status_ok()
        }

        let vtable = MongoExtensionQueryExecutionContextVTable {
            check_for_interrupt: killed,
            get_metrics: crate::operation_metrics::TestQuery::get,
            get_deadline_timestamp_ms: fixed_deadline,
            get_host_metrics: None,
            set_batch_size: None,
        };
        let mut upstream = FakeUpstream {
            base: MongoExtensionExecAggStage {
                vtable: &UPSTREAM_VTABLE,
            },
            row: Some(bson::to_vec(&doc! {"i": 1}).unwrap()),
            events: [
                MongoExtensionGetNextResultCode::kAdvanced,
                MongoExtensionGetNextResultCode::kEOF,
            ]
            .into_iter()
            .collect(),
            meta: Meta::Owned,
            meta_bytes: bson::to_vec(&meta_doc()).unwrap(),
            doc_frees: Arc::default(),
            meta_frees: Arc::default(),
        };
        let mut exec = exec_alloc(
            Vec::new(),
            Transform::Window(WindowExec::new(WindowSpec {
                limit: 10,
                max_bytes: 1024,
                finish: Box::new(|rows, ctx| {
                    assert_eq!(ctx.deadline_timestamp_ms()?, Some(DEADLINE_MS));
                    ctx.metrics().inc("finished", 1);
                    ctx.check_interrupt()?;
                    Ok(rows)
                }),
            })),
        );
        exec.source = std::ptr::addr_of_mut!(upstream).cast();

        let ptr = std::ptr::addr_of_mut!(exec).cast();
        let mut query = unsafe { crate::operation_metrics::TestQuery::new(ptr) };
        query.base.vtable = &vtable;
        let (code, _, _) = unsafe { window_pull_with_ctx(ptr, query.ptr()) };
        unsafe {
            let mut buf = std::ptr::null_mut();
            status::consume(((*(*query.metrics).vtable).serialize)(
                query.metrics,
                &mut buf,
            ))
            .unwrap();
            assert_eq!(
                byte_buf::take_document(buf).unwrap(),
                doc! {"finished":1i64}
            );
        }
        assert_eq!(code, INTERRUPTED);
        assert_eq!(upstream.doc_frees.load(Ordering::SeqCst), 1);
        assert_eq!(upstream.meta_frees.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn window_retains_partial_input_across_pause_and_finishes_at_eof() {
        use MongoExtensionGetNextResultCode::*;
        let mut upstream = FakeUpstream {
            base: MongoExtensionExecAggStage {
                vtable: &UPSTREAM_VTABLE,
            },
            row: Some(bson::to_vec(&doc! {"i":1}).unwrap()),
            events: [kAdvanced, kPauseExecution, kEOF].into_iter().collect(),
            meta: Meta::Borrowed,
            meta_bytes: bson::to_vec(&meta_doc()).unwrap(),
            doc_frees: Arc::default(),
            meta_frees: Arc::default(),
        };
        let mut exec = exec_alloc(
            Vec::new(),
            Transform::Window(WindowExec::new(WindowSpec {
                limit: 10,
                max_bytes: 1024,
                finish: Box::new(|rows, _| Ok(rows)),
            })),
        );
        exec.source = std::ptr::addr_of_mut!(upstream).cast();

        let ptr = std::ptr::addr_of_mut!(exec).cast();
        unsafe {
            assert!(window_pull(ptr).1 == kPauseExecution);
            assert_eq!(window_pull(ptr).2, Some(doc! {"i":1}));
            assert!(window_pull(ptr).1 == kEOF);
        }
        assert_eq!(upstream.doc_frees.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn window_errors_release_buffers_and_do_not_pull_again_until_reopen() {
        for (max_bytes, should_panic) in [(1, false), (1024, true)] {
            let mut source = FakeUpstream {
                base: MongoExtensionExecAggStage {
                    vtable: &UPSTREAM_VTABLE,
                },
                events: Default::default(),
                row: Some(bson::to_vec(&doc! {"i":1}).unwrap()),
                meta: Meta::Owned,
                meta_bytes: bson::to_vec(&meta_doc()).unwrap(),
                doc_frees: Arc::default(),
                meta_frees: Arc::default(),
            };
            let mut exec = exec_alloc(
                Vec::new(),
                Transform::Window(WindowExec::new(WindowSpec {
                    limit: 1,
                    max_bytes,
                    finish: Box::new(move |rows, _| {
                        assert!(!should_panic, "panic inside user callback");
                        Ok(rows)
                    }),
                })),
            );
            exec.source = std::ptr::addr_of_mut!(source).cast();

            let ptr = std::ptr::addr_of_mut!(exec).cast();
            unsafe {
                assert_ne!(window_pull(ptr).0, MONGO_EXTENSION_STATUS_OK);
                let _ = window_pull(ptr);
                assert_eq!(source.doc_frees.load(Ordering::SeqCst), 1);
                assert_eq!(source.meta_frees.load(Ordering::SeqCst), 1);
                (EXEC_VTABLE.reopen)(ptr);
                assert_ne!(window_pull(ptr).0, MONGO_EXTENSION_STATUS_OK);
                assert_eq!(source.doc_frees.load(Ordering::SeqCst), 2);
            }
        }
    }

    #[test]
    fn bounded_window_stops_pulling_and_preserves_owned_metadata() {
        let frees = Arc::new(AtomicUsize::new(0));
        let mut upstream = FakeUpstream {
            base: MongoExtensionExecAggStage {
                vtable: &UPSTREAM_VTABLE,
            },
            events: Default::default(),
            row: Some(bson::to_vec(&doc! {"n": 1}).unwrap()),
            meta: Meta::Owned,
            meta_bytes: bson::to_vec(&meta_doc()).unwrap(),
            doc_frees: frees.clone(),
            meta_frees: Arc::new(AtomicUsize::new(0)),
        };
        let mut exec = exec_alloc(
            Vec::new(),
            Transform::Window(WindowExec::new(WindowSpec {
                limit: 2,
                max_bytes: 1024,
                finish: Box::new(|rows, _| Ok(rows)),
            })),
        );

        exec.source = std::ptr::addr_of_mut!(upstream).cast();
        unsafe {
            for expected in [true, true, false, false] {
                let mut res = std::mem::MaybeUninit::uninit();
                let status = exec_get_next(
                    std::ptr::addr_of_mut!(exec).cast(),
                    std::ptr::null_mut(),
                    res.as_mut_ptr(),
                );
                assert_eq!(
                    ((*(*status).vtable).get_code)(status),
                    MONGO_EXTENSION_STATUS_OK
                );
                ((*(*status).vtable).destroy)(status);
                let res = res.assume_init();
                assert_eq!(
                    take_container(&res.result_document),
                    expected.then(|| doc! {"n":1})
                );
                assert_eq!(
                    take_container(&res.result_metadata),
                    expected.then(meta_doc)
                );
            }
        }
        assert_eq!(frees.load(Ordering::SeqCst), 2);
        assert_eq!(upstream.meta_frees.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn mapped_row_releases_upstream_owned_buffer() {
        let r = unsafe { pull_row(doc! { "_id": 1 }, Meta::Borrowed) };
        assert_eq!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.document, Some(doc! { "_id": 1, "mapped": true }));
        assert_eq!(
            r.doc_frees, 1,
            "upstream kByteBuf must be destroyed exactly once"
        );
    }

    #[test]
    fn failed_transform_releases_upstream_owned_buffer() {
        let r = unsafe { pull_row(doc! { "_id": 2, "fail": true }, Meta::Borrowed) };
        assert_ne!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.document, None);
        assert_eq!(
            r.doc_frees, 1,
            "upstream kByteBuf must be destroyed on errors too"
        );
    }

    #[test]
    fn mapped_row_hands_owned_metadata_to_caller() {
        let r = unsafe { pull_row(doc! { "_id": 3 }, Meta::Owned) };
        assert_eq!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.meta_frees, 0, "stage must not free metadata it passes on");
        assert_eq!(r.metadata, Some(meta_doc()));
    }

    #[test]
    fn failed_transform_releases_owned_metadata() {
        let r = unsafe { pull_row(doc! { "_id": 4, "fail": true }, Meta::Owned) };
        assert_ne!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.meta_frees, 1);
        assert_eq!(
            r.metadata, None,
            "released metadata must not be left in the result"
        );
    }

    #[test]
    fn undecodable_row_releases_owned_metadata() {
        let r = unsafe { pull(Some(vec![1, 2, 3]), Meta::Owned, doc! {}) };
        assert_ne!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.meta_frees, 1);
        assert_eq!(r.metadata, None);
    }

    #[test]
    fn panicking_transform_releases_owned_metadata() {
        let r = unsafe { pull_row(doc! { "_id": 5, "panic": true }, Meta::Owned) };
        assert_ne!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.meta_frees, 1);
        assert_eq!(r.metadata, None);
    }

    #[test]
    fn failed_transform_leaves_borrowed_metadata_alone() {
        let r = unsafe { pull_row(doc! { "_id": 6, "fail": true }, Meta::Borrowed) };
        assert_ne!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.metadata, Some(meta_doc()));
    }

    #[test]
    fn synthetic_eof_row_releases_owned_metadata() {
        let r = unsafe { pull(None, Meta::Owned, doc! {}) };
        assert_eq!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.document, Some(doc! { "generated": true }));
        assert_eq!(r.meta_frees, 1);
        assert_eq!(r.metadata, None);
    }

    #[test]
    fn failed_synthetic_eof_releases_owned_metadata() {
        let r = unsafe { pull(None, Meta::Owned, doc! { "fail": true }) };
        assert_ne!(r.code, MONGO_EXTENSION_STATUS_OK);
        assert_eq!(r.meta_frees, 1);
        assert_eq!(r.metadata, None);
    }

    #[test]
    fn reopen_clears_previous_advanced() {
        let mut exec = exec_alloc(Vec::new(), Transform::map(tag_row));
        exec.saw_upstream_advanced.set(true);
        unsafe {
            let st = exec_reset(std::ptr::addr_of_mut!(exec).cast());
            ((*(*st).vtable).destroy)(st);
        }
        assert!(!exec.saw_upstream_advanced.get());
    }
    #[test]
    fn reopen_allows_new_synthetic_row() {
        let mut exec = exec_alloc(Vec::new(), Transform::map(tag_row));
        exec.emitted_eof_synthetic.set(true);
        unsafe {
            let st = exec_reset(std::ptr::addr_of_mut!(exec).cast());
            ((*(*st).vtable).destroy)(st);
        }
        assert!(!exec.emitted_eof_synthetic.get());
    }
    #[test]
    fn map_rejects_extra_fields() {
        install_globals();
        let bytes = bson::to_vec(&doc! {"$leakProbe": {}, "extra": 1}).unwrap();
        unsafe {
            let mut out = std::ptr::null_mut();
            let st = desc_parse(
                std::ptr::null(),
                MongoExtensionByteView {
                    data: bytes.as_ptr(),
                    len: bytes.len() as u64,
                },
                &mut out,
            );
            let code = ((*(*st).vtable).get_code)(st);
            ((*(*st).vtable).destroy)(st);
            assert_ne!(code, MONGO_EXTENSION_STATUS_OK);
            assert!(out.is_null());
        }
    }

    #[test]
    fn typed_transform_receives_query_and_writes_metrics() {
        use crate::sys::MongoExtensionQueryExecutionContextVTable;
        unsafe extern "C" fn deadline(
            _: *const MongoExtensionQueryExecutionContext,
            out: *mut i64,
        ) -> *mut MongoExtensionStatus {
            *out = 42;
            status::status_ok()
        }
        unsafe extern "C" fn interrupt(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionStatus,
        ) -> *mut MongoExtensionStatus {
            status::new_error_status(99, "interrupted")
        }
        let vt = MongoExtensionQueryExecutionContextVTable {
            check_for_interrupt: interrupt,
            get_metrics: crate::operation_metrics::TestQuery::get,
            get_deadline_timestamp_ms: deadline,
            get_host_metrics: None,
            set_batch_size: None,
        };

        install_globals();
        let mut upstream = FakeUpstream {
            base: MongoExtensionExecAggStage {
                vtable: &UPSTREAM_VTABLE,
            },
            row: Some(bson::to_vec(&doc! {"x":1}).unwrap()),
            events: Default::default(),
            meta: Meta::Owned,
            meta_bytes: bson::to_vec(&meta_doc()).unwrap(),
            doc_frees: Arc::default(),
            meta_frees: Arc::default(),
        };
        struct Probe;
        impl crate::TransformStage for Probe {
            const NAME: &'static str = "$probe";
            type Args = Document;
            fn parse(args: Document) -> crate::ExtensionResult<Document> {
                Ok(args)
            }
            fn transform(
                row: Document,
                _: &Document,
                ctx: &mut crate::StageContext,
            ) -> crate::ExtensionResult<Document> {
                let deadline = ctx.deadline_timestamp_ms()?.unwrap();
                ctx.metrics().inc("deadline", deadline);
                ctx.check_interrupt()?;
                Ok(row)
            }
        }
        let mut exec = exec_alloc(bson::to_vec(&doc! {}).unwrap(), Transform::typed::<Probe>());
        exec.source = std::ptr::addr_of_mut!(upstream).cast();
        let p = std::ptr::addr_of_mut!(exec).cast();
        unsafe {
            let mut q = crate::operation_metrics::TestQuery::new(p);
            q.base.vtable = &vt;
            let m = q.metrics;
            let (code, _, _) = window_pull_with_ctx(p, q.ptr());
            let mut buf = std::ptr::null_mut();
            let st = ((*(*m).vtable).serialize)(m, &mut buf);
            ((*(*st).vtable).destroy)(st);
            let v = ((*(*buf).vtable).get_view)(buf);
            let doc =
                Document::from_reader(std::slice::from_raw_parts(v.data, v.len as usize)).unwrap();
            ((*(*buf).vtable).destroy)(buf);

            assert_eq!(code, 99);
            assert_eq!(doc, doc! {"deadline":42i64});
        }
    }

    #[test]
    fn malformed_host_buffer_destroyed_once() {
        let frees = Arc::default();
        let buf = counted_buf(vec![1, 2], &frees);
        assert!(unsafe { byte_buf::take_document(buf) }.is_err());
        assert_eq!(frees.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn valid_host_buffer_destroyed_once() {
        let frees = Arc::default();
        let buf = counted_buf(bson::to_vec(&doc! {"n":3}).unwrap(), &frees);
        assert_eq!(
            unsafe { byte_buf::take_document(buf) }.unwrap(),
            doc! {"n":3}
        );
        assert_eq!(frees.load(Ordering::SeqCst), 1);
    }
    fn window_case(
        limit: usize,
        budget: usize,
        events: &[MongoExtensionGetNextResultCode],
        finish: Box<crate::window::WindowFinish>,
        check: impl FnOnce(*mut MongoExtensionExecAggStage),
    ) {
        let mut source = FakeUpstream {
            base: MongoExtensionExecAggStage {
                vtable: &UPSTREAM_VTABLE,
            },
            events: events.iter().copied().collect(),
            row: Some(bson::to_vec(&doc! {"i":1}).unwrap()),
            meta: Meta::Owned,
            meta_bytes: bson::to_vec(&meta_doc()).unwrap(),
            doc_frees: Arc::default(),
            meta_frees: Arc::default(),
        };
        let mut exec = exec_alloc(
            Vec::new(),
            Transform::Window(WindowExec::new(WindowSpec {
                limit,
                max_bytes: budget,
                finish,
            })),
        );
        exec.source = std::ptr::addr_of_mut!(source).cast();
        check(std::ptr::addr_of_mut!(exec).cast());
        assert_eq!(
            source.doc_frees.load(Ordering::SeqCst),
            source.meta_frees.load(Ordering::SeqCst)
        );
    }
    fn row_size() -> usize {
        bson::to_vec(&doc! {"i":1}).unwrap().len() + bson::to_vec(&meta_doc()).unwrap().len()
    }
    #[test]
    fn exact_window_byte_limit_is_inclusive() {
        window_case(1, row_size(), &[], Box::new(|r, _| Ok(r)), |p| unsafe {
            let (code, _, doc) = window_pull(p);
            assert_eq!(code, 0);
            assert_eq!(doc, Some(doc! {"i":1}));
        })
    }
    #[test]
    fn metadata_counts_towards_window_budget() {
        window_case(1, row_size() - 1, &[], Box::new(|r, _| Ok(r)), |p| unsafe {
            assert_ne!(window_pull(p).0, 0)
        })
    }
    #[test]
    fn zero_window_never_calls_finish() {
        window_case(0, 0, &[], Box::new(|_, _| panic!("finish")), |p| unsafe {
            let (code, state, _) = window_pull(p);
            assert_eq!(code, 0);
            assert!(state == MongoExtensionGetNextResultCode::kEOF)
        })
    }
    #[test]
    fn empty_window_output_stays_at_eof() {
        window_case(
            1,
            row_size(),
            &[],
            Box::new(|_, _| Ok(vec![])),
            |p| unsafe {
                for _ in 0..2 {
                    let (code, state, _) = window_pull(p);
                    assert_eq!(code, 0);
                    assert!(state == MongoExtensionGetNextResultCode::kEOF)
                }
            },
        )
    }
    #[test]
    fn reopen_discards_partial_window() {
        use MongoExtensionGetNextResultCode::*;
        window_case(
            2,
            row_size() * 2,
            &[kAdvanced, kPauseExecution, kAdvanced, kEOF],
            Box::new(|r, _| {
                assert_eq!(r.len(), 1);
                Ok(r)
            }),
            |p| unsafe {
                assert!(window_pull(p).1 == kPauseExecution);
                status::consume(exec_reset(p)).unwrap();
                assert_eq!(window_pull(p).2, Some(doc! {"i":1}));
                assert!(window_pull(p).1 == kEOF)
            },
        )
    }
    #[test]
    fn consecutive_pauses_preserve_window() {
        use MongoExtensionGetNextResultCode::*;
        window_case(
            2,
            row_size() * 2,
            &[kAdvanced, kPauseExecution, kPauseExecution, kAdvanced],
            Box::new(|r, _| {
                assert_eq!(r.len(), 2);
                Ok(r)
            }),
            |p| unsafe {
                for state in [kPauseExecution, kPauseExecution, kAdvanced, kAdvanced, kEOF] {
                    let (code, actual, _) = window_pull(p);
                    assert_eq!(code, 0);
                    assert!(actual == state)
                }
            },
        )
    }
}
