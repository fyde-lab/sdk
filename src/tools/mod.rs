//! Cross-domain building blocks that aren't a domain of their own: logging,
//! hex encoding, the HTTP clients' starting point, the script store, the device's locale, the Lua sandbox, the local SQLite client, the client's own
//! directory, the on-device models (their files and their runtime) and test
//! fixtures.

pub(crate) mod client_dir;
pub(crate) mod hex;
pub(crate) mod http;
pub(crate) mod locale;
pub(crate) mod log;
pub(crate) mod models;
pub(crate) mod onnx;
pub(crate) mod sandbox;
pub(crate) mod sql;
pub(crate) mod store;
#[cfg(any(test, feature = "testing"))]
pub(crate) mod testing;
pub(crate) mod tract;
