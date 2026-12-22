<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Background processing on your own subscription

MemHouse can extract facts from your conversations in the background
([enrichment](architecture.md#enrichment-asynchronous-llm-fact-extraction-optional)). That needs a
language model. Instead of an API key, a local MemHouse can use an agent command line that you
are already signed in to, so the work runs on your Claude, ChatGPT, Google or Copilot
subscription. This is part of the free, Apache-2.0 core.

```bash
memhouse enrich use claude-code   # shows the plan's terms, picks a cheap model, turns enrichment on
memhouse enrich test              # one real call on a made-up sentence
memhouse serve                    # restart it: the server runs the background worker
```

`use` writes the terms of use above the setting in `config.toml` as a comment, and keeps the
previous file as `config.toml.memhouse.bak`. `memhouse enrich terms` shows them again, and
`memhouse enrich off` turns background processing off.

## Contents

- [Supported command lines](#supported-command-lines)
- [Terms of use](#terms-of-use)
- [What each call does](#what-each-call-does)
- [Limits and pauses](#limits-and-pauses)
- [Any other command line](#any-other-command-line)
- [Known limits](#known-limits)

## Supported command lines

| `memhouse enrich use` | Program | Default model | Works with |
|---|---|---|---|
| `claude-code` | `claude` | `haiku` (the current Haiku) | Claude Pro, Max, Ultra, Team, Enterprise |
| `codex` | `codex` | `gpt-6-luna` | ChatGPT Plus, Pro, Business, Enterprise, Edu |
| `antigravity` | `agy` | `gemini-4-hydrogen-low` | a personal Google account, Google AI Pro, Ultra |
| `gemini-cli` | `gemini` | `flash-lite` (the current Flash-Lite) | Gemini Code Assist Standard, Enterprise |
| `copilot` | `copilot` | `gpt-6-luna` | paid GitHub Copilot plans |

Extraction is a small task, so each default is a small, cheap model, with low reasoning effort
where the program has that setting. Choose another with `--model`. If your plan does not offer
the model, the log and `memhouse enrich test` say so.

Google has two entries because Gemini CLI stopped accepting personal accounts, Google AI Pro and
Google AI Ultra on 18 June 2026. Antigravity CLI is Google's replacement for those.

If the server can't find the program (a service often has a shorter `PATH` than your shell), give
its full path: `memhouse enrich use codex --command /opt/homebrew/bin/codex`. `memhouse doctor`
checks it.

## Terms of use

These notes are a reading of the providers' pages on **22 December 2026**, not legal advice.
Terms change often, and the provider's own pages decide.

**For every subscription:**

- Use only your own subscription, for your own memories, on your own machine. Don't share it,
  pool it, or serve other people with it. For a team or a product, use an API key. MemHouse
  refuses to start with a subscription when the server can be reached from other machines
  (`server.bind` is not a loopback address, or `server.public_url` is set).
- Every extraction counts against the same plan limits as your own work in that tool.
- The redacted text of your sessions goes to the provider under your plan's data settings. On
  personal plans these can allow training on it: check them.

| Provider | What the terms say about this use |
|---|---|
| Claude Code | `claude -p` counts against the plan's usage limits, which "assume ordinary, individual usage". Anthropic does not permit developers "to route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users". MemHouse starts only the unmodified `claude` that you signed in to yourself, and never sees the credentials. Whether a background job is ordinary use is Anthropic's call. [Legal and compliance](https://code.claude.com/docs/en/legal-and-compliance), [plans and `claude -p`](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan) |
| Codex | `codex exec` is OpenAI's documented non-interactive mode and uses the ChatGPT sign-in, but OpenAI recommends an API key for automation. Its Terms of Use forbid programmatically extracting data or output and getting around rate limits; they don't say how that applies to `codex exec`. [Non-interactive mode](https://learn.chatgpt.com/docs/non-interactive-mode), [authentication](https://learn.chatgpt.com/docs/auth), [terms](https://openai.com/policies/row-terms-of-use/) |
| Antigravity | **The riskiest of the five: Google can suspend Antigravity access.** The terms and FAQ permit the unmodified CLI in headless mode, also when another tool calls it. They forbid using it as "a raw model proxy for an external agent loop". Answers on Google's developer forum about programs that start `agy` have gone both ways. [Terms](https://antigravity.google/terms), [FAQ](https://antigravity.google/docs/faq) |
| Gemini CLI | Code Assist Standard and Enterprise are covered by your organization's Google Cloud agreement: ask its administrator. [Notice for personal accounts](https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals) |
| Copilot | GitHub documents running the CLI from scripts. We found nothing in its terms about background jobs on a personal plan. If you allowed additional paid usage, calls can cost money once the plan's credits are gone. [Product terms](https://docs.github.com/en/site-policy/github-terms/github-terms-for-additional-products-and-features), [Terms of Service](https://docs.github.com/en/site-policy/github-terms/github-terms-of-service) |

If you need certainty, use an API key or a local model ([`[enrich]`](configuration.md#enrich)):
extraction with a small model costs a fraction of a cent per session.

## What each call does

For each session the worker starts the program once, gives it the prompt on stdin and reads the
answer. The session text is untrusted and the program is an agent, so MemHouse:

- turns off its tools, hooks, plugins and MCP servers, and leaves out your instruction files.
  Antigravity has no such switch: MemHouse passes deny rules for commands, files, URLs and MCP;
- runs it in an empty directory under `$MEMHOUSE_HOME/cli/`;
- never puts session text in the arguments, where other users of the machine could read it;
- removes the provider's API keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, ...)
  and MemHouse's own settings from its environment. With a key present, the program would bill
  the key instead of using your plan;
- never reads, copies or stores the program's sign-in;
- keeps what the program printed out of the logs.

The facts it returns pass the same write gate as any other memory.

## Limits and pauses

| Setting in `[enrich.llm.cli]` | Default | |
|---|---|---|
| `max_calls_per_hour` | 60 | keeps a large import from using up the limits you work under; the rest waits. 0 = no cap |
| `timeout_secs` | 120 | a call that takes longer is stopped and retried |

One session is processed at a time, whatever `enrich.workers` says. When the plan's usage limit
is reached, the program is not signed in, it is missing, or it doesn't offer the model, processing
pauses for 15 minutes and then tries again. Waiting sessions stay queued and use up none of their
attempts. Recall keeps working on the raw conversation meanwhile.

`max_cost_usd` does not apply: the plan covers the calls, so they count as $0.

## Any other command line

A program that reads a prompt on stdin and prints only the answer can be used as it is:

```bash
memhouse enrich use command --model small-model --command /path/to/program --model {model}
```

`{model}` is replaced by the model's name. MemHouse can't turn off this program's tools for you:
use its own flags for that, because it reads untrusted text. Check its plan's terms too.

## Known limits

- **Not run against real subscriptions yet.** Claude Code 2.1.355, Codex CLI 0.179.0, Gemini CLI
  0.74.1 and Copilot CLI 1.0.129 were run for real against a local stand-in for their APIs. That
  covers the flags, the absence of tools and the parsing, not sign-in, plan limits or the
  quality of the facts. Antigravity CLI was built from its documentation only. Run
  `memhouse enrich test` first.
- **The quality of these models at extraction has not been measured** on the
  [benchmarks](benchmarks.md); the published results used another model.
- **Overhead.** Codex and Copilot add their own instructions to every call (roughly 5,000 and
  4,000 tokens). Claude Code and Gemini CLI add little.
- **Erasure stops at the program.** Copilot CLI, Gemini CLI and Antigravity CLI keep a history of
  their runs in your home directory, which `memhouse forget` does not reach. Claude Code and Codex
  are started without one. What the provider keeps is up to its own settings.
- Only enrichment can use a subscription. The write gate's model tiers and embeddings can't: they
  run on every write or recall, and starting a program takes seconds. Their defaults (rules, a
  local embedder) are free and need no key.
