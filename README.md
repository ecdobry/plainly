# plainly

plainly is a language server that checks prose against plain-language rules. Code checks the rules that need no judgment. [Liquid](https://www.liquid.ai)'s `d1-ultra` decision model judges the rest and gives a probability for each rule.

It reads Markdown, git commit messages and jj descriptions.

## Rules

Code rules run on every change:

| Rule | Flags | Fix |
|---|---|---|
| `long-sentence` | A sentence over 25 words | None |
| `numeric-date` | `10-09` or `2026-10-09` | Writes `Oct 9` or `Oct 9, 2026` |
| `filler-word` | Words such as "really", "very" or "basically" | Deletes the word |

Judgment rules run when a document opens and when it is saved. plainly sends each paragraph of four or more words to Liquid once, and asks every judgment question in that one request:

| Rule | Asks |
|---|---|
| `passive-voice` | Does passive voice hide who acts? |
| `one-idea` | Does a sentence carry more than one idea? |
| `mechanism-first` | Does a consequence come before its cause? |
| `hedging` | Do qualifiers add words but no information? |

A violation probability of 80% or more is a warning. From 50% to 80% it is a hint. Below 50% plainly shows nothing. A judgment marks the whole paragraph, because the model answers for the paragraph and not for a span.

plainly skips code blocks, inline code, URLs, Markdown headings and tables, front matter, and the comment lines that git and jj add.

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `LIQUID_API_KEY` | None | Turns the judgment rules on. Without it, only the code rules run. |
| `LIQUID_BASE_URL` | `https://api.liquid.ai` | Sends requests to another host, such as an LLM gateway. |

plainly never logs the text it sends. Its error messages name the failure, not the request or the reply.

## Helix

```toml
[language-server.plainly]
command = "plainly"

[[language]]
name = "markdown"
language-servers = ["marksman", "plainly"]
```

## Development

```sh
nix develop
cargo test
nix flake check
```
