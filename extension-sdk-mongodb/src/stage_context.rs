//! Execution context passed to stage hooks: logging, cached extension options, metrics, and host query controls.

use bson::Document;
use std::ptr::NonNull;
use std::sync::Mutex;

use crate::byte_buf;
use crate::error::{ExtensionError, Result};
use crate::extension_log;
use crate::host;
use crate::status;
use crate::sys::{MongoExtensionQueryExecutionContext, MONGO_EXTENSION_STATUS_OK};

/// Collection metadata captured while binding an extension stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogContext {
    /// Database name for the aggregation namespace.
    pub database_name: String,
    /// Collection name for the aggregation namespace.
    pub collection_name: String,
    /// Collection UUID string, when the host provides one.
    pub uuid: Option<String>,
    /// Whether binding happened in router context.
    pub in_router: bool,
    /// Explain verbosity active during bind.
    pub verbosity: u32,
    /// Shard on which the stage was bound, when available.
    pub shard_id: Option<String>,
    /// Whether a merger will consume this pipeline's output.
    pub will_be_merged: bool,
}

impl CatalogContext {
    /// Namespace in `db.collection` form.
    pub fn namespace(&self) -> String {
        format!("{}.{}", self.database_name, self.collection_name)
    }
}

/// Context available during stage `open` / `next` / `transform` callbacks.
///
/// Host handles are borrowed only for the duration of the callback.
#[derive(Debug)]
pub struct StageContext<'a> {
    query_ctx: Option<NonNull<MongoExtensionQueryExecutionContext>>,
    metrics: Option<&'a Mutex<Document>>,
    catalog: Option<&'a CatalogContext>,
}

impl<'a> StageContext<'a> {
    /// Constructs a detached context.
    pub fn new() -> Self {
        Self::bound(None, None, None)
    }

    fn bound(
        query_ctx: Option<&'a MongoExtensionQueryExecutionContext>,
        metrics: Option<&'a Mutex<Document>>,
        catalog: Option<&'a CatalogContext>,
    ) -> Self {
        Self {
            query_ctx: query_ctx.map(NonNull::from),
            metrics,
            catalog,
        }
    }

    pub(crate) unsafe fn for_exec(
        query: &'a *mut MongoExtensionQueryExecutionContext,
        exec: *mut crate::sys::MongoExtensionExecAggStage,
        catalog: Option<&'a CatalogContext>,
    ) -> Result<Self> {
        // Preserve the host pointer's provenance. The ABI header can be the first
        // field of a larger adapter accessed by the host's callbacks.
        Ok(Self {
            query_ctx: NonNull::new(*query),
            metrics: crate::operation_metrics::for_operation(query, exec)?,
            catalog,
        })
    }

    /// Extension options YAML / config blob captured during extension `initialize` (copy of host bytes).
    ///
    /// Returns `None` if the host did not provide options or the snapshot was not cached yet.
    pub fn extension_options_raw(&self) -> Option<Vec<u8>> {
        host::extension_options_snapshot()
    }

    /// Catalog metadata for the collection being aggregated, if the host supplied it.
    pub fn catalog(&self) -> Option<&CatalogContext> {
        self.catalog
    }

    /// Log at **info** severity (host logger; no-op if services or logger are unavailable).
    pub fn log_info(&mut self, message: &str) {
        extension_log::log_info(message);
    }

    /// Log at **debug** type with numeric `level` (host-defined verbosity).
    pub fn log_debug(&mut self, level: i32, message: &str) {
        extension_log::log_debug(level, message);
    }

    /// Log at **warning** severity.
    pub fn log_warn(&mut self, message: &str) {
        extension_log::log_warn(message);
    }

    /// Log at **error** severity.
    pub fn log_error(&mut self, message: &str) {
        extension_log::log_error(message);
    }

    /// Host deadline in milliseconds since epoch, if the query execution context exposes it.
    pub fn deadline_timestamp_ms(&self) -> Result<Option<i64>> {
        let Some(q) = self.query_ctx else {
            return Ok(None);
        };
        unsafe {
            let mut ts = 0;
            status::consume(((*q.as_ref().vtable).get_deadline_timestamp_ms)(
                q.as_ptr(),
                &mut ts,
            ))?;
            Ok(Some(ts))
        }
    }

    /// Propagate both callback errors and interrupts recorded by the host.
    pub fn check_interrupt(&mut self) -> Result<()> {
        let Some(q) = self.query_ctx else {
            return Ok(());
        };
        unsafe {
            let qs = status::new_error_status(MONGO_EXTENSION_STATUS_OK, "");
            let ret = ((*q.as_ref().vtable).check_for_interrupt)(q.as_ptr(), qs);
            if ret == qs {
                return status::consume(qs);
            }
            status::consume(ret).and(status::consume(qs))
        }
    }

    /// Request named host operation counters as BSON.
    pub fn host_metrics(&self, names: &[&str]) -> Result<Document> {
        let unavailable = || ExtensionError::Runtime("host metrics unavailable".into());
        let q = self.query_ctx.ok_or_else(unavailable)?;
        let names: Vec<_> = names.iter().map(|s| byte_buf::view(s.as_bytes())).collect();
        unsafe {
            let read = (*q.as_ref().vtable)
                .get_host_metrics
                .ok_or_else(unavailable)?;
            let mut out = std::ptr::null_mut();
            status::consume(read(
                q.as_ptr(),
                names.as_ptr(),
                names.len() as u64,
                &mut out,
            ))?;
            byte_buf::take_document(out)
        }
    }

    /// Request a positive batch size on a supported stream (MongoDB v9.0.9 ABI).
    pub fn set_batch_size(&self, n: u64) -> Result<()> {
        if n == 0 {
            return Err(ExtensionError::BadValue(
                "batch size must be positive".into(),
            ));
        }
        let unavailable = || ExtensionError::Runtime("batch size control unavailable".into());
        let q = self.query_ctx.ok_or_else(unavailable)?;
        unsafe {
            status::consume((*q.as_ref().vtable)
                .set_batch_size
                .ok_or_else(unavailable)?(q.as_ptr(), n))
        }
    }

    /// Writable view of BSON metrics for this stage (serialized to the host on demand).
    ///
    /// No-op if metrics were not bound for this call.
    pub fn metrics(&mut self) -> OperationMetricsSink<'_> {
        OperationMetricsSink {
            metrics: self.metrics,
        }
    }
}

impl Default for StageContext<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// Incremental updates to the stage's BSON metrics document.
pub struct OperationMetricsSink<'a> {
    metrics: Option<&'a std::sync::Mutex<bson::Document>>,
}

impl OperationMetricsSink<'_> {
    /// Adds `delta` to the signed integer stored at `key` (defaults missing keys to `0`).
    pub fn inc(&mut self, key: &str, delta: i64) {
        if let Some(Ok(mut g)) = self.metrics.map(|m| m.lock()) {
            let prev = match g.get(key) {
                Some(bson::Bson::Int32(n)) => i64::from(*n),
                Some(bson::Bson::Int64(n)) => *n,
                _ => 0,
            };
            g.insert(key, bson::Bson::Int64(prev.saturating_add(delta)));
        }
    }

    /// Stores `elapsed_ns` for `key` (overwrites previous value).
    pub fn record_time(&mut self, key: &str, elapsed_ns: u64) {
        if let Some(Ok(mut g)) = self.metrics.map(|m| m.lock()) {
            g.insert(
                key,
                bson::Bson::Int64(i64::try_from(elapsed_ns).unwrap_or(i64::MAX)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{
        MongoExtensionByteView, MongoExtensionExecAggStage, MongoExtensionOperationMetrics,
        MongoExtensionQueryExecutionContextVTable, MongoExtensionStatus,
    };

    const INTERRUPTED: i32 = 11601;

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

    unsafe extern "C" fn alive(
        _: *const MongoExtensionQueryExecutionContext,
        _: *mut MongoExtensionStatus,
    ) -> *mut MongoExtensionStatus {
        status::status_ok()
    }

    unsafe extern "C" fn no_metrics(
        _: *const MongoExtensionQueryExecutionContext,
        _: *mut MongoExtensionExecAggStage,
        _: *mut *mut MongoExtensionOperationMetrics,
    ) -> *mut MongoExtensionStatus {
        status::status_ok()
    }

    unsafe extern "C" fn no_deadline(
        _: *const MongoExtensionQueryExecutionContext,
        out: *mut i64,
    ) -> *mut MongoExtensionStatus {
        *out = i64::MAX;
        status::status_ok()
    }

    fn check_with(
        check_for_interrupt: unsafe extern "C" fn(
            *const MongoExtensionQueryExecutionContext,
            *mut MongoExtensionStatus,
        ) -> *mut MongoExtensionStatus,
    ) -> Result<()> {
        let vtable = MongoExtensionQueryExecutionContextVTable {
            check_for_interrupt,
            get_metrics: no_metrics,
            get_deadline_timestamp_ms: no_deadline,
            get_host_metrics: None,
            set_batch_size: None,
        };
        let query_ctx = MongoExtensionQueryExecutionContext { vtable: &vtable };
        let mut ctx = StageContext::bound(Some(&query_ctx), None, None);
        ctx.check_interrupt()
    }

    #[test]
    fn check_interrupt_reports_killed_operation() {
        assert_eq!(
            check_with(killed),
            Err(ExtensionError::HostError {
                code: INTERRUPTED,
                reason: "operation was interrupted".into(),
            })
        );
    }

    #[test]
    fn check_interrupt_continues_for_live_operation() {
        assert_eq!(check_with(alive), Ok(()));
    }

    #[test]
    fn interrupt_callback_failure_is_propagated() {
        unsafe extern "C" fn fail(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionStatus,
        ) -> *mut MongoExtensionStatus {
            status::new_error_status(99, "host failed")
        }
        assert_eq!(
            check_with(fail),
            Err(ExtensionError::HostError {
                code: 99,
                reason: "host failed".into()
            })
        );
    }

    fn metric(value: bson::Bson, delta: i64) -> i64 {
        let metrics = std::sync::Mutex::new(bson::doc! {"n": value});
        OperationMetricsSink {
            metrics: Some(&metrics),
        }
        .inc("n", delta);
        metrics.into_inner().unwrap().get_i64("n").unwrap()
    }
    #[test]
    fn metric_upper_bound() {
        assert_eq!(metric(i64::MAX.into(), 1), i64::MAX);
    }
    #[test]
    fn metric_lower_bound() {
        assert_eq!(metric(i64::MIN.into(), -1), i64::MIN);
    }
    #[test]
    fn metric_non_numeric_starts_at_zero() {
        assert_eq!(metric("old".into(), 3), 3);
    }
    #[test]
    fn metric_preserves_int32() {
        assert_eq!(metric(2i32.into(), 3), 5);
    }
    #[test]
    fn elapsed_time_does_not_wrap_negative() {
        let metrics = std::sync::Mutex::new(bson::Document::new());
        OperationMetricsSink {
            metrics: Some(&metrics),
        }
        .record_time("ns", u64::MAX);
        assert_eq!(
            metrics.into_inner().unwrap().get_i64("ns").unwrap(),
            i64::MAX
        );
    }

    fn controls() -> MongoExtensionQueryExecutionContextVTable {
        MongoExtensionQueryExecutionContextVTable {
            check_for_interrupt: alive,
            get_metrics: no_metrics,
            get_deadline_timestamp_ms: no_deadline,
            get_host_metrics: None,
            set_batch_size: None,
        }
    }
    #[test]
    fn detached_host_metrics_are_unavailable() {
        assert!(StageContext::new().host_metrics(&["nreturned"]).is_err());
    }
    #[test]
    fn missing_metric_callback_is_an_error() {
        let vt = controls();
        let q = MongoExtensionQueryExecutionContext { vtable: &vt };
        let ctx = StageContext::bound(Some(&q), None, None);
        assert!(ctx.host_metrics(&["x"]).is_err());
    }
    #[test]
    fn host_metrics_decode_requested_fields() {
        unsafe extern "C" fn read(
            _: *const MongoExtensionQueryExecutionContext,
            names: *const MongoExtensionByteView,
            n: u64,
            out: *mut *mut crate::sys::MongoExtensionByteBuf,
        ) -> *mut MongoExtensionStatus {
            if n != 1 || crate::byte_buf::bytes(&*names).ok() != Some(&b"rows"[..]) {
                return status::new_error_status(3, "names");
            }
            *out = crate::byte_buf::from_bson(&bson::doc! {"rows":8}).unwrap();
            status::status_ok()
        }
        let vt = MongoExtensionQueryExecutionContextVTable {
            get_host_metrics: Some(read),
            ..controls()
        };
        let q = MongoExtensionQueryExecutionContext { vtable: &vt };
        assert_eq!(
            StageContext::bound(Some(&q), None, None)
                .host_metrics(&["rows"])
                .unwrap(),
            bson::doc! {"rows":8}
        );
    }
    #[test]
    fn zero_batch_is_rejected() {
        assert!(matches!(
            StageContext::new().set_batch_size(0),
            Err(ExtensionError::BadValue(_))
        ));
    }
    #[test]
    fn detached_batch_is_rejected() {
        assert!(StageContext::new().set_batch_size(1).is_err());
    }
    #[test]
    fn absent_batch_slot_is_rejected() {
        let vt = controls();
        let q = MongoExtensionQueryExecutionContext { vtable: &vt };
        assert!(StageContext::bound(Some(&q), None, None)
            .set_batch_size(2)
            .is_err());
    }
    #[test]
    fn batch_preserves_stream_error() {
        unsafe extern "C" fn batch(
            _: *const MongoExtensionQueryExecutionContext,
            n: u64,
        ) -> *mut MongoExtensionStatus {
            if n == 12 {
                status::new_error_status(13150705, "unsupported stream")
            } else {
                status::status_ok()
            }
        }
        let vt = MongoExtensionQueryExecutionContextVTable {
            set_batch_size: Some(batch),
            ..controls()
        };
        let q = MongoExtensionQueryExecutionContext { vtable: &vt };
        let ctx = StageContext::bound(Some(&q), None, None);
        assert!(matches!(
            ctx.set_batch_size(12),
            Err(ExtensionError::HostError { code: 13150705, .. })
        ));
        assert!(ctx.set_batch_size(3).is_ok());
    }

    #[test]
    fn detached_deadline_is_none() {
        assert_eq!(StageContext::new().deadline_timestamp_ms(), Ok(None))
    }
    #[test]
    fn unlimited_deadline_is_preserved() {
        let vt = controls();
        let q = MongoExtensionQueryExecutionContext { vtable: &vt };
        assert_eq!(
            StageContext::bound(Some(&q), None, None).deadline_timestamp_ms(),
            Ok(Some(i64::MAX))
        );
    }
    #[test]
    fn deadline_failure_ignores_output() {
        unsafe extern "C" fn fail(
            _: *const MongoExtensionQueryExecutionContext,
            out: *mut i64,
        ) -> *mut MongoExtensionStatus {
            *out = 3;
            status::new_error_status(54, "deadline")
        }
        let vt = MongoExtensionQueryExecutionContextVTable {
            get_deadline_timestamp_ms: fail,
            ..controls()
        };
        let q = MongoExtensionQueryExecutionContext { vtable: &vt };
        assert!(matches!(
            StageContext::bound(Some(&q), None, None).deadline_timestamp_ms(),
            Err(ExtensionError::HostError { code: 54, .. })
        ));
    }
    #[test]
    fn interrupt_callback_error_takes_priority() {
        unsafe extern "C" fn both(
            q: *const MongoExtensionQueryExecutionContext,
            out: *mut MongoExtensionStatus,
        ) -> *mut MongoExtensionStatus {
            let _ = status::consume(killed(q, out));
            status::new_error_status(33, "callback")
        }
        assert!(matches!(
            check_with(both),
            Err(ExtensionError::HostError { code: 33, .. })
        ));
    }
    #[test]
    fn missing_interrupt_status_is_error() {
        unsafe extern "C" fn missing(
            _: *const MongoExtensionQueryExecutionContext,
            _: *mut MongoExtensionStatus,
        ) -> *mut MongoExtensionStatus {
            std::ptr::null_mut()
        }
        assert!(check_with(missing).is_err());
    }
    unsafe extern "C" fn read_metrics(
        _: *const MongoExtensionQueryExecutionContext,
        names: *const MongoExtensionByteView,
        n: u64,
        out: *mut *mut crate::sys::MongoExtensionByteBuf,
    ) -> *mut MongoExtensionStatus {
        match n {
            0 => *out = byte_buf::from_bson(&bson::doc! {}).unwrap(),
            1 => return status::new_error_status(47, "unknown metric"),
            2 if byte_buf::bytes(&*names).ok() == Some(b"a")
                && byte_buf::bytes(&*names.add(1)).ok() == Some(b"b") =>
            {
                *out = byte_buf::from_bson(&bson::doc! {"b":5}).unwrap()
            }
            3 => *out = byte_buf::into_raw_byte_buf(vec![1, 2, 3]),
            _ => {}
        }
        status::status_ok()
    }
    fn read(names: &[&str]) -> Result<Document> {
        let vt = MongoExtensionQueryExecutionContextVTable {
            get_host_metrics: Some(read_metrics),
            ..controls()
        };
        let q = MongoExtensionQueryExecutionContext { vtable: &vt };
        StageContext::bound(Some(&q), None, None).host_metrics(names)
    }
    #[test]
    fn host_metrics_empty_request() {
        assert_eq!(read(&[]), Ok(Document::new()))
    }
    #[test]
    fn unknown_host_metric_preserves_code() {
        assert!(matches!(
            read(&["bad"]),
            Err(ExtensionError::HostError { code: 47, .. })
        ))
    }
    #[test]
    fn host_metrics_can_omit_unpopulated_fields() {
        assert_eq!(read(&["a", "b"]), Ok(bson::doc! {"b":5}))
    }
    #[test]
    fn malformed_host_metrics_fail() {
        assert!(matches!(
            read(&["a", "b", "c"]),
            Err(ExtensionError::FailedToParse(_))
        ))
    }
    #[test]
    fn missing_host_metrics_output_fails() {
        assert!(read(&["a"; 4]).is_err())
    }
    #[test]
    fn batch_size_is_not_truncated() {
        unsafe extern "C" fn set(
            _: *const MongoExtensionQueryExecutionContext,
            n: u64,
        ) -> *mut MongoExtensionStatus {
            if n == u64::MAX {
                status::status_ok()
            } else {
                status::new_error_status(1, "truncated")
            }
        }
        let vt = MongoExtensionQueryExecutionContextVTable {
            set_batch_size: Some(set),
            ..controls()
        };
        let q = MongoExtensionQueryExecutionContext { vtable: &vt };
        assert_eq!(
            StageContext::bound(Some(&q), None, None).set_batch_size(u64::MAX),
            Ok(())
        );
    }
}
