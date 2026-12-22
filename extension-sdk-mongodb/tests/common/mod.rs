//! Shared mocks for integration tests (`mod common;` from each `tests/*.rs` crate).

use std::mem::ManuallyDrop;

use extension_sdk_mongodb::status;
use extension_sdk_mongodb::sys::{
    MongoExtensionAggStageAstNode, MongoExtensionAggStageDescriptor,
    MongoExtensionAggStageParseNode, MongoExtensionByteView, MongoExtensionHostPortal,
    MongoExtensionHostPortalVTable, MongoExtensionHostServices, MongoExtensionHostServicesVTable,
    MongoExtensionLogger, MongoExtensionPipelineRewriteRule, MongoExtensionStatus,
};
use extension_sdk_mongodb::version::EXTENSION_API_VERSION;

// Each integration test compiles this module separately and may supply its own callback.
#[allow(dead_code)]
pub(super) unsafe extern "C" fn mock_register_ok(
    _portal: *const MongoExtensionHostPortal,
    _descriptor: *const MongoExtensionAggStageDescriptor,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

unsafe extern "C" fn mock_get_extension_options(
    _portal: *const MongoExtensionHostPortal,
) -> MongoExtensionByteView {
    static OPTS: &[u8] = b"sharedLibraryPath: /tmp/x.so\n";
    MongoExtensionByteView {
        data: OPTS.as_ptr(),
        len: OPTS.len() as u64,
    }
}

unsafe extern "C" fn mock_register_stage_rules(
    _portal: *const MongoExtensionHostPortal,
    _stage_name: MongoExtensionByteView,
    _rules: *const MongoExtensionPipelineRewriteRule,
    _num_rules: usize,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

unsafe extern "C" fn mock_get_logger() -> *mut MongoExtensionLogger {
    std::ptr::null_mut()
}

unsafe extern "C" fn mock_user_asserted(_msg: MongoExtensionByteView) -> *mut MongoExtensionStatus {
    status::status_ok()
}

unsafe extern "C" fn mock_tripwire_asserted(
    _msg: MongoExtensionByteView,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

unsafe extern "C" fn mock_mark_idle_thread_block(
    _out: *mut *mut extension_sdk_mongodb::sys::MongoExtensionIdleThreadBlock,
    _name: *const std::ffi::c_char,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

unsafe extern "C" fn mock_create_host_agg_stage_parse_node(
    _bson: MongoExtensionByteView,
    _out: *mut *mut MongoExtensionAggStageParseNode,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

unsafe extern "C" fn mock_create_id_lookup(
    _bson: MongoExtensionByteView,
    _out: *mut *mut MongoExtensionAggStageAstNode,
) -> *mut MongoExtensionStatus {
    status::status_ok()
}

/// Mock host portal + services. Vtables are `Box::into_raw` allocations; `portal`/`svcs` hold those
/// addresses as `*const` (ABI). We never move a `Box` after forming a pointer into it (Miri-safe).
pub(super) struct MockHost {
    portal: ManuallyDrop<Box<MongoExtensionHostPortal>>,
    svcs: ManuallyDrop<Box<MongoExtensionHostServices>>,
    portal_vt: *mut MongoExtensionHostPortalVTable,
    svcs_vt: *mut MongoExtensionHostServicesVTable,
}

impl MockHost {
    pub(super) fn new(
        register: unsafe extern "C" fn(
            *const MongoExtensionHostPortal,
            *const MongoExtensionAggStageDescriptor,
        ) -> *mut MongoExtensionStatus,
    ) -> Box<Self> {
        let portal_vt = Box::new(MongoExtensionHostPortalVTable {
            register_stage_descriptor: register,
            get_extension_options: mock_get_extension_options,
            register_stage_rules: mock_register_stage_rules,
        });
        let portal_vt_raw = Box::into_raw(portal_vt);

        let svcs_vt = Box::new(MongoExtensionHostServicesVTable {
            get_logger: mock_get_logger,
            user_asserted: mock_user_asserted,
            tripwire_asserted: mock_tripwire_asserted,
            mark_idle_thread_block: mock_mark_idle_thread_block,
            create_host_agg_stage_parse_node: mock_create_host_agg_stage_parse_node,
            create_id_lookup: mock_create_id_lookup,
            create_document_results_and_metadata: None,
        });
        let svcs_vt_raw = Box::into_raw(svcs_vt);

        let portal = Box::new(MongoExtensionHostPortal {
            vtable: portal_vt_raw,
            host_extensions_api_version: EXTENSION_API_VERSION,
            host_mongodb_max_wire_version: 0,
        });
        let svcs = Box::new(MongoExtensionHostServices {
            vtable: svcs_vt_raw,
        });

        Box::new(Self {
            portal: ManuallyDrop::new(portal),
            svcs: ManuallyDrop::new(svcs),
            portal_vt: portal_vt_raw,
            svcs_vt: svcs_vt_raw,
        })
    }

    // Entry-point failure tests stop before portal initialization.
    #[allow(dead_code)]
    pub(super) fn portal(&self) -> &MongoExtensionHostPortal {
        &self.portal
    }

    pub(super) fn services(&self) -> &MongoExtensionHostServices {
        &self.svcs
    }
}

impl Drop for MockHost {
    fn drop(&mut self) {
        unsafe {
            ManuallyDrop::drop(&mut self.portal);
            ManuallyDrop::drop(&mut self.svcs);
            drop(Box::from_raw(self.portal_vt));
            drop(Box::from_raw(self.svcs_vt));
        }
    }
}
