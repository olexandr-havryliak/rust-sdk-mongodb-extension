//! Manual `#[repr(C)]` layout matching `mongodb_extension_api.h` (MongoDB Extensions public API).

/// Must match `MONGODB_EXTENSION_API_MAJOR_VERSION` in `api.h`.
pub const MONGODB_EXTENSION_API_MAJOR_VERSION: u32 = 1;
/// Must match `MONGODB_EXTENSION_API_MINOR_VERSION` in `api.h`.
pub const MONGODB_EXTENSION_API_MINOR_VERSION: u32 = 0;

pub const MONGO_EXTENSION_STATUS_RUNTIME_ERROR: i32 = -1;
pub const MONGO_EXTENSION_STATUS_OK: i32 = 0;

pub const GET_MONGODB_EXTENSION_SYMBOL: &[u8] = b"get_mongodb_extension\0";
pub const GET_MONGODB_EXTENSION_VERSIONS_SYMBOL: &[u8] = b"get_mongodb_extension_versions\0";

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MongoExtensionAPIVersion {
    pub major: u32,
    pub minor: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MongoExtensionAPIVersionVector {
    pub len: u64,
    pub versions: *const MongoExtensionAPIVersion,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MongoExtensionByteView {
    pub data: *const u8,
    pub len: u64,
}

#[repr(C)]
pub struct MongoExtensionByteBuf {
    pub vtable: *const MongoExtensionByteBufVTable,
}

#[repr(C)]
pub struct MongoExtensionByteBufVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionByteBuf),
    pub get_view: unsafe extern "C" fn(*const MongoExtensionByteBuf) -> MongoExtensionByteView,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MongoExtensionByteContainerType {
    kByteView = 0,
    kByteBuf = 1,
}

#[repr(C)]
pub union MongoExtensionByteContainerBytes {
    pub view: MongoExtensionByteView,
    pub buf: *mut MongoExtensionByteBuf,
}

#[repr(C)]
pub struct MongoExtensionByteContainer {
    pub type_: MongoExtensionByteContainerType,
    pub bytes: MongoExtensionByteContainerBytes,
}

#[repr(C)]
pub struct MongoExtensionStatus {
    pub vtable: *const MongoExtensionStatusVTable,
}

#[repr(C)]
pub struct MongoExtensionStatusVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionStatus),
    pub get_code: unsafe extern "C" fn(*const MongoExtensionStatus) -> i32,
    pub get_reason: unsafe extern "C" fn(*const MongoExtensionStatus) -> MongoExtensionByteView,
    pub set_code: unsafe extern "C" fn(*mut MongoExtensionStatus, i32),
    pub set_reason: unsafe extern "C" fn(
        *mut MongoExtensionStatus,
        MongoExtensionByteView,
    ) -> *mut MongoExtensionStatus,
    pub clone: unsafe extern "C" fn(
        *const MongoExtensionStatus,
        *mut *mut MongoExtensionStatus,
    ) -> *mut MongoExtensionStatus,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum MongoExtensionLogSeverity {
    kError = 0,
    kWarning = 1,
    kInfo = 2,
}

#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MongoExtensionLogType {
    kLog = 0,
    kDebug = 1,
}

#[repr(C)]
pub struct MongoExtensionOperationMetrics {
    pub vtable: *const MongoExtensionOperationMetricsVTable,
}

#[repr(C)]
pub struct MongoExtensionOperationMetricsVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionOperationMetrics),
    pub serialize: unsafe extern "C" fn(
        *const MongoExtensionOperationMetrics,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub update: unsafe extern "C" fn(
        *mut MongoExtensionOperationMetrics,
        MongoExtensionByteView,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MongoExtensionLogAttribute {
    pub name: MongoExtensionByteView,
    pub value: MongoExtensionByteView,
}

#[repr(C)]
pub struct MongoExtensionLogAttributesArray {
    pub size: u64,
    pub elements: *mut MongoExtensionLogAttribute,
}

#[repr(C)]
pub union MongoExtensionLogMessageSeverityOrLevel {
    pub severity: MongoExtensionLogSeverity,
    pub level: i32,
}

#[repr(C)]
pub struct MongoExtensionLogMessage {
    pub code: u32,
    pub message: MongoExtensionByteView,
    pub type_: MongoExtensionLogType,
    pub attributes: MongoExtensionLogAttributesArray,
    pub severity_or_level: MongoExtensionLogMessageSeverityOrLevel,
}

#[repr(C)]
pub struct MongoExtensionLogger {
    pub vtable: *const MongoExtensionLoggerVTable,
}

#[repr(C)]
pub struct MongoExtensionLoggerVTable {
    pub log: unsafe extern "C" fn(*const MongoExtensionLogMessage) -> *mut MongoExtensionStatus,
    // The C host overloads severity with debug levels 1..=5, outside the Rust enum.
    pub should_log:
        unsafe extern "C" fn(u32, MongoExtensionLogType, *mut bool) -> *mut MongoExtensionStatus,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum MongoExtensionExplainVerbosity {
    kNotExplain = 0,
    kQueryPlanner = 1,
    kExecStats = 2,
    kExecAllPlans = 3,
}

#[repr(C)]
pub struct MongoExtensionHostQueryShapeOpts {
    pub vtable: *const MongoExtensionHostQueryShapeOptsVTable,
}

#[repr(C)]
pub struct MongoExtensionHostQueryShapeOptsVTable {
    pub serialize_identifier: unsafe extern "C" fn(
        *const MongoExtensionHostQueryShapeOpts,
        MongoExtensionByteView,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub serialize_field_path: unsafe extern "C" fn(
        *const MongoExtensionHostQueryShapeOpts,
        MongoExtensionByteView,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub serialize_literal: unsafe extern "C" fn(
        *const MongoExtensionHostQueryShapeOpts,
        MongoExtensionByteView,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MongoExtensionNamespaceString {
    pub database_name: MongoExtensionByteView,
    pub collection_name: MongoExtensionByteView,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MongoExtensionResolvedNamespace {
    pub view_namespace: MongoExtensionNamespaceString,
    pub view_pipeline_len: usize,
    pub view_pipeline: *const MongoExtensionByteView,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MongoExtensionCatalogContext {
    pub namespace_string: MongoExtensionNamespaceString,
    pub uuid_string: MongoExtensionByteView,
    pub in_router: u8,
    pub verbosity: MongoExtensionExplainVerbosity,
    pub shard_id: MongoExtensionByteView,
    pub will_be_merged: u8,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum MongoExtensionAggStageNodeType {
    kParseNode = 0,
    kAstNode = 1,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum MongoExtensionClientType {
    kMongoExtensionClientTypeAny = 0,
    kMongoExtensionClientTypeInternal = 1,
}

#[repr(C)]
pub struct MongoExtensionAggStageDescriptor {
    pub vtable: *const MongoExtensionAggStageDescriptorVTable,
}

#[repr(C)]
pub struct MongoExtensionAggStageDescriptorVTable {
    pub get_name:
        unsafe extern "C" fn(*const MongoExtensionAggStageDescriptor) -> MongoExtensionByteView,
    pub get_client_type:
        unsafe extern "C" fn(*const MongoExtensionAggStageDescriptor) -> MongoExtensionClientType,
    pub parse: unsafe extern "C" fn(
        *const MongoExtensionAggStageDescriptor,
        MongoExtensionByteView,
        *mut *mut MongoExtensionAggStageParseNode,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
pub struct MongoExtensionAggStageParseNode {
    pub vtable: *const MongoExtensionAggStageParseNodeVTable,
}

#[repr(C)]
pub struct MongoExtensionAggStageAstNode {
    pub vtable: *const MongoExtensionAggStageAstNodeVTable,
}

#[repr(C)]
pub union MongoExtensionExpandedArrayElementUnion {
    pub parse: *mut MongoExtensionAggStageParseNode,
    pub ast: *mut MongoExtensionAggStageAstNode,
}

#[repr(C)]
pub struct MongoExtensionExpandedArrayElement {
    pub type_: MongoExtensionAggStageNodeType,
    pub parse_or_ast: MongoExtensionExpandedArrayElementUnion,
}

#[repr(C)]
pub struct MongoExtensionExpandedArray {
    pub size: usize,
    pub elements: *mut MongoExtensionExpandedArrayElement,
}

#[repr(C)]
pub struct MongoExtensionExpandedArrayContainer {
    pub vtable: *const MongoExtensionExpandedArrayContainerVTable,
}

#[repr(C)]
pub struct MongoExtensionExpandedArrayContainerVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionExpandedArrayContainer),
    pub size: unsafe extern "C" fn(*const MongoExtensionExpandedArrayContainer) -> usize,
    pub transfer: unsafe extern "C" fn(
        *mut MongoExtensionExpandedArrayContainer,
        *mut MongoExtensionExpandedArray,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
pub struct MongoExtensionAggStageParseNodeVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionAggStageParseNode),
    pub get_name:
        unsafe extern "C" fn(*const MongoExtensionAggStageParseNode) -> MongoExtensionByteView,
    pub get_query_shape: unsafe extern "C" fn(
        *const MongoExtensionAggStageParseNode,
        *const MongoExtensionHostQueryShapeOpts,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub expand: unsafe extern "C" fn(
        *const MongoExtensionAggStageParseNode,
        *mut *mut MongoExtensionExpandedArrayContainer,
    ) -> *mut MongoExtensionStatus,
    pub clone: unsafe extern "C" fn(
        *const MongoExtensionAggStageParseNode,
        *mut *mut MongoExtensionAggStageParseNode,
    ) -> *mut MongoExtensionStatus,
    pub to_bson_for_log: unsafe extern "C" fn(
        *const MongoExtensionAggStageParseNode,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum MongoExtensionFirstStageViewApplicationPolicy {
    kDefaultPrepend = 0,
    kDoNothing = 1,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MongoExtensionGetNextResultCode {
    kAdvanced = 0,
    kEOF = 1,
    kPauseExecution = 2,
}

#[repr(C)]
pub struct MongoExtensionGetNextResult {
    pub code: MongoExtensionGetNextResultCode,
    pub result_document: MongoExtensionByteContainer,
    pub result_metadata: MongoExtensionByteContainer,
}

#[repr(C)]
pub struct MongoExtensionExecAggStage {
    pub vtable: *const MongoExtensionExecAggStageVTable,
}

#[repr(C)]
pub struct MongoExtensionQueryExecutionContext {
    pub vtable: *const MongoExtensionQueryExecutionContextVTable,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum MongoExtensionDocsNeededConstraintType {
    kDocsNeededConstraintUnknown = 0,
    kDocsNeededConstraintNeedAll = 1,
    kDocsNeededConstraintDiscrete = 2,
}
#[repr(C)]
pub struct MongoExtensionDocsNeededConstraint {
    pub type_: MongoExtensionDocsNeededConstraintType,
    pub value: u64,
}
#[repr(C)]
pub struct MongoExtensionDocsNeededBounds {
    pub min_bounds: MongoExtensionDocsNeededConstraint,
    pub max_bounds: MongoExtensionDocsNeededConstraint,
}
#[repr(C)]
pub struct MongoExtensionPipelineRewriteContext {
    pub vtable: *const MongoExtensionPipelineRewriteContextVTable,
}
#[repr(C)]
pub struct MongoExtensionPipelineRewriteContextVTable {
    pub get_nth_next_stage: unsafe extern "C" fn(
        *const MongoExtensionPipelineRewriteContext,
        usize,
        *mut *mut MongoExtensionLogicalAggStage,
    ) -> *mut MongoExtensionStatus,
    pub erase_nth_next_stage: unsafe extern "C" fn(
        *mut MongoExtensionPipelineRewriteContext,
        usize,
        *mut bool,
    ) -> *mut MongoExtensionStatus,
    pub has_at_least_n_next_stages: unsafe extern "C" fn(
        *const MongoExtensionPipelineRewriteContext,
        usize,
        *mut bool,
    ) -> *mut MongoExtensionStatus,
    pub get_pipeline_suffix_bounds: unsafe extern "C" fn(
        *const MongoExtensionPipelineRewriteContext,
        *mut MongoExtensionDocsNeededBounds,
    ) -> *mut MongoExtensionStatus,
}
#[repr(C)]
pub struct MongoExtensionPipelineDependencies {
    pub vtable: *const MongoExtensionPipelineDependenciesVTable,
}
#[repr(C)]
pub struct MongoExtensionPipelineDependenciesVTable {
    pub needs_metadata: unsafe extern "C" fn(
        *const MongoExtensionPipelineDependencies,
        MongoExtensionByteView,
        *mut bool,
    ) -> *mut MongoExtensionStatus,
    pub needs_variable: unsafe extern "C" fn(
        *const MongoExtensionPipelineDependencies,
        MongoExtensionByteView,
        *mut bool,
    ) -> *mut MongoExtensionStatus,
    pub needs_whole_document: unsafe extern "C" fn(
        *const MongoExtensionPipelineDependencies,
        *mut bool,
    ) -> *mut MongoExtensionStatus,
    pub get_needed_fields: unsafe extern "C" fn(
        *const MongoExtensionPipelineDependencies,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum MongoExtensionStreamType {
    kMongoExtensionStreamTypeDocResult = 0,
    kMongoExtensionStreamTypeMetaResult = 1,
}

#[repr(C)]
pub struct MongoExtensionExecAggStageVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionExecAggStage),
    pub get_next: unsafe extern "C" fn(
        *mut MongoExtensionExecAggStage,
        *mut MongoExtensionQueryExecutionContext,
        *mut MongoExtensionGetNextResult,
    ) -> *mut MongoExtensionStatus,
    pub get_name: unsafe extern "C" fn(*const MongoExtensionExecAggStage) -> MongoExtensionByteView,
    pub create_metrics: unsafe extern "C" fn(
        *const MongoExtensionExecAggStage,
        *mut *mut MongoExtensionOperationMetrics,
    ) -> *mut MongoExtensionStatus,
    pub set_source: unsafe extern "C" fn(
        *mut MongoExtensionExecAggStage,
        *mut MongoExtensionExecAggStage,
    ) -> *mut MongoExtensionStatus,
    pub open: unsafe extern "C" fn(*mut MongoExtensionExecAggStage) -> *mut MongoExtensionStatus,
    pub reopen: unsafe extern "C" fn(*mut MongoExtensionExecAggStage) -> *mut MongoExtensionStatus,
    pub close: unsafe extern "C" fn(*mut MongoExtensionExecAggStage) -> *mut MongoExtensionStatus,
    pub explain: unsafe extern "C" fn(
        *const MongoExtensionExecAggStage,
        *mut MongoExtensionQueryExecutionContext,
        MongoExtensionExplainVerbosity,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
pub struct MongoExtensionQueryExecutionContextVTable {
    pub check_for_interrupt: unsafe extern "C" fn(
        *const MongoExtensionQueryExecutionContext,
        *mut MongoExtensionStatus,
    ) -> *mut MongoExtensionStatus,
    pub get_metrics: unsafe extern "C" fn(
        *const MongoExtensionQueryExecutionContext,
        *mut MongoExtensionExecAggStage,
        *mut *mut MongoExtensionOperationMetrics,
    ) -> *mut MongoExtensionStatus,
    pub get_deadline_timestamp_ms: unsafe extern "C" fn(
        *const MongoExtensionQueryExecutionContext,
        *mut i64,
    ) -> *mut MongoExtensionStatus,
    pub get_host_metrics: Option<
        unsafe extern "C" fn(
            *const MongoExtensionQueryExecutionContext,
            *const MongoExtensionByteView,
            u64,
            *mut *mut MongoExtensionByteBuf,
        ) -> *mut MongoExtensionStatus,
    >,
    pub set_batch_size: Option<
        unsafe extern "C" fn(
            *const MongoExtensionQueryExecutionContext,
            u64,
        ) -> *mut MongoExtensionStatus,
    >,
}

#[repr(C)]
pub struct MongoExtensionLogicalAggStage {
    pub vtable: *const MongoExtensionLogicalAggStageVTable,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum MongoExtensionDPLArrayElementType {
    kParse = 0,
    kLogical = 1,
}

#[repr(C)]
pub union MongoExtensionDPLArrayElementUnion {
    pub parse_node: *mut MongoExtensionAggStageParseNode,
    pub logical_stage: *mut MongoExtensionLogicalAggStage,
}

#[repr(C)]
pub struct MongoExtensionDPLArrayElement {
    pub type_: MongoExtensionDPLArrayElementType,
    pub element: MongoExtensionDPLArrayElementUnion,
}

#[repr(C)]
pub struct MongoExtensionDPLArray {
    pub size: usize,
    pub elements: *mut MongoExtensionDPLArrayElement,
}

#[repr(C)]
pub struct MongoExtensionDPLArrayContainer {
    pub vtable: *const MongoExtensionDPLArrayContainerVTable,
}

#[repr(C)]
pub struct MongoExtensionDPLArrayContainerVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionDPLArrayContainer),
    pub size: unsafe extern "C" fn(*const MongoExtensionDPLArrayContainer) -> usize,
    pub transfer: unsafe extern "C" fn(
        *mut MongoExtensionDPLArrayContainer,
        *mut MongoExtensionDPLArray,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
pub struct MongoExtensionDistributedPlanLogic {
    pub vtable: *const MongoExtensionDistributedPlanLogicVTable,
}

#[repr(C)]
pub struct MongoExtensionDistributedPlanLogicVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionDistributedPlanLogic),
    pub extract_shards_pipeline: unsafe extern "C" fn(
        *mut MongoExtensionDistributedPlanLogic,
        *mut *mut MongoExtensionDPLArrayContainer,
    ) -> *mut MongoExtensionStatus,
    pub extract_merging_pipeline: unsafe extern "C" fn(
        *mut MongoExtensionDistributedPlanLogic,
        *mut *mut MongoExtensionDPLArrayContainer,
    ) -> *mut MongoExtensionStatus,
    pub get_sort_pattern: unsafe extern "C" fn(
        *const MongoExtensionDistributedPlanLogic,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
pub struct MongoExtensionLogicalAggStageVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionLogicalAggStage),
    pub get_name:
        unsafe extern "C" fn(*const MongoExtensionLogicalAggStage) -> MongoExtensionByteView,
    pub serialize: unsafe extern "C" fn(
        *const MongoExtensionLogicalAggStage,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub explain: unsafe extern "C" fn(
        *const MongoExtensionLogicalAggStage,
        *mut MongoExtensionQueryExecutionContext,
        MongoExtensionExplainVerbosity,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub compile: unsafe extern "C" fn(
        *const MongoExtensionLogicalAggStage,
        *mut *mut MongoExtensionExecAggStage,
    ) -> *mut MongoExtensionStatus,
    pub get_distributed_plan_logic: unsafe extern "C" fn(
        *const MongoExtensionLogicalAggStage,
        *mut *mut MongoExtensionDistributedPlanLogic,
    ) -> *mut MongoExtensionStatus,
    pub clone: unsafe extern "C" fn(
        *const MongoExtensionLogicalAggStage,
        *mut *mut MongoExtensionLogicalAggStage,
    ) -> *mut MongoExtensionStatus,
    pub set_vector_search_limit_for_optimization_deprecated:
        unsafe extern "C" fn(
            *mut MongoExtensionLogicalAggStage,
            *mut i64,
        ) -> *mut MongoExtensionStatus,
    pub evaluate_pipeline_rewrite_rule_precondition:
        unsafe extern "C" fn(
            *const MongoExtensionLogicalAggStage,
            MongoExtensionByteView,
            *const MongoExtensionPipelineRewriteContext,
            *mut bool,
        ) -> *mut MongoExtensionStatus,
    pub evaluate_pipeline_rewrite_rule_transform: unsafe extern "C" fn(
        *mut MongoExtensionLogicalAggStage,
        MongoExtensionByteView,
        *mut MongoExtensionPipelineRewriteContext,
        *mut bool,
    )
        -> *mut MongoExtensionStatus,
    pub get_filter: unsafe extern "C" fn(
        *const MongoExtensionLogicalAggStage,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub apply_pipeline_suffix_dependencies: unsafe extern "C" fn(
        *mut MongoExtensionLogicalAggStage,
        *const MongoExtensionPipelineDependencies,
    ) -> *mut MongoExtensionStatus,
    pub get_sort_pattern: unsafe extern "C" fn(
        *const MongoExtensionLogicalAggStage,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub skip_stream: unsafe extern "C" fn(
        *mut MongoExtensionLogicalAggStage,
        MongoExtensionStreamType,
    ) -> *mut MongoExtensionStatus,
    pub get_docs_needed_bounds: unsafe extern "C" fn(
        *const MongoExtensionLogicalAggStage,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
pub struct MongoExtensionAggStageAstNodeVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionAggStageAstNode),
    pub get_name:
        unsafe extern "C" fn(*const MongoExtensionAggStageAstNode) -> MongoExtensionByteView,
    pub get_properties: unsafe extern "C" fn(
        *const MongoExtensionAggStageAstNode,
        *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus,
    pub promote: unsafe extern "C" fn(
        *const MongoExtensionAggStageAstNode,
        *const MongoExtensionCatalogContext,
        *mut *mut MongoExtensionLogicalAggStage,
    ) -> *mut MongoExtensionStatus,
    pub clone: unsafe extern "C" fn(
        *const MongoExtensionAggStageAstNode,
        *mut *mut MongoExtensionAggStageAstNode,
    ) -> *mut MongoExtensionStatus,
    pub get_first_stage_view_application_policy: unsafe extern "C" fn(
        *const MongoExtensionAggStageAstNode,
        *mut MongoExtensionFirstStageViewApplicationPolicy,
    )
        -> *mut MongoExtensionStatus,
    pub bind_resolved_namespace: unsafe extern "C" fn(
        *mut MongoExtensionAggStageAstNode,
        *const MongoExtensionResolvedNamespace,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
pub struct MongoExtensionIdleThreadBlock {
    pub vtable: *const MongoExtensionIdleThreadBlockVTable,
}

#[repr(C)]
pub struct MongoExtensionIdleThreadBlockVTable {
    pub destroy: unsafe extern "C" fn(*mut MongoExtensionIdleThreadBlock),
}

#[repr(C)]
pub struct MongoExtension {
    pub vtable: *const MongoExtensionVTable,
    pub version: MongoExtensionAPIVersion,
}

#[repr(C)]
pub struct MongoExtensionHostPortal {
    pub vtable: *const MongoExtensionHostPortalVTable,
    pub host_extensions_api_version: MongoExtensionAPIVersion,
    pub host_mongodb_max_wire_version: i32,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum MongoExtensionPipelineRewriteRuleTags {
    kPipelineRewriteRuleTagInPlace = 1 << 0,
    kPipelineRewriteRuleTagReordering = 1 << 1,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MongoExtensionPipelineRewriteRule {
    pub name: MongoExtensionByteView,
    pub tags: MongoExtensionPipelineRewriteRuleTags,
}

#[repr(C)]
pub struct MongoExtensionHostPortalVTable {
    pub register_stage_descriptor: unsafe extern "C" fn(
        *const MongoExtensionHostPortal,
        *const MongoExtensionAggStageDescriptor,
    ) -> *mut MongoExtensionStatus,
    pub get_extension_options:
        unsafe extern "C" fn(*const MongoExtensionHostPortal) -> MongoExtensionByteView,
    pub register_stage_rules: unsafe extern "C" fn(
        *const MongoExtensionHostPortal,
        MongoExtensionByteView,
        *const MongoExtensionPipelineRewriteRule,
        usize,
    ) -> *mut MongoExtensionStatus,
}

#[repr(C)]
pub struct MongoExtensionHostServices {
    pub vtable: *const MongoExtensionHostServicesVTable,
}

#[repr(C)]
pub struct MongoExtensionHostServicesVTable {
    pub get_logger: unsafe extern "C" fn() -> *mut MongoExtensionLogger,
    pub user_asserted: unsafe extern "C" fn(MongoExtensionByteView) -> *mut MongoExtensionStatus,
    pub tripwire_asserted:
        unsafe extern "C" fn(MongoExtensionByteView) -> *mut MongoExtensionStatus,
    pub mark_idle_thread_block: unsafe extern "C" fn(
        *mut *mut MongoExtensionIdleThreadBlock,
        *const std::ffi::c_char,
    ) -> *mut MongoExtensionStatus,
    pub create_host_agg_stage_parse_node: unsafe extern "C" fn(
        MongoExtensionByteView,
        *mut *mut MongoExtensionAggStageParseNode,
    ) -> *mut MongoExtensionStatus,
    pub create_id_lookup: unsafe extern "C" fn(
        MongoExtensionByteView,
        *mut *mut MongoExtensionAggStageAstNode,
    ) -> *mut MongoExtensionStatus,
    pub create_document_results_and_metadata: Option<
        unsafe extern "C" fn(
            MongoExtensionByteView,
            Option<MongoExtensionDocResultsDPLCallback>,
            *mut std::ffi::c_void,
            Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
            *mut *mut MongoExtensionAggStageAstNode,
        ) -> *mut MongoExtensionStatus,
    >,
}

#[repr(C)]
pub struct MongoExtensionVTable {
    pub initialize: unsafe extern "C" fn(
        *const MongoExtension,
        *const MongoExtensionHostPortal,
    ) -> *mut MongoExtensionStatus,
}

pub type get_mongodb_extension_versions_t =
    unsafe extern "C" fn(*mut MongoExtensionAPIVersionVector);

pub type get_mongo_extension_t = unsafe extern "C" fn(
    MongoExtensionAPIVersion,
    *const MongoExtensionHostServices,
    *mut *const MongoExtension,
) -> *mut MongoExtensionStatus;

pub type MongoExtensionDocResultsDPLCallback = unsafe extern "C" fn(
    *mut std::ffi::c_void,
    *mut MongoExtensionQueryExecutionContext,
    *mut *mut MongoExtensionByteBuf,
    *mut *mut MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus;
