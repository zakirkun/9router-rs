//! Model capability lookup, vision name detection, and thinking-level tables
//! (reference: `open-sse/providers/capabilities.js`,
//! `open-sse/providers/thinkingLevels.js`, `open-sse/providers/visionPatterns.js`,
//! `open-sse/providers/pricing.js` (`matchPattern`),
//! `open-sse/config/kiroConstants.js` (`resolveKiroEffortPath`)).
//!
//! OWNER: translator agent "pipeline".

use crate::registry::models::find_model;
use crate::registry::{is_openai_compatible, registry};
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Budget clamp range `{ min, max }` for budget-based thinking formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinkingRange {
    pub min: Option<i64>,
    pub max: Option<i64>,
}

/// Capability flags and limits of a model (`DEFAULT_CAPABILITIES` in capabilities.js).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    // Input modalities
    pub vision: bool,
    pub pdf: bool,
    pub audio_input: bool,
    pub video_input: bool,
    // Output modalities
    pub image_output: bool,
    pub audio_output: bool,
    // Features
    pub search: bool,
    pub tools: bool,
    pub reasoning: bool,
    // Limits (tokens)
    pub max_output_tokens: Option<i64>,
    pub context_length: Option<i64>,
    // Thinking metadata
    pub thinking_format: Option<String>,
    pub thinking_off_type: Option<String>,
    pub forced_tool_choice: Option<bool>,
    pub thinking_can_disable: Option<bool>,
    pub thinking_range: Option<ThinkingRange>,
    pub thinking_effort_supported: bool,
    pub long_decode: bool,
    /// Per-model effort set overriding the format default (`thinkingLevels` in capabilities.js).
    pub thinking_levels: Option<Vec<String>>,
    /// Non-streaming hop budget for Gemini 4 long decode (`nonStreamingHopTokens`).
    pub non_streaming_hop_tokens: Option<i64>,
}

/// `DEFAULT_CAPABILITIES` safe floor — every resolved result merges over this.
pub fn default_capabilities() -> Capabilities {
    Capabilities {
        vision: false,
        pdf: false,
        audio_input: false,
        video_input: false,
        image_output: false,
        audio_output: false,
        search: false,
        tools: true,
        reasoning: false,
        max_output_tokens: Some(64_000),
        context_length: Some(200_000),
        thinking_format: None,
        thinking_off_type: None,
        forced_tool_choice: None,
        thinking_can_disable: Some(true),
        thinking_range: None,
        thinking_effort_supported: false,
        long_decode: false,
        thinking_levels: None,
        non_streaming_hop_tokens: None,
    }
}

/// Partial capability override used by static tables (`MODEL_CAPABILITIES`,
/// `PROVIDER_CAPABILITIES`, `PATTERN_CAPABILITIES`).
#[derive(Clone, Copy)]
pub(crate) struct CapsPatch {
    pub(crate) vision: Option<bool>,
    pub(crate) pdf: Option<bool>,
    pub(crate) audio_input: Option<bool>,
    pub(crate) video_input: Option<bool>,
    pub(crate) image_output: Option<bool>,
    pub(crate) audio_output: Option<bool>,
    pub(crate) search: Option<bool>,
    pub(crate) tools: Option<bool>,
    pub(crate) reasoning: Option<bool>,
    pub(crate) thinking_format: Option<&'static str>,
    pub(crate) thinking_can_disable: Option<bool>,
    pub(crate) thinking_range: Option<ThinkingRange>,
    pub(crate) thinking_effort_supported: Option<bool>,
    pub(crate) thinking_off_type: Option<&'static str>,
    pub(crate) forced_tool_choice: Option<bool>,
    pub(crate) long_decode: Option<bool>,
    pub(crate) context_window: Option<i64>,
    pub(crate) max_output: Option<i64>,
    pub(crate) thinking_levels: Option<&'static [&'static str]>,
    pub(crate) non_streaming_hop_tokens: Option<i64>,
}

pub(crate) const EMPTY: CapsPatch = CapsPatch {
    vision: None,
    pdf: None,
    audio_input: None,
    video_input: None,
    image_output: None,
    audio_output: None,
    search: None,
    tools: None,
    reasoning: None,
    thinking_format: None,
    thinking_can_disable: None,
    thinking_range: None,
    thinking_effort_supported: None,
    thinking_off_type: None,
    forced_tool_choice: None,
    long_decode: None,
    context_window: None,
    max_output: None,
    thinking_levels: None,
    non_streaming_hop_tokens: None,
};

impl CapsPatch {
    pub(crate) fn apply_over_default(self) -> Capabilities {
        let mut caps = default_capabilities();
        if let Some(v) = self.vision {
            caps.vision = v;
        }
        if let Some(v) = self.pdf {
            caps.pdf = v;
        }
        if let Some(v) = self.audio_input {
            caps.audio_input = v;
        }
        if let Some(v) = self.video_input {
            caps.video_input = v;
        }
        if let Some(v) = self.image_output {
            caps.image_output = v;
        }
        if let Some(v) = self.audio_output {
            caps.audio_output = v;
        }
        if let Some(v) = self.search {
            caps.search = v;
        }
        if let Some(v) = self.tools {
            caps.tools = v;
        }
        if let Some(v) = self.reasoning {
            caps.reasoning = v;
        }
        if let Some(v) = self.thinking_format {
            caps.thinking_format = Some(v.to_string());
        }
        if let Some(v) = self.thinking_can_disable {
            caps.thinking_can_disable = Some(v);
        }
        if let Some(v) = self.thinking_range {
            caps.thinking_range = Some(v);
        }
        if let Some(v) = self.thinking_effort_supported {
            caps.thinking_effort_supported = v;
        }
        if let Some(v) = self.thinking_off_type {
            caps.thinking_off_type = Some(v.to_string());
        }
        if let Some(v) = self.forced_tool_choice {
            caps.forced_tool_choice = Some(v);
        }
        if let Some(v) = self.long_decode {
            caps.long_decode = v;
        }
        if let Some(v) = self.context_window {
            caps.context_length = Some(v);
        }
        if let Some(v) = self.max_output {
            caps.max_output_tokens = Some(v);
        }
        if let Some(v) = self.thinking_levels {
            caps.thinking_levels = Some(v.iter().map(|s| (*s).to_string()).collect());
        }
        if let Some(v) = self.non_streaming_hop_tokens {
            caps.non_streaming_hop_tokens = Some(v);
        }
        caps
    }
}

/// `capabilitiesFromServiceKind(kind)`: map dashboard service kinds to capabilities.
pub fn capabilities_from_service_kind(kind: &str) -> Option<Capabilities> {
    let patch = match kind {
        "imageToText" => CapsPatch {
            vision: Some(true),
            ..EMPTY
        },
        "image" => CapsPatch {
            image_output: Some(true),
            ..EMPTY
        },
        "stt" => CapsPatch {
            audio_input: Some(true),
            ..EMPTY
        },
        "tts" => CapsPatch {
            audio_output: Some(true),
            ..EMPTY
        },
        "embedding" => CapsPatch {
            tools: Some(false),
            ..EMPTY
        },
        _ => return None,
    };
    Some(patch.apply_over_default())
}

// ── Shared patch constants ───────────────────────────────────────────────────

const CLAUDE_ADAPTIVE_1M: CapsPatch = CapsPatch {
    vision: Some(true),
    pdf: Some(true),
    reasoning: Some(true),
    search: Some(true),
    thinking_format: Some("claude-adaptive"),
    context_window: Some(1_000_000),
    max_output: Some(128_000),
    ..EMPTY
};

const CLAUDE_FABLE_1M: CapsPatch = CapsPatch {
    thinking_can_disable: Some(false),
    ..CLAUDE_ADAPTIVE_1M
};

const CLAUDE_OPUS_55: CapsPatch = CapsPatch {
    thinking_can_disable: Some(false),
    forced_tool_choice: Some(false),
    ..CLAUDE_ADAPTIVE_1M
};

const CLAUDE_SONNET_55: CapsPatch = CapsPatch {
    thinking_off_type: Some("between_tools"),
    forced_tool_choice: Some(false),
    ..CLAUDE_ADAPTIVE_1M
};

const KIMI_K3_CAPS: CapsPatch = CapsPatch {
    vision: Some(true),
    video_input: Some(true),
    reasoning: Some(true),
    thinking_format: Some("kimi"),
    thinking_can_disable: Some(false),
    context_window: Some(1_048_576),
    max_output: Some(131_072),
    ..EMPTY
};

const KIMI_CODING_CAPS: CapsPatch = CapsPatch {
    vision: Some(true),
    video_input: Some(true),
    reasoning: Some(true),
    thinking_format: Some("kimi"),
    thinking_can_disable: Some(false),
    context_window: Some(262_144),
    max_output: Some(65_536),
    ..EMPTY
};

const KIRO_GPT_5_6_CAPS: CapsPatch = CapsPatch {
    vision: Some(true),
    reasoning: Some(true),
    search: Some(true),
    thinking_format: Some("openai"),
    context_window: Some(272_000),
    max_output: Some(128_000),
    ..EMPTY
};

const CODEX_GPT_56_SOL_CAPS: CapsPatch = CapsPatch {
    vision: Some(true),
    reasoning: Some(true),
    search: Some(true),
    thinking_format: Some("openai"),
    context_window: Some(372_000),
    max_output: Some(128_000),
    ..EMPTY
};

const CODEX_GPT_56_DEFAULT_CAPS: CapsPatch = CapsPatch {
    vision: Some(true),
    reasoning: Some(true),
    search: Some(true),
    thinking_format: Some("openai"),
    context_window: Some(272_000),
    max_output: Some(128_000),
    ..EMPTY
};

const CODEX_EXTENDED_CAPS: CapsPatch = CapsPatch {
    context_window: Some(872_000),
    ..CODEX_GPT_56_DEFAULT_CAPS
};

const DEVIN_CLI_GPT_CAPS: CapsPatch = CapsPatch {
    vision: Some(true),
    reasoning: Some(true),
    search: Some(true),
    thinking_format: Some("openai"),
    context_window: Some(200_000),
    max_output: Some(128_000),
    ..EMPTY
};

const SENSENOVA_INTL_CHAT: CapsPatch = CapsPatch {
    vision: Some(true),
    reasoning: Some(true),
    thinking_format: Some("openai"),
    context_window: Some(262_144),
    max_output: Some(65_536),
    ..EMPTY
};

const QWEN_CLOUD_TABLE: &[(&str, CapsPatch)] = &[
    (
        "qwen4-max",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(393_216),
            ..EMPTY
        },
    ),
    (
        "qwen4-max-preview",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(393_216),
            ..EMPTY
        },
    ),
    (
        "qwen3.8-max",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "qwen3.8-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "qwen3.7-max",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "qwen3.7-plus",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4-pro-0813",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_effort_supported: Some(true),
            context_window: Some(1_000_000),
            max_output: Some(393_216),
            ..EMPTY
        },
    ),
];

const MINIMAX_PROVIDER_TABLE: &[(&str, CapsPatch)] = &[(
    "MiniMax-M4",
    CapsPatch {
        tools: Some(true),
        vision: Some(true),
        reasoning: Some(true),
        thinking_format: Some("claude-adaptive"),
        thinking_can_disable: Some(false),
        context_window: Some(1_000_000),
        max_output: Some(262_144),
        ..EMPTY
    },
)];

const MINIMAX_CODE_TABLE: &[(&str, CapsPatch)] = &[
    (
        "MiniMax-M3.1-Flash-Preview",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("claude-adaptive"),
            thinking_can_disable: Some(false),
            context_window: Some(512_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "MiniMax-M3",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("claude-adaptive"),
            context_window: Some(512_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "MiniMax-M2.7",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("claude-adaptive"),
            thinking_can_disable: Some(false),
            context_window: Some(200_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "MiniMax-M2.7-highspeed",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("claude-adaptive"),
            thinking_can_disable: Some(false),
            context_window: Some(200_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
];

const QODER_TABLE: &[(&str, CapsPatch)] = &[
    (
        "auto",
        CapsPatch {
            context_window: Some(200_000),
            max_output: Some(32_768),
            ..EMPTY
        },
    ),
    (
        "efficient",
        CapsPatch {
            context_window: Some(200_000),
            max_output: Some(32_768),
            ..EMPTY
        },
    ),
    (
        "lite",
        CapsPatch {
            context_window: Some(200_000),
            max_output: Some(32_768),
            ..EMPTY
        },
    ),
    (
        "ultimate",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "performance",
        CapsPatch {
            vision: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "qmodel_38max",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "qmodel_latest",
        CapsPatch {
            vision: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "qmodel",
        CapsPatch {
            vision: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "qfmodel",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "kmodel_latest",
        CapsPatch {
            vision: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "kmodel",
        CapsPatch {
            vision: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "gmodel",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "gfmodel",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "dmodel",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "dfmodel",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "mmodel",
        CapsPatch {
            vision: Some(true),
            context_window: Some(200_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "smodel",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(180_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "cmodel",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            context_window: Some(180_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
];

const CODEX_TABLE: &[(&str, CapsPatch)] = &[
    ("gpt-6-astra", CODEX_GPT_56_DEFAULT_CAPS),
    ("gpt-6-sol", CODEX_GPT_56_DEFAULT_CAPS),
    ("gpt-6.1-sol", CODEX_GPT_56_DEFAULT_CAPS),
    (
        "gpt-6.1-terra",
        CapsPatch {
            context_window: Some(500_000),
            ..CODEX_GPT_56_DEFAULT_CAPS
        },
    ),
    ("gpt-6-luna", CODEX_GPT_56_DEFAULT_CAPS),
    ("gpt-6-astra[1m]", CODEX_EXTENDED_CAPS),
    ("gpt-6-sol[1m]", CODEX_EXTENDED_CAPS),
    ("gpt-6-luna[1m]", CODEX_EXTENDED_CAPS),
    ("gpt-5.6-sol[1m]", CODEX_EXTENDED_CAPS),
    ("gpt-5.6-terra[1m]", CODEX_EXTENDED_CAPS),
    ("gpt-5.6-luna[1m]", CODEX_EXTENDED_CAPS),
    ("gpt-5.6-sol", CODEX_GPT_56_SOL_CAPS),
    ("gpt-5.6-sol-review", CODEX_GPT_56_SOL_CAPS),
    ("gpt-5.6-terra", CODEX_GPT_56_DEFAULT_CAPS),
    ("gpt-5.6-terra-review", CODEX_GPT_56_DEFAULT_CAPS),
    ("gpt-5.6-luna", CODEX_GPT_56_DEFAULT_CAPS),
    ("gpt-5.6-luna-review", CODEX_GPT_56_DEFAULT_CAPS),
];

const DEVIN_CLI_TABLE: &[(&str, CapsPatch)] = &[
    ("gpt-5.4-high", DEVIN_CLI_GPT_CAPS),
    ("gpt-5.4-medium", DEVIN_CLI_GPT_CAPS),
    ("gpt-5.4-low", DEVIN_CLI_GPT_CAPS),
    ("gpt-5.5-xhigh", DEVIN_CLI_GPT_CAPS),
    ("gpt-5.5-high", DEVIN_CLI_GPT_CAPS),
    ("gpt-5.5-medium", DEVIN_CLI_GPT_CAPS),
    ("gpt-5.5-low", DEVIN_CLI_GPT_CAPS),
];

/// `MODEL_CAPABILITIES` exact-id table.
/// `PROVIDER_CAPABILITIES["gemini"]`
const PROVIDER_GEMINI_TABLE: &[(&str, CapsPatch)] = &[
    (
        "gemini-4-carbon",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1048576),
            max_output: Some(65536),
            long_decode: Some(true),
            non_streaming_hop_tokens: Some(32768),
            ..EMPTY
        },
    ),
    (
        "gemini-4-neon",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1048576),
            max_output: Some(65536),
            long_decode: Some(true),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["muse"]`
const PROVIDER_MUSE_TABLE: &[(&str, CapsPatch)] = &[
    (
        "muse-ember-1.1",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai-responses"),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["minimal", "low", "medium", "high", "xhigh", "max"]),
            context_window: Some(1048576),
            max_output: Some(524288),
            ..EMPTY
        },
    ),
    (
        "muse-ember-1.0",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai-responses"),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["minimal", "low", "medium", "high", "xhigh", "max"]),
            context_window: Some(1048576),
            max_output: Some(524288),
            ..EMPTY
        },
    ),
    (
        "muse-wonder-1.0",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai-responses"),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["minimal", "low", "medium", "high", "xhigh", "max"]),
            context_window: Some(1048576),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["opencode-zen"]`
const PROVIDER_OPENCODE_ZEN_TABLE: &[(&str, CapsPatch)] = &[
    (
        "deepseek-v4.1-flash-fast",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_levels: Some(&["none", "low", "high", "max"]),
            context_window: Some(1000000),
            max_output: Some(384000),
            ..EMPTY
        },
    ),
    (
        "glm-5.3-fast",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "high", "max"]),
            context_window: Some(1000000),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "kimi-k3.1-pro-fast",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "high", "max"]),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "gpt-6.3-astra",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai-responses"),
            context_window: Some(1050000),
            max_output: Some(128000),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "medium", "high", "xhigh", "max"]),
            audio_input: Some(true),
            ..EMPTY
        },
    ),
    (
        "muse-ember-1.1",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(false),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai-responses"),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["minimal", "low", "medium", "high", "xhigh", "max"]),
            context_window: Some(1048576),
            max_output: Some(270000),
            ..EMPTY
        },
    ),
    (
        "grok-4.7",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai-responses"),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "medium", "high", "xhigh"]),
            context_window: Some(500000),
            max_output: Some(500000),
            ..EMPTY
        },
    ),
    (
        "amazon-ergo-1.0",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "medium", "high", "xhigh", "max"]),
            context_window: Some(1048576),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["cloudflare-ai"]`
const PROVIDER_CLOUDFLARE_AI_TABLE: &[(&str, CapsPatch)] = &[
    (
        "@cf/thinkingmachines/inkling-2-small",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "@cf/deepseek-ai/deepseek-v4.1-flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(384000),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["alicode"]`
const PROVIDER_ALICODE_TABLE: &[(&str, CapsPatch)] = &[
    (
        "qwen3.7-plus",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1000000),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "qwen3.6-plus",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1000000),
            max_output: Some(65536),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["alims-intl"]`
const PROVIDER_ALIMS_INTL_TABLE: &[(&str, CapsPatch)] = &[
    (
        "qwen4-max",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1000000),
            max_output: Some(262144),
            ..EMPTY
        },
    ),
    (
        "glm-5.4",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("zai"),
            thinking_effort_supported: Some(true),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "high", "max"]),
            context_window: Some(1048576),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "kimi-k3.1-pro",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("kimi"),
            thinking_can_disable: Some(false),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4.1-flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            context_window: Some(1000000),
            max_output: Some(393216),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["volcengine-ark"]`
const PROVIDER_VOLCENGINE_ARK_TABLE: &[(&str, CapsPatch)] = &[
    (
        "doubao-seed-2.1-pro",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(262144),
            ..EMPTY
        },
    ),
    (
        "doubao-seed-2.1-lite",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            audio_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(262144),
            ..EMPTY
        },
    ),
    (
        "glm-5.4",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4.1-flash-1214",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(393216),
            ..EMPTY
        },
    ),
    (
        "kimi-k3.1-pro",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["cerebras"]`
const PROVIDER_CEREBRAS_TABLE: &[(&str, CapsPatch)] = &[
    (
        "inkling-2-small",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262144),
            max_output: Some(40960),
            ..EMPTY
        },
    ),
    (
        "qwen-3.8-27b",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(131072),
            max_output: Some(40960),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["groq"]`
const PROVIDER_GROQ_TABLE: &[(&str, CapsPatch)] = &[(
    "qwen/qwen3.8-27b",
    CapsPatch {
        vision: Some(true),
        reasoning: Some(true),
        thinking_format: Some("openai"),
        context_window: Some(131072),
        max_output: Some(16384),
        ..EMPTY
    },
)];

/// `PROVIDER_CAPABILITIES["sambanova"]`
const PROVIDER_SAMBANOVA_TABLE: &[(&str, CapsPatch)] = &[
    (
        "MiniMax-M3.1-Flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "GLM-5.3",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["fireworks"]`
const PROVIDER_FIREWORKS_TABLE: &[(&str, CapsPatch)] = &[
    (
        "accounts/fireworks/models/deepseek-v4p1-flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(384000),
            ..EMPTY
        },
    ),
    (
        "accounts/fireworks/models/kimi-k3p1-pro",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "accounts/fireworks/models/minimax-m3p1-flash",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(524288),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["together"]`
const PROVIDER_TOGETHER_TABLE: &[(&str, CapsPatch)] = &[
    (
        "deepseek-ai/DeepSeek-V4.1-Flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(384000),
            ..EMPTY
        },
    ),
    (
        "stepfun-ai/Step-5",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(65536),
            ..EMPTY
        },
    ),
    (
        "thinkingmachines/Inkling-2-Small",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(262144),
            ..EMPTY
        },
    ),
    (
        "moonshotai/Kimi-K3.1-Pro",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "MiniMaxAI/MiniMax-M3.1-Flash",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(524288),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["synthetic"]`
const PROVIDER_SYNTHETIC_TABLE: &[(&str, CapsPatch)] = &[
    (
        "hf:Amazon-FMR/Ergo",
        CapsPatch {
            reasoning: Some(true),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "medium", "high", "xhigh", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(524288),
            max_output: Some(65536),
            ..EMPTY
        },
    ),
    (
        "hf:deepseek-ai/DeepSeek-V4.1-Flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_levels: Some(&["none", "low", "high", "xhigh", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(524288),
            max_output: Some(65536),
            ..EMPTY
        },
    ),
    (
        "hf:moonshotai/Kimi-K3.1-Pro",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "high", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(524288),
            max_output: Some(65536),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["featherless"]`
const PROVIDER_FEATHERLESS_TABLE: &[(&str, CapsPatch)] = &[
    (
        "Amazon-FMR/Ergo",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262144),
            max_output: Some(32768),
            ..EMPTY
        },
    ),
    (
        "deepseek-ai/DeepSeek-V4.1-Flash-1214",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262144),
            max_output: Some(32768),
            ..EMPTY
        },
    ),
    (
        "moonshotai/Kimi-K3.1-Pro",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262144),
            ..EMPTY
        },
    ),
    (
        "Qwen/Qwen4-35B-A3B",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(32768),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["morph"]`
const PROVIDER_MORPH_TABLE: &[(&str, CapsPatch)] = &[
    (
        "morph-ergo",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "morph-dsv41flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "morph-kimik31",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "morph-qwen4-35b-a3b",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["deeprelay"]`
const PROVIDER_DEEPRELAY_TABLE: &[(&str, CapsPatch)] = &[
    (
        "glm-5.4",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["minimal", "low", "medium", "high", "xhigh", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4.1-flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_levels: Some(&["none", "minimal", "low", "medium", "high", "xhigh", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(393216),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["runcrate"]`
const PROVIDER_RUNCRATE_TABLE: &[(&str, CapsPatch)] = &[
    (
        "deepseek-ai/DeepSeek-V4.1-Flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(1048576),
            ..EMPTY
        },
    ),
    (
        "Qwen/Qwen3.8-27B",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262144),
            max_output: Some(235929),
            ..EMPTY
        },
    ),
    (
        "MiniMaxAI/minimax-m3-1-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1000000),
            max_output: Some(1000000),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["bazaarlink"]`
const PROVIDER_BAZAARLINK_TABLE: &[(&str, CapsPatch)] = &[
    (
        "deepseek-v4.1-flash-1214",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_levels: Some(&["none", "low", "high", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(943718),
            ..EMPTY
        },
    ),
    (
        "qwen4-35b-a3b",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_levels: Some(&["none", "low", "high", "xhigh"]),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(65536),
            ..EMPTY
        },
    ),
    (
        "qwen4-max",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_levels: Some(&["none", "low", "high", "xhigh"]),
            thinking_format: Some("openai"),
            context_window: Some(1000000),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "kimi-k3.1-pro",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_levels: Some(&["none", "low", "high", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(943718),
            ..EMPTY
        },
    ),
    (
        "gpt-6.3-astra",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "medium", "high", "xhigh", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(1050000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "minimax-m3.1-flash",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_can_disable: Some(false),
            thinking_levels: Some(&["low", "medium", "high", "xhigh", "max"]),
            thinking_format: Some("openai"),
            context_window: Some(1000000),
            max_output: Some(524288),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["llm7"]`
const PROVIDER_LLM7_TABLE: &[(&str, CapsPatch)] = &[
    (
        "ergo",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1000000),
            ..EMPTY
        },
    ),
    (
        "glm-5.4",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1000000),
            ..EMPTY
        },
    ),
    (
        "gpt-6.3-astra",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1050000),
            ..EMPTY
        },
    ),
    (
        "kimi-k3.1-pro",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1000000),
            ..EMPTY
        },
    ),
    (
        "minimax-m3.1-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(975000),
            ..EMPTY
        },
    ),
];

/// `PROVIDER_CAPABILITIES["kilo-gateway"]`
const PROVIDER_KILO_GATEWAY_TABLE: &[(&str, CapsPatch)] = &[
    (
        "prime-intellect/intellect-4:free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "recursive/flint-v1.1:free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262144),
            max_output: Some(235929),
            ..EMPTY
        },
    ),
    (
        "nvidia/nemotron-3.5-super-vl:free",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1000000),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "nvidia/nemotron-3.5-lightning:free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1000000),
            max_output: Some(65536),
            ..EMPTY
        },
    ),
];

const MODEL_CAPABILITIES_LIST: &[(&str, CapsPatch)] = &[
    (
        "sensenova-6.8-flash-lite",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    ("claude-fable-5-2", CLAUDE_FABLE_1M),
    ("claude-fable-5-1", CLAUDE_FABLE_1M),
    ("claude-haiku-5-5", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-5.5", CLAUDE_OPUS_55),
    ("claude-opus-5.5-thinking", CLAUDE_OPUS_55),
    ("claude-opus-5.5-agentic", CLAUDE_OPUS_55),
    ("claude-opus-5.5-thinking-agentic", CLAUDE_OPUS_55),
    ("claude-sonnet-5.5", CLAUDE_SONNET_55),
    ("claude-opus-5-5", CLAUDE_OPUS_55),
    ("claude-opus-5-5-thinking", CLAUDE_OPUS_55),
    ("claude-opus-5-5-max", CLAUDE_OPUS_55),
    ("claude-opus-5-5-high", CLAUDE_OPUS_55),
    ("claude-opus-5-5-medium", CLAUDE_OPUS_55),
    ("claude-opus-5-5-low", CLAUDE_OPUS_55),
    ("claude-opus-5", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-5-thinking", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-5-agentic", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-5-thinking-agentic", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-4.6", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-4.7", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-4-7", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-4.8", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-4-6", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-4-8", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-4.8-thinking", CLAUDE_ADAPTIVE_1M),
    ("claude-opus-4-8-thinking", CLAUDE_ADAPTIVE_1M),
    ("claude-sonnet-4.6", CLAUDE_ADAPTIVE_1M),
    ("claude-sonnet-4-6", CLAUDE_ADAPTIVE_1M),
    ("claude-sonnet-5-5", CLAUDE_SONNET_55),
    ("claude-sonnet-5-5-thinking", CLAUDE_SONNET_55),
    ("claude-sonnet-5-5-max", CLAUDE_SONNET_55),
    ("claude-sonnet-5-5-high", CLAUDE_SONNET_55),
    ("claude-sonnet-5-5-medium", CLAUDE_SONNET_55),
    ("claude-sonnet-5-5-low", CLAUDE_SONNET_55),
    ("claude-sonnet-5", CLAUDE_ADAPTIVE_1M),
    ("claude-sonnet-5-thinking", CLAUDE_ADAPTIVE_1M),
    ("claude-sonnet-5-agentic", CLAUDE_ADAPTIVE_1M),
    ("claude-sonnet-5-thinking-agentic", CLAUDE_ADAPTIVE_1M),
    (
        "gpt-image-1",
        CapsPatch {
            image_output: Some(true),
            tools: Some(false),
            ..EMPTY
        },
    ),
    (
        "glm-5.3-flash",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("zai"),
            thinking_can_disable: Some(false),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "glm-4.6v",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("zai"),
            context_window: Some(128_000),
            max_output: Some(32_768),
            ..EMPTY
        },
    ),
    (
        "glm-4.5v",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("zai"),
            context_window: Some(64_000),
            max_output: Some(16_384),
            ..EMPTY
        },
    ),
    (
        "glm-5.2",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("zai"),
            thinking_effort_supported: Some(true),
            thinking_can_disable: Some(false),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "glm-5.3-flash-free",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4-flash-vision-exp",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            context_window: Some(1_000_000),
            max_output: Some(384_000),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4.1-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            context_window: Some(1_000_000),
            max_output: Some(384_000),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4-1-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            context_window: Some(1_000_000),
            max_output: Some(384_000),
            ..EMPTY
        },
    ),
    (
        "deepseek-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            context_window: Some(128_000),
            max_output: Some(64_000),
            ..EMPTY
        },
    ),
    (
        "vision-model",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            ..EMPTY
        },
    ),
    (
        "coder-model",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            ..EMPTY
        },
    ),
    ("kimi-k3", KIMI_K3_CAPS),
    ("k3", KIMI_K3_CAPS),
    ("kimi-k3.1-pro", KIMI_K3_CAPS),
    ("k3.1-pro", KIMI_K3_CAPS),
    ("k3.1-pro-highspeed", KIMI_K3_CAPS),
    ("kimi-for-coding", KIMI_CODING_CAPS),
    ("kimi-for-coding-highspeed", KIMI_CODING_CAPS),
    ("kimi-k2.7-code", KIMI_CODING_CAPS),
    ("kimi-k2.7-code-highspeed", KIMI_CODING_CAPS),
    (
        "muse-spark-1.2-contributor-free",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "muse-spark-1.3-contributor-free",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "union-alpha",
        CapsPatch {
            vision: Some(true),
            context_window: Some(262_144),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "space-bunny-free",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(524_288),
            ..EMPTY
        },
    ),
    (
        "space-bunny",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(524_288),
            ..EMPTY
        },
    ),
    (
        "big-pickle",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(200_000),
            max_output: Some(32_000),
            ..EMPTY
        },
    ),
    (
        "exo-free",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "fledge-alpha-free",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "longcat-2.0",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "longcat-2.0-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "longcat-2.5-preview-free",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "north-mini-code-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(256_000),
            max_output: Some(64_000),
            ..EMPTY
        },
    ),
    (
        "ring-2.6-1t-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262_000),
            max_output: Some(66_000),
            ..EMPTY
        },
    ),
    (
        "x-preview-f-free",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "longcat-2.5-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_000_000),
            max_output: Some(262_144),
            ..EMPTY
        },
    ),
    (
        "iceman-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262_144),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "inkling-2-small-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "beam-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "flint-40b-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262_144),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "nemotron-3.5-super-vl-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "jev-1.13-free",
        CapsPatch {
            reasoning: Some(false),
            thinking_format: Some("openai"),
            context_window: Some(64_000),
            max_output: Some(32_000),
            ..EMPTY
        },
    ),
    (
        "nemotron-3.5-lightning-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(262_144),
            max_output: Some(262_144),
            ..EMPTY
        },
    ),
    (
        "hy4-flash-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "claude-opus-5-6",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-adaptive"),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            thinking_can_disable: Some(false),
            forced_tool_choice: Some(false),
            ..EMPTY
        },
    ),
    (
        "claude-sonnet-5-6",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-adaptive"),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            thinking_can_disable: Some(false),
            forced_tool_choice: Some(false),
            ..EMPTY
        },
    ),
    (
        "tidepool-alpha-free",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
];

static MODEL_CAPABILITIES: LazyLock<HashMap<&'static str, CapsPatch>> =
    LazyLock::new(|| MODEL_CAPABILITIES_LIST.iter().copied().collect());

/// `CODEBUDDY_STATIC_CAPABILITIES` — generated from the gateway product-config
/// snapshot (`codebuddyModelData.js`), plus the legacy ids the gateway still
/// accepts. Both domains mirror the same lineup.
const CODEBUDDY_CAPS_TABLE: &[(&str, CapsPatch)] = &[
    (
        "hy4std",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(960000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hy4free",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(960000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hy4flash-free",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(960000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hy4flash-dev",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(960000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hy4flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(960000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "minimax-m4",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "minimax-m2.7",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "minimax-m2.7-ioa",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4.1-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(true),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "glm-5.4",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(true),
            context_window: Some(1000000),
            max_output: Some(32768),
            ..EMPTY
        },
    ),
    (
        "glm-5.3",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "glm-5.3-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(131072),
            ..EMPTY
        },
    ),
    (
        "glm-5.2",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "space-bunny",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "minimax-m3.1-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "kimi-k3.1-pro",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "kimi-k2.6",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "kimi-k2.6-ioa",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "kimi-k3-1",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "kimi-k2.8-preview",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(true),
            context_window: Some(300000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4-pro",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "step-5",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "step-5-preview",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "mimo-v2.6-pro",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "deepseek-v4-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(50000),
            ..EMPTY
        },
    ),
    (
        "deepseek-v3-2-volc",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(96000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "minimax-m2.5",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(200000),
            max_output: Some(48000),
            ..EMPTY
        },
    ),
    (
        "glm-5.0",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(true),
            context_window: Some(200000),
            max_output: Some(48000),
            ..EMPTY
        },
    ),
    (
        "glm-5.0-turbo",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(200000),
            max_output: Some(48000),
            ..EMPTY
        },
    ),
    (
        "glm-4.7",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(true),
            context_window: Some(200000),
            max_output: Some(48000),
            ..EMPTY
        },
    ),
    (
        "glm-4.6",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(true),
            context_window: Some(168000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "glm-4.6v",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(true),
            context_window: Some(128000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "kimi-k2.5",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(164000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "kimi-k2-thinking",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(164000),
            max_output: Some(32000),
            ..EMPTY
        },
    ),
    (
        "hy4-preview-x",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(960000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hunyuan-chat",
        CapsPatch {
            vision: Some(false),
            reasoning: Some(false),
            context_window: Some(200000),
            max_output: Some(8192),
            ..EMPTY
        },
    ),
    (
        "glm-5.1",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(200000),
            max_output: Some(48000),
            ..EMPTY
        },
    ),
    (
        "minimax-m3",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(512000),
            max_output: Some(524288),
            ..EMPTY
        },
    ),
    (
        "hy3",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(192000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hy3-preview",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(192000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hy4-preview",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(1000000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hy4",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(960000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
    (
        "hy4-flash",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            thinking_can_disable: Some(false),
            context_window: Some(960000),
            max_output: Some(64000),
            ..EMPTY
        },
    ),
];

/// `getStaticCodeBuddyThinkingLevels` — per-model `reasoning.supportedEfforts`.
const CODEBUDDY_THINKING_LEVELS: &[(&str, &[&str])] = &[
    ("hy4std", &["high"]),
    ("hy4free", &["high"]),
    ("hy4flash-free", &["high"]),
    ("hy4flash-dev", &["high"]),
    ("hy4flash", &["high"]),
    ("minimax-m4", &["low", "medium", "high", "xhigh", "max"]),
    ("minimax-m2.7", &["low", "medium", "high", "xhigh", "max"]),
    (
        "minimax-m2.7-ioa",
        &["low", "medium", "high", "xhigh", "max"],
    ),
    ("deepseek-v4.1-flash", &["low", "high", "max"]),
    ("glm-5.4", &["low", "high", "max"]),
    ("glm-5.3", &["low", "high", "max"]),
    ("glm-5.3-flash", &["low", "high", "max"]),
    ("space-bunny", &["low", "medium", "high", "xhigh", "max"]),
    (
        "minimax-m3.1-flash",
        &["low", "medium", "high", "xhigh", "max"],
    ),
    ("kimi-k3.1-pro", &["low", "high", "max"]),
    ("kimi-k2.6", &["low", "high", "max"]),
    ("kimi-k2.6-ioa", &["low", "high", "max"]),
    ("kimi-k2.8-preview", &["low", "high", "max"]),
    ("step-5", &["low", "medium", "high"]),
    ("step-5-preview", &["low", "medium", "high"]),
    ("hy4-preview-x", &["high"]),
    ("hy3", &["low", "high"]),
    ("hy4-preview", &["high"]),
    ("hy4", &["high"]),
    ("hy4-flash", &["high"]),
];
/// `getStaticCodeBuddyThinkingLevels(provider, model)` — vendor prefix and
/// `(level)` suffix stripped before the lookup.
fn static_codebuddy_thinking_levels(model: &str) -> Option<&'static [&'static str]> {
    let base = crate::registry::codebuddy::normalize_model_id(model);
    CODEBUDDY_THINKING_LEVELS
        .iter()
        .find(|(id, _)| *id == base)
        .map(|(_, levels)| *levels)
}

/// `applyDeclaredCaps` — user-declared custom-model caps may only flip flags on.
fn apply_declared_caps(
    mut caps: Capabilities,
    provider: &str,
    catalog_provider: &str,
    model: &str,
) -> Capabilities {
    let declared = crate::catalog::get_declared_caps(provider, model).or_else(|| {
        (normalize_codebuddy_provider(provider).is_some()
            && !catalog_provider.is_empty()
            && catalog_provider != provider)
            .then(|| crate::catalog::get_declared_caps(catalog_provider, model))
            .flatten()
    });
    let Some(declared) = declared else {
        return caps;
    };
    caps.vision |= declared.vision;
    caps.pdf |= declared.pdf;
    caps.audio_input |= declared.audio_input;
    caps.video_input |= declared.video_input;
    caps.image_output |= declared.image_output;
    caps.audio_output |= declared.audio_output;
    caps.search |= declared.search;
    caps
}

/// Lookup in `PROVIDER_CAPABILITIES[provider]`.
fn provider_override(provider: &str, model: &str, base_model: &str) -> Option<CapsPatch> {
    let table: &[(&str, CapsPatch)] = match provider {
        "minimax" | "minimax-cn" => MINIMAX_PROVIDER_TABLE,
        "mistral" => &[
            (
                "mistral-large-latest",
                CapsPatch {
                    vision: Some(true),
                    context_window: Some(1_048_576),
                    ..EMPTY
                },
            ),
            (
                "mistral-large-4",
                CapsPatch {
                    vision: Some(true),
                    context_window: Some(1_048_576),
                    ..EMPTY
                },
            ),
            (
                "mistral-large-4-0",
                CapsPatch {
                    vision: Some(true),
                    context_window: Some(1_048_576),
                    ..EMPTY
                },
            ),
        ],
        "nvidia" => &[
            (
                "nvidia/nemotron-3.5-bolt-e4b",
                CapsPatch {
                    tools: Some(true),
                    context_window: Some(128_000),
                    max_output: Some(8_192),
                    ..EMPTY
                },
            ),
            (
                "nvidia/nemotron-3.5-lightning-30b-a3b",
                CapsPatch {
                    tools: Some(false),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    context_window: Some(128_000),
                    max_output: Some(8_192),
                    ..EMPTY
                },
            ),
            (
                "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
                CapsPatch {
                    tools: Some(false),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    context_window: Some(128_000),
                    max_output: Some(8_192),
                    ..EMPTY
                },
            ),
            (
                "nvidia/nemotron-3-ultra-550b-a55b",
                CapsPatch {
                    tools: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    context_window: Some(1_000_000),
                    max_output: Some(8_192),
                    ..EMPTY
                },
            ),
            (
                "poolside/laguna-xs-2.1",
                CapsPatch {
                    tools: Some(true),
                    context_window: Some(200_000),
                    max_output: Some(32_000),
                    ..EMPTY
                },
            ),
            (
                "meta/llama-guard-4-12b",
                CapsPatch {
                    tools: Some(false),
                    context_window: Some(128_000),
                    max_output: Some(4_096),
                    ..EMPTY
                },
            ),
            (
                "nvidia/riva-translate-4b-instruct-v2",
                CapsPatch {
                    tools: Some(false),
                    context_window: Some(128_000),
                    max_output: Some(4_096),
                    ..EMPTY
                },
            ),
            (
                "meta/llama-3.3-70b-instruct",
                CapsPatch {
                    tools: Some(true),
                    context_window: Some(128_000),
                    max_output: Some(4_096),
                    ..EMPTY
                },
            ),
            (
                "minimaxai/minimax-m2.7",
                CapsPatch {
                    tools: Some(false),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    thinking_can_disable: Some(false),
                    context_window: Some(200_000),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
            (
                "minimaxai/minimax-m3.1-flash",
                CapsPatch {
                    tools: Some(true),
                    vision: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    thinking_can_disable: Some(false),
                    context_window: Some(262_144),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
            (
                "minimaxai/minimax-m3",
                CapsPatch {
                    tools: Some(false),
                    vision: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    thinking_can_disable: Some(false),
                    context_window: Some(512_000),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
            (
                "z-ai/glm-5.2",
                CapsPatch {
                    tools: Some(false),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    context_window: Some(200_000),
                    max_output: Some(128_000),
                    ..EMPTY
                },
            ),
            (
                "deepseek-ai/deepseek-v4-pro",
                CapsPatch {
                    tools: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    context_window: Some(1_000_000),
                    max_output: Some(65_536),
                    ..EMPTY
                },
            ),
            (
                "deepseek-ai/deepseek-v4-flash",
                CapsPatch {
                    tools: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    context_window: Some(1_000_000),
                    max_output: Some(65_536),
                    ..EMPTY
                },
            ),
        ],
        "opencode-go" => &[
            (
                "glm-5.3-flash",
                CapsPatch {
                    vision: Some(true),
                    video_input: Some(true),
                    pdf: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    thinking_can_disable: Some(false),
                    context_window: Some(1_000_000),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
            (
                "claude-haiku-5-5",
                CapsPatch {
                    vision: Some(true),
                    reasoning: Some(true),
                    search: Some(true),
                    thinking_format: Some("claude-adaptive"),
                    context_window: Some(1_000_000),
                    max_output: Some(128_000),
                    ..EMPTY
                },
            ),
        ],
        "github" => &[(
            "claude-haiku-5.5",
            CapsPatch {
                vision: Some(true),
                pdf: Some(true),
                reasoning: Some(true),
                search: Some(true),
                thinking_format: Some("claude-adaptive"),
                context_window: Some(1_000_000),
                max_output: Some(128_000),
                ..EMPTY
            },
        )],
        "google-ai-plan" => &[(
            "gemini-flash-lite-latest",
            CapsPatch {
                vision: Some(true),
                audio_input: Some(true),
                video_input: Some(true),
                reasoning: Some(true),
                search: Some(true),
                thinking_format: Some("gemini-level"),
                thinking_can_disable: Some(false),
                context_window: Some(1_048_576),
                max_output: Some(65_536),
                ..EMPTY
            },
        )],
        "opencode" => &[
            (
                "mimo-v2.6-flash-free",
                CapsPatch {
                    vision: Some(true),
                    audio_input: Some(true),
                    video_input: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    thinking_can_disable: Some(true),
                    context_window: Some(1_048_576),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
            (
                "deepseek-v4.1-flash-free",
                CapsPatch {
                    vision: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("deepseek"),
                    context_window: Some(330_000),
                    max_output: Some(128_000),
                    ..EMPTY
                },
            ),
        ],
        "commandcode" => &[(
            "claude-haiku-5-5",
            CapsPatch {
                vision: Some(true),
                reasoning: Some(true),
                search: Some(true),
                thinking_format: Some("commandcode"),
                thinking_effort_supported: Some(true),
                context_window: Some(1_000_000),
                max_output: Some(128_000),
                ..EMPTY
            },
        )],
        "codex" | "cx" => CODEX_TABLE,
        "kiro" => &[
            (
                "auto",
                CapsPatch {
                    vision: Some(true),
                    ..EMPTY
                },
            ),
            ("gpt-5.6-sol", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-terra", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-luna", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-sol-thinking", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-terra-thinking", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-luna-thinking", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-sol-agentic", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-terra-agentic", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-luna-agentic", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-sol-thinking-agentic", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-terra-thinking-agentic", KIRO_GPT_5_6_CAPS),
            ("gpt-5.6-luna-thinking-agentic", KIRO_GPT_5_6_CAPS),
        ],
        "devin-cli" | "dv" | "devin" => DEVIN_CLI_TABLE,
        "codebuddy-cn" | "codebuddy-intl" => CODEBUDDY_CAPS_TABLE,
        "poolside" => &[
            (
                "laguna-s-2.1",
                CapsPatch {
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    context_window: Some(1_000_000),
                    max_output: Some(32_000),
                    ..EMPTY
                },
            ),
            (
                "laguna-xs-2.1",
                CapsPatch {
                    reasoning: Some(true),
                    thinking_format: Some("openai"),
                    context_window: Some(200_000),
                    max_output: Some(32_000),
                    ..EMPTY
                },
            ),
        ],
        "ollama" => &[(
            "deepseek-v4.1-flash:cloud",
            CapsPatch {
                vision: Some(true),
                reasoning: Some(true),
                thinking_format: Some("deepseek"),
                context_window: Some(1_000_000),
                max_output: Some(384_000),
                ..EMPTY
            },
        )],
        "alitp-intl" | "qwencloud" => QWEN_CLOUD_TABLE,
        "minimax-code" | "minimax-code-global" => MINIMAX_CODE_TABLE,
        "nous" => &[
            (
                "meituan/longcat-2.0:free",
                CapsPatch {
                    tools: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("nous"),
                    context_window: Some(1_048_756),
                    max_output: Some(262_144),
                    ..EMPTY
                },
            ),
            (
                "meituan/longcat-2.5-preview:free",
                CapsPatch {
                    tools: Some(true),
                    vision: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("nous"),
                    context_window: Some(1_048_576),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
            (
                "stepfun/step-5-preview:free",
                CapsPatch {
                    tools: Some(true),
                    vision: Some(true),
                    video_input: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("nous"),
                    context_window: Some(1_000_000),
                    max_output: Some(64_000),
                    ..EMPTY
                },
            ),
            (
                "upstage/solar-mini4:free",
                CapsPatch {
                    tools: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("nous"),
                    context_window: Some(524_288),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
            (
                "stepfun/step-3.7-flash:free",
                CapsPatch {
                    tools: Some(true),
                    vision: Some(true),
                    video_input: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("nous"),
                    context_window: Some(262_144),
                    max_output: Some(256_000),
                    ..EMPTY
                },
            ),
            (
                "poolside/laguna-s-2.1:free",
                CapsPatch {
                    tools: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("nous"),
                    context_window: Some(262_144),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
            (
                "poolside/laguna-xs-2.1:free",
                CapsPatch {
                    tools: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("nous"),
                    context_window: Some(262_144),
                    max_output: Some(32_768),
                    ..EMPTY
                },
            ),
            (
                "stealth/missingno",
                CapsPatch {
                    tools: Some(true),
                    reasoning: Some(true),
                    thinking_format: Some("nous"),
                    context_window: Some(262_144),
                    max_output: Some(131_072),
                    ..EMPTY
                },
            ),
        ],
        "qoder" | "qoder-cn" => QODER_TABLE,
        "sensenova-intl" => &[
            ("sensenova-6.8-flash", SENSENOVA_INTL_CHAT),
            ("sensenova-6.8-flash-lite", SENSENOVA_INTL_CHAT),
            ("sensenova-6.7-flash-lite", SENSENOVA_INTL_CHAT),
        ],
        "gemini" => PROVIDER_GEMINI_TABLE,
        "muse" => PROVIDER_MUSE_TABLE,
        "opencode-zen" => PROVIDER_OPENCODE_ZEN_TABLE,
        "cloudflare-ai" => PROVIDER_CLOUDFLARE_AI_TABLE,
        "alicode" => PROVIDER_ALICODE_TABLE,
        "alims-intl" => PROVIDER_ALIMS_INTL_TABLE,
        "volcengine-ark" => PROVIDER_VOLCENGINE_ARK_TABLE,
        "cerebras" => PROVIDER_CEREBRAS_TABLE,
        "groq" => PROVIDER_GROQ_TABLE,
        "sambanova" => PROVIDER_SAMBANOVA_TABLE,
        "fireworks" => PROVIDER_FIREWORKS_TABLE,
        "together" => PROVIDER_TOGETHER_TABLE,
        "synthetic" => PROVIDER_SYNTHETIC_TABLE,
        "featherless" => PROVIDER_FEATHERLESS_TABLE,
        "morph" => PROVIDER_MORPH_TABLE,
        "deeprelay" => PROVIDER_DEEPRELAY_TABLE,
        "runcrate" => PROVIDER_RUNCRATE_TABLE,
        "bazaarlink" => PROVIDER_BAZAARLINK_TABLE,
        "llm7" => PROVIDER_LLM7_TABLE,
        "kilo-gateway" => PROVIDER_KILO_GATEWAY_TABLE,
        _ => return None,
    };

    table
        .iter()
        .find(|(k, _)| *k == model)
        .or_else(|| table.iter().find(|(k, _)| *k == base_model))
        .map(|(_, v)| *v)
}

/// `PATTERN_CAPABILITIES` ordered glob table (first match wins).
const PATTERN_CAPABILITIES: &[(&str, CapsPatch)] = &[
    // ── Claude ───────────────────────────────────────────────────────
    ("*claude*opus-5*", CLAUDE_ADAPTIVE_1M),
    ("*claude*sonnet-5*", CLAUDE_ADAPTIVE_1M),
    (
        "*claude*opus-4.6*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-adaptive"),
            ..EMPTY
        },
    ),
    (
        "*claude*opus-4.7*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-adaptive"),
            ..EMPTY
        },
    ),
    (
        "*claude*opus-4.8*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-adaptive"),
            ..EMPTY
        },
    ),
    (
        "*claude*sonnet-4.6*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-adaptive"),
            ..EMPTY
        },
    ),
    (
        "*claude*sonnet-4.7*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-adaptive"),
            ..EMPTY
        },
    ),
    (
        "*claude*haiku-5*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            ..EMPTY
        },
    ),
    (
        "*claude*haiku-4*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            ..EMPTY
        },
    ),
    (
        "*claude*opus-4*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            ..EMPTY
        },
    ),
    (
        "*claude*sonnet-4*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            ..EMPTY
        },
    ),
    (
        "*claude*haiku*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            ..EMPTY
        },
    ),
    (
        "*claude*opus*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            ..EMPTY
        },
    ),
    (
        "*claude*sonnet*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            ..EMPTY
        },
    ),
    (
        "*claude*fable*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*claude*mythos*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*claude-3*",
        CapsPatch {
            vision: Some(true),
            ..EMPTY
        },
    ),
    (
        "*claude*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("claude-budget"),
            ..EMPTY
        },
    ),
    // ── Gemini ───────────────────────────────────────────────────────
    (
        "*gemini*image*",
        CapsPatch {
            vision: Some(true),
            image_output: Some(true),
            context_window: Some(1_048_576),
            ..EMPTY
        },
    ),
    (
        "*gemini-4-hydrogen*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1_048_576),
            max_output: Some(65_536),
            long_decode: Some(true),
            ..EMPTY
        },
    ),
    (
        "*gemini-helium*",
        CapsPatch {
            vision: Some(true),
            pdf: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1048576),
            max_output: Some(65536),
            long_decode: Some(true),
            ..EMPTY
        },
    ),
    (
        "*gemini-4*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1_048_576),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*gemini-3.8*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1_048_576),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*gemini-3.7*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1_048_576),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*gemini-3*pro*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1_048_576),
            max_output: Some(65_535),
            ..EMPTY
        },
    ),
    (
        "*gemini-3*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-level"),
            thinking_can_disable: Some(false),
            context_window: Some(1_048_576),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*gemini-2.5*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("gemini-budget"),
            thinking_range: Some(ThinkingRange {
                min: Some(0),
                max: Some(24_576),
            }),
            context_window: Some(1_048_576),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*gemini-2*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            search: Some(true),
            context_window: Some(1_048_576),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*gemini*",
        CapsPatch {
            vision: Some(true),
            search: Some(true),
            context_window: Some(1_048_576),
            ..EMPTY
        },
    ),
    (
        "*gemma*",
        CapsPatch {
            vision: Some(true),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*nanobanana*",
        CapsPatch {
            vision: Some(true),
            image_output: Some(true),
            ..EMPTY
        },
    ),
    // ── OpenAI GPT-6.x ───────────────────────────────────────────────
    (
        "*gpt-6*image*",
        CapsPatch {
            image_output: Some(true),
            ..EMPTY
        },
    ),
    (
        "*gpt-6*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_050_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    // ── OpenAI GPT-5.x / 4.x / 3.5 / oss ─────────────────────────────
    (
        "*gpt-5*image*",
        CapsPatch {
            image_output: Some(true),
            ..EMPTY
        },
    ),
    (
        "*gpt-5*codex*",
        CapsPatch {
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(400_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-5.4-mini*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(400_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-5.4-nano*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(400_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-5.4*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_050_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-5.5*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_050_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-5.6*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_050_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-5*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(400_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-4o*",
        CapsPatch {
            vision: Some(true),
            search: Some(true),
            context_window: Some(128_000),
            max_output: Some(16_384),
            ..EMPTY
        },
    ),
    (
        "*gpt-4.1*",
        CapsPatch {
            vision: Some(true),
            context_window: Some(1_000_000),
            max_output: Some(32_768),
            ..EMPTY
        },
    ),
    (
        "*gpt-4-turbo*",
        CapsPatch {
            vision: Some(true),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-4*",
        CapsPatch {
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*gpt-3.5*",
        CapsPatch {
            context_window: Some(16_385),
            max_output: Some(4_096),
            ..EMPTY
        },
    ),
    (
        "*gpt-oss*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    // ── OpenAI o-series ──────────────────────────────────────────────
    (
        "*o1-mini*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*o1*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(200_000),
            max_output: Some(100_000),
            ..EMPTY
        },
    ),
    (
        "*o3*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(200_000),
            max_output: Some(100_000),
            ..EMPTY
        },
    ),
    (
        "*o4*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(200_000),
            max_output: Some(100_000),
            ..EMPTY
        },
    ),
    // ── Grok ─────────────────────────────────────────────────────────
    (
        "*grok*image*",
        CapsPatch {
            image_output: Some(true),
            ..EMPTY
        },
    ),
    (
        "*grok-code*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(256_000),
            ..EMPTY
        },
    ),
    (
        "*grok-4.7*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(500_000),
            max_output: Some(500_000),
            ..EMPTY
        },
    ),
    (
        "*grok-4.6*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(500_000),
            max_output: Some(500_000),
            ..EMPTY
        },
    ),
    (
        "*grok-4.5*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(500_000),
            max_output: Some(64_000),
            ..EMPTY
        },
    ),
    (
        "*grok-4*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(256_000),
            ..EMPTY
        },
    ),
    (
        "*grok-3*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "*grok*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            search: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(256_000),
            ..EMPTY
        },
    ),
    // ── Qwen ─────────────────────────────────────────────────────────
    (
        "*qwen*vl*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(262_144),
            ..EMPTY
        },
    ),
    (
        "*qwen*omni*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(262_144),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*qwen*coder*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            ..EMPTY
        },
    ),
    (
        "*qwen*max*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*qwen3.5*",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*qwen3.6*",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*qwen3.7*",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*qwen*plus*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(1_000_000),
            max_output: Some(65_536),
            ..EMPTY
        },
    ),
    (
        "*qwen*235b*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(262_144),
            ..EMPTY
        },
    ),
    (
        "*qwq*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            thinking_can_disable: Some(false),
            context_window: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "*qwen*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("qwen"),
            context_window: Some(262_144),
            ..EMPTY
        },
    ),
    // ── Kimi ─────────────────────────────────────────────────────────
    ("*kimi*k3*", KIMI_K3_CAPS),
    ("*kimi*for-coding*", KIMI_CODING_CAPS),
    ("*kimi*k2.7*code*", KIMI_CODING_CAPS),
    (
        "*kimi*k2*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("kimi"),
            context_window: Some(262_144),
            max_output: Some(262_144),
            ..EMPTY
        },
    ),
    (
        "*kimi*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("kimi"),
            context_window: Some(262_144),
            ..EMPTY
        },
    ),
    // ── GLM / Z.ai ───────────────────────────────────────────────────
    (
        "*glm-5.4*",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("zai"),
            thinking_effort_supported: Some(true),
            thinking_can_disable: Some(false),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*glm-5.3*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("zai"),
            thinking_effort_supported: Some(true),
            thinking_can_disable: Some(false),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*glm-5.2*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("zai"),
            thinking_effort_supported: Some(true),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*glm-5*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("zai"),
            context_window: Some(200_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*glm-4.7*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("zai"),
            context_window: Some(200_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*glm-4*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("zai"),
            context_window: Some(200_000),
            ..EMPTY
        },
    ),
    (
        "*glm*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("zai"),
            context_window: Some(200_000),
            ..EMPTY
        },
    ),
    // ── DeepSeek ─────────────────────────────────────────────────────
    (
        "*deepseek-v4.*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_effort_supported: Some(true),
            context_window: Some(1_000_000),
            max_output: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*deepseek-v4-1*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_effort_supported: Some(true),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "*deepseek-v41*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_effort_supported: Some(true),
            context_window: Some(1000000),
            max_output: Some(128000),
            ..EMPTY
        },
    ),
    (
        "*deepseek-v4*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_effort_supported: Some(true),
            context_window: Some(1_000_000),
            max_output: Some(384_000),
            ..EMPTY
        },
    ),
    (
        "*reasoner*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_can_disable: Some(false),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*deepseek-r*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_can_disable: Some(false),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*deepseek-chat*",
        CapsPatch {
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*deepseek*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    // ── MiniMax ──────────────────────────────────────────────────────
    (
        "*minimax*image*",
        CapsPatch {
            image_output: Some(true),
            ..EMPTY
        },
    ),
    (
        "*minimax-m3*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("minimax"),
            context_window: Some(1_000_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "*minimax-m2.7*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("minimax"),
            thinking_can_disable: Some(false),
            context_window: Some(204_800),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "*minimax-m2.5*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("minimax"),
            thinking_can_disable: Some(false),
            context_window: Some(204_800),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "*minimax*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("minimax"),
            thinking_can_disable: Some(false),
            context_window: Some(200_000),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    // ── Xiaomi MiMo ──────────────────────────────────────────────────
    (
        "*mimo*v2.6*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_can_disable: Some(false),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "*mimo*v2.5*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            video_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_can_disable: Some(false),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "*mimo*omni*",
        CapsPatch {
            vision: Some(true),
            audio_input: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_can_disable: Some(false),
            context_window: Some(262_144),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    (
        "*mimo*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("deepseek"),
            thinking_can_disable: Some(false),
            context_window: Some(262_144),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    // ── Llama ────────────────────────────────────────────────────────
    (
        "*llama-4*",
        CapsPatch {
            vision: Some(true),
            context_window: Some(1_000_000),
            ..EMPTY
        },
    ),
    (
        "*llama*",
        CapsPatch {
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    // ── Mistral ──────────────────────────────────────────────────────
    (
        "*codestral*",
        CapsPatch {
            context_window: Some(256_000),
            ..EMPTY
        },
    ),
    (
        "*mistral-large*",
        CapsPatch {
            vision: Some(true),
            context_window: Some(256_000),
            ..EMPTY
        },
    ),
    (
        "*mistral*",
        CapsPatch {
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    // ── Cohere ───────────────────────────────────────────────────────
    (
        "*command-a-vision*",
        CapsPatch {
            vision: Some(true),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*command*",
        CapsPatch {
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    // ── Perplexity ───────────────────────────────────────────────────
    (
        "*sonar*",
        CapsPatch {
            search: Some(true),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*pplx*",
        CapsPatch {
            search: Some(true),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*perplexity*",
        CapsPatch {
            search: Some(true),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    // ── Poolside Laguna ──────────────────────────────────────────────
    (
        "*laguna-s-2.1*free*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(200_000),
            max_output: Some(32_000),
            ..EMPTY
        },
    ),
    (
        "*laguna-s-2.1*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_000_000),
            max_output: Some(32_000),
            ..EMPTY
        },
    ),
    (
        "*laguna*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(200_000),
            max_output: Some(32_000),
            ..EMPTY
        },
    ),
    // ── Muse Spark ───────────────────────────────────────────────────
    (
        "*muse*ember*",
        CapsPatch {
            vision: Some(true),
            video_input: Some(true),
            pdf: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1048576),
            max_output: Some(524288),
            ..EMPTY
        },
    ),
    (
        "*muse*spark*",
        CapsPatch {
            vision: Some(true),
            reasoning: Some(true),
            thinking_format: Some("openai"),
            context_window: Some(1_048_576),
            max_output: Some(131_072),
            ..EMPTY
        },
    ),
    // ── Others ───────────────────────────────────────────────────────
    (
        "*hunyuan*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("hunyuan"),
            context_window: Some(262_144),
            max_output: Some(262_144),
            ..EMPTY
        },
    ),
    (
        "hy3*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("hunyuan"),
            context_window: Some(262_144),
            max_output: Some(262_144),
            ..EMPTY
        },
    ),
    (
        "*step-*",
        CapsPatch {
            reasoning: Some(true),
            thinking_format: Some("step"),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*nemotron*",
        CapsPatch {
            reasoning: Some(true),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
    (
        "*ling-*",
        CapsPatch {
            reasoning: Some(true),
            context_window: Some(128_000),
            ..EMPTY
        },
    ),
];

/// Command Code known text-only denylist (`COMMANDCODE_TEXT_ONLY`).
const COMMANDCODE_TEXT_ONLY: &[&str] = &[
    "deepseek/deepseek-v4-pro",
    "deepseek/deepseek-v4-flash",
    "deepseek/deepseek-v4-flash-fast",
    "zai-org/glm-5.3",
    "zai-org/glm-5.2",
    "zai-org/glm-5.2-fast",
    "zai-org/glm-5.1",
    "zai-org/glm-5",
    "minimaxai/minimax-m2.7",
    "minimax/minimax-m2.7-free",
    "minimaxai/minimax-m2.5",
    "xiaomi/mimo-v2.5-pro",
    "qwen/qwen3.6-max-preview",
    "qwen/qwen3.7-max",
    "meituan/longcat-2.0:free",
    "stepfun/step-3.5-flash",
    "tencent/hy4-preview",
    "tencent/hy3",
    "tencent/hy3-paid",
    "nvidia/nemotron-3-ultra-550b-a55b",
    "poolside/laguna-s-2.1-free",
    "inclusionai/ling-3.0-flash-free",
    "inclusionai/ling-3.0-flash-sante:free",
];

fn is_commandcode_text_only(model: &str) -> bool {
    let key = model.to_lowercase();
    for id in COMMANDCODE_TEXT_ONLY {
        if key == *id {
            return true;
        }
        let base = id.rsplit('/').next().unwrap_or(id);
        if key == base || key.ends_with(&format!("/{base}")) {
            return true;
        }
    }
    false
}

/// `matchPattern(pattern, model)` from `open-sse/providers/pricing.js`.
///
/// Anchored case-insensitive glob match where `*` matches any run of non-newline chars.
pub fn match_pattern(pattern: &str, model: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let s: Vec<char> = model.to_lowercase().chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;

    while si < s.len() {
        if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_si = si;
            pi += 1;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some(sp) = star_pi {
            if s[star_si] == '\n' || s[star_si] == '\r' {
                return false;
            }
            star_si += 1;
            si = star_si;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// `looksLikeVisionModel(modelId)` from `open-sse/providers/visionPatterns.js`.
pub fn looks_like_vision_model(model_id: &str) -> bool {
    if model_id.is_empty() {
        return false;
    }
    static NOT_VISION: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(^|[-_/:.])(image|img)([-_/:.]|$)|stable-image|gen[0-9]_image|nanobanana|imagine|t2v|i2v|flux|dall|sdxl|diffusion|embed|rerank|guard|moderation|tts|stt|whisper|voice|speech|audio",
        )
        .ok()
    });
    static VISION_NAME: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(^|[-_/:.])(vision|vl|vlm|multimodal|omni|visual)([-_/:.]|$)|[0-9]\.[0-9]+v([-_/:.]|$)|(^|[-_/:.])glm-[0-9]+v([-_/:.]|$)|(^|[-_/:.])(llava|pixtral|internvl|cogvlm|minicpm-v|moondream|idefics|fuyu)",
        )
        .ok()
    });

    let id = model_id.to_lowercase();
    if NOT_VISION.as_ref().is_some_and(|re| re.is_match(&id)) {
        return false;
    }
    VISION_NAME.as_ref().is_some_and(|re| re.is_match(&id))
}

fn refine(
    patch: Option<CapsPatch>,
    catalog_provider: &str,
    model: &str,
    provider: &str,
    apply_runtime_overrides: bool,
) -> Capabilities {
    let mut result = match patch {
        Some(p) => p.apply_over_default(),
        None => default_capabilities(),
    };

    if apply_runtime_overrides {
        // 1. Synced model-catalog.json modalities (strictly additive) & gateway limits
        if let Some(modalities) = crate::catalog::get_catalog_modalities(catalog_provider, model) {
            if modalities.vision {
                result.vision = true;
            }
            if modalities.pdf {
                result.pdf = true;
            }
            if modalities.audio_input {
                result.audio_input = true;
            }
            if modalities.video_input {
                result.video_input = true;
            }
        }
        if let Some(limits) = crate::catalog::get_catalog_limits(catalog_provider, model) {
            if let Some(cw) = limits.context_window.filter(|&v| v > 0) {
                result.context_length = Some(cw);
            }
            if let Some(mo) = limits.max_output.filter(|&v| v > 0) {
                result.max_output_tokens = Some(mo);
            }
        }

        // 2. User-declared capabilities for custom models (SQLite `customModels` KV)
        if let Some(declared) = crate::catalog::get_declared_caps(provider, model) {
            if declared.vision {
                result.vision = true;
            }
            if declared.pdf {
                result.pdf = true;
            }
            if declared.audio_input {
                result.audio_input = true;
            }
            if declared.video_input {
                result.video_input = true;
            }
            if declared.image_output {
                result.image_output = true;
            }
            if declared.audio_output {
                result.audio_output = true;
            }
            if declared.search {
                result.search = true;
            }
            if declared.tools {
                result.tools = true;
            }
            if declared.reasoning {
                result.reasoning = true;
            }
            if let Some(cw) = declared.context_window.filter(|&v| v > 0) {
                result.context_length = Some(cw);
            }
            if let Some(mo) = declared.max_output.filter(|&v| v > 0) {
                result.max_output_tokens = Some(mo);
            }
        }
    }

    if !result.vision && looks_like_vision_model(model) {
        result.vision = true;
    }
    result
}

/// `getCapabilitiesForModel(provider, model)`.
///
/// Pass `""` for `provider` when provider-agnostic lookup is desired (mirrors JS `null`/`undefined`).
pub fn get_capabilities_for_model(provider: &str, model: &str) -> Capabilities {
    get_capabilities_for_model_inner(provider, model, provider, true)
}

/// `getCapabilitiesForModel(provider, model, catalogProvider)` with explicit catalog provider key.
pub fn get_capabilities_for_model_with_catalog(
    provider: &str,
    model: &str,
    catalog_provider: &str,
) -> Capabilities {
    get_capabilities_for_model_inner(provider, model, catalog_provider, true)
}

/// Pure static capability resolution ignoring synced `model-catalog.json` and custom model
/// overrides — used by `catalog::collect_registry_entries` so repeated syncs compute deltas
/// against hand-written tables without detaching the live catalog for concurrent requests.
pub fn get_capabilities_for_model_static(provider: &str, model: &str) -> Capabilities {
    get_capabilities_for_model_inner(provider, model, provider, false)
}

fn get_capabilities_for_model_inner(
    provider: &str,
    model: &str,
    catalog_provider: &str,
    apply_runtime_overrides: bool,
) -> Capabilities {
    if model.is_empty() {
        return default_capabilities();
    }

    let base_model = model.rsplit('/').next().unwrap_or(model);

    // `normalizeCodeBuddyProvider` — `cbcn`/`cbai` are dashboard aliases.
    let provider = normalize_codebuddy_provider(provider).unwrap_or(provider);
    let catalog_provider =
        normalize_codebuddy_provider(catalog_provider).unwrap_or(catalog_provider);

    // Live product-config metadata is authoritative and carries the complete field
    // set, so it must not inherit name-pattern modalities (`getRemoteCaps`).
    if normalize_codebuddy_provider(provider).is_some() {
        let remote = crate::registry::codebuddy::model_metadata(provider, model)
            .or_else(|| crate::registry::codebuddy::model_metadata(provider, base_model))
            .or_else(|| {
                (catalog_provider != provider)
                    .then(|| crate::registry::codebuddy::model_metadata(catalog_provider, model))
                    .flatten()
            })
            .or_else(|| {
                (catalog_provider != provider)
                    .then(|| {
                        crate::registry::codebuddy::model_metadata(catalog_provider, base_model)
                    })
                    .flatten()
            });
        if let Some((caps, _)) = remote {
            return apply_declared_caps(caps, provider, catalog_provider, model);
        }
    }

    if provider == "commandcode" || provider == "cmc" {
        if let Some(patch) = provider_override("commandcode", model, base_model) {
            return patch.apply_over_default();
        }
        return Capabilities {
            reasoning: true,
            thinking_format: Some("commandcode".to_string()),
            thinking_effort_supported: true,
            vision: !is_commandcode_text_only(model),
            context_length: Some(1_000_000),
            max_output_tokens: Some(200_000),
            ..default_capabilities()
        };
    }

    // 1. Provider-specific override (short-circuits before refine)
    if !provider.is_empty() {
        if let Some(patch) = provider_override(provider, model, base_model) {
            return patch.apply_over_default();
        }
    }

    // 2. Canonical exact lookup
    static GLM_DASH_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)^glm-(\d+)-(\d+)(-|$)").ok());
    let normalized_model = match GLM_DASH_RE.as_ref() {
        Some(re) => re.replace(base_model, "glm-$1.$2$3").into_owned(),
        None => base_model.to_string(),
    };

    if let Some(&patch) = MODEL_CAPABILITIES
        .get(base_model)
        .or_else(|| MODEL_CAPABILITIES.get(model))
        .or_else(|| MODEL_CAPABILITIES.get(normalized_model.as_str()))
    {
        return refine(
            Some(patch),
            catalog_provider,
            model,
            provider,
            apply_runtime_overrides,
        );
    }

    // 3. Pattern match (first match wins)
    for &(pattern, patch) in PATTERN_CAPABILITIES {
        if match_pattern(pattern, &normalized_model) || match_pattern(pattern, model) {
            return refine(
                Some(patch),
                catalog_provider,
                model,
                provider,
                apply_runtime_overrides,
            );
        }
    }

    // 4. Safe floor + catalog/custom caps + vision name heuristic
    refine(
        None,
        catalog_provider,
        model,
        provider,
        apply_runtime_overrides,
    )
}

/// `isGemini4Model(model)`.
pub fn is_gemini4_model(model: &str) -> bool {
    static RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|/)gemini-4(?:$|[-.])").ok());
    RE.as_ref().is_some_and(|re| re.is_match(model))
}

/// `aggregateComboCapabilities(comboModels)` (supports optional nested combo lookup).
pub fn aggregate_combo_capabilities(
    combo_models: &[String],
    combo_lookup: Option<&HashMap<String, Vec<String>>>,
) -> Option<Capabilities> {
    aggregate_combo_inner(combo_models, combo_lookup, 0)
}

fn aggregate_combo_inner(
    combo_models: &[String],
    combo_lookup: Option<&HashMap<String, Vec<String>>>,
    depth: usize,
) -> Option<Capabilities> {
    if combo_models.is_empty() || depth > 6 {
        return None;
    }
    let all_caps: Vec<Capabilities> = combo_models
        .iter()
        .map(|full_id| {
            if !full_id.contains('/') {
                if let Some(nested) = combo_lookup.and_then(|m| m.get(full_id)) {
                    if let Some(c) = aggregate_combo_inner(nested, combo_lookup, depth + 1) {
                        return c;
                    }
                }
            }
            match full_id.find('/') {
                Some(idx) => get_capabilities_for_model(&full_id[..idx], &full_id[idx + 1..]),
                None => get_capabilities_for_model("", full_id),
            }
        })
        .collect();
    let first = all_caps.first()?;
    let min_ctx = all_caps.iter().filter_map(|c| c.context_length).min();
    let max_out = all_caps.iter().filter_map(|c| c.max_output_tokens).max();
    Some(Capabilities {
        vision: all_caps.iter().any(|c| c.vision),
        pdf: all_caps.iter().any(|c| c.pdf),
        audio_input: all_caps.iter().any(|c| c.audio_input),
        video_input: all_caps.iter().any(|c| c.video_input),
        image_output: all_caps.iter().any(|c| c.image_output),
        audio_output: all_caps.iter().any(|c| c.audio_output),
        search: all_caps.iter().any(|c| c.search),
        tools: all_caps.iter().all(|c| c.tools),
        reasoning: first.reasoning,
        thinking_format: first.thinking_format.clone(),
        thinking_can_disable: first.thinking_can_disable,
        thinking_range: first.thinking_range,
        thinking_effort_supported: first.thinking_effort_supported,
        thinking_off_type: first.thinking_off_type.clone(),
        forced_tool_choice: first.forced_tool_choice,
        long_decode: first.long_decode,
        thinking_levels: first.thinking_levels.clone(),
        non_streaming_hop_tokens: None,
        context_length: min_ctx,
        max_output_tokens: max_out,
    })
}

// ── Thinking levels (reference: open-sse/providers/thinkingLevels.js) ────────

const L_BASE: &[&str] = &["none", "low", "medium", "high"];
const L_ON_OFF: &[&str] = &["none", "thinking"];
const L_OPENAI: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];
const L_LEVEL_MAX: &[&str] = &["none", "low", "medium", "high", "max"];
const L_BUDGET_X: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];
const L_GEMINI: &[&str] = &["minimal", "low", "medium", "high"];
const L_HI_MAX: &[&str] = &["none", "high", "max"];
const CODEX_GPT_5_6_LEVELS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `normalizeCodeBuddyProvider(provider)` — `cbcn`/`cbai` aliases to catalog ids.
pub fn normalize_codebuddy_provider(provider: &str) -> Option<&'static str> {
    crate::registry::codebuddy::normalize_provider(provider)
}

struct PatternThinkingEntry {
    provider: Option<&'static str>,
    pattern: &'static str,
    levels: &'static [&'static str],
}

const PATTERN_THINKING: &[PatternThinkingEntry] = &[
    PatternThinkingEntry {
        provider: Some("antigravity"),
        pattern: "*gemini-helium*",
        levels: &["low", "medium", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*gemini-helium*",
        levels: &["minimal", "low", "medium", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*gemini-4-neon*",
        levels: &["low", "medium", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*gemini-4-hydrogen*",
        levels: &["low", "medium", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*gemini-4*",
        levels: &["low", "medium", "high"],
    },
    PatternThinkingEntry {
        provider: Some("antigravity"),
        pattern: "*claude*sonnet-5-5*",
        levels: &["low", "medium", "high", "max"],
    },
    PatternThinkingEntry {
        provider: Some("antigravity"),
        pattern: "*claude*sonnet-5.5*",
        levels: &["low", "medium", "high", "max"],
    },
    PatternThinkingEntry {
        provider: Some("antigravity"),
        pattern: "*claude*opus-5-5*",
        levels: &["low", "medium", "high", "max"],
    },
    PatternThinkingEntry {
        provider: Some("antigravity"),
        pattern: "*claude*opus-5.5*",
        levels: &["low", "medium", "high", "max"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*claude*4.6*",
        levels: &["none", "low", "medium", "high", "max"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*claude*4-6*",
        levels: &["none", "low", "medium", "high", "max"],
    },
    PatternThinkingEntry {
        provider: Some("codex"),
        pattern: "*gpt-6*",
        levels: &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: Some("codex"),
        pattern: "*gpt-5.6-sol*",
        levels: &[
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ],
    },
    PatternThinkingEntry {
        provider: Some("codex"),
        pattern: "*gpt-5.6-terra*",
        levels: &[
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ],
    },
    PatternThinkingEntry {
        provider: Some("codex"),
        pattern: "*gpt-5.6-luna*",
        levels: &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*codex*",
        levels: &["low", "medium", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: Some("opencode"),
        pattern: "*mimo*v2.6*",
        levels: &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*mimo*v2.6*",
        levels: &["none", "low", "medium", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: Some("opencode-go"),
        pattern: "*muse-ember*",
        levels: &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: Some("openrouter"),
        pattern: "*muse-ember*",
        levels: &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*muse-ember*",
        levels: &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*mimo*v2.5-pro*",
        levels: &["none", "low", "medium", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-cn"),
        pattern: "deepseek-v4-pro",
        levels: &["low", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-cn"),
        pattern: "deepseek-v4.1-flash",
        levels: &["low", "high", "max"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*deepseek-v4.1-flash-free*",
        levels: &["low", "high", "max"],
    },
    PatternThinkingEntry {
        provider: None,
        pattern: "*deepseek-v4.*",
        levels: &["none", "low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-cn"),
        pattern: "glm-5.3",
        levels: &["low", "high", "max"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-cn"),
        pattern: "glm-5.3-flash",
        levels: &["low", "high", "max"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-cn"),
        pattern: "glm-5.2",
        levels: &["high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-cn"),
        pattern: "kimi-k2.8-preview",
        levels: &["low", "high", "max"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-cn"),
        pattern: "hy3",
        levels: &["low", "high"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-cn"),
        pattern: "hy4-preview",
        levels: &["high"],
    },
    PatternThinkingEntry {
        provider: Some("codebuddy-intl"),
        pattern: "deepseek-v4*",
        levels: &["low", "high", "xhigh"],
    },
    PatternThinkingEntry {
        provider: Some("minimax-code"),
        pattern: "MiniMax-M3.1*",
        levels: &["low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: Some("minimax-code"),
        pattern: "MiniMax-M3",
        levels: &["none", "high"],
    },
    PatternThinkingEntry {
        provider: Some("minimax-code-global"),
        pattern: "MiniMax-M3.1*",
        levels: &["low", "medium", "high", "xhigh", "max"],
    },
    PatternThinkingEntry {
        provider: Some("minimax-code-global"),
        pattern: "MiniMax-M3",
        levels: &["none", "high"],
    },
];

fn format_levels(thinking_format: Option<&str>) -> &'static [&'static str] {
    match thinking_format {
        Some("openai") => L_OPENAI,
        Some("claude-adaptive") | Some("claude-budget") | Some("commandcode") => L_BUDGET_X,
        Some("gemini-level") => L_GEMINI,
        Some("gemini-budget") | Some("qwen") | Some("hunyuan") | Some("step") | Some("nous") => {
            L_BASE
        }
        Some("zai") | Some("minimax") => L_ON_OFF,
        Some("kimi") => L_LEVEL_MAX,
        Some("deepseek") => L_HI_MAX,
        _ => L_BASE,
    }
}

fn parse_claude_version(model: &str) -> Option<(u64, Option<u64>)> {
    static RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?:^|[/.])claude(?:[/.][a-z]+)*[/.](\d+)(?:[/.](\d+))?(?:[/.]|$)").ok()
    });
    let normalized = model.to_lowercase().replace('-', ".");
    let caps = RE.as_ref()?.captures(&normalized)?;
    let major = caps.get(1)?.as_str().parse::<u64>().ok()?;
    let minor = caps.get(2).and_then(|m| m.as_str().parse::<u64>().ok());
    Some((major, minor))
}

/// `resolveKiroEffortPath(model)` from `open-sse/config/kiroConstants.js`.
pub fn resolve_kiro_effort_path(model: &str) -> Option<&'static str> {
    static GPT_56_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?:^|[/.])gpt[/.]5[/.]6(?:[/.]|$)").ok());
    let normalized = model.to_lowercase().replace('-', ".");
    if GPT_56_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&normalized))
    {
        return Some("reasoning");
    }
    if !normalized.contains("claude") {
        return None;
    }
    let (major, minor) = parse_claude_version(model)?;
    let date_suffix_minor = minor.is_some_and(|m| m >= 1000);
    if major < 4
        || (major == 4 && (minor.is_none() || minor.is_some_and(|m| m <= 5) || date_suffix_minor))
    {
        None
    } else {
        Some("output_config")
    }
}

/// `getThinkingLevels(provider, model)` from `open-sse/providers/thinkingLevels.js`.
///
/// Returns `None` when the model has no reasoning capability (or Kiro does not
/// support native effort for it).
pub fn get_thinking_levels(provider: Option<&str>, model: &str) -> Option<Vec<String>> {
    // `cbcn`/`cbai` resolve to the catalog ids before any table lookup.
    let codebuddy_provider = provider.and_then(normalize_codebuddy_provider);
    let normalized_provider = match (codebuddy_provider, provider) {
        (Some(id), _) => Some(id),
        (None, Some("ag")) => Some("antigravity"),
        (None, other) => other,
    };
    if normalized_provider == Some("kiro") && resolve_kiro_effort_path(model).is_none() {
        return None;
    }
    let provider_str = normalized_provider.unwrap_or("");
    let caps = get_capabilities_for_model(provider_str, model);
    if !caps.reasoning {
        return None;
    }

    static SUFFIX_STRIP_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\([^()]+\)\s*$").ok());
    let base_id = match SUFFIX_STRIP_RE.as_ref() {
        Some(re) => re.replace(model, "").into_owned(),
        None => model.to_string(),
    };

    // Codex per-model thinkingLevels override from embedded registry (`PROVIDER_MODELS["cx"]`).
    let model_levels: Option<Vec<String>> = if normalized_provider == Some("codex") {
        find_model("cx", &base_id)
            .filter(|e| e.id == base_id)
            .or_else(|| {
                registry()
                    .provider_models
                    .get("cx")
                    .and_then(|models| models.iter().find(|e| e.id == base_id))
            })
            .and_then(|entry| entry.extra.get("thinkingLevels"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
    } else {
        None
    };

    // CodeBuddy's static snapshot outranks `caps.thinkingLevels`.
    let static_levels: Option<&'static [&'static str]> =
        codebuddy_provider.and_then(|_| static_codebuddy_thinking_levels(&base_id));

    let hit_levels: Option<&'static [&'static str]> = PATTERN_THINKING
        .iter()
        .find(|entry| {
            (entry.provider.is_none()
                || entry.provider == normalized_provider
                // codebuddy-cn and codebuddy-intl ride the same gateway catalog.
                || (entry.provider == Some("codebuddy-cn")
                    && normalized_provider == Some("codebuddy-intl"))
                || (entry.provider == Some("codebuddy-intl")
                    && normalized_provider == Some("codebuddy-cn")))
                && match_pattern(entry.pattern, model)
        })
        .map(|entry| entry.levels);

    static OPENAI_MAX_EFFORT_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|/)gpt-(?:5\.6|6)(?:[.-]|$)").ok());

    let mut levels: Vec<String> = if let Some(ml) = model_levels {
        ml
    } else if let Some(sl) = static_levels {
        sl.iter().map(|s| (*s).to_string()).collect()
    } else if let Some(cl) = caps.thinking_levels.clone() {
        // `caps.thinkingLevels` outranks the pattern table in `thinkingLevels.js`.
        cl
    } else if let Some(hl) = hit_levels {
        hl.iter().map(|s| (*s).to_string()).collect()
    } else if is_openai_compatible(provider_str)
        && OPENAI_MAX_EFFORT_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&base_id))
    {
        CODEX_GPT_5_6_LEVELS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    } else {
        format_levels(caps.thinking_format.as_deref())
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    };

    if caps.thinking_can_disable == Some(false) {
        levels.retain(|l| l != "none");
    }
    Some(levels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_match_pattern() {
        assert!(match_pattern(
            "*claude*opus-5*",
            "anthropic/claude-opus-5-thinking"
        ));
        assert!(match_pattern("MiniMax-M3", "minimax-m3"));
        assert!(match_pattern("*deepseek-v4.*", "deepseek-v4.1-flash"));
        assert!(!match_pattern("*deepseek-v4.*", "deepseek-v4-flash"));
        assert!(match_pattern("hy3*", "hy3-preview"));
        assert!(!match_pattern("hy3*", "foo-hy3"));
    }

    #[test]
    fn vision_name_heuristics() {
        assert!(looks_like_vision_model("qwen3-vl-plus"));
        assert!(looks_like_vision_model("glm-4.6v"));
        assert!(looks_like_vision_model("glm-5v-turbo"));
        assert!(looks_like_vision_model("vendor/llava-1.6"));
        assert!(!looks_like_vision_model("gpt-4v"));
        assert!(!looks_like_vision_model("flux-vision-1"));
        assert!(!looks_like_vision_model("text-embedding-vl"));
        assert!(!looks_like_vision_model("gpt-image-1"));
        assert!(!looks_like_vision_model("whisper-omni"));
    }

    #[test]
    fn exact_and_provider_capabilities() {
        let ds41 = get_capabilities_for_model("openrouter", "deepseek/deepseek-v4.1-flash");
        assert!(ds41.vision);
        assert!(ds41.reasoning);
        assert_eq!(ds41.thinking_format.as_deref(), Some("deepseek"));
        assert_eq!(ds41.context_length, Some(1_000_000));
        assert_eq!(ds41.max_output_tokens, Some(384_000));

        let ds40 = get_capabilities_for_model("opencode-go", "deepseek-v4-flash");
        assert!(!ds40.vision);
        assert!(ds40.reasoning);

        let opus55 = get_capabilities_for_model("claude", "claude-opus-5.5");
        assert_eq!(opus55.thinking_format.as_deref(), Some("claude-adaptive"));
        assert_eq!(opus55.thinking_can_disable, Some(false));
        assert_eq!(opus55.forced_tool_choice, Some(false));
        assert_eq!(opus55.context_length, Some(1_000_000));
        assert_eq!(opus55.max_output_tokens, Some(128_000));

        let sonnet55 = get_capabilities_for_model("claude", "claude-sonnet-5-5");
        assert_eq!(sonnet55.thinking_off_type.as_deref(), Some("between_tools"));
        assert_eq!(sonnet55.forced_tool_choice, Some(false));

        let kiro_gpt = get_capabilities_for_model("kiro", "openai/gpt-5.6-sol");
        assert_eq!(kiro_gpt.context_length, Some(272_000));
        assert_eq!(kiro_gpt.max_output_tokens, Some(128_000));
        assert_eq!(kiro_gpt.thinking_format.as_deref(), Some("openai"));

        // Provider override short-circuits vision name heuristic ("omni" in nvidia model)
        let nim_omni =
            get_capabilities_for_model("nvidia", "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning");
        assert!(!nim_omni.vision);
        assert!(!nim_omni.tools);

        // CommandCode default + denylist + explicit override
        let cmc_ds = get_capabilities_for_model("commandcode", "deepseek/deepseek-v4-flash");
        assert!(!cmc_ds.vision);
        assert_eq!(cmc_ds.max_output_tokens, Some(200_000));
        assert_eq!(cmc_ds.thinking_format.as_deref(), Some("commandcode"));

        let cmc_haiku = get_capabilities_for_model("commandcode", "claude-haiku-5-5");
        assert!(cmc_haiku.vision);
        assert_eq!(cmc_haiku.max_output_tokens, Some(128_000));

        // GLM dash normalization (glm-5-2 → glm-5.2)
        let glm52 = get_capabilities_for_model("", "glm-5-2");
        assert_eq!(glm52.context_length, Some(1_000_000));
        assert_eq!(glm52.thinking_can_disable, Some(false));
        assert!(glm52.thinking_effort_supported);

        // OpenCode free overrides
        let oc_ds = get_capabilities_for_model("opencode", "deepseek-v4.1-flash-free");
        assert_eq!(oc_ds.context_length, Some(330_000));
        assert_eq!(oc_ds.max_output_tokens, Some(128_000));

        let oc_glm = get_capabilities_for_model("opencode", "glm-5.3-flash-free");
        assert_eq!(oc_glm.thinking_format.as_deref(), Some("openai"));
        assert_eq!(oc_glm.thinking_can_disable, Some(false));
    }

    #[test]
    fn gemini4_detection() {
        assert!(is_gemini4_model("gemini-4-hydrogen"));
        assert!(is_gemini4_model("google/gemini-4"));
        assert!(is_gemini4_model("google/gemini-4.0-pro"));
        assert!(!is_gemini4_model("gemini-3.5-flash"));
        assert!(!is_gemini4_model("gemini-40-pro"));
        assert!(!is_gemini4_model("my-gemini-4"));
    }

    #[test]
    fn v065_provider_tables_and_thinking_levels() {
        // v0.6.5 provider rows absent before this port (capabilities.js PROVIDER_CAPABILITIES).
        let helium = get_capabilities_for_model("antigravity", "gemini-helium");
        assert!(helium.vision && helium.long_decode);
        assert_eq!(helium.thinking_format.as_deref(), Some("gemini-level"));

        let carbon = get_capabilities_for_model("gemini", "gemini-4-carbon");
        assert_eq!(carbon.non_streaming_hop_tokens, Some(32_768));
        assert_eq!(carbon.max_output_tokens, Some(65_536));

        let muse = get_capabilities_for_model("muse", "muse-ember-1.1");
        assert!(muse.audio_input && muse.video_input && muse.pdf);
        assert_eq!(muse.max_output_tokens, Some(524_288));
        assert_eq!(
            muse.thinking_levels.as_deref(),
            Some(
                ["minimal", "low", "medium", "high", "xhigh", "max"]
                    .map(str::to_string)
                    .as_slice()
            )
        );

        // thinkingLevels outranks the format default in getThinkingLevels.
        assert_eq!(
            get_thinking_levels(Some("muse"), "muse-ember-1.1"),
            Some(
                ["minimal", "low", "medium", "high", "xhigh", "max"]
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            )
        );

        // opencode-zen fast rows keep their per-model effort sets and canDisable.
        let fast = get_capabilities_for_model("opencode-zen", "kimi-k3.1-pro-fast");
        assert!(fast.video_input);
        assert_eq!(fast.thinking_can_disable, Some(false));
        assert_eq!(fast.max_output_tokens, Some(1_048_576));

        // A sample of the newly ported provider tables.
        let groq = get_capabilities_for_model("groq", "qwen/qwen3.8-27b");
        assert_eq!(groq.max_output_tokens, Some(16_384));
        let bazaar = get_capabilities_for_model("bazaarlink", "deepseek-v4.1-flash-1214");
        assert_eq!(bazaar.max_output_tokens, Some(943_718));
        let kilo = get_capabilities_for_model("kilo-gateway", "nvidia/nemotron-3.5-super-vl:free");
        assert!(kilo.vision && kilo.video_input);

        // New families that only have pattern rows.
        let ember = get_capabilities_for_model("acme", "some-muse-ember-9");
        assert_eq!(ember.max_output_tokens, Some(524_288));
        let v41 = get_capabilities_for_model("acme", "vendor/deepseek-v4-1-flash");
        assert_eq!(v41.context_length, Some(1_000_000));

        // Claude 5.6 exact rows.
        let opus56 = get_capabilities_for_model("anthropic", "claude-opus-5-6");
        assert_eq!(opus56.thinking_can_disable, Some(false));
        assert_eq!(opus56.forced_tool_choice, Some(false));
    }

    #[test]
    fn codebuddy_static_catalog_caps_and_levels() {
        // Generated from `codebuddyModelData.js` (product-config snapshot).
        let flash = get_capabilities_for_model("codebuddy-cn", "glm-5.3-flash");
        assert!(flash.vision && flash.reasoning);
        assert_eq!(flash.context_length, Some(1_000_000));
        assert_eq!(flash.max_output_tokens, Some(131_072));
        assert_eq!(flash.thinking_can_disable, Some(false));

        // `effectiveContextOverrides` keeps kimi-k2.8-preview at its default 300k.
        let kimi = get_capabilities_for_model("cbcn", "kimi-k2.8-preview");
        assert_eq!(kimi.context_length, Some(300_000));

        // Short dashboard aliases resolve to the same table, and vendor prefixes and
        // `(level)` suffixes are stripped by the level lookup.
        assert_eq!(
            get_thinking_levels(Some("cbcn"), "vendor/glm-5.3(high)"),
            Some(vec!["low".into(), "high".into(), "max".into()])
        );
        // `hy4` is a LEGACY_ALIAS of `hy4std` (always thinks, no `none`).
        assert_eq!(
            get_thinking_levels(Some("codebuddy-intl"), "hy4"),
            Some(vec!["high".into()])
        );
        // Non-reasoning rows carry no levels at all.
        assert_eq!(
            get_thinking_levels(Some("codebuddy-cn"), "hunyuan-chat"),
            None
        );
    }

    #[test]
    fn thinking_levels_codex_kiro_and_compat() {
        assert_eq!(
            get_thinking_levels(Some("codex"), "gpt-5.6-sol"),
            Some(vec![
                "none".into(),
                "minimal".into(),
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into(),
                "ultra".into()
            ])
        );
        assert_eq!(
            get_thinking_levels(Some("codex"), "gpt-6-sol"),
            Some(vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into()
            ])
        );
        assert_eq!(
            get_thinking_levels(Some("codex"), "gpt-5.3-codex"),
            Some(vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into()
            ])
        );
        assert_eq!(get_thinking_levels(Some("kiro"), "claude-sonnet-4.5"), None);
        assert_eq!(get_thinking_levels(Some("kiro"), "glm-5"), None);
        let kiro_46 = get_thinking_levels(Some("kiro"), "claude-opus-4.6").unwrap();
        assert!(!kiro_46.contains(&"xhigh".to_string()));
        assert!(kiro_46.contains(&"max".to_string()));
        let kiro_5 = get_thinking_levels(Some("kiro"), "claude-sonnet-5").unwrap();
        assert!(kiro_5.contains(&"xhigh".to_string()));
        assert!(kiro_5.contains(&"max".to_string()));

        // OpenAI-compatible node gets max for GPT-5.6 / GPT-6
        let compat = get_thinking_levels(Some("openai-compatible-chat-1"), "gpt-6-astra").unwrap();
        assert!(compat.contains(&"max".to_string()));
        let compat_old = get_thinking_levels(Some("openai-compatible-chat-1"), "gpt-5").unwrap();
        assert!(!compat_old.contains(&"max".to_string()));

        // ag alias normalizes to antigravity
        assert_eq!(
            get_thinking_levels(Some("ag"), "claude-opus-5.5"),
            Some(vec![
                "low".into(),
                "medium".into(),
                "high".into(),
                "max".into()
            ])
        );
    }

    #[test]
    fn combo_aggregation() {
        let models = vec![
            "openai/gpt-5".to_string(),
            "anthropic/claude-opus-4-6".to_string(),
        ];
        let agg = aggregate_combo_capabilities(&models, None).unwrap();
        assert!(agg.vision);
        assert!(agg.pdf);
        assert!(agg.tools);
        assert!(agg.reasoning);
        assert_eq!(agg.thinking_format.as_deref(), Some("openai"));
        assert_eq!(agg.context_length, Some(400_000));
        assert_eq!(agg.max_output_tokens, Some(128_000));
    }

    #[test]
    fn catalog_overlay_precedence_respects_provider_short_circuit() {
        let _lock = crate::catalog::GLOBAL_CATALOG_TEST_LOCK.blocking_lock();
        let mut models = indexmap::IndexMap::new();
        models.insert(
            "github:claude-sonnet-4".to_string(),
            crate::catalog::CatalogModalities {
                vision: true,
                pdf: true,
                audio_input: true,
                video_input: false,
            },
        );
        models.insert(
            "nvidia:nemotron-3-nano-omni-30b-a3b-reasoning".to_string(),
            crate::catalog::CatalogModalities {
                vision: true,
                pdf: true,
                audio_input: false,
                video_input: false,
            },
        );
        let mut providers = indexmap::IndexMap::new();
        let mut gh_map = indexmap::IndexMap::new();
        gh_map.insert(
            "claude-sonnet-4".to_string(),
            crate::catalog::CatalogLimits {
                context_window: None,
                max_output: Some(32_000),
            },
        );
        providers.insert("github".to_string(), gh_map);
        let mut nv_map = indexmap::IndexMap::new();
        nv_map.insert(
            "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning".to_string(),
            crate::catalog::CatalogLimits {
                context_window: Some(999_999),
                max_output: Some(99_999),
            },
        );
        providers.insert("nvidia".to_string(), nv_map);

        crate::catalog::set_catalog_data(crate::catalog::CatalogData {
            models,
            providers,
            prices: indexmap::IndexMap::new(),
        });

        // Step 3 pattern match receives catalog modalities and limit delta
        let gh = get_capabilities_for_model("github", "claude-sonnet-4");
        assert!(gh.audio_input);
        assert_eq!(gh.max_output_tokens, Some(32_000));

        // Step 1 PROVIDER_CAPABILITIES short-circuits BEFORE catalog overlay
        let nv =
            get_capabilities_for_model("nvidia", "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning");
        assert!(!nv.vision);
        assert_eq!(nv.context_length, Some(128_000));
        assert_eq!(nv.max_output_tokens, Some(8_192));

        crate::catalog::set_catalog_data(crate::catalog::CatalogData::default());
    }
}
