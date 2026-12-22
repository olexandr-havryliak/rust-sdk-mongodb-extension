//! Passthrough extension: `get_extension_impl` + mocked `initialize` registers the descriptor.

mod common;

use common::{mock_register_ok, MockHost};
use extension_sdk_mongodb::default_map_stage_static_properties;
use extension_sdk_mongodb::passthrough::{get_extension_impl, StageGlobals};
use extension_sdk_mongodb::version::EXTENSION_API_VERSION;
use extension_sdk_mongodb::{
    status,
    sys::{
        MongoExtension, MongoExtensionAggStageDescriptor, MongoExtensionHostPortal,
        MongoExtensionStatus, MONGO_EXTENSION_STATUS_OK,
    },
};

#[test]
fn passthrough_initialize_preserves_registration_status() {
    unsafe extern "C" fn reject(
        _: *const MongoExtensionHostPortal,
        _: *const MongoExtensionAggStageDescriptor,
    ) -> *mut MongoExtensionStatus {
        status::new_error_status(73, "descriptor rejected")
    }
    let host = MockHost::new(mock_register_ok);
    let globals = StageGlobals {
        name: "$passSdkInitTest",
        expect_empty: false,
        static_properties_doc: default_map_stage_static_properties,
        expand_from_args_doc: None,
    };
    let mut out: *const MongoExtension = std::ptr::null();
    unsafe {
        let st = get_extension_impl(
            globals,
            EXTENSION_API_VERSION,
            std::ptr::from_ref(host.services()),
            std::ptr::addr_of_mut!(out),
        );
        assert!(!st.is_null());
        let svt = (*st).vtable;
        assert_eq!(((*svt).get_code)(st), MONGO_EXTENSION_STATUS_OK);
        ((*svt).destroy)(st);
        assert!(!out.is_null());

        let ev = (*out).vtable;
        let rejecting = MockHost::new(reject);
        let failed = ((*ev).initialize)(out, rejecting.portal());
        assert!(!failed.is_null());
        let vt = &*(*failed).vtable;
        assert_eq!((vt.get_code)(failed), 73);
        let message = (vt.get_reason)(failed);
        assert_eq!(
            std::slice::from_raw_parts(message.data, message.len as usize),
            b"descriptor rejected"
        );
        (vt.destroy)(failed);

        let init_st = ((*ev).initialize)(out, std::ptr::from_ref(host.portal()));
        assert!(!init_st.is_null());
        let iv = (*init_st).vtable;
        assert_eq!(((*iv).get_code)(init_st), MONGO_EXTENSION_STATUS_OK);
        ((*iv).destroy)(init_st);
    }
}
