//! Bounded blocking stages which operate on an ordered prefix of the upstream stream.

use crate::error::{ExtensionError, Result as ExtensionResult};
use crate::{byte_buf, status, sys::*, StageContext};
use bson::Document;

/// One owned BSON document and the associated opaque host metadata.
pub struct WindowRow {
    /// Original BSON bytes (preserved exactly when the stage only reorders).
    pub document: Vec<u8>,
    /// Serialized upstream metadata, empty when absent.
    pub metadata: Vec<u8>,
}

/// Batch callback that consumes the owned input rows and yields the output order.
pub type WindowFinish =
    dyn Fn(Vec<WindowRow>, &mut StageContext) -> ExtensionResult<Vec<WindowRow>> + Send + Sync;

/// Parameters of one bounded stage instance.
pub struct WindowSpec {
    /// Maximum number of upstream documents to consume.
    pub limit: usize,
    /// Maximum combined size of buffered BSON and metadata.
    pub max_bytes: usize,
    /// Called once per non-empty input window.
    pub finish: Box<WindowFinish>,
}

/// Construct a window from a stage's parsed BSON arguments.
pub type WindowFactory = fn(Document) -> Result<WindowSpec, String>;

pub(crate) struct WindowExec {
    spec: WindowSpec,
    input: Vec<WindowRow>,
    bytes: usize,
    output: Option<std::vec::IntoIter<WindowRow>>,
}

impl WindowExec {
    pub(crate) fn new(spec: WindowSpec) -> Self {
        Self {
            spec,
            input: Vec::new(),
            bytes: 0,
            output: None,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.input = Vec::new();
        self.bytes = 0;
        self.output = None;
    }

    pub(crate) fn stop(&mut self) {
        self.input = Vec::new();
        self.output = Some(Vec::new().into_iter());
    }

    pub(crate) unsafe fn next(
        &mut self,
        source: *mut MongoExtensionExecAggStage,
        ctx: *mut MongoExtensionQueryExecutionContext,
        out: *mut MongoExtensionGetNextResult,
    ) -> ExtensionResult<*mut MongoExtensionStatus> {
        use MongoExtensionGetNextResultCode::*;
        out.write(empty_result(kEOF));
        if self.output.is_none() {
            while !source.is_null() && self.input.len() < self.spec.limit {
                let mut row = empty_result(kEOF);
                let st = ((*(*source).vtable).get_next)(source, ctx, &mut row);
                if !st.is_null() {
                    if ((*(*st).vtable).get_code)(st) != MONGO_EXTENSION_STATUS_OK {
                        self.stop();
                        return Ok(st);
                    }
                    ((*(*st).vtable).destroy)(st);
                }
                if row.code == kPauseExecution {
                    out.write(row);
                    return Ok(status::status_ok());
                }
                let document = Container(row.result_document);
                let metadata = Container(row.result_metadata);
                if row.code == kEOF {
                    break;
                }
                let document = document.bytes()?;
                let metadata = metadata.bytes()?;
                self.bytes = self
                    .bytes
                    .saturating_add(document.len())
                    .saturating_add(metadata.len());
                if self.bytes > self.spec.max_bytes {
                    return Err(ExtensionError::Runtime(
                        "stage input exceeds the window byte limit".into(),
                    ));
                }
                self.input.push(WindowRow {
                    document: document.to_vec(),
                    metadata: metadata.to_vec(),
                });
            }
            let rows = std::mem::take(&mut self.input);
            let result = if rows.is_empty() {
                rows
            } else {
                let mut stage_ctx = StageContext::new();
                stage_ctx.bind_execution(ctx, None);
                (self.spec.finish)(rows, &mut stage_ctx)?
            };
            self.output = Some(result.into_iter());
        }
        if let Some(row) = self.output.as_mut().and_then(Iterator::next) {
            out.write(MongoExtensionGetNextResult {
                code: kAdvanced,
                result_document: container(row.document),
                result_metadata: container(row.metadata),
            });
        }
        Ok(status::status_ok())
    }
}

fn container(bytes: Vec<u8>) -> MongoExtensionByteContainer {
    if bytes.is_empty() {
        return super::map_transform::empty_byte_container();
    }
    MongoExtensionByteContainer {
        type_: MongoExtensionByteContainerType::kByteBuf,
        bytes: MongoExtensionByteContainerBytes {
            buf: byte_buf::into_raw_byte_buf(bytes),
        },
    }
}

fn empty_result(code: MongoExtensionGetNextResultCode) -> MongoExtensionGetNextResult {
    MongoExtensionGetNextResult {
        code,
        result_document: super::map_transform::empty_byte_container(),
        result_metadata: super::map_transform::empty_byte_container(),
    }
}

struct Container(MongoExtensionByteContainer);

impl Container {
    unsafe fn bytes(&self) -> ExtensionResult<&[u8]> {
        let view = match self.0.type_ {
            MongoExtensionByteContainerType::kByteView => self.0.bytes.view,
            MongoExtensionByteContainerType::kByteBuf => {
                let buf = self.0.bytes.buf;
                if buf.is_null() {
                    return Err(ExtensionError::Runtime("null upstream buffer".into()));
                }
                ((*(*buf).vtable).get_view)(buf)
            }
        };
        if view.len == 0 {
            return Ok(&[]);
        }
        if view.data.is_null() || view.len > isize::MAX as u64 {
            return Err(ExtensionError::Runtime("invalid upstream byte view".into()));
        }
        Ok(std::slice::from_raw_parts(view.data, view.len as usize))
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if self.0.type_ == MongoExtensionByteContainerType::kByteBuf {
            unsafe {
                let buf = self.0.bytes.buf;
                if !buf.is_null() {
                    ((*(*buf).vtable).destroy)(buf);
                }
            }
        }
    }
}
