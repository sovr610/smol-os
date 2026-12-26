// SPDX-License-Identifier: GPL-3.0-or-later
//! What the memory of a conversation depends on, from a model file's header
//! or its `config.json` (D-148).
//!
//! Most layers keep a key and a value for every token of the context. In
//! today's models many do not: they look back a fixed number of tokens
//! (sliding windows), keep a state of a fixed size (recurrent layers), or
//! use the keys of another layer. Counting them all as full attention asks
//! for several times the memory, and the context comes out too short.
//!
//! The rules are llama.cpp's, as of the build TermOS installs:
//! `src/models/*.cpp` say which layers are which, `llama-hparams.cpp` and
//! `llama-kv-cache*.cpp` how much each keeps. Some of them are nowhere in
//! the file, so an architecture that is not in the table and has a key that
//! tells of such layers is counted as full attention, and marked as
//! ([`Shape::known`]) not known.

use serde_json::Value;

use crate::gguf::{Header, MAX_LAYERS};

/// Tokens a model works on at once (llama.cpp's `--ubatch-size`).
pub const UBATCH: u64 = 512;
/// Bytes of a number in the caches (f16) and in a recurrent state (f32).
const F16: u64 = 2;
const F32: u64 = 4;

/// What the memory of one conversation depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Shape {
    /// The layers that run.
    pub layers: u64,
    /// The context the model was trained for, if known.
    pub context: Option<u64>,
    /// Bytes per token in the layers that see the whole context.
    pub full: u64,
    /// Bytes per token in the layers that see only [`Shape::window`] tokens.
    pub windowed: u64,
    pub window: u64,
    /// Bytes of the recurrent layers' state, whatever the context.
    pub recurrent: u64,
    /// Bytes of the weights that llama.cpp leaves on the disk, and reads
    /// from there row by row: a table of embeddings that can be larger than
    /// the rest of the model.
    pub table: u64,
    /// Whether the count follows llama.cpp's rules for this architecture.
    /// Else it is a cautious one: every layer as full attention.
    pub known: bool,
}

/// llama.cpp rounds a cache up to this many tokens.
fn padded(tokens: u64) -> u64 {
    tokens.div_ceil(256).saturating_mul(256)
}

impl Shape {
    /// A model whose layers all see the whole context.
    pub fn plain(
        layers: u64,
        kv_heads: u64,
        key_dim: u64,
        value_dim: u64,
        context: Option<u64>,
    ) -> Self {
        Self {
            layers,
            context,
            full: layers
                .saturating_mul(kv_heads)
                .saturating_mul(key_dim.saturating_add(value_dim))
                .saturating_mul(F16),
            known: true,
            ..Self::default()
        }
    }

    /// Bytes of the caches for one conversation of `context` tokens.
    pub fn cache(&self, context: u64) -> u64 {
        let cells = padded(context);
        let window = padded(cells.min(self.window.saturating_add(UBATCH)));
        self.full
            .saturating_mul(cells)
            .saturating_add(self.windowed.saturating_mul(window))
            .saturating_add(self.recurrent)
    }

    /// Bytes of one of llama.cpp's checkpoints: what cannot be rolled back
    /// (windows and recurrent states). 0: the model needs none.
    pub fn checkpoint(&self, context: u64) -> u64 {
        self.windowed
            .saturating_mul(self.window.min(context))
            .saturating_add(self.recurrent)
    }
}

/// Which of an architecture's layers do not see the whole context.
#[derive(Clone, Copy)]
enum Rule {
    /// All of them do.
    Plain,
    /// Windowed by the file's pattern (one entry per layer, or a period: the
    /// last of each group is full, or the first). Without one, `period`;
    /// 0: the file must have one.
    Window { period: u64, full_first: bool },
    /// Recurrent as listed, else all but every nth (`full_attention_interval`).
    Listed,
    /// Recurrent where a layer has no KV heads.
    NoHeads,
    /// The same, where it has no feed-forward part either. A layer with one
    /// has neither cache nor state.
    NoHeadsNoForward,
    /// Every layer has both.
    Both,
}

/// The smallest table llama.cpp leaves on the disk.
const LARGE_TABLE: u64 = 4 << 30;

fn rule(arch: &str, layers: u64) -> Option<Rule> {
    let window = |period| Rule::Window {
        period,
        full_first: false,
    };
    Some(match arch {
        "qwen35" | "qwen35moe" | "qwen3next" | "qwen4exp" => Rule::Listed,
        "granitehybrid" | "jamba" | "lfm2" | "lfm2moe" | "lfm3" | "plamo2" => Rule::NoHeads,
        "nemotron_h" | "nemotron_h_moe" => Rule::NoHeadsNoForward,
        "falcon-h1" | "inkling2" | "inkling2_loop" => Rule::Both,
        "gemma2" | "gpt-oss" => window(2),
        "gemma3n" | "ricursive" => window(5),
        "gemma3" => window(6),
        "plamo3" => window(8),
        "cohere2" | "olmo2" | "exaone-moe" | "afmoe" | "mellum" | "muse-glimmer" | "llama4"
        | "ergo" | "limite" => window(4),
        "cohere2moe" | "smallthinker" | "laguna" => Rule::Window {
            period: 4,
            full_first: true,
        },
        "gemma4" | "mimo2" | "step35" | "muse-spark" | "granite_swa" | "domynedge" | "beam"
        | "flint" | "maple" | "spark2_5" | "maion-coder" | "bienenelfe1" | "kolibri1" => window(0),
        // Only the large one has windows.
        "exaone4" if layers == 64 => window(4),
        // Its windows are switched off in llama.cpp.
        "phi3" | "exaone4" | "nanbeige" => Rule::Plain,
        _ => return None,
    })
}

/// Keys that tell of layers which do not simply keep every token.
const SPECIAL: &[&str] = &[
    "attention.sliding_window",
    "attention.recurrent_layers",
    "attention.compress_ratios",
    "attention.shared_kv_layers",
    "attention.kv_source_map",
    "attention.kv_source_layers",
    "attention.indexer.key_length",
    "attention.key_length_mla_swa",
    "full_attention_interval",
    "ssm.state_size",
    "ssm.inner_size",
    "kda.head_dim",
    "wkv.head_size",
    "shortconv.l_cache",
];

/// The shape of the model a GGUF header describes.
pub(crate) fn of(h: &Header) -> Option<Shape> {
    let arch = h.architecture()?;
    let all = h.arch_u64("block_count")?;
    let embedding = h.arch_u64("embedding_length")?;
    let context = h.arch_u64("context_length");
    let get = |key: &str| h.arch_u64(key).unwrap_or(0);

    // The first layer that has heads tells their size.
    let bound = all.min(MAX_LAYERS);
    let heads_of = |i| h.of_layer("attention.head_count", i).unwrap_or(0);
    let heads = (0..bound).map(heads_of).find(|n| *n > 0).unwrap_or(0);
    let kv_heads = |i| {
        h.of_layer("attention.head_count_kv", i)
            .unwrap_or_else(|| heads_of(i))
    };
    let most = (0..bound).map(kv_heads).max().unwrap_or(heads);
    let dim = embedding.checked_div(heads).unwrap_or(0);
    let or = |key: &str, other: u64| h.arch_u64(key).unwrap_or(other);
    let key = or("attention.key_length", dim);
    let value = or("attention.value_length", dim);
    // Latent attention keeps one compressed row and no values.
    let latent = get("attention.key_length_mla") > 0 && get("attention.value_length_mla") > 0;
    let row = |key: u64, value: u64| {
        key.saturating_add(if latent { 0 } else { value })
            .saturating_mul(F16)
    };
    let full_row = row(key, value);
    let window_row = row(
        or("attention.key_length_swa", key),
        or("attention.value_length_swa", value),
    );
    let index_row = get("attention.indexer.key_length").saturating_mul(2 * F16);

    // The state of one layer that has one, for one conversation.
    let state = match (arch, get("shortconv.l_cache")) {
        (_, 0) => state_of(
            get("ssm.conv_kernel"),
            get("ssm.inner_size"),
            get("ssm.state_size"),
            get("ssm.group_count"),
        ),
        ("inkling2" | "inkling2_loop", n) => most
            .saturating_mul(key)
            .saturating_add(embedding)
            .saturating_mul(2 * F32)
            .saturating_mul(n - 1),
        (_, n) => embedding.saturating_mul(F32).saturating_mul(n - 1),
    };
    if heads == 0 && state == 0 {
        return None;
    }

    // The last blocks may be for drafting (MTP), which TermOS does not use.
    let layers = all.saturating_sub(get("nextn_predict_layers"));
    // Some models run layers again, and each pass keeps what it needs.
    let (start, end, passes) = match arch {
        "nanbeige" => (0, layers, get("num_loops")),
        _ => (
            get("loop.start"),
            get("loop.end").min(layers),
            get("loop.count"),
        ),
    };
    let again = passes
        .saturating_sub(1)
        .saturating_mul(end.saturating_sub(start));
    let runs = all.saturating_add(again);

    let special = SPECIAL.iter().any(|k| match h.arch_u64(k) {
        Some(n) => n > 0,
        None => h.has(k),
    });
    let rule = rule(arch, all).or_else(|| (!special).then_some(Rule::Plain));
    let Some(rule) = rule.filter(|_| runs <= MAX_LAYERS) else {
        // Not known: every layer as if it kept every token and a state.
        let kda = get("kda.head_dim");
        let kda = kda
            .saturating_mul(heads)
            .saturating_mul(kda.saturating_add(9))
            .saturating_mul(F32);
        return Some(Shape {
            layers: all,
            context,
            full: most
                .max(1)
                .saturating_mul(full_row)
                .saturating_add(index_row)
                .saturating_mul(runs),
            recurrent: state.saturating_add(kda).saturating_mul(runs),
            table: table_of(h),
            known: false,
            ..Shape::default()
        });
    };

    let window = match (arch, h.arch_u64("attention.sliding_window")) {
        // Fixed in llama.cpp, whatever the file says but 0.
        ("llama4", None | Some(1..)) => 8192,
        ("smallthinker", Some(1..)) | ("gemma2" | "exaone4", None) => 4096,
        (_, n) => n.unwrap_or(0),
    };
    let own_until = match arch {
        "gemma3n" => 20,
        _ => all.saturating_sub(get("attention.shared_kv_layers")),
    };
    let pattern = h.layers_of("attention.sliding_window_pattern");
    let listed = h.layers_of("attention.recurrent_layers");
    let at = |list: &[u64], i: u64| {
        usize::try_from(i)
            .ok()
            .and_then(|i| list.get(i))
            .is_some_and(|n| *n != 0)
    };
    let mut shape = Shape {
        layers,
        context,
        window,
        table: table_of(h),
        known: true,
        ..Shape::default()
    };
    let repeated = (start..end).cycle().take(again as usize);
    for i in (0..layers).chain(repeated) {
        let no_heads = kv_heads(i) == 0;
        let (attends, recurrent) = match rule {
            Rule::Plain | Rule::Window { .. } => (true, false),
            Rule::Listed => {
                let r = match listed {
                    Some(l) => at(l, i),
                    None => !(i + 1).is_multiple_of(or("full_attention_interval", 4).max(1)),
                };
                (!r, r)
            }
            Rule::NoHeads => (!no_heads, no_heads),
            Rule::NoHeadsNoForward => {
                let forward = h.of_layer("feed_forward_length", i).unwrap_or(0) > 0;
                (!no_heads && !forward, no_heads && !forward)
            }
            Rule::Both => (true, true),
        };
        let windowed = window > 0
            && match rule {
                Rule::Window { period, full_first } => match pattern {
                    Some(p) => at(p, i),
                    None => match or("attention.sliding_window_pattern", period) {
                        0 => false,
                        n if full_first => !i.is_multiple_of(n),
                        n => i % n < n - 1,
                    },
                },
                // LFM2 has no pattern: its window is for all that attend.
                Rule::NoHeads | Rule::Both => pattern.map_or(arch == "lfm2", |p| at(p, i)),
                _ => false,
            };
        if recurrent {
            shape.recurrent = shape.recurrent.saturating_add(state);
        }
        if !attends || i >= own_until {
            continue;
        }
        let bytes = kv_heads(i).saturating_mul(if windowed { window_row } else { full_row });
        if windowed {
            shape.windowed = shape.windowed.saturating_add(bytes);
        } else {
            shape.full = shape.full.saturating_add(bytes).saturating_add(index_row);
        }
    }
    Some(shape)
}

/// Bytes of a recurrent layer's state: a convolution's last inputs, and what
/// it has made of all tokens before.
fn state_of(conv: u64, inner: u64, size: u64, groups: u64) -> u64 {
    conv.saturating_sub(1)
        .saturating_mul(inner.saturating_add(groups.saturating_mul(2).saturating_mul(size)))
        .saturating_add(size.saturating_mul(inner))
        .saturating_mul(F32)
}

/// What stays on the disk ([`Shape::table`]): rows for every pair or triple
/// of tokens. The header has their number, not their type: counted in the
/// smallest that quantizers choose for it, 4.5 bits a number.
fn table_of(h: &Header) -> u64 {
    let list = |key| h.layers_of(key).unwrap_or(&[]);
    let rows = list("ple.head_offsets")
        .iter()
        .zip(list("ple.head_vocab_sizes"))
        .map(|(from, n)| from.saturating_add(*n))
        .max()
        .unwrap_or(0);
    let row = h.arch_u64("embedding_length_per_layer_input").unwrap_or(0);
    let bytes = rows.saturating_mul(row) / 16 * 9;
    if bytes > LARGE_TABLE { bytes } else { 0 }
}

/// The shape a Hugging Face `config.json` describes.
pub fn of_config(v: &Value) -> Option<Shape> {
    // A model that also sees or hears has the language model's part apart.
    let v = v
        .get("text_config")
        .filter(|t| t.get("num_hidden_layers").is_some())
        .unwrap_or(v);
    let get = |k: &str| v.get(k).and_then(Value::as_u64);
    let layers = get("num_hidden_layers")?;
    let heads = get("num_attention_heads")?;
    let hidden = get("hidden_size")?;
    let dim = get("head_dim").unwrap_or_else(|| hidden.checked_div(heads).unwrap_or(0));
    let kv_heads = get("num_key_value_heads").unwrap_or(heads);
    let context = get("max_position_embeddings");
    let mut shape = Shape::plain(layers, kv_heads, dim, dim, context);
    let kinds = v.get("layer_types").and_then(Value::as_array);
    let Some(kinds) = kinds.filter(|k| k.len() as u64 == layers && layers <= MAX_LAYERS) else {
        // Something else than attention, and not where.
        shape.known = !v.as_object().is_some_and(|o| {
            o.keys().any(|k| {
                ["linear_", "mamba_", "ssm_", "kda_"]
                    .iter()
                    .any(|p| k.starts_with(p))
            })
        });
        return Some(shape);
    };
    let row = |heads: u64, dim: u64| heads.saturating_mul(dim).saturating_mul(2 * F16);
    // The layers that see everything can have other heads (Gemma 4).
    let full_row = row(
        get("num_global_key_value_heads").unwrap_or(kv_heads),
        get("global_head_dim").unwrap_or(dim),
    );
    let of = |k: &str| get(k).unwrap_or(0);
    let linear = state_of(
        of("linear_conv_kernel_dim"),
        of("linear_num_value_heads").saturating_mul(of("linear_value_head_dim")),
        of("linear_key_head_dim"),
        of("linear_num_key_heads"),
    );
    let mamba = state_of(
        of("mamba_d_conv"),
        of("mamba_expand").saturating_mul(hidden),
        of("mamba_d_state"),
        of("mamba_n_groups"),
    );
    shape.full = 0;
    shape.window = of("sliding_window");
    for kind in kinds {
        match kind.as_str() {
            Some("sliding_attention") if shape.window > 0 => {
                shape.windowed = shape.windowed.saturating_add(row(kv_heads, dim));
            }
            Some("linear_attention") if linear > 0 => {
                shape.recurrent = shape.recurrent.saturating_add(linear);
            }
            Some("mamba") if mamba > 0 => {
                shape.recurrent = shape.recurrent.saturating_add(mamba);
            }
            Some("full_attention" | "attention") => {
                shape.full = shape.full.saturating_add(full_row);
            }
            _ => {
                shape.full = shape.full.saturating_add(full_row.max(row(kv_heads, dim)));
                shape.known = false;
            }
        }
    }
    Some(shape)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::gguf::{self, Value as G};

    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;

    /// A header with these keys below the architecture's name, written and
    /// read back.
    pub(crate) fn header(arch: &str, keys: &[(&str, G)]) -> Header {
        let mut all = vec![("general.architecture".to_owned(), G::Str(arch.into()))];
        all.extend(keys.iter().map(|(k, v)| (format!("{arch}.{k}"), v.clone())));
        let entries: Vec<(&str, G)> = all.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        gguf::parse(&gguf::build(&entries, 0)).expect("parses")
    }

    fn n(key: &str, value: u64) -> (&str, G) {
        (key, G::U64(value))
    }

    fn attention<'a>(layers: u64, kv_heads: u64, key: u64, value: u64) -> Vec<(&'a str, G)> {
        vec![
            n("block_count", layers),
            n("context_length", 262_144),
            n("embedding_length", 4096),
            n("attention.head_count", 32),
            n("attention.head_count_kv", kv_heads),
            n("attention.key_length", key),
            n("attention.value_length", value),
        ]
    }

    fn state<'a>(conv: u64, inner: u64, size: u64, groups: u64) -> Vec<(&'a str, G)> {
        vec![
            n("ssm.conv_kernel", conv),
            n("ssm.inner_size", inner),
            n("ssm.state_size", size),
            n("ssm.group_count", groups),
        ]
    }

    /// Qwen3.5-9B: every fourth of 32 layers attends.
    pub(crate) fn hybrid_9b() -> Shape {
        let mut keys = attention(32, 4, 256, 256);
        keys.extend(state(4, 4096, 128, 16));
        keys.push(n("full_attention_interval", 4));
        of(&header("qwen35", &keys)).expect("shape")
    }

    /// The table "GiB of cache" of the M14f reports, with one slot.
    #[track_caller]
    fn is(s: &Shape, per_token: u64, fixed_mib: u64, gib: [f64; 3]) {
        assert!(s.known, "{s:?}");
        assert_eq!(s.full, per_token, "bytes per token: {s:?}");
        let fixed = s.cache(4096) - s.full * 4096;
        assert_eq!(fixed / MIB, fixed_mib, "{s:?}");
        for (context, want) in [4096, 32_768, 65_536].into_iter().zip(gib) {
            let got = s.cache(context) as f64 / (1u64 << 30) as f64;
            assert!((got - want).abs() < 0.006, "{context}: {got:.3} for {want}");
        }
    }

    #[test]
    fn recurrent_layers_keep_a_state_and_no_tokens() {
        is(&hybrid_9b(), 32 * KIB, 50, [0.17, 1.05, 2.05]);
        // Qwen3.5-35B-A3B, 40 layers; the layers listed one by one.
        let mut keys = attention(40, 2, 256, 256);
        keys.extend(state(4, 4096, 128, 16));
        let listed: Vec<u64> = (0..40).map(|i| u64::from(i % 4 != 3)).collect();
        keys.push(("attention.recurrent_layers", G::numbers(&listed)));
        let moe = of(&header("qwen35moe", &keys)).expect("shape");
        is(&moe, 20 * KIB, 62, [0.14, 0.69, 1.31]);
        // The list counts, not the interval.
        keys.push(n("full_attention_interval", 2));
        assert_eq!(of(&header("qwen35moe", &keys)), Some(moe));
        // Granite 4.0 H Small: 4 of 40 layers have KV heads.
        let mut keys = attention(40, 0, 128, 128);
        let heads: Vec<u64> = (0..40).map(|i| if i % 10 == 5 { 8 } else { 0 }).collect();
        keys[4].1 = G::numbers(&heads);
        keys.extend(state(4, 8192, 128, 1));
        let granite = of(&header("granitehybrid", &keys)).expect("shape");
        is(&granite, 16 * KIB, 147, [0.21, 0.64, 1.14]);
        // Nemotron Nano 9B v2: 27 recurrent, 4 attend, 25 have neither.
        let blocks = "M-M-M-MM-M-M-M*-M-M-M*-M-M-M-M*-M-M-M-M*-M-MM-M-M-M-M-M-";
        let of_block = |c: char, n: u64| -> Vec<u64> {
            blocks.chars().map(|b| if b == c { n } else { 0 }).collect()
        };
        let mut keys = attention(56, 0, 128, 128);
        keys[4].1 = G::numbers(&of_block('*', 8));
        keys.push(("feed_forward_length", G::numbers(&of_block('-', 15_680))));
        keys.extend(state(4, 10_240, 128, 8));
        let nemotron = of(&header("nemotron_h", &keys)).expect("shape");
        is(&nemotron, 16 * KIB, 138, [0.20, 0.64, 1.14]);
        // Falcon-H1: every layer both attends and keeps a state.
        let mut keys = attention(2, 2, 64, 64);
        keys.extend(state(4, 1536, 256, 1));
        let both = of(&header("falcon-h1", &keys)).expect("shape");
        assert_eq!(both.full, 2 * 2 * 128 * 2);
        assert_eq!(both.recurrent, 2 * 4 * (3 * (1536 + 512) + 256 * 1536));
        // LFM2: a short convolution instead of a state.
        let mut keys = attention(3, 0, 64, 64);
        keys[4].1 = G::numbers(&[0, 0, 8]);
        keys.push(n("shortconv.l_cache", 3));
        let lfm2 = of(&header("lfm2", &keys)).expect("shape");
        assert_eq!((lfm2.full, lfm2.recurrent), (8 * 128 * 2, 2 * 4096 * 2 * 4));
    }

    #[test]
    fn windowed_layers_keep_the_window() {
        // gpt-oss-20b: every other of 24 layers looks back 128 tokens.
        let mut keys = attention(24, 8, 64, 64);
        keys.push(n("attention.sliding_window", 128));
        let oss = of(&header("gpt-oss", &keys)).expect("shape");
        is(&oss, 24 * KIB, 18, [0.11, 0.77, 1.52]);
        // The period comes from the file where it has one: the last of each
        // three is full.
        let mut keys = attention(6, 1, 64, 64);
        keys.push(n("attention.sliding_window", 1000));
        keys.push(n("attention.sliding_window_pattern", 3));
        let gemma = of(&header("gemma3", &keys)).expect("shape");
        assert_eq!((gemma.full, gemma.windowed), (2 * 256, 4 * 256));
        // 1000 + 512 tokens, rounded up to 1536; less where the context is.
        assert_eq!(gemma.cache(32_768), 2 * 256 * 32_768 + 4 * 256 * 1536);
        assert_eq!(gemma.cache(1024), 6 * 256 * 1024);
        // Without a window there is none.
        let keys = attention(6, 1, 64, 64);
        let plain = of(&header("gemma3", &keys)).expect("shape");
        assert_eq!((plain.full, plain.windowed), (6 * 256, 0));
        // Gemma 4 26B: 25 of 30 layers have windows, and more heads.
        let mut keys = attention(30, 0, 512, 512);
        let of_kind = |full: u64, windowed: u64| -> Vec<u64> {
            (0..30)
                .map(|i| if i % 6 == 5 { full } else { windowed })
                .collect()
        };
        keys[4].1 = G::numbers(&of_kind(2, 8));
        keys.extend([
            n("attention.key_length_swa", 256),
            n("attention.value_length_swa", 256),
            n("attention.sliding_window", 1024),
            (
                "attention.sliding_window_pattern",
                G::numbers(&of_kind(0, 1)),
            ),
        ]);
        let gemma = of(&header("gemma4", &keys)).expect("shape");
        is(&gemma, 20 * KIB, 300, [0.37, 0.92, 1.54]);
        assert_eq!(gemma.checkpoint(65_536), 200 * MIB);
        // The first of each four is full.
        let mut keys = attention(8, 1, 64, 64);
        keys.push(n("attention.sliding_window", 512));
        let first = of(&header("cohere2moe", &keys)).expect("shape");
        assert_eq!((first.full, first.windowed), (2 * 256, 6 * 256));
        // Phi's are switched off in llama.cpp.
        let phi = of(&header("phi3", &keys)).expect("shape");
        assert_eq!((phi.full, phi.windowed, phi.known), (8 * 256, 0, true));
    }

    #[test]
    fn shared_layers_and_drafting_blocks_keep_nothing() {
        // The pattern layer by layer, other sizes in the windowed layers, the
        // last two layers without a cache of their own.
        let mut keys = attention(8, 0, 512, 512);
        keys[4].1 = G::numbers(&[4, 4, 4, 2, 4, 2, 4, 2]);
        keys.extend([
            n("attention.key_length_swa", 256),
            n("attention.value_length_swa", 256),
            n("attention.sliding_window", 1024),
            (
                "attention.sliding_window_pattern",
                G::numbers(&[1, 1, 1, 0, 1, 0, 1, 0]),
            ),
            n("attention.shared_kv_layers", 2),
        ]);
        let gemma = of(&header("gemma4", &keys)).expect("shape");
        assert!(gemma.known);
        assert_eq!(gemma.full, 2 * 2 * 1024 * 2);
        assert_eq!(gemma.windowed, 4 * 4 * 512 * 2);
        // The last block is for drafting, which TermOS does not use. The
        // files of Qwen3.5 have one.
        let mut keys = attention(33, 4, 256, 256);
        keys.extend(state(4, 4096, 128, 16));
        keys.push(n("nextn_predict_layers", 1));
        assert_eq!(of(&header("qwen35", &keys)), Some(hybrid_9b()));
    }

    #[test]
    fn layers_that_run_again_keep_a_cache_for_each_pass() {
        // Nanbeige 4.3 3B: 22 layers, all of them twice.
        let mut keys = attention(22, 8, 128, 128);
        keys.push(n("num_loops", 2));
        let s = of(&header("nanbeige", &keys)).expect("shape");
        assert_eq!((s.layers, s.full, s.known), (22, 176 * KIB, true));
        // Inkling 2 Mini: 24 layers, of which 6 to 17 run three times. The
        // sixth of each six sees everything, and every layer keeps a state.
        let mut keys = attention(24, 8, 128, 128);
        keys[2].1 = G::U64(2304);
        let windows: Vec<u64> = (0..24).map(|i| u64::from(i % 6 != 5)).collect();
        keys.extend([
            n("attention.sliding_window", 1024),
            ("attention.sliding_window_pattern", G::numbers(&windows)),
            n("shortconv.l_cache", 4),
            n("loop.start", 6),
            n("loop.end", 18),
            n("loop.count", 3),
        ]);
        let s = of(&header("inkling2_loop", &keys)).expect("shape");
        assert_eq!((s.full, s.windowed), (8 * 4 * KIB, 40 * 4 * KIB));
        assert_eq!(s.recurrent, 48 * 4 * 3 * 2 * (1024 + 2304));
        assert!(s.known);
        // One nobody knows is counted with all of its passes, too.
        let odd = of(&header("tomorrow", &keys)).expect("shape");
        assert_eq!((odd.full, odd.known), (48 * 4 * KIB, false));
        // More layers than llama.cpp takes.
        keys.push(n("loop.count", u64::MAX));
        assert!(!of(&header("inkling2_loop", &keys)).expect("shape").known);
    }

    #[test]
    fn a_large_table_stays_on_the_disk() {
        // Qwen4 35B A3B: 16 ranges of 10 million rows of 128 numbers. In
        // the smallest type quantizers give it (4.5 bits) 11.5 of 35.2 GB.
        let mut keys = attention(41, 2, 256, 256);
        keys.extend(state(4, 4096, 128, 16));
        let ranges: Vec<u64> = (0..16).map(|i| i * 10_000_000).collect();
        keys.extend([
            n("nextn_predict_layers", 1),
            n("attention.indexer.key_length", 128),
            n("embedding_length_per_layer_input", 128),
            ("ple.head_offsets", G::numbers(&ranges)),
            ("ple.head_vocab_sizes", G::numbers(&[10_000_000; 16])),
        ]);
        let s = of(&header("qwen4exp", &keys)).expect("shape");
        assert_eq!((s.full, s.known), (25 * KIB, true));
        assert_eq!(s.table, 11_520_000_000);
        // llama.cpp loads one of 4 GiB or less with the rest.
        keys.push(n("embedding_length_per_layer_input", 32));
        assert_eq!(of(&header("qwen4exp", &keys)).expect("shape").table, 0);
    }

    #[test]
    fn latent_attention_keeps_one_row() {
        // DeepSeek-V2-Lite: a row of 512 + 64 for each of 27 layers.
        let mut keys = attention(27, 1, 576, 512);
        keys.push(n("attention.key_length_mla", 192));
        keys.push(n("attention.value_length_mla", 128));
        let s = of(&header("deepseek2", &keys)).expect("shape");
        assert_eq!((s.full, s.known), (27 * 576 * 2, true));
    }

    #[test]
    fn what_is_not_known_is_counted_in_full() {
        // The plain ones: 128 KiB a token for Llama 3.1 8B.
        let plain = of(&header("llama", &attention(32, 8, 128, 128))).expect("shape");
        assert_eq!((plain.full, plain.known), (128 * KIB, true));
        // An architecture of tomorrow with a window or a state.
        let mut keys = attention(4, 0, 128, 128);
        keys[4].1 = G::numbers(&[0, 0, 0, 8]);
        keys.extend(state(4, 1024, 16, 0));
        for more in [
            None,
            Some(n("attention.sliding_window", 128)),
            Some(n("kda.head_dim", 64)),
            Some(n("attention.indexer.key_length", 128)),
        ] {
            let mut keys = keys.clone();
            keys.extend(more);
            let s = of(&header("tomorrow", &keys)).expect("shape");
            assert!(!s.known, "{s:?}");
            assert!(s.full >= 4 * 8 * 256 * 2 && s.windowed == 0, "{s:?}");
            assert!(s.recurrent >= 4 * 4 * (3 * 1024 + 16 * 1024), "{s:?}");
        }
    }

    #[test]
    fn strange_numbers_are_no_harm() {
        let huge = [
            n("block_count", u64::MAX),
            n("embedding_length", u64::MAX),
            n("attention.head_count", 1),
            n("attention.head_count_kv", u64::MAX),
            n("ssm.inner_size", u64::MAX),
            n("ssm.state_size", u64::MAX),
        ];
        for arch in ["llama", "qwen35", "gemma3", "nemotron_h", "x"] {
            let s = of(&header(arch, &huge)).expect("shape");
            assert!(!s.known);
            assert_eq!(s.cache(u64::MAX), u64::MAX, "{arch}");
        }
        // Zeros where a number divides; arrays that are too short.
        let zeros = [
            n("block_count", 4),
            n("embedding_length", 64),
            n("attention.head_count", 4),
            ("attention.head_count_kv", G::numbers(&[4])),
            n("loop.start", 9),
            n("loop.count", 3),
            n("attention.sliding_window", 0),
            n("attention.sliding_window_pattern", 0),
            n("full_attention_interval", 0),
        ];
        for arch in ["qwen35", "gemma3", "cohere2moe", "granitehybrid"] {
            assert!(of(&header(arch, &zeros)).is_some(), "{arch}");
        }
        assert_eq!(of(&header("llama", &[n("block_count", 2)])), None);
    }

    #[test]
    fn config_json_has_the_same_shape() {
        let qwen = serde_json::json!({
            "architectures": ["Qwen2ForCausalLM"], "num_hidden_layers": 24, "num_attention_heads": 14,
            "num_key_value_heads": 2, "hidden_size": 896, "max_position_embeddings": 32768
        });
        let s = of_config(&qwen).expect("shape");
        assert_eq!(s, Shape::plain(24, 2, 64, 64, Some(32_768)));
        // The language model of one that sees, below `text_config`.
        let kinds: Vec<&str> = (0..32)
            .map(|i| {
                if i % 4 == 3 {
                    "full_attention"
                } else {
                    "linear_attention"
                }
            })
            .collect();
        let seeing = serde_json::json!({
            "vision_config": {"num_hidden_layers": 27, "hidden_size": 1152, "num_attention_heads": 16},
            "text_config": {
                "num_hidden_layers": 32, "num_attention_heads": 16, "num_key_value_heads": 4,
                "hidden_size": 4096, "head_dim": 256, "max_position_embeddings": 262_144,
                "layer_types": kinds, "linear_conv_kernel_dim": 4, "linear_num_key_heads": 16,
                "linear_key_head_dim": 128, "linear_num_value_heads": 32, "linear_value_head_dim": 128
            }
        });
        assert_eq!(of_config(&seeing), Some(hybrid_9b()));
        // Gemma 4 26B, Qwen3.8-27B and Granite 4.0 H 350M, from their own.
        let every = |n: usize, nth: usize, one: &str, rest: &str| -> Vec<String> {
            (1..=n)
                .map(|i| if i % nth == 0 { one } else { rest }.to_owned())
                .collect()
        };
        let gemma = of_config(&serde_json::json!({"text_config": {
            "num_hidden_layers": 30, "num_attention_heads": 16, "num_key_value_heads": 8,
            "num_global_key_value_heads": 2, "hidden_size": 2816, "head_dim": 256,
            "global_head_dim": 512, "sliding_window": 1024, "max_position_embeddings": 262_144,
            "layer_types": every(30, 6, "full_attention", "sliding_attention")
        }}));
        is(&gemma.expect("shape"), 20 * KIB, 300, [0.37, 0.92, 1.54]);
        let qwen = of_config(&serde_json::json!({"text_config": {
            "num_hidden_layers": 64, "num_attention_heads": 24, "num_key_value_heads": 4,
            "hidden_size": 5120, "head_dim": 256, "max_position_embeddings": 262_144,
            "layer_types": every(64, 4, "full_attention", "linear_attention"),
            "linear_conv_kernel_dim": 4, "linear_num_key_heads": 16, "linear_key_head_dim": 128,
            "linear_num_value_heads": 48, "linear_value_head_dim": 128
        }}));
        is(&qwen.expect("shape"), 64 * KIB, 149, [0.40, 2.15, 4.15]);
        let granite = of_config(&serde_json::json!({
            "num_hidden_layers": 32, "num_attention_heads": 12, "num_key_value_heads": 4,
            "hidden_size": 768, "layer_types": every(32, 8, "attention", "mamba"),
            "mamba_d_conv": 4, "mamba_d_state": 128, "mamba_expand": 2, "mamba_n_groups": 1
        }))
        .expect("shape");
        assert_eq!((granite.full, granite.known), (4 * 4 * 64 * 4, true));
        assert_eq!(granite.recurrent, 28 * 4 * (3 * (1536 + 256) + 128 * 1536));
        // A kind of layer nobody told us about is counted in full.
        let odd = serde_json::json!({
            "num_hidden_layers": 2, "num_attention_heads": 2, "hidden_size": 128,
            "sliding_window": 512, "layer_types": ["sliding_attention", "dream_attention"]
        });
        let s = of_config(&odd).expect("shape");
        assert_eq!(
            (s.full, s.windowed, s.window, s.known),
            (512, 512, 512, false)
        );
        assert_eq!(
            of_config(&serde_json::json!({"num_hidden_layers": 2})),
            None
        );
    }
}
