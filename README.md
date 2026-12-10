# plainly

plainly is a language server that checks prose against plain-language rules. Code checks the rules that need no judgment. A System One decision model judges the rest and gives a probability for each rule. You choose the endpoint and the model; see [Providers](#providers).

It reads Markdown, git commit messages and jj descriptions.

## Install

Run it once with Nix, without installing it:

```sh
nix run github:ecdobry/plainly
```

Install it into your Nix profile:

```sh
nix profile install github:ecdobry/plainly
```

Download a release binary for macOS on Apple silicon (`aarch64-apple-darwin`) or Linux on x86_64 (`x86_64-unknown-linux-gnu`). Each tarball has a `.sha256` file beside it:

```sh
gh release download --repo ecdobry/plainly --pattern '*-aarch64-apple-darwin.tar.gz*'
shasum -a 256 -c plainly-*-aarch64-apple-darwin.tar.gz.sha256
tar -xzf plainly-*-aarch64-apple-darwin.tar.gz
```

Install it with Cargo. This needs Rust 1.88 or later and a C compiler:

```sh
cargo install --git https://github.com/ecdobry/plainly
```

Each method puts a `plainly` binary on your `PATH`. Point your editor at it as shown in [Helix](#helix).

## Rules

Code rules run on every change:

| Rule | Flags | Fix |
|---|---|---|
| `long-sentence` | A sentence over 25 words, by default | None |
| `numeric-date` | `2026-10-09` as a warning. `10-09` as a hint, because it can be a range such as "10-15 minutes". | Writes `Oct 9, 2026` or `Oct 9`. Only the fix for the full date is preferred. |
| `filler-word` | Words such as "really", "very" or "basically". You can replace the list. | Deletes the word and a comma that goes with it. At the start of a sentence, it capitalizes the next word. |

Judgment rules run when a document opens and when it is saved. By default, plainly sends each paragraph of four or more words to a System One decision model once. It asks every enabled judgment question in that one request:

| Rule | Asks |
|---|---|
| `passive-voice` | Does passive voice hide who acts? |
| `one-idea` | Does a sentence carry more than one idea? |
| `mechanism-first` | Does a consequence come before its cause? |
| `hedging` | Do qualifiers add words but no information? |

By default, a violation probability of 80% or more is a warning. From 50% to 80% it is a hint. Below 50% plainly shows nothing. A judgment marks the whole paragraph, because the model answers for the paragraph and not for a span.

plainly sends one paragraph at a time. It drops a waiting paragraph once no open document holds it. When the key, the network or the rate limit fails a request, plainly drops every waiting paragraph and tries them again on the next save.

plainly skips fenced and indented code blocks, inline code, URLs, Markdown headings and tables, front matter, and the comment lines that git and jj add.

To turn a rule off, change a limit or add a judgment question, see [Configuration](#configuration).

## Configuration

You can change the rules in two places: your editor's settings for plainly, and a `plainly.toml` file in your project. Both take the same fields. The editor sends them as JSON in `initializationOptions`, and the file holds them as TOML.

| Field | Default | Meaning |
|---|---|---|
| `disable` | `[]` | Rule ids to turn off. Any code or judgment rule id works, including the id of a question you add. |
| `fillers` | The built-in list | The filler words. This list replaces the built-in list. Case does not matter. |
| `max_sentence_words` | `25` | The most words a sentence can have before `long-sentence` flags it. It must be at least 1. |
| `warning_at` | `0.8` | The violation probability at which a judgment becomes a warning. |
| `hint_at` | `0.5` | The violation probability at which a judgment becomes a hint. It must not be above `warning_at`. Both are between 0 and 1. |
| `min_words` | `4` | The fewest words a paragraph needs before plainly asks the model about it. |
| `question` | The four built-in questions | Judgment questions to add. Each one needs `rule`, `message`, `instructions`, `clear` and `violation`, and none can be empty. A question with a built-in rule id replaces that rule. |

This `plainly.toml` turns off two rules, shortens sentences and adds a question:

```toml
disable = ["hedging", "numeric-date"]
max_sentence_words = 20

[[question]]
rule = "jargon"
message = "Jargon a new reader won't know. Define it or use a plain word."
instructions = "Does this paragraph use jargon without defining it?"
clear = "Every term is common or defined where it first appears."
violation = "A term a new reader would not know appears without a definition."
```

In Helix, the `config` table of the language server holds the same fields:

```toml
[language-server.plainly]
command = "plainly"
config = { disable = ["filler-word"], warning_at = 0.9, hint_at = 0.6 }
```

### Precedence

plainly applies three sources in order. Each later source overrides the fields it sets and keeps the rest:

1. The built-in defaults.
2. The editor's settings.
3. The nearest `plainly.toml`.

`disable` is the exception. It collects the rule ids from every source, so a file cannot turn a rule back on. Questions merge by `rule`: a later source replaces a question with the same id and adds the rest.

### Where plainly looks

For each document, plainly looks for `plainly.toml` in the document's folder and then in each parent folder, up to the filesystem root. It uses the first one it finds. If it finds none, it looks directly inside each workspace folder that the editor sent. An editor that sends no workspace folders sends a root folder instead, and plainly looks there. This fallback covers git commit messages and jj descriptions that the editor opens from a temporary folder.

plainly reads the file when a document opens and when you save it. It reads the file again only after the file changes. plainly reads the editor's settings once, at start-up, so restart the language server after you change them.

### Errors

A bad source never stops plainly. plainly logs one error that names the source, the line and the field. For example:

```text
plainly: /repo/plainly.toml:2: `max_words`: unknown field `max_words`, expected one of … Using the settings without this file.
```

plainly then uses the sources below the bad one, and the code rules keep running. The editor's settings are JSON, so their errors have no line.

plainly rejects a source that has:

- A field it does not know, in the file or in a question.
- A value of the wrong type, or a TOML syntax error.
- A threshold outside 0 to 1, or `hint_at` above `warning_at`.
- A `max_sentence_words` of 0.
- A question with a missing or empty field.

## Endpoint

The judgment rules need all of these variables. None has a default.

| Variable | Purpose |
|---|---|
| `PLAINLY_DECISIONS_URL` | The full URL of a System One decisions endpoint, such as a provider's API or an LLM gateway's route. It must use `https`, except for a loopback host such as `127.0.0.1`, `::1` or `localhost`. |
| `PLAINLY_MODEL` | The decision model to ask. The endpoint must serve it. |
| `PLAINLY_API_KEY` | A fixed bearer token for the endpoint. |
| `PLAINLY_API_KEY_COMMAND` | A shell command that prints a bearer token. plainly runs it before every request, so a short-lived token stays fresh. |

Set the URL, the model, and exactly one of `PLAINLY_API_KEY` or `PLAINLY_API_KEY_COMMAND`. If a variable is missing, or both key variables are set, only the code rules run, and plainly logs which variable to fix. The judgment rules send your prose to the endpoint, so read [Privacy](#privacy) first.

## Providers

Any endpoint that serves the System One decisions API works. For example, [Liquid](https://www.liquid.ai) serves it:

| Variable | Value |
|---|---|
| `PLAINLY_DECISIONS_URL` | `https://api.liquid.ai/decisions/v1/systemone` |
| `PLAINLY_MODEL` | `d1-ultra` |

For another provider, take the URL and the model name from its documentation.

## Privacy

When the judgment rules are on, plainly sends prose to the endpoint in `PLAINLY_DECISIONS_URL` as soon as a document opens, and again on each save. The provider that runs the endpoint receives that text. This applies to every file the editor gives plainly, including git commit messages and jj descriptions.

plainly sends each paragraph exactly as you wrote it. It does not mask the paragraph first, so inline code, URLs and link targets in the paragraph leave your machine too. Code blocks, headings, tables, front matter and git or jj comment lines are not paragraphs, so plainly does not send them.

To keep a document on your machine, unset `PLAINLY_DECISIONS_URL`. Only the code rules run then, and they make no network requests.

plainly never logs the text it sends. Its error messages name the failure, not the request or the reply. When the key command fails, the message quotes the first line of its stderr.

## Helix

```toml
[language-server.plainly]
command = "plainly"

[language-server.plainly.environment]
PLAINLY_DECISIONS_URL = "https://api.liquid.ai/decisions/v1/systemone"
PLAINLY_MODEL = "d1-ultra"
PLAINLY_API_KEY_COMMAND = "pass show liquid/api-key"
# Or a fixed key instead of the command. Set only one of the two.
# PLAINLY_API_KEY = "..."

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
