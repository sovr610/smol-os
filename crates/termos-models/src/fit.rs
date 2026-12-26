// SPDX-License-Identifier: GPL-3.0-or-later
//! Will it fit? The memory a model needs at a context, the context that
//! fits, where the model can go (all on the GPU, split between GPU and CPU,
//! or CPU only), and which of a repository's files to choose
//! (ARCHITECTURE.md §12, D-066, D-148).
//!
//! An estimate, shown before anything is downloaded:
//! - weights: the files' sizes (exact), less what llama.cpp leaves on the
//!   disk;
//! - the caches of one conversation ([`Shape::cache`]), from the GGUF header
//!   or `config.json`;
//! - what llama-server keeps besides in system memory: earlier
//!   conversations and checkpoints, both bounded by TermOS ([`HostCache`]);
//! - overhead: 256 MiB plus 5% of the weights plus the attention mask
//!   (compute buffers, the runtime);
//! - headroom: 10% of the memory it goes into stays free, on a GPU 1 GiB at
//!   least, as llama.cpp keeps it.

use std::sync::LazyLock;

use regex::Regex;
use termos_core::config::models::Context;
pub use termos_core::config::models::{AGENT_CONTEXT, tokens, too_short};
use termos_hw::GpuVendor;
use termos_hw::accel::{Accelerators, GpuMemory};

pub use crate::shape::Shape;
use crate::shape::UBATCH;

const MIB: u64 = 1 << 20;

/// The contexts `[models] context = "auto"` chooses from.
pub const STEPS: [u64; 5] = [65_536, 32_768, 16_384, 8_192, 4_096];
/// The least that is worth the GPU's memory alone, and the most without one:
/// a CPU needs minutes to read more.
const GOOD: u64 = 32_768;
/// The least a start that failed for memory is tried again with.
pub const LEAST: u64 = 8_192;

/// What llama-server may keep in system memory besides the model. Its own
/// limits (8 GiB of earlier conversations, 32 checkpoints of 50 to 200 MiB)
/// could take more than the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCache {
    /// Earlier conversations, in MiB (`--cache-ram`): with one slot, a second
    /// window takes the first one's place, and this brings it back. One that
    /// takes more is not kept, and read again.
    pub ram_mib: u64,
    /// Points inside a conversation to go back to (`--ctx-checkpoints`), for
    /// models that cannot simply drop what came later.
    pub checkpoints: u64,
}

/// The most for earlier conversations, and what the checkpoints aim at.
const HOST_MIB: u64 = 512;
/// llama.cpp makes two for each request, near its end: with fewer than three
/// none is left of the request before.
const FEWEST: u64 = 3;
const MOST: u64 = 8;

impl HostCache {
    pub fn new(shape: Option<&Shape>, context: u64) -> Self {
        let one = shape.map_or(0, |s| s.checkpoint(context));
        let checkpoints = (HOST_MIB * MIB)
            .checked_div(one)
            .map_or(MOST, |n| n.clamp(FEWEST, MOST));
        // An earlier conversation goes in with its checkpoints.
        let whole = shape.map_or(u64::MAX, |s| {
            s.cache(context)
                .saturating_add(one.saturating_mul(checkpoints))
        });
        Self {
            ram_mib: whole.div_ceil(MIB).min(HOST_MIB),
            checkpoints,
        }
    }

    pub fn bytes(&self, shape: Option<&Shape>, context: u64) -> u64 {
        let one = shape.map_or(0, |s| s.checkpoint(context));
        (self.ram_mib * MIB).saturating_add(one.saturating_mul(self.checkpoints))
    }
}

/// Bytes a model needs at a context length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    /// What is loaded of the files.
    pub weights: u64,
    /// What llama.cpp reads from the disk as it needs it ([`Shape::table`]).
    pub on_disk: u64,
    pub kv_cache: u64,
    /// In system memory, wherever the layers are.
    pub host_cache: u64,
    pub overhead: u64,
    pub context: u64,
    pub layers: u64,
    /// Whether the cache was counted by the architecture's own rules
    /// ([`Shape::known`]).
    pub known: bool,
}

impl Estimate {
    /// `files`: their size.
    pub fn new(files: u64, shape: Option<&Shape>, context: u64) -> Self {
        // Saturating: the numbers come from downloaded headers.
        let context = shape
            .and_then(|s| s.context)
            .map_or(context, |c| context.min(c));
        let on_disk = shape.map_or(0, |s| s.table);
        let on_disk = if on_disk < files { on_disk } else { 0 };
        let weights = files - on_disk;
        Self {
            weights,
            on_disk,
            // Unknown shape: a cautious guess of 10% of the weights.
            kv_cache: shape.map_or(weights / 10, |s| s.cache(context)),
            host_cache: HostCache::new(shape, context).bytes(shape, context),
            overhead: (256 * MIB)
                .saturating_add(weights / 20)
                .saturating_add(context.saturating_mul(4 * UBATCH)),
            context,
            layers: shape.map_or(0, |s| s.layers),
            known: shape.is_some_and(|s| s.known),
        }
    }

    /// A model that has no conversations (embeddings, a server that manages
    /// its own memory).
    pub fn weights_only(weights: u64) -> Self {
        Self {
            weights,
            on_disk: 0,
            kv_cache: 0,
            host_cache: 0,
            overhead: (256 * MIB).saturating_add(weights / 20),
            context: 0,
            layers: 0,
            known: true,
        }
    }

    /// The size of the files.
    pub fn files(&self) -> u64 {
        self.weights.saturating_add(self.on_disk)
    }

    /// What goes where the layers go.
    fn on_device(&self) -> u64 {
        self.weights
            .saturating_add(self.kv_cache)
            .saturating_add(self.overhead)
    }

    pub fn total(&self) -> u64 {
        self.on_device().saturating_add(self.host_cache)
    }
}

/// Where a model can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Every layer on the GPU (or in unified memory).
    Gpu,
    /// About `gpu_layers` of `layers` on the GPU, the rest on the CPU.
    /// llama.cpp decides which; for models of experts, those go first.
    Partial {
        gpu_layers: u64,
        layers: u64,
    },
    Cpu,
    /// Not enough memory anywhere.
    TooBig,
}

impl Placement {
    /// Better placements sort first.
    fn rank(self) -> u8 {
        match self {
            Self::Gpu => 0,
            Self::Partial { .. } => 1,
            Self::Cpu => 2,
            Self::TooBig => 3,
        }
    }

    pub fn describe(self) -> String {
        match self {
            Self::Gpu => "fits on the GPU".into(),
            Self::Partial { gpu_layers, layers } => {
                format!("{gpu_layers} of {layers} layers on the GPU, the rest on the CPU")
            }
            Self::Cpu => "runs on the CPU".into(),
            Self::TooBig => "too large for this machine".into(),
        }
    }
}

/// With 10% of `mem` kept free, does `need` fit?
fn fits(need: u64, mem: u64) -> bool {
    need.saturating_add(need / 10) <= mem
}

/// What a model may take of a GPU's free memory: llama.cpp leaves 1 GiB of
/// each device alone, and moves layers to the CPU to keep it.
fn gpu_room(free: u64) -> u64 {
    free.saturating_sub((free / 10).max(1 << 30))
}

/// The room a model has on each GPU it can be spread over, the largest
/// first, and whether that is the system's own memory.
fn gpu_rooms(hw: &Accelerators) -> (Vec<u64>, bool) {
    if hw.metal || (hw.unified_memory && hw.pi_model.is_none()) {
        // macOS lets the GPU use a part of the memory: two thirds of it on
        // small Macs, more on large ones. The least of what is reported.
        let free = hw.memory_available.min(hw.memory_total / 3 * 2);
        return (vec![gpu_room(free)], true);
    }
    if hw.unified_memory {
        return (Vec::new(), false);
    }
    let free = |g: &GpuMemory| g.free.or(g.total);
    let Some(best) = hw
        .gpus
        .iter()
        .filter(|g| free(g).is_some())
        .max_by_key(|g| free(g))
    else {
        return (Vec::new(), false);
    };
    // llama.cpp spreads the layers over all cards, but leaves a processor's
    // own graphics out beside one. Those are never NVIDIA's, and never the
    // same as the card.
    let mut rooms: Vec<u64> = hw
        .gpus
        .iter()
        .filter(|g| {
            g.vendor == best.vendor && (g.vendor == GpuVendor::Nvidia || g.name == best.name)
        })
        .filter_map(free)
        .map(gpu_room)
        .collect();
    rooms.sort_by_key(|r| std::cmp::Reverse(*r));
    (rooms, false)
}

/// Where `est` can run on `hw` (`gpu`: a GPU build of llama.cpp can be
/// used).
pub fn place(est: &Estimate, hw: &Accelerators, gpu: bool) -> Placement {
    let ram = hw.memory_available;
    if gpu {
        let (rooms, shared) = gpu_rooms(hw);
        // In shared memory everything together has to fit as well.
        let beside = |on_cpu: u64| {
            fits(
                if shared {
                    est.total()
                } else {
                    on_cpu.saturating_add(est.host_cache)
                },
                ram,
            )
        };
        // Every card has buffers of its own.
        let mut room = 0u64;
        for card in rooms {
            room = room.saturating_add(card.saturating_sub(est.overhead));
            if est.weights.saturating_add(est.kv_cache) <= room && beside(0) {
                return Placement::Gpu;
            }
        }
        if let Some(per_layer) = est
            .weights
            .saturating_add(est.kv_cache)
            .checked_div(est.layers)
        {
            let gpu_layers = room.checked_div(per_layer).map_or(0, |n| n.min(est.layers));
            let on_cpu = (est.layers - gpu_layers)
                .saturating_mul(per_layer)
                .saturating_add(est.overhead);
            if gpu_layers > 0 && beside(on_cpu) {
                return Placement::Partial {
                    gpu_layers,
                    layers: est.layers,
                };
            }
        }
    }
    if fits(est.total(), ram) {
        Placement::Cpu
    } else {
        Placement::TooBig
    }
}

/// The machine once these loaded models are gone. Only what they surely have
/// is counted: weights and caches, on the GPU or beside it as they run.
pub fn without(hw: &Accelerators, loaded: &[(Estimate, Placement)]) -> Accelerators {
    let mut hw = hw.clone();
    let (mut ram, mut on_gpu) = (0u64, 0u64);
    for (est, place) in loaded {
        let all = est.weights.saturating_add(est.kv_cache);
        let there = match place {
            _ if hw.unified_memory => 0,
            Placement::Gpu => all,
            Placement::Partial { gpu_layers, layers } => (all / (*layers).max(1))
                .saturating_mul(*gpu_layers)
                .min(all),
            Placement::Cpu | Placement::TooBig => 0,
        };
        on_gpu = on_gpu.saturating_add(there);
        ram = ram.saturating_add(all - there);
    }
    hw.memory_available = hw.memory_available.saturating_add(ram).min(hw.memory_total);
    for g in &mut hw.gpus {
        if let (Some(free), Some(total)) = (g.free, g.total) {
            let back = on_gpu.min(total.saturating_sub(free));
            g.free = Some(free + back);
            on_gpu -= back;
        }
    }
    hw
}

/// The context for a model and where it then runs. `Auto`: the most of
/// [`STEPS`] and the model's own limit that fits, first wholly on the GPU
/// (32K or more), then with system memory; on the CPU alone 32K at most.
/// Where nothing fits, the least is estimated, for what is said about it. A
/// number is kept, whether it fits or not.
pub fn choose(
    files: u64,
    shape: Option<&Shape>,
    context: Context,
    hw: &Accelerators,
    gpu: bool,
) -> (Estimate, Placement) {
    let at = |context: u64| {
        let est = Estimate::new(files, shape, context);
        (est, place(&est, hw, gpu))
    };
    if let Context::Tokens(n) = context {
        return at(u64::from(n));
    }
    if shape.is_none() {
        // Nothing says how much a longer one takes.
        return at(STEPS[STEPS.len() - 1]);
    }
    let mut best = None;
    for (est, placement) in STEPS.into_iter().map(at) {
        // 32K or more, or all that the model can.
        let good = est.context >= GOOD || shape.and_then(|s| s.context) == Some(est.context);
        if placement == Placement::Gpu && good {
            return (est, placement);
        }
        let slow = placement == Placement::Cpu && est.context > GOOD;
        if placement != Placement::TooBig && !slow && best.is_none() {
            best = Some((est, placement));
        }
    }
    best.unwrap_or_else(|| at(STEPS[STEPS.len() - 1]))
}

/// The largest files for which `ok` holds, to 64 MiB: what can be said
/// when a model does not fit, or before one is chosen.
pub fn largest(
    shape: &Shape,
    context: Context,
    hw: &Accelerators,
    gpu: bool,
    ok: impl Fn(&Estimate, Placement) -> bool,
) -> u64 {
    let (mut low, mut high) = (0u64, 1u64 << 42);
    while high - low > 64 * MIB {
        let middle = low + (high - low) / 2;
        let (est, placement) = choose(middle, Some(shape), context, hw, gpu);
        if ok(&est, placement) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}

/// The next smaller context to start a model with that did not get its
/// memory.
pub fn smaller(context: u64) -> Option<u64> {
    STEPS.into_iter().find(|c| *c < context && *c >= LEAST)
}

static QUANT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[-_.])((?:I?Q[1-8](?:_[0-9A-Z]+)*)|BF16|F16|F32|FP16|FP32|MXFP4|TQ[12]_0)(?:[-_.]|$)")
        .expect("a valid built-in pattern")
});

/// The quantization in a file name (`Q4_K_M`, `IQ3_XXS`, `F16`…).
pub fn quant_label(file: &str) -> Option<String> {
    let stem = file.rsplit('/').next().unwrap_or(file);
    let stem = stem.strip_suffix(".gguf").unwrap_or(stem);
    QUANT
        .captures_iter(stem)
        .last()
        .map(|c| c[1].to_ascii_uppercase())
}

/// One choice among a repository's files.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub file: String,
    pub quant: Option<String>,
    pub estimate: Estimate,
    pub placement: Placement,
}

/// Ranks a repository's files: first what leaves room for agent work, then
/// the best placement, and within it the largest file (more bits keep more
/// quality).
pub fn rank(
    files: &[(String, u64)],
    shape: Option<&Shape>,
    context: Context,
    hw: &Accelerators,
    gpu: bool,
) -> Vec<Choice> {
    let mut choices: Vec<Choice> = files
        .iter()
        .map(|(file, size)| {
            let (estimate, placement) = choose(*size, shape, context, hw, gpu);
            Choice {
                file: file.clone(),
                quant: quant_label(file),
                placement,
                estimate,
            }
        })
        .collect();
    let short = |c: &Choice| match c.estimate.context {
        GOOD.. => 0,
        AGENT_CONTEXT.. => 1,
        _ => 2,
    };
    choices.sort_by(|a, b| {
        (a.placement == Placement::TooBig)
            .cmp(&(b.placement == Placement::TooBig))
            .then(short(a).cmp(&short(b)))
            .then(a.placement.rank().cmp(&b.placement.rank()))
            .then(b.estimate.files().cmp(&a.estimate.files()))
    });
    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn llama3_8b() -> Shape {
        Shape::plain(32, 8, 128, 128, Some(8192))
    }

    /// Llama 3.1 8B: the same with a longer context.
    fn llama31_8b() -> Shape {
        Shape::plain(32, 8, 128, 128, Some(131_072))
    }

    fn machine(ram: u64, vram: Option<u64>) -> Accelerators {
        Accelerators {
            memory_total: ram,
            memory_available: ram,
            gpus: vram
                .map(|v| GpuMemory {
                    name: "gpu".into(),
                    vendor: GpuVendor::Nvidia,
                    total: Some(v),
                    free: Some(v),
                })
                .into_iter()
                .collect(),
            ..Accelerators::default()
        }
    }

    #[test]
    fn kv_cache_matches_the_published_numbers() {
        // Llama 3 8B at 8192 tokens, f16: 1 GiB of KV cache.
        let e = Estimate::new(4_920_000_000, Some(&llama3_8b()), 8192);
        assert_eq!(e.kv_cache, GIB);
        // Asking for more context than the model has is capped.
        assert_eq!(Estimate::new(1, Some(&llama3_8b()), 100_000).context, 8192);
        assert_eq!(Estimate::new(1, Some(&llama3_8b()), 4096).kv_cache, GIB / 2);
    }

    #[test]
    fn placements() {
        let q4 = Estimate::new(4_920_000_000, Some(&llama3_8b()), 8192); // ≈ 6.0 GiB in all
        assert_eq!(
            place(&q4, &machine(32 * GIB, Some(24 * GIB)), true),
            Placement::Gpu
        );
        assert_eq!(
            place(&q4, &machine(32 * GIB, Some(24 * GIB)), false),
            Placement::Cpu,
            "a CPU build"
        );
        match place(&q4, &machine(32 * GIB, Some(4 * GIB)), true) {
            Placement::Partial { gpu_layers, layers } => {
                assert!(gpu_layers > 10 && gpu_layers < 32 && layers == 32)
            }
            other => panic!("{other:?}"),
        }
        // llama.cpp leaves 1 GiB of a GPU alone, not a tenth: with 7 GiB
        // free it would move layers to the CPU.
        assert!(matches!(
            place(&q4, &machine(32 * GIB, Some(7 * GIB)), true),
            Placement::Partial { .. }
        ));
        assert_eq!(place(&q4, &machine(16 * GIB, None), true), Placement::Cpu);
        assert_eq!(place(&q4, &machine(4 * GIB, None), true), Placement::TooBig);
        let mut mac = machine(16 * GIB, None);
        mac.metal = true;
        mac.unified_memory = true;
        assert_eq!(place(&q4, &mac, true), Placement::Gpu);
        // The GPU gets no more than two thirds of a Mac's memory.
        let big = Estimate::new(10 * GIB, Some(&llama3_8b()), 8192);
        assert!(matches!(place(&big, &mac, true), Placement::Partial { .. }));
    }

    #[test]
    fn caches_of_llama_server_are_bounded_and_counted() {
        let of = |s: &Shape| {
            (
                HostCache::new(Some(s), 65_536),
                HostCache::new(Some(s), 65_536).bytes(Some(s), 65_536) / MIB,
            )
        };
        // Nothing to go back to in a model that can drop what came later.
        assert_eq!(
            of(&llama31_8b()),
            (
                HostCache {
                    ram_mib: 512,
                    checkpoints: 8
                },
                512
            )
        );
        // 50 MiB each: eight are 402 MiB.
        assert_eq!(
            of(&crate::shape::tests::hybrid_9b()),
            (
                HostCache {
                    ram_mib: 512,
                    checkpoints: 8
                },
                914
            )
        );
        // 200 MiB each: three, or none is left of the request before.
        let gemma = Shape {
            windowed: 200 << 10,
            window: 1024,
            ..llama31_8b()
        };
        assert_eq!(
            of(&gemma),
            (
                HostCache {
                    ram_mib: 512,
                    checkpoints: 3
                },
                1112
            )
        );
        // A small conversation needs little.
        let tiny = Shape::plain(2, 2, 16, 16, Some(512));
        assert_eq!(HostCache::new(Some(&tiny), 512).ram_mib, 1);
        // They are in system memory: a GPU has none of it.
        let est = Estimate::new(5 * GIB, Some(&llama31_8b()), 4096);
        assert_eq!(est.total() - est.on_device(), 512 * MIB);
        assert_eq!(
            place(&est, &machine(8 * GIB, Some(8 * GIB)), true),
            Placement::Gpu
        );
        let full = place(&est, &machine(GIB / 2, Some(8 * GIB)), true);
        assert_eq!(full, Placement::TooBig, "no room for them");
    }

    #[test]
    fn the_context_is_what_fits() {
        const Q4: u64 = 4_920_000_000;
        let auto = |shape: &Shape, weights: u64, hw: &Accelerators, gpu: bool| {
            let (est, place) = choose(weights, Some(shape), Context::Auto, hw, gpu);
            (est.context, place)
        };
        let l31 = llama31_8b();
        // 128 KiB a token: 8 GiB at 64K, 4 GiB at 32K.
        let big = machine(64 * GIB, Some(24 * GIB));
        assert_eq!(auto(&l31, Q4, &big, true), (65_536, Placement::Gpu));
        assert_eq!(
            auto(&l31, Q4, &machine(64 * GIB, Some(12 * GIB)), true),
            (32_768, Placement::Gpu),
            "all of it on the GPU, rather than a longer one that is split"
        );
        // Not wholly on the GPU at 32K: what system memory holds as well.
        let (context, place) = auto(&l31, Q4, &machine(64 * GIB, Some(8 * GIB)), true);
        assert!(context == 65_536 && matches!(place, Placement::Partial { .. }));
        // Without a GPU 32K at most, also where there is room.
        assert_eq!(auto(&l31, Q4, &machine(256 * GIB, None), true).0, 32_768);
        assert_eq!(auto(&l31, Q4, &big, false), (32_768, Placement::Cpu));
        // Less and less memory.
        for (ram, want) in [(12, 32_768), (9, 16_384), (8, 8_192), (7, 4_096)] {
            let got = auto(&l31, Q4, &machine(ram * GIB, None), true);
            assert_eq!(got, (want, Placement::Cpu), "{ram} GiB");
            assert_eq!(too_short(want).is_some(), want < 16_384);
        }
        let none = auto(&l31, Q4, &machine(3 * GIB, None), true);
        assert_eq!(none, (4_096, Placement::TooBig));
        // A hybrid model keeps a quarter: 32K where Llama has 8K.
        let hybrid = crate::shape::tests::hybrid_9b();
        assert_eq!(auto(&hybrid, Q4, &machine(8 * GIB, None), true).0, 32_768);
        // Never more than the model's own, which is enough for the GPU.
        assert_eq!(auto(&llama3_8b(), Q4, &big, true), (8_192, Placement::Gpu));
        let own = Shape {
            context: Some(40_960),
            ..l31
        };
        assert_eq!(auto(&own, Q4, &big, true), (40_960, Placement::Gpu));
        // Nothing known about the model: no guess at a long one.
        assert_eq!(choose(Q4, None, Context::Auto, &big, true).0.context, 4_096);
        // A number is kept, also where it does not fit.
        let (est, place) = choose(
            Q4,
            Some(&l31),
            Context::Tokens(131_072),
            &machine(8 * GIB, None),
            true,
        );
        assert_eq!((est.context, place), (131_072, Placement::TooBig));
    }

    #[test]
    fn more_than_one_gpu() {
        let card = |name: &str, vendor, free: u64| GpuMemory {
            name: name.into(),
            vendor,
            total: Some(24 * GIB),
            free: Some(free * GIB),
        };
        let with = |gpus| Accelerators {
            gpus,
            ..machine(32 * GIB, None)
        };
        let est = Estimate::new(30 * GIB, Some(&llama31_8b()), 8192);
        let nv = |free| card("RTX", GpuVendor::Nvidia, free);
        // llama.cpp spreads the layers over both.
        let two = with(vec![nv(24), nv(23)]);
        assert_eq!(place(&est, &two, true), Placement::Gpu);
        // One of them is in use.
        let half = with(vec![nv(6), nv(24)]);
        let Placement::Partial { gpu_layers, .. } = place(&est, &half, true) else {
            panic!("{:?}", place(&est, &half, true));
        };
        assert!((20..32).contains(&gpu_layers), "{gpu_layers}");
        // Graphics in the processor do not help a card.
        let amd = |name, free| card(name, GpuVendor::Amd, free);
        for beside in [amd("Radeon Graphics", 16), amd("Radeon RX", 16)] {
            let cards = with(vec![nv(24), beside.clone()]);
            assert_ne!(place(&est, &cards, true), Placement::Gpu);
            let cards = with(vec![amd("Radeon RX", 24), beside.clone()]);
            assert_eq!(
                place(&est, &cards, true) == Placement::Gpu,
                beside.name == "Radeon RX"
            );
        }
    }

    #[test]
    fn a_gpu_too_small_for_a_layer_is_none() {
        // Graphics in the processor, with 512 MiB of their own: the model
        // runs on the CPU, which reads 64K for minutes.
        let small = machine(64 * GIB, Some(GIB / 2));
        let (est, place) = choose(
            4_920_000_000,
            Some(&llama31_8b()),
            Context::Auto,
            &small,
            true,
        );
        assert_eq!((est.context, place), (32_768, Placement::Cpu));
    }

    #[test]
    fn a_model_that_goes_gives_back_what_it_has() {
        let est = Estimate::new(8 * GIB, Some(&llama31_8b()), 16_384);
        assert_eq!(est.kv_cache, 2 * GIB);
        let mut hw = machine(32 * GIB, Some(24 * GIB));
        hw.memory_available = 4 * GIB;
        hw.gpus[0].free = Some(3 * GIB);
        let half = Placement::Partial {
            gpu_layers: 16,
            layers: 32,
        };
        for (place, ram, vram) in [
            (Placement::Gpu, 4, 13),
            (Placement::Cpu, 14, 3),
            (half, 9, 8),
        ] {
            let then = without(&hw, &[(est, place)]);
            assert_eq!(then.memory_available, ram * GIB, "{place:?}");
            assert_eq!(then.gpus[0].free, Some(vram * GIB), "{place:?}");
        }
        // Never more than there is.
        let many = [(est, Placement::Gpu); 9];
        assert_eq!(without(&hw, &many).gpus[0].free, Some(24 * GIB));
        // A Mac's GPU has the system's memory.
        hw.unified_memory = true;
        hw.gpus.clear();
        let then = without(&hw, &[(est, Placement::Gpu)]);
        assert_eq!(then.memory_available, 14 * GIB);
    }

    #[test]
    fn a_table_on_the_disk_takes_no_memory() {
        // Qwen4 35B A3B, UD-Q4_K_M: 35.2 GB, of which 11.5 are the table.
        let qwen4 = Shape {
            layers: 40,
            full: 25 << 10,
            recurrent: 62 * MIB,
            table: 11_520_000_000,
            known: true,
            context: Some(1 << 20),
            ..Shape::default()
        };
        const FILES: u64 = 35_184_587_040;
        let of = |ram: u64, vram| {
            let hw = machine(ram * GIB, vram);
            let (est, place) = choose(FILES, Some(&qwen4), Context::Auto, &hw, true);
            assert_eq!((est.files(), est.on_disk), (FILES, 11_520_000_000));
            (est.context, place)
        };
        assert_eq!(of(30, None), (32_768, Placement::Cpu));
        let (context, place) = of(24, Some(24 * GIB));
        assert!(context == 65_536 && matches!(place, Placement::Partial { .. }));
        // A file smaller than the table does not have it.
        assert_eq!(Estimate::new(GIB, Some(&qwen4), 4096).on_disk, 0);
    }

    #[test]
    fn a_failed_start_has_less_to_try() {
        assert_eq!(smaller(65_536), Some(32_768));
        assert_eq!(smaller(40_960), Some(32_768));
        assert_eq!(smaller(16_384), Some(8_192));
        assert_eq!(smaller(8_192), None);
        assert_eq!(smaller(512), None);
        assert_eq!(
            (tokens(65_536), tokens(40_000)),
            ("64K".into(), "40000".into())
        );
    }

    #[test]
    fn the_largest_file_that_fits_comes_first() {
        let files = vec![
            ("m-Q2_K.gguf".to_owned(), 3_180_000_000),
            ("m-Q4_K_M.gguf".to_owned(), 4_920_000_000),
            ("m-Q8_0.gguf".to_owned(), 8_540_000_000),
            ("m-F16.gguf".to_owned(), 16_070_000_000),
        ];
        let r = rank(
            &files,
            Some(&llama3_8b()),
            Context::Tokens(8192),
            &machine(64 * GIB, Some(8 * GIB)),
            true,
        );
        assert_eq!(r[0].quant.as_deref(), Some("Q4_K_M"));
        assert_eq!(r[0].placement, Placement::Gpu);
        assert_eq!(
            (r[1].quant.as_deref(), r[1].placement),
            (Some("Q2_K"), Placement::Gpu)
        );
        assert!(
            matches!(r[2].placement, Placement::Partial { .. }),
            "{:?}",
            r[2]
        );
        let cpu_only = rank(
            &files,
            Some(&llama3_8b()),
            Context::Auto,
            &machine(12 * GIB, None),
            true,
        );
        assert_eq!(cpu_only[0].quant.as_deref(), Some("Q8_0"));
        assert_eq!(
            cpu_only.last().map(|c| c.placement),
            Some(Placement::TooBig)
        );
        // A model that can do more: the file that leaves room for agent
        // work, not the largest one that starts.
        let auto = rank(
            &files,
            Some(&llama31_8b()),
            Context::Auto,
            &machine(12 * GIB, None),
            true,
        );
        let got: Vec<_> = auto
            .iter()
            .map(|c| (c.quant.as_deref().unwrap_or(""), c.estimate.context))
            .collect();
        assert_eq!(
            got[..3],
            [("Q4_K_M", 32_768), ("Q2_K", 32_768), ("Q8_0", 8_192)]
        );
    }

    #[test]
    fn quant_labels() {
        for (f, q) in [
            ("Meta-Llama-3-8B-Instruct-Q4_K_M.gguf", Some("Q4_K_M")),
            ("qwen2.5-0.5b-instruct-q8_0.gguf", Some("Q8_0")),
            ("gemma-2-2b-it-IQ3_XXS.gguf", Some("IQ3_XXS")),
            ("model-bf16-00001-of-00002.gguf", Some("BF16")),
            ("tinyllamas/stories260K.gguf", None),
            ("ggml-model-f16.gguf", Some("F16")),
        ] {
            assert_eq!(quant_label(f).as_deref(), q, "{f}");
        }
    }

    #[test]
    fn absurd_headers_do_not_overflow() {
        let huge = Shape::plain(u64::MAX, u64::MAX, u64::MAX, 1, None);
        let e = Estimate::new(u64::MAX, Some(&huge), u64::MAX);
        assert_eq!(e.total(), u64::MAX);
        let hw = Accelerators {
            memory_available: 8 * GIB,
            gpus: vec![GpuMemory {
                name: "g".into(),
                vendor: GpuVendor::Nvidia,
                total: Some(8 * GIB),
                free: Some(8 * GIB),
            }],
            ..Accelerators::default()
        };
        assert_eq!(place(&e, &hw, true), Placement::TooBig);
    }
}
