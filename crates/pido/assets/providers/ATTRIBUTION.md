# Provider icon attribution

The PNGs in this directory are provider logos shown next to each provider's
own entry in pido's settings. They were taken from
[`@lobehub/icons-static-png`](https://www.npmjs.com/package/@lobehub/icons-static-png)
v2.13.0 (MIT: https://github.com/lobehub/lobe-icons) and downscaled from
640×640 to 128×128.

That package's MIT license covers its packaging of the artwork; the logos
themselves remain trademarks of their respective owners. pido uses them
solely to identify the corresponding provider ("nominative use", the same
practice as LobeChat, Cherry Studio, VS Code and other clients that display
vendor logos beside integration entries). No endorsement or affiliation is
implied, and the marks are not part of pido's own branding. Do not use these
files for marketing material — each brand's own guidelines govern that.

Files ending in `-dark` are the light-glyph variants of monochrome logos,
for dark grounds; their plain namesakes are the dark-glyph variants for
light grounds. Every other file is the brand's colour mark, used on both
grounds. A provider without a file here falls back to pido's letter tile.

| File(s) | Brand | Source stem in the package |
| --- | --- | --- |
| amazon-bedrock.png | Amazon Bedrock | `bedrock-color` |
| ant-ling.png | Ant Ling | `ling-color` |
| anthropic(.png/-dark.png) | Anthropic | `anthropic` (mono) |
| azure.png | Microsoft Azure | `azure-color` |
| baseten(.png/-dark.png) | Baseten | `baseten` (mono) |
| cerebras.png | Cerebras | `cerebras-color` |
| cloudflare.png | Cloudflare | `cloudflare-color` |
| codex.png | OpenAI Codex | `codex-color` |
| deepseek.png | DeepSeek | `deepseek-color` |
| fireworks.png | Fireworks | `fireworks-color` |
| gemini.png | Google Gemini | `gemini-color` |
| github-copilot(.png/-dark.png) | GitHub Copilot | `githubcopilot` (mono) |
| groq(.png/-dark.png) | Groq | `groq` (mono) |
| huggingface.png | Hugging Face | `huggingface-color` |
| kimi.png | Kimi | `kimi-color` |
| meta.png | Meta | `meta-color` |
| minimax.png | MiniMax | `minimax-color` |
| mistral.png | Mistral | `mistral-color` |
| moonshotai(.png/-dark.png) | Moonshot AI | `moonshot` (mono) |
| nvidia.png | NVIDIA | `nvidia-color` |
| openai(.png/-dark.png) | OpenAI | `openai` (mono) |
| opencode(.png/-dark.png) | OpenCode | `opencode` (mono) |
| openrouter.png | OpenRouter | `openrouter-color` |
| qwen.png | Qwen | `qwen-color` |
| together.png | Together AI | `together-color` |
| typesafe(.png/-dark.png) | Typesafe | `typesafeai` (mono) |
| vercel(.png/-dark.png) | Vercel | `vercel` (mono) |
| vertexai.png | Google Vertex AI | `vertexai-color` |
| xai(.png/-dark.png) | xAI | `xai` (mono) |
| zai(.png/-dark.png) | Z.ai | `zai` (mono) |

To refresh: bump the package version in the URL above, re-extract, and rerun
the picker (it maps each file to its source stem). No provider id maps to the
`-text` wordmark files; those are for large surfaces only.
