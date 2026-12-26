// SPDX-License-Identifier: GPL-3.0-or-later
//! GGUF headers (D-066, D-148), from files and partial downloads: parsing
//! never panics, asks for more bytes only when it needs them, keeps no more
//! than its limits, reads a prefix the same way as the whole; and the
//! estimate and the context chosen from any header are sound.
#![no_main]

use libfuzzer_sys::fuzz_target;
use termos_core::config::models::Context;
use termos_hw::accel::Accelerators;
use termos_models::{fit, gguf};

fuzz_target!(|data: &[u8]| {
    match gguf::parse(data) {
        Err(gguf::GgufError::Incomplete(need)) => {
            assert!(
                need > data.len() as u64,
                "asked for {need} with {} given",
                data.len()
            );
        }
        Err(_) => {}
        Ok(h) => {
            // Trailing bytes (the tensors) change nothing.
            let mut longer = data.to_vec();
            longer.extend_from_slice(&[0xAB; 64]);
            let again = gguf::parse(&longer).expect("a longer buffer parses too");
            assert_eq!(again.meta.len(), h.meta.len());
            let _ = (h.architecture(), h.name(), h.is_chat());
            let _ = (h.has_chat_template(), h.has_tools());
            let mut kept = 0;
            for v in h.meta.values() {
                if let gguf::Value::Array { len, numbers, .. } = v {
                    assert!(numbers.is_empty() || numbers.len() as u64 == *len);
                    assert!(numbers.len() as u64 <= gguf::MAX_LAYERS);
                    kept += numbers.len();
                }
            }
            assert!(kept <= 1 << 16, "{kept} numbers of arrays");
            let shape = h.shape();
            for context in [0, 4096, u64::MAX] {
                let e = fit::Estimate::new(u64::MAX / 3, shape.as_ref(), context);
                assert_eq!(e.files(), u64::MAX / 3);
                assert!(e.total() >= e.weights);
                for gpu in [false, true] {
                    let p = fit::place(&e, &Accelerators::default(), gpu);
                    let _ = p.describe();
                }
            }
            // A longer conversation never takes less, and what is chosen is
            // within the model's limit.
            let hw = Accelerators {
                memory_total: 32 << 30,
                memory_available: 16 << 30,
                ..Accelerators::default()
            };
            let (e, _) = fit::choose(4 << 30, shape.as_ref(), Context::Auto, &hw, false);
            assert!(e.context <= 32_768);
            if let Some(s) = shape {
                assert!(s.cache(4_096) <= s.cache(65_536));
                assert!(s.context.is_none_or(|c| e.context <= c));
            }
        }
    }
});
