<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Background processing on your own subscription

MemHouse can extract facts from your conversations in the background
([enrichment](architecture.md#enrichment-asynchronous-llm-fact-extraction-optional)). That needs a
language model. A local MemHouse can use a plan you already pay for, in the way its provider
supports. This is part of the free, Apache-2.0 core.

| You have | Use | Standing |
|---|---|---|
| ChatGPT Go, Plus, Pro or Business | `memhouse enrich use chatgpt` | **supported**: OpenAI's terms cover it |
| Claude Max, Ultra or Team | `memhouse enrich use claude` | **supported**: an API key, paid from the plan's monthly API credits |
| Claude Pro, or no plan | `memhouse enrich use claude` | **supported**: an API key you pay for; a fraction of a cent per session |
| Cursor (now Grok Build), Gemini | an API key in [`[enrich.llm]`](configuration.md#enrich) | **supported**: billed separately from the plan |
| Claude Code, Codex, Gemini CLI, Copilot | `memhouse enrich use claude-code`, ... | **grey area**: [read this first](#command-lines-a-grey-area) |

Then, for each of them:

```bash
memhouse enrich test    # one real call on a made-up sentence
memhouse serve          # restart it: the server runs the background worker
```

`use` shows the terms of use, asks before a subscription is used, and writes the terms above the
setting in `config.toml` as a comment. The previous file is kept as `config.toml.memhouse.bak`.
`memhouse enrich terms` shows the terms again, and `memhouse enrich off` turns background
processing off.

## Contents

- [ChatGPT](#chatgpt)
- [Claude](#claude)
- [Command lines: a grey area](#command-lines-a-grey-area)
- [Terms for every subscription](#terms-for-every-subscription)
- [Limits and pauses](#limits-and-pauses)
- [Any other command line](#any-other-command-line)
- [Known limits](#known-limits)

The notes on terms are a reading of the providers' pages on **22 December 2026**, not legal advice.
Terms change often, and the provider's own pages decide.

## ChatGPT

```bash
memhouse enrich use chatgpt
```

This uses [Sign in with ChatGPT](https://learn.chatgpt.com/docs/sign-in-with-chatgpt), OpenAI's way
for open-source apps that run on your machine to use your plan. The command asks whether
MemHouse may use the plan in the background, then opens your browser. There you sign in at OpenAI
and allow the use of your plan. The browser has to run on the same machine. The default model is
`gpt-6-luna`, at low reasoning effort; `--model` chooses another one your plan lists.

What [OpenAI's terms](https://openai.com/policies/sign-in-with-chatgpt-terms/) ask for, and what
MemHouse does:

| The terms | MemHouse |
|---|---|
| "Obtain express consent before background use" | asks first, records the answer with the sign-in, and sends nothing without it |
| tokens only through OpenAI's flow, stored "local and under the user's control" | one file, `$MEMHOUSE_HOME/chatgpt/account.json`, that only your user can read. It holds the tokens, OpenAI's opaque identifier of the account and the date of your consent; no name or email address |
| only for you, never pooled or shared, no "general-purpose API access for other tools" | only enrichment uses it, and a [benchmark run](benchmarks.md#answering-with-further-searches---answer-steps) you start by hand with `--llm-provider chatgpt`; the server refuses to start when other machines can reach it |
| usable "without paying you" | part of the free core |

- **See and limit it:** <https://chatgpt.com/settings/usage> shows what MemHouse used and lets you
  set a weekly cap for it. The use counts toward your plan's limits, which all apps and Codex share:
  on Plus a 5-hour and a weekly one. You need no credits for it.
- **End it:** `memhouse enrich sign-out` revokes the access at OpenAI and deletes the tokens. With
  `--forget` you can sign in with another account afterwards. You can also disconnect MemHouse in
  ChatGPT, under Settings > Security and login.
- **What is sent:** the redacted text of a session and MemHouse's instructions, with `store: false`.
  Your ChatGPT data settings apply. MemHouse gets no access to your ChatGPT conversations.
- It is a preview at OpenAI, which can change it or suspend an app's access.

## Claude

```bash
memhouse enrich use claude
export ANTHROPIC_API_KEY=...     # for the shell or service that runs `memhouse serve`
```

Anthropic asks applications to use an API key and does not let them use a plan's sign-in
([legal and compliance](https://code.claude.com/docs/en/legal-and-compliance)). Max, Ultra and Team
plans include [monthly API credits](https://platform.claude.com/docs/en/about-claude/api-credits-for-subscribers)
for this: on 22 December 2026 $100 for Max, $200 for Ultra, and $20 to $100 a seat for Team. Pro and
Free have none.

To use the credits:

1. On claude.ai open Settings > Billing (Team: Organization settings > Billing). Under API credits,
   choose a Claude Console organization and accept the terms. A new plan can do this after 7 days.
2. In the [Console](https://platform.claude.com) of that organization, create an API key. A
   workspace of its own with a spend limit keeps MemHouse from using all the credits.

The default model is `claude-haiku-5-5` ($0.10 / $0.50 per million tokens), without reasoning.
Nothing is charged beyond the credits unless you add funds or turn on auto-reload. When they run
out, the queue waits. `max_cost_usd` can't count these calls, because the API reports tokens and no
cost: use the workspace's spend limit.

## Command lines: a grey area

MemHouse can also start an agent command line you are signed in to, which then runs on your plan.
It works, but no provider clearly allows background jobs of another program on a personal plan, and
yours could be limited. MemHouse asks before it sets one up. Prefer the ways above.

| `memhouse enrich use` | Program | Default model | Works with |
|---|---|---|---|
| `claude-code` | `claude` | `haiku` (the current Haiku) | Claude Pro, Max, Ultra, Team, Enterprise |
| `codex` | `codex` | `gpt-6-luna` | ChatGPT Plus, Pro, Business, Enterprise, Edu |
| `gemini-cli` | `gemini` | `flash-lite` (the current Flash-Lite) | Gemini Code Assist Standard, Enterprise |
| `copilot` | `copilot` | `gpt-6-luna` | paid GitHub Copilot plans |

| Provider | What the terms say about this use |
|---|---|
| Claude Code | `claude -p` counts against the plan's usage limits, which "assume ordinary, individual usage". Anthropic does not permit developers "to route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users". MemHouse starts only the unmodified `claude` that you signed in to yourself, and never sees the credentials. Whether a background job is ordinary use is Anthropic's call. [Legal and compliance](https://code.claude.com/docs/en/legal-and-compliance), [plans and `claude -p`](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan) |
| Codex | `codex exec` is OpenAI's documented non-interactive mode, also for scheduled jobs, and uses the ChatGPT sign-in, but OpenAI recommends an API key for automation. Its Terms of Use forbid programmatically extracting data or output; they don't say how that applies to `codex exec`. `chatgpt` above uses the same plan with terms that do cover this. [Non-interactive mode](https://learn.chatgpt.com/docs/non-interactive-mode), [authentication](https://learn.chatgpt.com/docs/auth), [terms](https://openai.com/policies/row-terms-of-use/) |
| Gemini CLI | Since 18 June 2026 only for Code Assist Standard and Enterprise, under your organization's Google Cloud agreement: ask its administrator. [Notice for personal accounts](https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals) |
| Copilot | GitHub documents running the CLI from scripts. We found nothing in its terms about background jobs on a personal plan. If you allowed additional paid usage, calls can cost money once the plan's credits are gone. [Product terms](https://docs.github.com/en/site-policy/github-terms/github-terms-for-additional-products-and-features), [Terms of Service](https://docs.github.com/en/site-policy/github-terms/github-terms-of-service) |

Google's Antigravity CLI is left out on purpose: [its terms](https://antigravity.google/terms)
forbid use as "a raw model proxy for an external agent loop", and Google can suspend the account.

If the server can't find the program (a service often has a shorter `PATH` than your shell), give
its full path: `memhouse enrich use codex --command /opt/homebrew/bin/codex`. `memhouse doctor`
checks it.

For each session the worker starts the program once, gives it the prompt on stdin and reads the
answer. The session text is untrusted and the program is an agent, so MemHouse:

- turns off its tools, hooks, plugins and MCP servers, and leaves out your instruction files;
- runs it in an empty directory under `$MEMHOUSE_HOME/cli/`;
- never puts session text in the arguments, where other users of the machine could read it;
- removes the providers' API keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, ...),
  every key that `config.toml` names (`api_key_env`, `siem.otlp_headers_env`) and MemHouse's own
  settings from its environment. With a key present, the program would bill the key instead of
  using your plan. The program does get the rest of the environment, and with it the token of a
  connected CRM or help desk (`memhouse provider`): use an API key on a server that has one;
- never reads, copies or stores the program's sign-in;
- keeps what the program printed out of the logs.

## Terms for every subscription

- Use only your own subscription, for your own memories, on your own machine. Don't share it,
  pool it, or serve other people with it. For a team or a product, use an API key. MemHouse
  refuses to start with a subscription when the server can be reached from other machines
  (`server.bind` is not a loopback address, or `server.public_url` is set), and refuses requests
  that came through a proxy (a public `Host`, or a forwarding header). A proxy or tunnel set up to
  hide both can't be told apart from you: don't put one in front of it. For the same reason, don't
  share its Postgres database with a MemHouse server that others use: servers on one database share
  the enrichment queue, so yours would process their sessions on your plan. Sessions already waiting
  there count too: before you switch a server that others have used, let its queue empty.
- Every extraction counts against the same plan limits as your own work.
- The redacted text of your sessions goes to the provider under your plan's data settings. On
  personal plans these can allow training on it: check them.

The facts that come back pass the same write gate as any other memory.

## Limits and pauses

These hold for `chatgpt` and the command lines:

| Setting in `[enrich.llm.subscription]` | Default | |
|---|---|---|
| `max_calls_per_hour` | 60 | keeps a large import from using up the limits you work under; the rest waits. 0 = no cap |
| `timeout_secs` | 120 | a call that takes longer is stopped and retried |

One session is processed at a time, whatever `enrich.workers` says. When the plan's usage limit
is reached, you are not signed in, the program is missing, or the plan doesn't offer the model,
processing pauses for 15 minutes and then tries again. When the service is down for a moment, it
waits 30 seconds, then longer each time. Waiting sessions stay queued and use up none of their
attempts. Recall keeps working on the raw conversation meanwhile.

`max_cost_usd` does not apply: the plan covers the calls, so they count as $0, also in the
[usage report and against a budget](economics.md). A tenant's budget still has a say: each call
reserves the smallest amount there is ($0.000001) while it runs, so a tenant whose cap is $0 or
used up makes no call on a plan either, and a call whose process dies is charged that amount.

## Any other command line

A program that reads a prompt on stdin and prints only the answer can be used as it is:

```bash
memhouse enrich use command --model small-model --command /path/to/program --model {model}
```

`{model}` is replaced by the model's name. MemHouse can't turn off this program's tools for you:
use its own flags for that, because it reads untrusted text. Check its plan's terms too.

## Known limits

- **Little run against real plans.** `chatgpt` was run on one ChatGPT Plus plan: the sign-in, two
  extractions and a recall, then by the benchmark, where 1,000 sessions took about 4% of the plan's
  5-hour limit and 1% of its weekly one: watch <https://chatgpt.com/settings/usage> at first. A Claude API key and the command lines have not been
  used on a real account; Claude Code 2.1.355, Codex CLI 0.179.0, Gemini CLI 0.74.1 and Copilot CLI
  1.0.129 were run against a local stand-in for their APIs. Run `memhouse enrich test` first.
- **`gpt-6-luna` extracts facts that led to fewer right answers** than those of the API default,
  `qwen/qwen3.7-flash`: 4.4 points fewer on 250 LongMemEval_S questions (95% interval 0.8 to 8.2),
  most of it on questions about time ([details](benchmarks.md#answering-with-further-searches---answer-steps)).
  The other models here have not been measured; the published results used `qwen/qwen3.7-flash`.
- **Overhead.** Codex and Copilot add their own instructions to every call (roughly 5,000 and
  4,000 tokens). `chatgpt` adds none, so it uses less of the same plan than `codex`.
- **Erasure stops at the program.** Copilot CLI and Gemini CLI keep a history of their runs in your
  home directory, which `memhouse forget` does not reach. Claude Code and Codex are started without
  one. What the provider keeps is up to its own settings.
- **`chatgpt` needs a browser on the machine that runs MemHouse** for the first sign-in.
- Only enrichment, and a benchmark run you start by hand, can use a subscription. The write gate's model tiers and embeddings can't: they
  run on every write or recall. Their defaults (rules, a local embedder) are free and need no key.
