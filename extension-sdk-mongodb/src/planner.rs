//! Query shape serialization, downstream dependencies and pipeline optimization.
use crate::{
    byte_buf, panics::ffi_boundary, status, sys::*, ExtensionError, ExtensionResult as Result,
};
use bson::{Bson, Document};
use std::marker::PhantomData;

/// Serialize the inner stage arguments using the host's query shape options.
pub type ShapeHook = fn(&Document, &QueryShape<'_>) -> Result<Document>;
/// Adapt inner stage arguments to the fields used downstream.
pub type DependencyHook = fn(&mut Document, &PipelineDependencies<'_>) -> Result<()>;

/// Optional callbacks for a stage. Without a custom shape, argument names are
/// preserved and each value is passed to the host as a literal.
#[derive(Clone, Copy, Default)]
pub struct StageHooks {
    /// Use this to distinguish identifiers and field paths from literal values.
    pub query_shape: Option<ShapeHook>,
    /// Changes to the arguments are committed on success.
    pub dependencies: Option<DependencyHook>,
    /// Registered in order at extension initialization.
    pub rules: &'static [RewriteRule],
}

impl StageHooks {
    /// Default behavior for stages without planner callbacks.
    pub const DEFAULT: Self = Self {
        query_shape: None,
        dependencies: None,
        rules: &[],
    };
    fn validate(self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for rule in self.rules {
            if rule.name.is_empty() || !seen.insert(rule.name) {
                return Err(ExtensionError::BadValue(format!(
                    "empty or duplicate rewrite rule name {:?}",
                    rule.name
                )));
            }
        }
        Ok(())
    }
    fn rule(self, name: &[u8]) -> Result<&'static RewriteRule> {
        self.rules
            .iter()
            .find(|r| r.name.as_bytes() == name)
            .ok_or_else(|| ExtensionError::BadValue("unknown rewrite rule".into()))
    }
    pub(crate) unsafe fn register(
        self,
        portal: *const MongoExtensionHostPortal,
        stage: &str,
        descriptor: *const MongoExtensionAggStageDescriptor,
    ) -> Result<()> {
        self.validate()?;
        status::consume(crate::host::register_stage_descriptor(portal, descriptor))?;
        if self.rules.is_empty() {
            return Ok(());
        }
        use MongoExtensionPipelineRewriteRuleTags::*;
        let rules: Vec<_> = self
            .rules
            .iter()
            .map(|r| MongoExtensionPipelineRewriteRule {
                name: byte_buf::view(r.name.as_bytes()),
                tags: match r.kind {
                    RuleKind::InPlace => kPipelineRewriteRuleTagInPlace,
                    RuleKind::Reordering => kPipelineRewriteRuleTagReordering,
                },
            })
            .collect();
        status::consume(((*(*portal).vtable).register_stage_rules)(
            portal,
            byte_buf::view(stage.as_bytes()),
            rules.as_ptr(),
            rules.len(),
        ))
    }
}

/// Borrowed serialization options for one query shape callback.
pub struct QueryShape<'a> {
    raw: *const MongoExtensionHostQueryShapeOpts,
    lifetime: PhantomData<&'a MongoExtensionHostQueryShapeOpts>,
}
type Serialize = unsafe extern "C" fn(
    *const MongoExtensionHostQueryShapeOpts,
    MongoExtensionByteView,
    *mut *mut MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus;
impl QueryShape<'_> {
    fn serialize(&self, callback: Serialize, input: &[u8]) -> Result<Vec<u8>> {
        let mut out = std::ptr::null_mut();
        unsafe {
            status::consume(callback(self.raw, byte_buf::view(input), &mut out))?;
            byte_buf::take_bytes(out)
        }
    }
    fn string(&self, callback: Serialize, input: &str) -> Result<String> {
        String::from_utf8(self.serialize(callback, input.as_bytes())?).map_err(parse_error)
    }
    /// Serialize an identifier such as a collection name.
    pub fn identifier(&self, name: &str) -> Result<String> {
        self.string(unsafe { (*(*self.raw).vtable).serialize_identifier }, name)
    }
    /// Serialize a dotted field path.
    pub fn field_path(&self, path: &str) -> Result<String> {
        self.string(unsafe { (*(*self.raw).vtable).serialize_field_path }, path)
    }
    /// Apply the current literal policy to one BSON value.
    pub fn literal(&self, value: &Bson) -> Result<Bson> {
        let doc = bson::to_vec(&bson::doc! {"":value.clone()}).map_err(parse_error)?;
        // The v9.0.9 adapter reads a BSONElement inside its enclosing document.
        let bytes = self.serialize(
            unsafe { (*(*self.raw).vtable).serialize_literal },
            &doc[4..doc.len() - 1],
        )?;
        decode_literal(&bytes)
    }
}

fn parse_error(e: impl std::fmt::Display) -> ExtensionError {
    ExtensionError::FailedToParse(e.to_string())
}

fn unnamed_literal(bytes: &[u8]) -> Result<Bson> {
    // A Document would merge duplicate keys before we could count the fields.
    let doc = bson::raw::RawDocument::from_bytes(bytes).map_err(parse_error)?;
    let mut entries = doc.iter();
    let Some(Ok(("", value))) = entries.next() else {
        return Err(parse_error("expected one unnamed BSON literal"));
    };
    if entries.next().is_some() {
        return Err(parse_error("expected one unnamed BSON literal"));
    }
    Bson::try_from(value).map_err(parse_error)
}

fn decode_literal(bytes: &[u8]) -> Result<Bson> {
    // Raw elements can coincidentally start with their own encoded length.
    // Only a valid single-field envelope takes precedence over the v9.0.9 format.
    let size = i32::try_from(bytes.len()).map_err(parse_error)?;
    if bytes.starts_with(&size.to_le_bytes()) {
        if let Ok(value) = unnamed_literal(bytes) {
            return Ok(value);
        }
    }
    let len = size
        .checked_add(5)
        .ok_or_else(|| parse_error("BSON literal too large"))?;
    let mut wrapped = Vec::with_capacity(len as usize);
    wrapped.extend_from_slice(&len.to_le_bytes());
    wrapped.extend_from_slice(bytes);
    wrapped.push(0);
    unnamed_literal(&wrapped)
}

fn boundary(f: impl FnOnce() -> Result<()>) -> *mut MongoExtensionStatus {
    match ffi_boundary(f) {
        None => status::new_error_status(-1, "panic in planner callback"),
        Some(Err(e)) => e.into_raw_status(),
        Some(Ok(())) => status::status_ok(),
    }
}

pub(crate) unsafe fn shape(
    name: &str,
    bytes: &[u8],
    hooks: StageHooks,
    ctx: *const MongoExtensionHostQueryShapeOpts,
    out: *mut *mut MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    if out.is_null() {
        return status::new_error_status(-1, "missing query shape output");
    }
    *out = std::ptr::null_mut();
    boundary(|| {
        let mut args = Document::from_reader(bytes).map_err(parse_error)?;
        if !ctx.is_null() {
            // Host callbacks downcast the ABI header to a larger adapter. Keep
            // the original pointer's provenance for access to its trailing state.
            let shape = QueryShape {
                raw: ctx,
                lifetime: PhantomData,
            };
            if let Some(custom) = hooks.query_shape {
                args = custom(&args, &shape)?
            } else {
                for (_, v) in args.iter_mut() {
                    *v = shape.literal(v)?;
                }
            }
        }
        *out = byte_buf::from_bson(&bson::doc! {name:args}).map_err(parse_error)?;
        Ok(())
    })
}

/// Requirements of downstream stages, borrowed from the host.
pub struct PipelineDependencies<'a> {
    raw: *const MongoExtensionPipelineDependencies,
    lifetime: PhantomData<&'a MongoExtensionPipelineDependencies>,
}
impl PipelineDependencies<'_> {
    /// Whether downstream stages use a metadata field.
    pub fn needs_metadata(&self, name: &str) -> Result<bool> {
        let mut result = false;
        unsafe {
            status::consume(((*(*self.raw).vtable).needs_metadata)(
                self.raw,
                byte_buf::view(name.as_bytes()),
                &mut result,
            ))?
        }
        Ok(result)
    }
    /// Whether a built-in variable is referenced downstream.
    pub fn needs_variable(&self, name: &str) -> Result<bool> {
        let mut result = false;
        unsafe {
            status::consume(((*(*self.raw).vtable).needs_variable)(
                self.raw,
                byte_buf::view(name.as_bytes()),
                &mut result,
            ))?
        }
        Ok(result)
    }
    /// Whether downstream stages require all fields.
    pub fn needs_whole_document(&self) -> Result<bool> {
        let mut result = false;
        unsafe {
            status::consume(((*(*self.raw).vtable).needs_whole_document)(
                self.raw,
                &mut result,
            ))?
        }
        Ok(result)
    }
    /// Dotted field paths, or None when the entire document is needed.
    pub fn needed_fields(&self) -> Result<Option<Vec<String>>> {
        let mut out = std::ptr::null_mut();
        let fields = unsafe {
            status::consume(((*(*self.raw).vtable).get_needed_fields)(
                self.raw, &mut out,
            ))?;
            if out.is_null() {
                return Ok(None);
            }
            byte_buf::take_document(out)?
        };
        fields
            .into_iter()
            .enumerate()
            .map(|(index, (k, v))| match v {
                Bson::String(s) if k == index.to_string() => Ok(s),
                _ => Err(parse_error("expected a BSON array of field names")),
            })
            .collect::<Result<_>>()
            .map(Some)
    }
}

pub(crate) unsafe fn apply_dependencies(
    bytes: &mut Vec<u8>,
    hooks: StageHooks,
    ctx: *const MongoExtensionPipelineDependencies,
) -> *mut MongoExtensionStatus {
    boundary(|| {
        let Some(callback) = hooks.dependencies else {
            return Ok(());
        };
        if ctx.is_null() {
            return Err(parse_error("missing pipeline dependencies"));
        }
        let deps = PipelineDependencies {
            raw: ctx,
            lifetime: PhantomData,
        };
        let mut args = Document::from_reader(bytes.as_slice()).map_err(parse_error)?;
        callback(&mut args, &deps)?;
        *bytes = bson::to_vec(&args).map_err(parse_error)?;
        Ok(())
    })
}

/// Scope of one pipeline rewrite.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    /// May modify only this stage.
    InPlace,
    /// May also remove adjacent stages.
    Reordering,
}
/// Named optimizer rule. The host can requeue a rule after a successful change.
#[derive(Clone, Copy)]
pub struct RewriteRule {
    /// Unique within this stage.
    pub name: &'static str,
    /// Operations permitted by the rule.
    pub kind: RuleKind,
    /// Inspect this stage and the pipeline suffix.
    pub precondition: fn(&Document, &RewriteContext<'_>) -> Result<bool>,
    /// Return true to commit changed arguments and request reevaluation.
    pub transform: fn(&mut Document, &mut RewriteContext<'_>) -> Result<bool>,
}

/// Number of documents needed downstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocsNeeded {
    /// No bound is available.
    Unknown,
    /// All input is needed.
    All,
    /// Discrete document count.
    Count(u64),
}
impl From<MongoExtensionDocsNeededConstraint> for DocsNeeded {
    fn from(c: MongoExtensionDocsNeededConstraint) -> Self {
        use MongoExtensionDocsNeededConstraintType::*;
        match c.type_ {
            kDocsNeededConstraintUnknown => Self::Unknown,
            kDocsNeededConstraintNeedAll => Self::All,
            kDocsNeededConstraintDiscrete => Self::Count(c.value),
        }
    }
}

/// Host pipeline available for one rewrite callback.
pub struct RewriteContext<'a> {
    raw: *const MongoExtensionPipelineRewriteContext,
    kind: RuleKind,
    erased: bool,
    lifetime: PhantomData<&'a MongoExtensionPipelineRewriteContext>,
}
impl RewriteContext<'_> {
    /// Test how many stages follow the current stage.
    pub fn has_at_least(&self, n: usize) -> Result<bool> {
        // MongoDB compares n to the iterator distance as a signed ptrdiff_t.
        if n > isize::MAX as usize {
            return Ok(false);
        }
        let mut result = false;
        unsafe {
            status::consume(((*(*self.raw).vtable).has_at_least_n_next_stages)(
                self.raw,
                n,
                &mut result,
            ))?
        }
        Ok(result)
    }
    fn suffix_offset(&self, index: usize) -> Result<Option<usize>> {
        // Host offset zero denotes the current stage. Both host operations
        // assert that a nonzero offset is in range.
        let Some(offset) = index.checked_add(1) else {
            return Ok(None);
        };
        Ok(self.has_at_least(offset)?.then_some(offset))
    }
    /// Copy a following stage before the host reuses its handle. Index 0 is the
    /// first stage after this one. Missing stages return None.
    pub fn next_stage(&self, index: usize) -> Result<Option<Document>> {
        let Some(offset) = self.suffix_offset(index)? else {
            return Ok(None);
        };
        unsafe {
            let mut stage = std::ptr::null_mut();
            status::consume(((*(*self.raw).vtable).get_nth_next_stage)(
                self.raw, offset, &mut stage,
            ))?;
            if stage.is_null() {
                return Ok(None);
            }
            let mut out = std::ptr::null_mut();
            status::consume(((*(*stage).vtable).serialize)(stage, &mut out))?;
            byte_buf::take_document(out).map(Some)
        }
    }
    /// Erase a following stage immediately. Index 0 is the first stage after this one.
    /// Missing stages return false. Host erasures cannot be rolled back.
    pub fn erase(&mut self, index: usize) -> Result<bool> {
        if self.kind != RuleKind::Reordering {
            return Err(ExtensionError::BadValue(
                "only reordering rules may erase stages".into(),
            ));
        }
        let Some(offset) = self.suffix_offset(index)? else {
            return Ok(false);
        };
        let mut result = false;
        unsafe {
            status::consume(((*(*self.raw).vtable).erase_nth_next_stage)(
                self.raw.cast_mut(),
                offset,
                &mut result,
            ))?
        }
        self.erased |= result;
        Ok(result)
    }
    /// Return the lower and upper bounds for the pipeline suffix.
    pub fn suffix_bounds(&self) -> Result<(DocsNeeded, DocsNeeded)> {
        let unknown = || MongoExtensionDocsNeededConstraint {
            type_: MongoExtensionDocsNeededConstraintType::kDocsNeededConstraintUnknown,
            value: 0,
        };
        let mut bounds = MongoExtensionDocsNeededBounds {
            min_bounds: unknown(),
            max_bounds: unknown(),
        };
        unsafe {
            status::consume(((*(*self.raw).vtable).get_pipeline_suffix_bounds)(
                self.raw,
                &mut bounds,
            ))?
        }
        Ok((bounds.min_bounds.into(), bounds.max_bounds.into()))
    }
}

unsafe fn rewrite(
    hooks: StageHooks,
    name: MongoExtensionByteView,
    raw: *const MongoExtensionPipelineRewriteContext,
    out: *mut bool,
    run: impl FnOnce(&RewriteRule, &mut RewriteContext<'_>) -> Result<bool>,
) -> *mut MongoExtensionStatus {
    if out.is_null() {
        return status::new_error_status(-1, "missing rewrite output");
    }
    *out = false;
    boundary(|| {
        if hooks.rules.is_empty() {
            return Ok(());
        }
        let rule = hooks.rule(byte_buf::bytes(&name)?)?;
        if raw.is_null() {
            return Err(parse_error("missing rewrite context"));
        }
        let mut ctx = RewriteContext {
            raw,
            kind: rule.kind,
            erased: false,
            lifetime: PhantomData,
        };
        *out = run(rule, &mut ctx)? || ctx.erased;
        Ok(())
    })
}
pub(crate) unsafe fn precondition(
    bytes: &[u8],
    hooks: StageHooks,
    name: MongoExtensionByteView,
    ctx: *const MongoExtensionPipelineRewriteContext,
    out: *mut bool,
) -> *mut MongoExtensionStatus {
    rewrite(hooks, name, ctx, out, |rule, context| {
        let args = Document::from_reader(bytes).map_err(parse_error)?;
        (rule.precondition)(&args, context)
    })
}
pub(crate) unsafe fn transform(
    bytes: &mut Vec<u8>,
    hooks: StageHooks,
    name: MongoExtensionByteView,
    ctx: *mut MongoExtensionPipelineRewriteContext,
    out: *mut bool,
) -> *mut MongoExtensionStatus {
    rewrite(hooks, name, ctx, out, |rule, context| {
        let mut args = Document::from_reader(bytes.as_slice()).map_err(parse_error)?;
        let changed = (rule.transform)(&mut args, context)?;
        if changed {
            *bytes = bson::to_vec(&args).map_err(parse_error)?
        }
        Ok(changed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn literal_element_from_host_adapter() {
        let b = bson::to_vec(&doc! {"":"?string"}).unwrap();
        assert_eq!(
            decode_literal(&b[4..b.len() - 1]).unwrap(),
            Bson::String("?string".into())
        );
    }
    #[test]
    fn literal_document_from_header() {
        assert_eq!(
            decode_literal(&bson::to_vec(&doc! {"":42}).unwrap()).unwrap(),
            Bson::Int32(42)
        );
    }
    #[test]
    fn raw_document_literal_can_look_like_a_length_prefixed_document() {
        // A one-field document with key "x" has 13 bytes of string overhead.
        let value = doc! {"x": "a".repeat(65_537 - 13)};
        let encoded = bson::to_vec(&doc! {"": &value}).unwrap();
        let element = &encoded[4..encoded.len() - 1];
        assert_eq!(element.len(), 65_539);
        assert_eq!(&element[..4], &65_539_i32.to_le_bytes());
        assert_eq!(decode_literal(element).unwrap(), Bson::Document(value));
    }
    #[test]
    fn duplicate_unnamed_literals_are_rejected() {
        // Two null elements with the same empty key.
        assert!(decode_literal(&[9, 0, 0, 0, 10, 0, 10, 0, 0]).is_err());
    }
    #[test]
    fn rejects_named_literal() {
        assert!(decode_literal(&bson::to_vec(&doc! {"a":1}).unwrap()).is_err());
    }
    #[test]
    fn rejects_truncated_literal() {
        assert!(decode_literal(&[2, 0]).is_err());
    }

    unsafe extern "C" fn literal(
        _: *const MongoExtensionHostQueryShapeOpts,
        input: MongoExtensionByteView,
        out: *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus {
        if decode_literal(byte_buf::bytes(&input).unwrap()).ok()
            != Some(Bson::String("secret".into()))
        {
            return status::new_error_status(7, "unexpected input");
        }
        let b = bson::to_vec(&doc! {"":"?"}).unwrap();
        *out = byte_buf::into_raw_byte_buf(b[4..b.len() - 1].to_vec());
        status::status_ok()
    }
    unsafe extern "C" fn identifier(
        _: *const MongoExtensionHostQueryShapeOpts,
        _: MongoExtensionByteView,
        out: *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus {
        *out = byte_buf::into_raw_byte_buf(b"hashed".to_vec());
        status::status_ok()
    }
    unsafe extern "C" fn path(
        _: *const MongoExtensionHostQueryShapeOpts,
        _: MongoExtensionByteView,
        _: *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus {
        status::new_error_status(9, "path error")
    }
    #[repr(C)]
    struct ShapeAdapter {
        base: MongoExtensionHostQueryShapeOpts,
        replacement: &'static str,
    }

    unsafe extern "C" fn adapter_identifier(
        ctx: *const MongoExtensionHostQueryShapeOpts,
        _: MongoExtensionByteView,
        out: *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus {
        let replacement = (*ctx.cast::<ShapeAdapter>()).replacement;
        *out = byte_buf::into_raw_byte_buf(replacement.as_bytes().to_vec());
        status::status_ok()
    }

    static OPTIONS: MongoExtensionHostQueryShapeOptsVTable =
        MongoExtensionHostQueryShapeOptsVTable {
            serialize_literal: literal,
            serialize_identifier: adapter_identifier,
            serialize_field_path: path,
        };
    fn shape_result(hooks: StageHooks) -> Result<Document> {
        let opts = ShapeAdapter {
            base: MongoExtensionHostQueryShapeOpts { vtable: &OPTIONS },
            replacement: "from adapter",
        };
        let mut out = std::ptr::null_mut();
        unsafe {
            status::consume(shape(
                "$s",
                &bson::to_vec(&doc! {"q":"secret"}).unwrap(),
                hooks,
                std::ptr::from_ref(&opts).cast(),
                &mut out,
            ))?;
            byte_buf::take_document(out)
        }
    }
    #[test]
    fn default_shape_uses_host_literals() {
        assert_eq!(
            shape_result(StageHooks::DEFAULT).unwrap(),
            doc! {"$s":{"q":"?"}}
        );
    }
    #[test]
    fn shape_identifier_reads_state_after_abi_header() {
        let hooks = StageHooks {
            query_shape: Some(|_, opts| Ok(doc! {"field":opts.identifier("name")?})),
            ..StageHooks::DEFAULT
        };
        assert_eq!(
            shape_result(hooks).unwrap(),
            doc! {"$s":{"field":"from adapter"}}
        );
    }
    #[test]
    fn host_shape_error_propagates() {
        let hooks = StageHooks {
            query_shape: Some(|_, opts| Ok(doc! {"field":opts.field_path("a.b")?})),
            ..StageHooks::DEFAULT
        };
        assert!(matches!(
            shape_result(hooks),
            Err(ExtensionError::HostError { code: 9, .. })
        ));
    }
    #[test]
    fn shape_panic_contained() {
        assert!(shape_result(StageHooks {
            query_shape: Some(|_, _| panic!("shape")),
            ..StageHooks::DEFAULT
        })
        .is_err());
    }

    #[test]
    fn dependencies_update_bson() {
        unsafe extern "C" fn yes(
            _: *const MongoExtensionPipelineDependencies,
            _: MongoExtensionByteView,
            out: *mut bool,
        ) -> *mut MongoExtensionStatus {
            *out = true;
            status::status_ok()
        }
        unsafe extern "C" fn whole(
            _: *const MongoExtensionPipelineDependencies,
            out: *mut bool,
        ) -> *mut MongoExtensionStatus {
            *out = false;
            status::status_ok()
        }
        unsafe extern "C" fn fields(
            _: *const MongoExtensionPipelineDependencies,
            out: *mut *mut MongoExtensionByteBuf,
        ) -> *mut MongoExtensionStatus {
            *out = byte_buf::from_bson(&doc! {"0":"a.b","1":"id"}).unwrap();
            status::status_ok()
        }
        let vt = MongoExtensionPipelineDependenciesVTable {
            needs_variable: yes,
            needs_metadata: yes,
            needs_whole_document: whole,
            get_needed_fields: fields,
        };
        let deps = MongoExtensionPipelineDependencies { vtable: &vt };
        let mut args = bson::to_vec(&doc! {}).unwrap();
        let hooks = StageHooks {
            dependencies: Some(|args, d| {
                if !d.needs_whole_document()?
                    && d.needs_variable("SEARCH_META")?
                    && d.needs_metadata("searchScore")?
                {
                    args.insert("fields", d.needed_fields()?.unwrap());
                }
                Ok(())
            }),
            ..StageHooks::DEFAULT
        };
        unsafe { status::consume(apply_dependencies(&mut args, hooks, &deps)).unwrap() }
        assert_eq!(
            Document::from_reader(&args[..]).unwrap(),
            doc! {"fields":["a.b","id"]}
        );
    }
    const RULE: RewriteRule = RewriteRule {
        name: "fold",
        kind: RuleKind::InPlace,
        precondition: |_, _| Ok(true),
        transform: |args, _| {
            args.insert("limit", 3);
            Ok(true)
        },
    };
    const HOOKS: StageHooks = StageHooks {
        rules: &[RULE],
        ..StageHooks::DEFAULT
    };
    #[test]
    fn duplicate_rule_names_fail() {
        assert!(StageHooks {
            rules: &[RULE, RULE],
            ..StageHooks::DEFAULT
        }
        .validate()
        .is_err());
    }
    #[test]
    fn missing_rule_fails() {
        assert!(HOOKS.rule(b"other").is_err());
    }
    #[test]
    fn rewrite_updates_args_only_on_change() {
        let mut args = bson::to_vec(&doc! {}).unwrap();
        let mut changed = false;
        let mut ctx = MongoExtensionPipelineRewriteContext {
            vtable: std::ptr::null(),
        };
        unsafe {
            status::consume(precondition(
                &args,
                HOOKS,
                byte_buf::view(b"fold"),
                &ctx,
                &mut changed,
            ))
            .unwrap();
            assert!(changed);
            status::consume(transform(
                &mut args,
                HOOKS,
                byte_buf::view(b"fold"),
                &mut ctx,
                &mut changed,
            ))
            .unwrap();
        }
        assert!(changed);
        assert_eq!(Document::from_reader(&args[..]).unwrap(), doc! {"limit":3});
    }
    #[test]
    fn in_place_cannot_erase() {
        let mut args = bson::to_vec(&doc! {}).unwrap();
        let mut changed = true;
        let mut ctx = MongoExtensionPipelineRewriteContext {
            vtable: std::ptr::null(),
        };
        let hooks = StageHooks {
            rules: &[RewriteRule {
                transform: |a, c| {
                    a.insert("x", 1);
                    c.erase(0)
                },
                ..RULE
            }],
            ..HOOKS
        };
        unsafe {
            assert!(status::consume(transform(
                &mut args,
                hooks,
                byte_buf::view(b"fold"),
                &mut ctx,
                &mut changed
            ))
            .is_err())
        }
        assert!(!changed);
        assert_eq!(args, bson::to_vec(&doc! {}).unwrap());
    }

    #[test]
    fn registers_stage_rules_with_expected_name_and_tag() {
        unsafe extern "C" fn descriptor(
            _: *const MongoExtensionHostPortal,
            _: *const MongoExtensionAggStageDescriptor,
        ) -> *mut MongoExtensionStatus {
            status::status_ok()
        }
        unsafe extern "C" fn options(_: *const MongoExtensionHostPortal) -> MongoExtensionByteView {
            byte_buf::view(b"")
        }
        unsafe extern "C" fn register(
            _: *const MongoExtensionHostPortal,
            stage: MongoExtensionByteView,
            rules: *const MongoExtensionPipelineRewriteRule,
            n: usize,
        ) -> *mut MongoExtensionStatus {
            if n == 1
                && byte_buf::bytes(&stage).ok() == Some(&b"$source"[..])
                && byte_buf::bytes(&(*rules).name).ok() == Some(&b"fold"[..])
                && matches!(
                    (*rules).tags,
                    MongoExtensionPipelineRewriteRuleTags::kPipelineRewriteRuleTagInPlace
                )
            {
                return status::new_error_status(55, "host registration error");
            }
            status::new_error_status(56, "wrong rule")
        }
        let vt = MongoExtensionHostPortalVTable {
            register_stage_descriptor: descriptor,
            get_extension_options: options,
            register_stage_rules: register,
        };
        let portal = MongoExtensionHostPortal {
            vtable: &vt,
            host_extensions_api_version: crate::version::EXTENSION_API_VERSION,
            host_mongodb_max_wire_version: 0,
        };
        let descriptor = MongoExtensionAggStageDescriptor {
            vtable: std::ptr::null(),
        };
        unsafe {
            StageHooks::DEFAULT
                .register(&portal, "$source", &descriptor)
                .unwrap();
            assert!(matches!(
                HOOKS.register(&portal, "$source", &descriptor),
                Err(ExtensionError::HostError { code: 55, .. })
            ));
        }
    }

    #[test]
    fn unchanged_transform_discards_edits() {
        let mut args = bson::to_vec(&doc! {}).unwrap();
        let mut changed = true;
        let mut ctx = MongoExtensionPipelineRewriteContext {
            vtable: std::ptr::null(),
        };
        let hooks = StageHooks {
            rules: &[RewriteRule {
                transform: |a, _| {
                    a.insert("x", 1);
                    Ok(false)
                },
                ..RULE
            }],
            ..HOOKS
        };
        unsafe {
            status::consume(transform(
                &mut args,
                hooks,
                byte_buf::view(b"fold"),
                &mut ctx,
                &mut changed,
            ))
            .unwrap()
        }
        assert!(!changed);
        assert_eq!(args, bson::to_vec(&doc! {}).unwrap());
    }

    fn roundtrip_literal(value: Bson) {
        unsafe extern "C" fn echo(
            _: *const MongoExtensionHostQueryShapeOpts,
            input: MongoExtensionByteView,
            out: *mut *mut MongoExtensionByteBuf,
        ) -> *mut MongoExtensionStatus {
            *out = byte_buf::into_raw_byte_buf(byte_buf::bytes(&input).unwrap().to_vec());
            status::status_ok()
        }
        let vt = MongoExtensionHostQueryShapeOptsVTable {
            serialize_identifier: identifier,
            serialize_field_path: path,
            serialize_literal: echo,
        };
        let host = MongoExtensionHostQueryShapeOpts { vtable: &vt };
        assert_eq!(
            QueryShape {
                raw: &host,
                lifetime: PhantomData
            }
            .literal(&value)
            .unwrap(),
            value
        );
    }
    #[test]
    fn literal_null() {
        roundtrip_literal(Bson::Null)
    }
    #[test]
    fn literal_nested_document() {
        roundtrip_literal(doc! {"a":{"b":3i64}}.into())
    }
    #[test]
    fn literal_heterogeneous_array() {
        roundtrip_literal(bson::bson!([1,null,{"s":"x"}]))
    }
    #[test]
    fn literal_embedded_nul() {
        roundtrip_literal(Bson::String("a\0b".into()))
    }
    #[test]
    fn literal_binary() {
        roundtrip_literal(Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: vec![0, 255, 1],
        }))
    }
    #[test]
    fn rejects_multiple_literals() {
        assert!(decode_literal(&bson::to_vec(&doc! {"":true,"extra":1}).unwrap()).is_err());
    }
    #[test]
    fn null_shape_output_fails() {
        unsafe {
            assert!(status::consume(shape(
                "$s",
                &[],
                HOOKS,
                std::ptr::null(),
                std::ptr::null_mut()
            ))
            .is_err())
        }
    }
    #[test]
    fn malformed_shape_clears_output() {
        let mut out = std::ptr::dangling_mut();
        unsafe {
            assert!(status::consume(shape("$s", &[1], HOOKS, std::ptr::null(), &mut out)).is_err())
        }
        assert!(out.is_null());
    }
    #[test]
    fn missing_literal_buffer_is_error() {
        unsafe extern "C" fn missing(
            _: *const MongoExtensionHostQueryShapeOpts,
            _: MongoExtensionByteView,
            _: *mut *mut MongoExtensionByteBuf,
        ) -> *mut MongoExtensionStatus {
            status::status_ok()
        }
        let vt = MongoExtensionHostQueryShapeOptsVTable {
            serialize_identifier: identifier,
            serialize_field_path: path,
            serialize_literal: missing,
        };
        let host = MongoExtensionHostQueryShapeOpts { vtable: &vt };
        assert!(QueryShape {
            raw: &host,
            lifetime: PhantomData
        }
        .literal(&Bson::Null)
        .is_err());
    }

    #[repr(C)]
    struct Dependencies {
        base: MongoExtensionPipelineDependencies,
        fields: Option<Document>,
    }
    unsafe extern "C" fn unused_name(
        _: *const MongoExtensionPipelineDependencies,
        _: MongoExtensionByteView,
        out: *mut bool,
    ) -> *mut MongoExtensionStatus {
        *out = false;
        status::status_ok()
    }
    unsafe extern "C" fn whole(
        d: *const MongoExtensionPipelineDependencies,
        out: *mut bool,
    ) -> *mut MongoExtensionStatus {
        *out = (*d.cast::<Dependencies>()).fields.is_none();
        status::status_ok()
    }
    unsafe extern "C" fn fields(
        d: *const MongoExtensionPipelineDependencies,
        out: *mut *mut MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus {
        if let Some(doc) = &(*d.cast::<Dependencies>()).fields {
            *out = byte_buf::from_bson(doc).unwrap();
        }
        status::status_ok()
    }
    fn read_fields(fields_doc: Option<Document>) -> Result<Option<Vec<String>>> {
        let vt = MongoExtensionPipelineDependenciesVTable {
            needs_metadata: unused_name,
            needs_variable: unused_name,
            needs_whole_document: whole,
            get_needed_fields: fields,
        };
        let deps = Dependencies {
            base: MongoExtensionPipelineDependencies { vtable: &vt },
            fields: fields_doc,
        };
        let hooks = StageHooks {
            dependencies: Some(|args, d| {
                args.insert("whole", d.needs_whole_document()?);
                if let Some(fields) = d.needed_fields()? {
                    args.insert("fields", fields);
                }
                Ok(())
            }),
            ..StageHooks::DEFAULT
        };
        let mut args = bson::to_vec(&doc! {}).unwrap();
        unsafe {
            status::consume(apply_dependencies(
                &mut args,
                hooks,
                std::ptr::from_ref(&deps).cast(),
            ))?
        }
        let mut result = Document::from_reader(args.as_slice()).unwrap();
        assert_eq!(result.get_bool("whole").unwrap(), deps.fields.is_none());
        Ok(result
            .remove("fields")
            .map(|fields| bson::from_bson(fields).unwrap()))
    }
    #[test]
    fn dependencies_read_field_names_after_abi_header() {
        assert_eq!(
            read_fields(Some(doc! {"0":"sku"})).unwrap(),
            Some(vec!["sku".to_owned()])
        );
    }
    #[test]
    fn whole_document_has_no_field_list() {
        assert_eq!(read_fields(None).unwrap(), None)
    }
    #[test]
    fn empty_fields_are_distinct_from_whole_document() {
        assert_eq!(read_fields(Some(doc! {})).unwrap(), Some(vec![]))
    }
    #[test]
    fn non_string_field_is_rejected() {
        assert!(read_fields(Some(doc! {"0":1})).is_err())
    }
    #[test]
    fn field_array_with_gap_is_rejected() {
        assert!(read_fields(Some(doc! {"0":"a","2":"c"})).is_err())
    }
    #[test]
    fn empty_rule_name_is_invalid() {
        assert!(StageHooks {
            rules: &[RewriteRule { name: "", ..RULE }],
            ..HOOKS
        }
        .validate()
        .is_err())
    }
    fn dependency_failure(callback: DependencyHook) {
        let mut args = bson::to_vec(&doc! {"keep":true}).unwrap();
        let original = args.clone();
        let ctx = MongoExtensionPipelineDependencies {
            vtable: std::ptr::null(),
        };
        let hooks = StageHooks {
            dependencies: Some(callback),
            ..HOOKS
        };
        unsafe {
            assert!(status::consume(apply_dependencies(&mut args, hooks, &ctx)).is_err());
        }
        assert_eq!(args, original);
    }
    #[test]
    fn dependency_error_does_not_commit() {
        dependency_failure(|a, _| {
            a.clear();
            Err(parse_error("error"))
        })
    }
    #[test]
    fn dependency_panic_does_not_commit() {
        dependency_failure(|a, _| {
            a.clear();
            panic!("deps")
        })
    }

    unsafe extern "C" fn stage_at(
        _: *const MongoExtensionPipelineRewriteContext,
        index: usize,
        out: *mut *mut MongoExtensionLogicalAggStage,
    ) -> *mut MongoExtensionStatus {
        *out = std::ptr::null_mut();
        match index {
            1 => status::new_error_status(90, "first following stage"),
            2 => status::status_ok(),
            _ => status::new_error_status(92, "unexpected lookup offset"),
        }
    }
    unsafe extern "C" fn erase_at(
        _: *mut MongoExtensionPipelineRewriteContext,
        index: usize,
        out: *mut bool,
    ) -> *mut MongoExtensionStatus {
        match index {
            1 => *out = true,
            2 => return status::new_error_status(91, "erase"),
            _ => return status::new_error_status(93, "unexpected erase offset"),
        }
        status::status_ok()
    }
    unsafe extern "C" fn at_least(
        _: *const MongoExtensionPipelineRewriteContext,
        n: usize,
        out: *mut bool,
    ) -> *mut MongoExtensionStatus {
        if n > isize::MAX as usize {
            return status::new_error_status(94, "unrepresentable distance");
        }
        *out = n <= 2;
        status::status_ok()
    }
    unsafe extern "C" fn bounds(
        _: *const MongoExtensionPipelineRewriteContext,
        out: *mut MongoExtensionDocsNeededBounds,
    ) -> *mut MongoExtensionStatus {
        use MongoExtensionDocsNeededConstraintType::*;
        (*out).min_bounds.type_ = kDocsNeededConstraintDiscrete;
        (*out).min_bounds.value = 7;
        (*out).max_bounds.type_ = kDocsNeededConstraintNeedAll;
        status::status_ok()
    }
    fn rewrite_case(rule: &'static [RewriteRule]) -> Result<bool> {
        let vt = MongoExtensionPipelineRewriteContextVTable {
            get_nth_next_stage: stage_at,
            erase_nth_next_stage: erase_at,
            has_at_least_n_next_stages: at_least,
            get_pipeline_suffix_bounds: bounds,
        };
        let mut raw = MongoExtensionPipelineRewriteContext { vtable: &vt };
        let mut changed = true;
        let mut args = bson::to_vec(&doc! {"keep":1}).unwrap();
        let original = args.clone();
        let result = unsafe {
            status::consume(transform(
                &mut args,
                StageHooks {
                    rules: rule,
                    ..HOOKS
                },
                byte_buf::view(b"fold"),
                &mut raw,
                &mut changed,
            ))
        };
        if result.is_err() {
            assert!(!changed);
            assert_eq!(args, original);
        }
        result.map(|_| changed)
    }
    const MOVE: RewriteRule = RewriteRule {
        kind: RuleKind::Reordering,
        ..RULE
    };
    #[test]
    fn successful_erase_requeues_even_without_argument_edits() {
        assert_eq!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| {
                    c.erase(0)?;
                    Ok(false)
                },
                ..MOVE
            }]),
            Ok(true)
        )
    }
    #[test]
    fn no_erase_no_requeue() {
        assert_eq!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| c.erase(2),
                ..MOVE
            }]),
            Ok(false)
        )
    }
    #[test]
    fn erase_error_preserves_host_code() {
        assert!(matches!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| c.erase(1),
                ..MOVE
            }]),
            Err(ExtensionError::HostError { code: 91, .. })
        ))
    }
    #[test]
    fn suffix_stage_count() {
        assert_eq!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| Ok(c.has_at_least(2)? && !c.has_at_least(3)?),
                ..MOVE
            }]),
            Ok(true)
        )
    }
    #[test]
    fn missing_suffix_stage() {
        assert_eq!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| Ok(c.next_stage(2)?.is_none()),
                ..MOVE
            }]),
            Ok(true)
        )
    }
    #[test]
    fn suffix_stage_error() {
        assert!(matches!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| Ok(c.next_stage(0)?.is_some()),
                ..MOVE
            }]),
            Err(ExtensionError::HostError { code: 90, .. })
        ))
    }
    #[test]
    fn host_may_return_null_for_available_stage() {
        assert_eq!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| Ok(c.next_stage(1)?.is_none()),
                ..MOVE
            }]),
            Ok(true)
        );
    }
    #[test]
    fn suffix_offsets_cannot_wrap_or_exceed_host_distance() {
        assert_eq!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| {
                    for index in [usize::MAX, isize::MAX as usize] {
                        if c.has_at_least(index.saturating_add(1))?
                            || c.next_stage(index)?.is_some()
                            || c.erase(index)?
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                },
                ..MOVE
            }]),
            Ok(true)
        );
    }
    #[test]
    fn suffix_bounds_preserve_order() {
        assert_eq!(
            rewrite_case(&[RewriteRule {
                transform: |_, c| Ok(c.suffix_bounds()? == (DocsNeeded::Count(7), DocsNeeded::All)),
                ..MOVE
            }]),
            Ok(true)
        )
    }
    #[test]
    fn transform_panic_discards_edits() {
        assert!(rewrite_case(&[RewriteRule {
            transform: |a, _| {
                a.clear();
                panic!("rewrite")
            },
            ..MOVE
        }])
        .is_err())
    }
    #[test]
    fn transform_error_discards_edits() {
        assert!(rewrite_case(&[RewriteRule {
            transform: |a, _| {
                a.clear();
                Err(parse_error("rewrite"))
            },
            ..MOVE
        }])
        .is_err())
    }
}
