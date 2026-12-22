//! Server fixtures for the Rust SDK for MongoDB Extensions.
//! Each shared library exports one pair of MongoDB entry points.

#[cfg(not(any(feature = "typed", feature = "passthrough", feature = "window")))]
mod map;
#[cfg(feature = "typed")]
mod typed;
#[cfg(feature = "window")]
mod window;
#[cfg(feature = "passthrough")]
extension_sdk_mongodb::export_transform_stage!("$sdkPass", true);
