//! The product mark and the provider logos, embedded in the binary.
//!
//! gpui's image pipeline decodes raster data, so the pieces the UI draws are
//! PNGs carried in the executable (the SVGs in `assets/` are the source of
//! truth for documents and the web, where a vector is wanted). Each
//! `ImageSource` needs a stable `id` so gpui can cache the decoded texture.
//!
//! The wordmark comes in two palettes: the navy-to-cyan original for light
//! grounds, and a light-first version whose navy end would otherwise vanish
//! against a dark theme's background. The provider logos under
//! `assets/providers/` are the vendors' own marks, shown beside their names
//! only — `ATTRIBUTION.md` in that directory records where each came from
//! and the terms it is shown under.

use std::sync::Arc;

use gpui::{Image, ImageFormat, ImageSource};

/// `pido`, set as the wordmark, for light backgrounds.
const WORDMARK_LIGHT: &[u8] = include_bytes!("../assets/pido-word-light.png");
/// The same wordmark, recoloured for dark backgrounds.
const WORDMARK_DARK: &[u8] = include_bytes!("../assets/pido-word-dark.png");

/// A provider's colour mark, shown on every ground.
struct ColorMark {
    /// The pi provider ids sharing this logo (gateways and regional
    /// variants alias one brand's file).
    ids: &'static [&'static str],
    bytes: &'static [u8],
}

/// A provider's monochrome glyph, embedded in both palettes.
struct MonoMark {
    /// The pi provider ids sharing this glyph.
    ids: &'static [&'static str],
    /// Dark glyph, for light grounds.
    light: &'static [u8],
    /// Light glyph, for dark grounds.
    dark: &'static [u8],
}

/// Colour marks. One row per `assets/providers/` file without a `-dark`
/// sibling; keep in step with that directory's ATTRIBUTION.md.
const COLOR_MARKS: &[ColorMark] = &[
    ColorMark {
        ids: &["amazon-bedrock"],
        bytes: include_bytes!("../assets/providers/amazon-bedrock.png"),
    },
    ColorMark {
        ids: &["ant-ling"],
        bytes: include_bytes!("../assets/providers/ant-ling.png"),
    },
    ColorMark {
        ids: &["azure"],
        bytes: include_bytes!("../assets/providers/azure.png"),
    },
    ColorMark {
        ids: &["cerebras"],
        bytes: include_bytes!("../assets/providers/cerebras.png"),
    },
    ColorMark {
        ids: &["cloudflare-ai-gateway", "cloudflare-workers-ai"],
        bytes: include_bytes!("../assets/providers/cloudflare.png"),
    },
    ColorMark {
        ids: &["openai-codex"],
        bytes: include_bytes!("../assets/providers/codex.png"),
    },
    ColorMark {
        ids: &["deepseek"],
        bytes: include_bytes!("../assets/providers/deepseek.png"),
    },
    ColorMark {
        ids: &["fireworks"],
        bytes: include_bytes!("../assets/providers/fireworks.png"),
    },
    ColorMark {
        ids: &["google"],
        bytes: include_bytes!("../assets/providers/gemini.png"),
    },
    ColorMark {
        ids: &["huggingface"],
        bytes: include_bytes!("../assets/providers/huggingface.png"),
    },
    ColorMark {
        ids: &["kimi-coding"],
        bytes: include_bytes!("../assets/providers/kimi.png"),
    },
    ColorMark {
        ids: &["meta"],
        bytes: include_bytes!("../assets/providers/meta.png"),
    },
    ColorMark {
        ids: &["minimax", "minimax-cn"],
        bytes: include_bytes!("../assets/providers/minimax.png"),
    },
    ColorMark {
        ids: &["mistral"],
        bytes: include_bytes!("../assets/providers/mistral.png"),
    },
    ColorMark {
        ids: &["nvidia"],
        bytes: include_bytes!("../assets/providers/nvidia.png"),
    },
    ColorMark {
        ids: &["openrouter"],
        bytes: include_bytes!("../assets/providers/openrouter.png"),
    },
    ColorMark {
        ids: &[
            "qwen-token-plan",
            "qwen-token-plan-cn",
            "qwen-token-plan-individual",
            "qwen-token-plan-individual-cn",
        ],
        bytes: include_bytes!("../assets/providers/qwen.png"),
    },
    ColorMark {
        ids: &["together"],
        bytes: include_bytes!("../assets/providers/together.png"),
    },
    ColorMark {
        ids: &["google-vertex"],
        bytes: include_bytes!("../assets/providers/vertexai.png"),
    },
];

/// Monochrome marks. `assets/providers/<name>.png` holds the dark glyph and
/// `<name>-dark.png` the light one, mirroring `light`/`dark` here.
const MONO_MARKS: &[MonoMark] = &[
    MonoMark {
        ids: &["anthropic"],
        light: include_bytes!("../assets/providers/anthropic.png"),
        dark: include_bytes!("../assets/providers/anthropic-dark.png"),
    },
    MonoMark {
        ids: &["baseten"],
        light: include_bytes!("../assets/providers/baseten.png"),
        dark: include_bytes!("../assets/providers/baseten-dark.png"),
    },
    MonoMark {
        ids: &["github-copilot"],
        light: include_bytes!("../assets/providers/github-copilot.png"),
        dark: include_bytes!("../assets/providers/github-copilot-dark.png"),
    },
    MonoMark {
        ids: &["groq"],
        light: include_bytes!("../assets/providers/groq.png"),
        dark: include_bytes!("../assets/providers/groq-dark.png"),
    },
    MonoMark {
        ids: &["moonshotai", "moonshotai-cn"],
        light: include_bytes!("../assets/providers/moonshotai.png"),
        dark: include_bytes!("../assets/providers/moonshotai-dark.png"),
    },
    MonoMark {
        ids: &["openai"],
        light: include_bytes!("../assets/providers/openai.png"),
        dark: include_bytes!("../assets/providers/openai-dark.png"),
    },
    MonoMark {
        ids: &["opencode"],
        light: include_bytes!("../assets/providers/opencode.png"),
        dark: include_bytes!("../assets/providers/opencode-dark.png"),
    },
    MonoMark {
        ids: &["typesafe"],
        light: include_bytes!("../assets/providers/typesafe.png"),
        dark: include_bytes!("../assets/providers/typesafe-dark.png"),
    },
    MonoMark {
        ids: &["vercel-ai-gateway"],
        light: include_bytes!("../assets/providers/vercel.png"),
        dark: include_bytes!("../assets/providers/vercel-dark.png"),
    },
    MonoMark {
        ids: &["xai"],
        light: include_bytes!("../assets/providers/xai.png"),
        dark: include_bytes!("../assets/providers/xai-dark.png"),
    },
    MonoMark {
        ids: &["zai", "zai-coding-cn"],
        light: include_bytes!("../assets/providers/zai.png"),
        dark: include_bytes!("../assets/providers/zai-dark.png"),
    },
];

/// Cache slots for the colour marks, clear of the wordmark's ids.
const COLOR_ID_BASE: u64 = 100;
/// Cache slots for the monochrome marks: two per row (palette picks one).
const MONO_ID_BASE: u64 = 200;

/// The wordmark for a dark or light ground, `id` distinct from other images
/// on screen.
pub fn wordmark(dark: bool, id: u64) -> ImageSource {
    image(id, if dark { WORDMARK_DARK } else { WORDMARK_LIGHT })
}

/// The provider's own logo, when one is bundled for it. `dark` picks the
/// glyph palette of a monochrome mark; colour marks ignore it. Providers
/// without a bundled logo (custom ones from `auth.json`, or vendors without
/// a list-worthy mark) return `None` for the letter tile.
pub fn provider_icon(provider: &str, dark: bool) -> Option<ImageSource> {
    for (index, mark) in COLOR_MARKS.iter().enumerate() {
        if mark.ids.contains(&provider) {
            return Some(image(COLOR_ID_BASE + index as u64 * 2, mark.bytes));
        }
    }
    for (index, mark) in MONO_MARKS.iter().enumerate() {
        if mark.ids.contains(&provider) {
            let bytes = if dark { mark.dark } else { mark.light };
            return Some(image(MONO_ID_BASE + index as u64 * 2 + dark as u64, bytes));
        }
    }
    None
}

/// Wrap embedded bytes for gpui, `id` keying the decoded-texture cache.
fn image(id: u64, bytes: &[u8]) -> ImageSource {
    ImageSource::Image(Arc::new(Image {
        format: ImageFormat::Png,
        bytes: bytes.to_vec(),
        id,
    }))
}
