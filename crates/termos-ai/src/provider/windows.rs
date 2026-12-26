// SPDX-License-Identifier: GPL-3.0-or-later
//! How much a provider's models take, learned on the way.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use termos_core::config::agents::ProviderConfig;

use super::{ModelInfo, ProviderError, Reply};

/// What is known of the models' windows, in tokens.
#[derive(Debug, Default)]
pub(super) struct Windows {
    /// The user's word, for all of the provider's models.
    set: Option<u32>,
    known: Mutex<Known>,
}

#[derive(Debug, Default)]
struct Known {
    listed: BTreeMap<String, u32>,
    /// Where the server drew the line itself.
    refused: BTreeMap<String, u32>,
}

impl Windows {
    pub(super) fn new(cfg: &ProviderConfig) -> Self {
        Self {
            set: cfg.context.map(std::num::NonZeroU32::get),
            known: Mutex::default(),
        }
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn of(&self, model: &str) -> Option<u32> {
        let known = self.known();
        let refused = known.refused.get(model).copied();
        // The user goes before the list.
        let said = self.set.or_else(|| known.listed.get(model).copied());
        // Both can be wrong, and what was refused does not fit. Or the server
        // was started again since, with less.
        match (said, refused) {
            (Some(said), Some(refused)) => Some(said.min(refused)),
            (said, refused) => said.or(refused),
        }
    }

    /// From the list of models.
    pub(super) fn listed(&self, models: &[ModelInfo]) {
        let mut known = self.known();
        for m in models {
            let window = m.context.and_then(|c| u32::try_from(c).ok());
            if let Some(w) = window.filter(|w| *w > 0) {
                known.listed.insert(m.id.clone(), w);
            }
        }
    }

    /// From how a request went.
    pub(super) fn learn(&self, model: &str, went: &Result<Reply, ProviderError>) {
        let mut known = self.known();
        match went {
            Ok(reply) => {
                // It was started again with more room.
                let line = known.refused.get(model).copied();
                if line.is_some_and(|l| reply.usage.total() > u64::from(l)) {
                    known.refused.remove(model);
                }
            }
            Err(e) => {
                if let Some(limit) = e.too_long.and_then(|t| t.limit) {
                    known.refused.insert(model.to_owned(), limit);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ErrorKind, StopReason, TooLong, Usage};
    use termos_core::config::agents::ProviderKind;

    #[test]
    fn a_refusal_counts_more_than_a_list_or_a_setting() {
        let model = |id: &str, context| ModelInfo {
            id: id.into(),
            name: None,
            context,
            max_output: None,
            price: None,
        };
        let refusal = |limit| {
            let mut e = ProviderError::new(ErrorKind::TooLong, "too long");
            e.too_long = Some(TooLong { sent: None, limit });
            Err(e)
        };
        let reply = |input| {
            let usage = Usage {
                input,
                ..Usage::default()
            };
            Ok(Reply::new(Vec::new(), StopReason::EndTurn, usage))
        };
        let mut cfg = ProviderConfig::new(ProviderKind::OpenaiCompatible);
        let w = Windows::new(&cfg);
        assert_eq!(w.of("a"), None);
        w.listed(&[
            model("a", Some(131_072)),
            model("b", None),
            model("c", Some(0)),
        ]);
        assert_eq!(
            (w.of("a"), w.of("b"), w.of("c")),
            (Some(131_072), None, None)
        );
        w.learn("a", &refusal(None));
        assert_eq!(w.of("a"), Some(131_072));
        w.learn("a", &refusal(Some(8192)));
        assert_eq!(w.of("a"), Some(8192));
        // Listed again, it is still what the server takes.
        w.listed(&[model("a", Some(131_072))]);
        w.learn("a", &reply(8000));
        assert_eq!(w.of("a"), Some(8192));
        // Started again with less.
        w.listed(&[model("a", Some(4096))]);
        assert_eq!(w.of("a"), Some(4096));
        w.listed(&[model("a", Some(131_072))]);
        w.learn("a", &reply(9000));
        assert_eq!(w.of("a"), Some(131_072));

        cfg.context = std::num::NonZeroU32::new(32_768);
        let w = Windows::new(&cfg);
        w.listed(&[model("a", Some(131_072))]);
        assert_eq!(
            (w.of("a"), w.of("never listed")),
            (Some(32_768), Some(32_768))
        );
        w.learn("a", &refusal(Some(200_000)));
        assert_eq!(w.of("a"), Some(32_768));
        w.learn("a", &refusal(Some(4096)));
        assert_eq!(w.of("a"), Some(4096));
    }
}
