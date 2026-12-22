//! BSON-backed [`MongoExtensionOperationMetrics`](crate::sys::MongoExtensionOperationMetrics) for stages.

use crate::{sys::*, ExtensionError, ExtensionResult};
use std::sync::Mutex;

use bson::Document;

use crate::byte_buf;
use crate::status;
#[repr(C)]
struct SdkOperationMetrics {
    base: MongoExtensionOperationMetrics,
    doc: Mutex<Document>,
}

unsafe extern "C" fn sdk_met_destroy(p: *mut MongoExtensionOperationMetrics) {
    if p.is_null() {
        return;
    }
    drop(Box::from_raw(p.cast::<SdkOperationMetrics>()));
}

unsafe extern "C" fn sdk_met_serialize(
    p: *const MongoExtensionOperationMetrics,
    out: *mut *mut crate::sys::MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    if p.is_null() || out.is_null() {
        return status::new_error_status(-1, "missing metrics serialization argument");
    }
    let this = p.cast::<SdkOperationMetrics>();
    let d = (*this).doc.lock().map(|g| g.clone()).unwrap_or_default();
    match byte_buf::from_bson(&d) {
        Ok(b) => {
            *out = b;
            status::status_ok()
        }
        Err(e) => {
            *out = std::ptr::null_mut();
            crate::error::ExtensionError::FailedToParse(e.to_string()).into_raw_status()
        }
    }
}

unsafe extern "C" fn sdk_met_update(
    p: *mut MongoExtensionOperationMetrics,
    patch: MongoExtensionByteView,
) -> *mut MongoExtensionStatus {
    if p.is_null() {
        return status::new_error_status(-1, "missing metrics object");
    }
    let this = p.cast::<SdkOperationMetrics>();
    let bytes = match byte_buf::bytes(&patch) {
        Ok(b) => b,
        Err(e) => return e.into_raw_status(),
    };
    let Ok(extra) = Document::from_reader(bytes) else {
        return status::new_error_status(-1, "invalid metrics BSON");
    };
    if let Ok(mut g) = (*this).doc.lock() {
        for (k, v) in extra {
            g.insert(k, v);
        }
    }
    status::status_ok()
}

static SDK_METRICS_VTABLE: MongoExtensionOperationMetricsVTable =
    MongoExtensionOperationMetricsVTable {
        destroy: sdk_met_destroy,
        serialize: sdk_met_serialize,
        update: sdk_met_update,
    };

pub(crate) unsafe extern "C" fn exec_create_metrics(
    _: *const MongoExtensionExecAggStage,
    out: *mut *mut MongoExtensionOperationMetrics,
) -> *mut MongoExtensionStatus {
    if out.is_null() {
        return status::new_error_status(-1, "missing metrics output");
    }
    *out = Box::into_raw(Box::new(SdkOperationMetrics {
        base: MongoExtensionOperationMetrics {
            vtable: &SDK_METRICS_VTABLE,
        },
        doc: Mutex::default(),
    }))
    .cast();
    status::status_ok()
}

// getMore can reuse an executor with a different operation. Never cache this borrow.
pub(crate) unsafe fn for_operation(
    query: &*mut MongoExtensionQueryExecutionContext,
    exec: *mut MongoExtensionExecAggStage,
) -> ExtensionResult<Option<&Mutex<Document>>> {
    let q = *query;
    if q.is_null() {
        return Ok(None);
    }
    let mut out = std::ptr::null_mut();
    status::consume(((*(*q).vtable).get_metrics)(q, exec, &mut out))?;
    if out.is_null() {
        return Ok(None);
    }
    if !std::ptr::eq((*out).vtable, &SDK_METRICS_VTABLE) {
        return Err(ExtensionError::Runtime(
            "unexpected operation metrics implementation".into(),
        ));
    }
    Ok(Some(&(*out.cast::<SdkOperationMetrics>()).doc))
}

pub(crate) unsafe extern "C" fn exec_explain(
    exec: *const MongoExtensionExecAggStage,
    ctx: *mut MongoExtensionQueryExecutionContext,
    _: MongoExtensionExplainVerbosity,
    out: *mut *mut MongoExtensionByteBuf,
) -> *mut MongoExtensionStatus {
    if out.is_null() {
        return status::new_error_status(-1, "missing explain output");
    }
    *out = std::ptr::null_mut();
    match crate::panics::ffi_boundary(|| {
        let doc = for_operation(&ctx, exec.cast_mut())?
            .and_then(|m| m.lock().ok().map(|g| g.clone()))
            .unwrap_or_default();
        byte_buf::from_bson(&doc).map_err(|e| ExtensionError::Runtime(e.to_string()))
    }) {
        Some(Ok(buf)) => {
            *out = buf;
            status::status_ok()
        }
        Some(Err(e)) => e.into_raw_status(),
        None => status::new_error_status(-1, "panic during explain"),
    }
}

#[cfg(test)]
#[repr(C)]
pub(crate) struct TestQuery {
    pub base: MongoExtensionQueryExecutionContext,
    pub metrics: *mut MongoExtensionOperationMetrics,
}
#[cfg(test)]
impl TestQuery {
    pub unsafe extern "C" fn get(
        q: *const MongoExtensionQueryExecutionContext,
        _: *mut MongoExtensionExecAggStage,
        out: *mut *mut MongoExtensionOperationMetrics,
    ) -> *mut MongoExtensionStatus {
        *out = (*q.cast::<Self>()).metrics;
        status::status_ok()
    }
    pub unsafe fn new(exec: *mut MongoExtensionExecAggStage) -> Self {
        unsafe extern "C" fn alive(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionStatus,
        ) -> *mut MongoExtensionStatus {
            status::status_ok()
        }
        unsafe extern "C" fn deadline(
            _: *const MongoExtensionQueryExecutionContext,
            out: *mut i64,
        ) -> *mut MongoExtensionStatus {
            *out = 42;
            status::status_ok()
        }
        static VT: MongoExtensionQueryExecutionContextVTable =
            MongoExtensionQueryExecutionContextVTable {
                check_for_interrupt: alive,
                get_metrics: TestQuery::get,
                get_deadline_timestamp_ms: deadline,
                get_host_metrics: None,
                set_batch_size: None,
            };
        let mut metrics = std::ptr::null_mut();
        status::consume(((*(*exec).vtable).create_metrics)(exec, &mut metrics)).unwrap();
        Self {
            base: MongoExtensionQueryExecutionContext { vtable: &VT },
            metrics,
        }
    }
    pub fn ptr(&mut self) -> *mut MongoExtensionQueryExecutionContext {
        std::ptr::from_mut(self).cast()
    }
}
#[cfg(test)]
impl Drop for TestQuery {
    fn drop(&mut self) {
        unsafe { ((*(*self.metrics).vtable).destroy)(self.metrics) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;
    struct Metrics(*mut MongoExtensionOperationMetrics);
    impl Metrics {
        fn new() -> Self {
            let mut p = std::ptr::null_mut();
            unsafe { status::consume(exec_create_metrics(std::ptr::null(), &mut p)).unwrap() }
            Self(p)
        }
        fn update(&self, bytes: &[u8]) -> ExtensionResult<()> {
            unsafe { status::consume(((*(*self.0).vtable).update)(self.0, byte_buf::view(bytes))) }
        }
        fn doc(&self) -> Document {
            let mut out = std::ptr::null_mut();
            unsafe {
                status::consume(((*(*self.0).vtable).serialize)(self.0, &mut out)).unwrap();
                byte_buf::take_document(out).unwrap()
            }
        }
    }
    impl Drop for Metrics {
        fn drop(&mut self) {
            unsafe { sdk_met_destroy(self.0) }
        }
    }
    #[test]
    fn initial_metrics_are_empty() {
        assert!(Metrics::new().doc().is_empty())
    }
    #[test]
    fn updates_replace_only_supplied_keys() {
        let m = Metrics::new();
        m.update(&bson::to_vec(&doc! {"rows":1,"other":true}).unwrap())
            .unwrap();
        m.update(&bson::to_vec(&doc! {"rows":7i64}).unwrap())
            .unwrap();
        assert_eq!(m.doc(), doc! {"rows":7i64,"other":true});
    }
    #[test]
    fn malformed_patch_keeps_existing_data() {
        let m = Metrics::new();
        m.update(&bson::to_vec(&doc! {"v":1}).unwrap()).unwrap();
        assert!(m.update(&[1, 2]).is_err());
        assert_eq!(m.doc(), doc! {"v":1});
    }
    #[test]
    fn null_patch_storage_is_invalid() {
        let m = Metrics::new();
        unsafe {
            assert!(status::consume(sdk_met_update(
                m.0,
                MongoExtensionByteView {
                    data: std::ptr::null(),
                    len: 4
                }
            ))
            .is_err())
        }
    }
    #[test]
    fn create_requires_output() {
        unsafe {
            assert!(
                status::consume(exec_create_metrics(std::ptr::null(), std::ptr::null_mut()))
                    .is_err()
            )
        }
    }
    #[test]
    fn serialize_requires_output() {
        let m = Metrics::new();
        unsafe { assert!(status::consume(sdk_met_serialize(m.0, std::ptr::null_mut())).is_err()) }
    }
    #[test]
    fn serialized_buffer_outlives_metrics() {
        let mut buf = std::ptr::null_mut();
        let m = Metrics::new();
        unsafe {
            status::consume(sdk_met_serialize(m.0, &mut buf)).unwrap();
            drop(m);
            assert!(byte_buf::take_document(buf).unwrap().is_empty())
        }
    }
    fn explain(
        get: unsafe extern "C" fn(
            *const MongoExtensionQueryExecutionContext,
            *mut MongoExtensionExecAggStage,
            *mut *mut MongoExtensionOperationMetrics,
        ) -> *mut MongoExtensionStatus,
    ) -> ExtensionResult<Document> {
        unsafe extern "C" fn interrupt(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionStatus,
        ) -> *mut MongoExtensionStatus {
            status::status_ok()
        }
        unsafe extern "C" fn deadline(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut i64,
        ) -> *mut MongoExtensionStatus {
            status::status_ok()
        }
        let vt = MongoExtensionQueryExecutionContextVTable {
            get_metrics: get,
            check_for_interrupt: interrupt,
            get_deadline_timestamp_ms: deadline,
            get_host_metrics: None,
            set_batch_size: None,
        };
        let mut q = MongoExtensionQueryExecutionContext { vtable: &vt };
        let mut out = std::ptr::dangling_mut();
        unsafe {
            let result = status::consume(exec_explain(
                std::ptr::null(),
                &mut q,
                MongoExtensionExplainVerbosity::kExecStats,
                &mut out,
            ));
            if result.is_err() {
                assert!(out.is_null())
            }
            result?;
            byte_buf::take_document(out)
        }
    }
    #[test]
    fn explain_forwards_metrics_error() {
        unsafe extern "C" fn fail(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionExecAggStage,
            _: *mut *mut MongoExtensionOperationMetrics,
        ) -> *mut MongoExtensionStatus {
            status::new_error_status(41, "failed")
        }
        assert!(matches!(
            explain(fail),
            Err(ExtensionError::HostError { code: 41, .. })
        ))
    }
    #[test]
    fn explain_without_metrics_returns_empty_document() {
        unsafe extern "C" fn missing(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionExecAggStage,
            _: *mut *mut MongoExtensionOperationMetrics,
        ) -> *mut MongoExtensionStatus {
            status::status_ok()
        }
        assert_eq!(explain(missing), Ok(doc! {}))
    }
    #[test]
    fn explain_rejects_foreign_metrics_before_cast() {
        unsafe extern "C" fn foreign(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionExecAggStage,
            out: *mut *mut MongoExtensionOperationMetrics,
        ) -> *mut MongoExtensionStatus {
            static mut OTHER: MongoExtensionOperationMetrics = MongoExtensionOperationMetrics {
                vtable: std::ptr::null(),
            };
            *out = std::ptr::addr_of_mut!(OTHER);
            status::status_ok()
        }
        assert!(explain(foreign).is_err());
    }
}
