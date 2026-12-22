//! Minimal **passthrough transform** stage: parses `{$stageName: <args>}`, forwards documents from the
//! upstream executable stage unchanged.
//!
//! Use [`export_transform_stage`] from the crate root.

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
    MongoExtensionByteContainer, MongoExtensionByteContainerType, MongoExtensionByteView,
    MongoExtensionCatalogContext, MongoExtensionClientType, MongoExtensionDistributedPlanLogic,
    MongoExtensionExecAggStage, MongoExtensionExecAggStageVTable,
    MongoExtensionExpandedArrayContainer, MongoExtensionExplainVerbosity,
    MongoExtensionFirstStageViewApplicationPolicy, MongoExtensionGetNextResult,
    MongoExtensionGetNextResultCode, MongoExtensionLogicalAggStage,
    MongoExtensionLogicalAggStageVTable, MongoExtensionPipelineDependencies,
    MongoExtensionPipelineRewriteContext, MongoExtensionQueryExecutionContext,
    MongoExtensionResolvedNamespace, MongoExtensionStatus, MongoExtensionStreamType,
    MongoExtensionVTable,
};
use crate::version::{supports_selected_version, EXTENSION_API_VERSION};

/// Stage name and parse options shared by generated `get_mongodb_extension`.
#[derive(Clone, Copy)]
pub struct StageGlobals {
    /// Stage key including leading `$`, e.g. `"$myRustPass"`.
    pub name: &'static str,
    /// If true, the inner document must be empty (like `$testFoo: {}`).
    pub expect_empty: bool,
    /// BSON for `get_properties` on the AST node (planner static properties).
    pub static_properties_doc: fn() -> Document,
    /// Optional parse-time expansion; [`export_transform_stage!`](crate::export_transform_stage) passes `None`.
    pub expand_from_args_doc: Option<fn(Document) -> Result<Expansion, String>>,
}

static ACTIVE_STAGE: OnceLock<StageGlobals> = OnceLock::new();

fn globals() -> StageGlobals {
    *ACTIVE_STAGE.get().expect("extension globals not installed")
}

fn name_bytes() -> &'static [u8] {
    globals().name.as_bytes()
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
        let g = globals();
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
    crate::planner::shape(
        globals().name,
        &(*this).args,
        crate::planner::StageHooks::DEFAULT,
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
        || -> Result<*mut MongoExtensionExpandedArrayContainer, String> {
            let this = p.cast::<ParseObj>();
            let args_bytes = (*this).args.clone();
            let args_doc =
                Document::from_reader(args_bytes.as_slice()).map_err(|e| e.to_string())?;
            let g = globals();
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
    let g = globals();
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
    crate::stage_properties::write_properties(globals().static_properties_doc, out)
}

unsafe extern "C" fn ast_bind(
    p: *const MongoExtensionAggStageAstNode,
    _ctx: *const MongoExtensionCatalogContext,
    out: *mut *mut MongoExtensionLogicalAggStage,
) -> *mut MongoExtensionStatus {
    let this = p.cast::<AstObj>();
    let logical = Box::into_raw(Box::new(logical_alloc((*this).args.clone())))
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
    args: Vec<u8>,
}

fn logical_alloc(args: Vec<u8>) -> LogicalObj {
    LogicalObj {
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
    let g = globals();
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
    _: *const MongoExtensionLogicalAggStage,
    out: *mut *mut MongoExtensionExecAggStage,
) -> *mut MongoExtensionStatus {
    *out = Box::into_raw(Box::new(ExecObj {
        base: MongoExtensionExecAggStage {
            vtable: &EXEC_VTABLE,
        },
        source: std::ptr::null_mut(),
    }))
    .cast();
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
    let n = Box::into_raw(Box::new(logical_alloc((*this).args.clone())))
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
    _: *const MongoExtensionLogicalAggStage,
    _: MongoExtensionByteView,
    _: *const MongoExtensionPipelineRewriteContext,
    result: *mut bool,
) -> *mut MongoExtensionStatus {
    *result = false;
    status::status_ok()
}

unsafe extern "C" fn log_rewrite_transform(
    _: *mut MongoExtensionLogicalAggStage,
    _: MongoExtensionByteView,
    _: *mut MongoExtensionPipelineRewriteContext,
    result: *mut bool,
) -> *mut MongoExtensionStatus {
    *result = false;
    status::status_ok()
}

unsafe extern "C" fn log_null_byte_buf(
    _: *const MongoExtensionLogicalAggStage,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    *out = std::ptr::null_mut();
    status::status_ok()
}

unsafe extern "C" fn log_apply_suffix_deps(
    _: *mut MongoExtensionLogicalAggStage,
    _: *const MongoExtensionPipelineDependencies,
) -> *mut MongoExtensionStatus {
    status::status_ok()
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

// --- Exec (passthrough) ---

#[repr(C)]
struct ExecObj {
    base: MongoExtensionExecAggStage,
    source: *mut MongoExtensionExecAggStage,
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
    if src.is_null() {
        (*res).code = MongoExtensionGetNextResultCode::kEOF;
        let empty_view = MongoExtensionByteView {
            data: std::ptr::null(),
            len: 0,
        };
        (*res).result_document = MongoExtensionByteContainer {
            type_: MongoExtensionByteContainerType::kByteView,
            bytes: crate::sys::MongoExtensionByteContainerBytes { view: empty_view },
        };
        (*res).result_metadata = MongoExtensionByteContainer {
            type_: MongoExtensionByteContainerType::kByteView,
            bytes: crate::sys::MongoExtensionByteContainerBytes { view: empty_view },
        };
        return status::status_ok();
    }
    let vt = (*src).vtable;
    let st = ((*vt).get_next)(src, ctx, res);
    if st.is_null() {
        return status::new_error_status(-1, "missing upstream status");
    }
    st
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

unsafe extern "C" fn exec_noop(_: *mut MongoExtensionExecAggStage) -> *mut MongoExtensionStatus {
    status::status_ok()
}

static EXEC_VTABLE: MongoExtensionExecAggStageVTable = MongoExtensionExecAggStageVTable {
    destroy: exec_destroy,
    get_next: exec_get_next,
    get_name: exec_get_name,
    create_metrics: exec_create_metrics,
    set_source: exec_set_source,
    open: exec_noop,
    reopen: exec_noop,
    close: exec_noop,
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
        let ext = EXTENSION_OBJ_ADDR.get().copied().ok_or_else(|| {
            crate::ExtensionError::Runtime("extension object not installed".into())
        })? as *const ExtensionObj;
        status::consume(host::register_stage_descriptor(
            portal,
            std::ptr::addr_of!((*ext).descriptor.base),
        ))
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

/// Shared implementation for the `export_transform_stage!` macro.
///
/// # Safety
/// Non-null host services must satisfy the MongoDB lifetime/callback contract;
/// non-null `extension_out` must be aligned and writable for one pointer.
pub unsafe fn get_extension_impl(
    globals: StageGlobals,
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
    let _ = ACTIVE_STAGE.get_or_init(|| globals);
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
    fn install() {
        ACTIVE_STAGE.get_or_init(|| StageGlobals {
            name: "$probe",
            expect_empty: true,
            static_properties_doc: || panic!("planner panic"),
            expand_from_args_doc: None,
        });
    }
    #[test]
    fn passthrough_rejects_extra_fields() {
        install();
        let bytes = bson::to_vec(&bson::doc! {"$probe": {}, "extra": 1}).unwrap();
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
            assert_ne!(code, crate::sys::MONGO_EXTENSION_STATUS_OK);
            assert!(out.is_null());
        }
    }
    #[test]
    fn planner_properties_panic_returns_error() {
        install();
        unsafe {
            let mut out = std::ptr::null_mut();
            let st = ast_get_properties(std::ptr::null(), &mut out);
            let code = ((*(*st).vtable).get_code)(st);
            ((*(*st).vtable).destroy)(st);
            assert_ne!(code, crate::sys::MONGO_EXTENSION_STATUS_OK);
            assert!(out.is_null());
        }
    }

    #[test]
    fn no_source_returns_empty_eof_repeatedly() {
        let mut exec = ExecObj {
            base: MongoExtensionExecAggStage {
                vtable: &EXEC_VTABLE,
            },
            source: std::ptr::null_mut(),
        };
        unsafe {
            for _ in 0..2 {
                let mut result = std::mem::MaybeUninit::uninit();
                status::consume(exec_get_next(
                    std::ptr::from_mut(&mut exec).cast(),
                    std::ptr::null_mut(),
                    result.as_mut_ptr(),
                ))
                .unwrap();
                let row = result.assume_init();
                assert!(row.code == MongoExtensionGetNextResultCode::kEOF);
                for c in [row.result_document, row.result_metadata] {
                    assert!(matches!(
                        c.type_,
                        MongoExtensionByteContainerType::kByteView
                    ));
                    assert_eq!(c.bytes.view.len, 0);
                }
            }
        }
    }
    #[test]
    fn passthrough_forwards_upstream_failure() {
        unsafe extern "C" fn fail(
            _: *mut MongoExtensionExecAggStage,
            _: *mut MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionGetNextResult,
        ) -> *mut MongoExtensionStatus {
            status::new_error_status(81, "upstream")
        }
        let vt = MongoExtensionExecAggStageVTable {
            get_next: fail,
            ..EXEC_VTABLE
        };
        let mut source = MongoExtensionExecAggStage { vtable: &vt };
        let mut exec = ExecObj {
            base: MongoExtensionExecAggStage {
                vtable: &EXEC_VTABLE,
            },
            source: &mut source,
        };
        let mut result = std::mem::MaybeUninit::uninit();
        let err = unsafe {
            status::consume(exec_get_next(
                std::ptr::from_mut(&mut exec).cast(),
                std::ptr::null_mut(),
                result.as_mut_ptr(),
            ))
        };
        assert!(matches!(
            err,
            Err(crate::ExtensionError::HostError { code: 81, .. })
        ));
    }
}
