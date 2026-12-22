//! Extension-owned [`MongoExtensionByteBuf`](crate::sys::MongoExtensionByteBuf) helpers.

use std::boxed::Box;

use crate::sys::{
    MongoExtensionByteBuf, MongoExtensionByteBufVTable, MongoExtensionByteView,
    MongoExtensionStatus,
};

/// Heap object: C-visible `MongoExtensionByteBuf` plus owned bytes.
#[repr(C)]
pub struct OwnedByteBuf {
    /// Public ABI header (must be first).
    pub base: MongoExtensionByteBuf,
    /// Owned BSON or other payload.
    pub data: Vec<u8>,
}

unsafe extern "C" fn byte_buf_destroy(p: *mut MongoExtensionByteBuf) {
    if p.is_null() {
        return;
    }
    let this = p.cast::<OwnedByteBuf>();
    drop(Box::from_raw(this));
}

unsafe extern "C" fn byte_buf_get_view(p: *const MongoExtensionByteBuf) -> MongoExtensionByteView {
    let this = p.cast::<OwnedByteBuf>();
    let s = &(*this).data;
    MongoExtensionByteView {
        data: s.as_ptr(),
        len: s.len() as u64,
    }
}

static BYTE_BUF_VTABLE: MongoExtensionByteBufVTable = MongoExtensionByteBufVTable {
    destroy: byte_buf_destroy,
    get_view: byte_buf_get_view,
};

/// Build a host-owned buffer (caller receives ownership per API docs).
pub fn into_raw_byte_buf(bytes: Vec<u8>) -> *mut MongoExtensionByteBuf {
    let b = Box::new(OwnedByteBuf {
        base: MongoExtensionByteBuf {
            vtable: &BYTE_BUF_VTABLE,
        },
        data: bytes,
    });
    Box::into_raw(b)
        .cast::<OwnedByteBuf>()
        .cast::<MongoExtensionByteBuf>()
}

/// Convenience: BSON document to raw byte buffer for the host.
pub fn from_bson(doc: &bson::Document) -> Result<*mut MongoExtensionByteBuf, bson::ser::Error> {
    let mut v = Vec::new();
    doc.to_writer(&mut v)?;
    Ok(into_raw_byte_buf(v))
}

/// Wrap `Ok(buf_ptr)` or map BSON encode error to a fresh error [`MongoExtensionStatus`](crate::sys::MongoExtensionStatus).
pub fn from_bson_status(
    doc: &bson::Document,
) -> Result<*mut MongoExtensionByteBuf, *mut MongoExtensionStatus> {
    match from_bson(doc) {
        Ok(p) => Ok(p),
        Err(e) => Err(crate::status::new_error_status(-1, format!("{e}"))),
    }
}

pub(crate) fn view(data: &[u8]) -> MongoExtensionByteView {
    MongoExtensionByteView {
        data: data.as_ptr(),
        len: data.len() as u64,
    }
}

// The caller guarantees readable storage for the lifetime of the borrowed view.
pub(crate) unsafe fn bytes(v: &MongoExtensionByteView) -> crate::ExtensionResult<&[u8]> {
    if v.len == 0 {
        return Ok(&[]);
    }
    if v.data.is_null() || v.len > isize::MAX as u64 {
        return Err(crate::ExtensionError::BadValue("invalid byte view".into()));
    }
    Ok(std::slice::from_raw_parts(v.data, v.len as usize))
}

pub(crate) unsafe fn take_bytes(
    buf: *mut MongoExtensionByteBuf,
) -> crate::ExtensionResult<Vec<u8>> {
    if buf.is_null() {
        return Err(crate::ExtensionError::Runtime("missing host buffer".into()));
    }
    let vt = &*(*buf).vtable;
    let v = (vt.get_view)(buf);
    let result = bytes(&v).map(<[u8]>::to_vec);
    (vt.destroy)(buf);
    result
}

pub(crate) unsafe fn take_document(
    buf: *mut MongoExtensionByteBuf,
) -> crate::ExtensionResult<bson::Document> {
    bson::from_slice(&take_bytes(buf)?)
        .map_err(|e| crate::ExtensionError::FailedToParse(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn null_empty_view_is_empty() {
        let v = MongoExtensionByteView {
            data: std::ptr::null(),
            len: 0,
        };
        assert_eq!(unsafe { bytes(&v) }.unwrap(), &[] as &[u8]);
    }
    #[test]
    fn null_nonempty_view_is_invalid() {
        let v = MongoExtensionByteView {
            data: std::ptr::null(),
            len: 4,
        };
        assert!(unsafe { bytes(&v) }.is_err());
    }
    #[test]
    fn oversized_view_is_invalid() {
        let v = MongoExtensionByteView {
            data: b"x".as_ptr(),
            len: u64::MAX,
        };
        assert!(unsafe { bytes(&v) }.is_err());
    }
    #[test]
    fn rejects_missing_document() {
        assert!(unsafe { take_document(std::ptr::null_mut()) }.is_err());
    }
    #[test]
    fn malformed_document_is_rejected() {
        assert!(unsafe { take_document(into_raw_byte_buf(vec![1, 2])) }.is_err());
    }
}
