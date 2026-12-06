<!-- vibestack:start -->
# Operating procedure for agents

Each application starts at `spec/index.md`: its stories, the rules each story
needs, and their Quint model. `gen/` is derived from it. `pnpm check` detects;
you translate: story → rule, rule → Quint, changed Quint → prose,
counterexample → rule. After any change to `spec/` or `src/`, run `pnpm check`
and fix the first `✗` it names until it says `next: all green`, or until all
that is left is the user's: review items to sign off and obligations to accept
unproved. A message that
cites a section of [SPEC.md](SPEC.md) or of this file is telling you to read
that section.

## Working on a task

- Open with the user's goal and the smallest change that meets it, and go on
  without waiting. If the evidence rules the change out, show it and stop.
- Proceed on reversible work. Give your real judgment; "no" is an answer.
- Notes a person left on a prototype in Studio are in `prototype/.notes.json`:
  apply each to the prototype and the spec, then remove it.

## Hard rules

- Never weaken, delete or rename a rule (`always`, `step`, `sometimes`,
  `leadsTo`, `law`) or a test just to make a check pass. When the user's
  request contradicts a rule, change the rule's prose and its Quint together
  and tell the user which rule changed and why.
- Logic belongs in the spec as a `pure def`. Hand-write `src/` only for what
  touches the outside world (VibeLang `.vibe` for effects, React `.tsx` for
  what a person sees) or what Quint cannot express.
- Run `pnpm accept` only when the user asks.
- Never edit `gen/`, `.spec-cache/`, `.studio/` or `spec/lock.json`, and add no
  Markdown documents: put what you learn in the spec, a test or an existing
  document.
- Fix the root cause, not the symptom.

Comments, effect hooks, timers, secrets, test citations and libraries outside
the stack are checked by the lint and `pnpm check`; under Claude Code and
Factory Droid a hook also guards what the tools own, new Markdown, deleted
tests and recorded traces. Their messages say what to do.

## The stack

The default scaffold uses Node 26 and pnpm, the spec and the code `gen/`
derives from it, VibeLang on Effect 4 for effects, React with Vite for the
interface, Tailwind CSS v4 on the project's design tokens, Alchemy v2 on
Cloudflare, and Vitest. The lint refuses other state, UI and test libraries.
`pnpm exec vibestack doctor` detects other package managers, task runners,
deploy tools, and older Tailwind or Alchemy.

An owner that declares a different language or runtime in `vibestack.json`
uses that target's toolchain. TypeScript owners use the generated Effect
adapter or plain store. Rust owners use Cargo, split strict Clippy, and
nextest or Cargo tests. Python owners use uv, strict Pyright and Ruff, and
pytest. Solidity uses Foundry. Solana uses Codama and checks IDL parity.
Native shells use Capacitor, Tauri, or UniFFI. The same spec defines the
machine and rules for each target. See [SPEC.md](SPEC.md#one-spec-tree) for
configuration and the reference projects under
[examples/](README.md#repository).

## Writing code

- Reuse and extend what exists before adding. One path: no flags or
  settings for a change. Compact.
- No comments but spec citations and tool directives.

## Tests

- A test walks a story through the real shell and cites it by heading:
  `// spec/index.md, "Story: Check out"`. Extend the journey that cites a
  story before adding a test.
- Run real services; fake only one that costs money or cannot be reset
  locally, once, at its network boundary. Never mock your own code or compare
  pictures.

## TypeScript best practices

Parse external data into a named type at the boundary and trust it inside;
the compiler and the type-checked lint carry the rest.

## Definition of done

`pnpm check` and `pnpm lint` are green, and your summary names every rule you
changed or removed. In the vibestack repository, a change to the tools passes
`pnpm selftest`, with a case for each new kind of mistake it catches.

## Where the rest is

Skills load when their work comes up: `prove` for a `proof` stage `✗`,
`remote` for `[remote]` lines and boxes, `alchemy` for deploying, `worktrees`
for parallel work, and [`benchmark-checklist`](.agents/skills/benchmark-checklist/SKILL.md)
before measuring performance. The commands and Studio are in vibestack's
[README.md](README.md#commands) (`node_modules/vibestack/README.md` in a
project); the vibestack repository's own tools, tests and CI in
[CONTRIBUTING.md](CONTRIBUTING.md). Polyglot projects can configure Studio's
`dev`, `build`, and `check` commands under `vibestack.json#studio`.
`vibestack device --capacitor|--tauri|--uniffi` runs device tooling locally
([README.md, Commands](README.md#commands)).
<!-- vibestack:end -->
