// SPDX-License-Identifier: GPL-3.0-or-later
//! Whether a key is one, for a service that lists its models for everybody:
//! there [`super::Provider::list_models`] proves nothing.

use secrecy::{ExposeSecret as _, SecretString};
use termos_core::redact::Redactor;

use super::http::{client, get_json};
use super::{ErrorKind, ProviderError};

/// Asks `url`, which only a good key opens. The key is in no error.
pub async fn key_opens(url: &str, key: &SecretString) -> Result<(), ProviderError> {
    let mut value =
        reqwest::header::HeaderValue::from_str(&format!("Bearer {}", key.expose_secret()))
            .map_err(|_| {
                ProviderError::new(
                    ErrorKind::Config,
                    "the API key has characters a header cannot carry",
                )
            })?;
    value.set_sensitive(true);
    let req = client(url)?
        .get(url)
        .header(reqwest::header::AUTHORIZATION, value);
    get_json(req).await.map(|_| ()).map_err(|mut e| {
        let mut redactor = Redactor::new();
        redactor.add(key);
        e.message = redactor.text_known(&e.message);
        e
    })
}
