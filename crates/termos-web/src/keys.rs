// SPDX-License-Identifier: GPL-3.0-or-later
//! The page's own keys: of its certificate on the home network, and the one
//! that signs notifications (D-184). They say that this is the same TermOS as
//! before and open nothing of the user's, so they lie in a file that only the
//! user can read, as SSH's host keys do.

#[cfg(feature = "tls")]
mod made;
#[cfg(feature = "tls")]
pub use made::Keys;

/// This build has no keys.
#[cfg(not(feature = "tls"))]
#[derive(Debug)]
pub struct Keys {
    pub fingerprint: String,
}

#[cfg(not(feature = "tls"))]
impl Keys {
    pub fn open(_: &std::path::Path) -> Result<Self, String> {
        Err("this build of TermOS has no TLS support (the `tls` feature)".into())
    }
}
