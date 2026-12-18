<div align="center">

# Occam

**Parse at the boundary. Trust the core. Cut everything else.**

Strip LLM-generated defensive bloat, dead wrappers, copy-pasted blocks, and swallowed errors from your codebase—without touching real boundary validation.

[![CI](https://img.shields.io/github/actions/workflow/status/Chao-superw/occam/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/Chao-superw/occam/actions/workflows/ci.yml)
[![npm](https://img.shields.io/npm/v/occam-code?style=flat-square&color=cb3837&label=npm)](https://www.npmjs.com/package/occam-code)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](./LICENSE)
[![Rust](https://img.shields.io/badge/built_with-Rust_%2B_Tree--sitter-dea584?style=flat-square)](./Cargo.toml)
[![Languages](https://img.shields.io/badge/languages-TS%2FJS_%C2%B7_Python_%C2%B7_Go_%C2%B7_Rust_%C2%B7_Java-2ea44f?style=flat-square)](#language-coverage)

**English** · [简体中文](./README.zh-CN.md)

[The Problem](#the-problem) · [How It Works](#how-it-works) · [Quick Start](#quick-start) · [Benchmarks](#benchmarks) · [CLI Reference](#cli-reference)

<br>

<img src="./assets/before-after.svg" alt="Occam AST Surgery: Before vs After" width="100%">

</div>

---

## The Problem

AI coding agents write defensive code everywhere. Even two or three calls deep inside a typed module—right after Zod, Pydantic, or an HTTP handler already validated the input—models routinely emit:

- Re-checks on non-null parameters (`if (x === null || typeof x !== 'string') return ''`)
- Private wrapper functions that only forward arguments to one other function
- Copy-pasted 40-line `try/catch` or recovery blocks across sibling functions
- `try { ... } catch { return 0 }` around internal logic, turning real bugs into silent bad data
- Comments that restate the next line of syntax (`// Check if used is greater than limit`)

Putting *"don't write over-defensive code"* in `CLAUDE.md` stops working once a session grows long. Standard linters cannot fix it either, because **a null check at an HTTP route is required, while the exact same null check inside a validated core function is dead weight**.

Occam builds a cross-function call graph with Tree-sitter, measures how far each function sits from external entrypoints (HTTP/RPC handlers, CLI args, I/O, public exports), checks compiler strictness (`tsconfig.json` `strictNullChecks`, static types, generics, variable reassignments), and gives your coding agent an exact surgical worklist.

---

## See It in Action

Suppose an agent just wrote `src/quota.ts` (`strict: true`):

```ts
// External boundary: header comes straight from Request.headers.get()
export function parseQuotaHeader(rawHeader: string | null, rawOverride?: string): number | null {
  if (rawHeader === null || rawHeader.trim() === '') return null
  const [limit, used] = rawHeader.split(':').map(Number)
  if (!Number.isFinite(limit) || !Number.isFinite(used)) return null
  const bonus = rawOverride ? parseBonusSilently(rawOverride) : 0
  return forwardRemainingCalc(limit + bonus, used)
}

// Helper function to forward the quota calculation
function forwardRemainingCalc(limit: number, used: number): number {
  return computeRemaining(limit, used)
}

function computeRemaining(limit: number, used: number): number {
  if (limit === null || limit === undefined || used === null || used === undefined) return 0
  if (typeof limit !== 'number' || typeof used !== 'number') return 0
  try {
    // Check if used is greater than limit
    if (used >= limit) return 0
    return limit - used
  } catch (err) {
    console.error('unexpected math error', err)
    throw err
  }
}

function parseBonusSilently(rawJson: string): number {
  try {
    return (JSON.parse(rawJson) as { bonus?: number }).bonus ?? 0
  } catch {
    return 0
  }
}
```

Run `occam analyze --diff`:

```text
occam — Parse at the boundary. Trust the core. Cut everything else.
scope: git diff HEAD | files: 1 | functions: 4 | lines: 35
candidates: 6 L1 (safe auto-trim) | 1 L2 (contract / structural review)

OCC-001 [L1] src/quota.ts:10-10 — Code-narrating comment restates syntax
OCC-002 [L1] src/quota.ts:11-13 [pub_dist=1] — Premature indirection: `forwardRemainingCalc` purely forwards to `computeRemaining` (1 call site)
OCC-003 [L1] src/quota.ts:16-16 [pub_dist=2] — Over-defensive internal guard (`RedundantNullCheck`) inside `computeRemaining`
OCC-004 [L1] src/quota.ts:17-17 [pub_dist=2] — Over-defensive internal guard (`RuntimeTypeCheck`) inside `computeRemaining`
OCC-005 [L1] src/quota.ts:19-19 — Code-narrating comment restates syntax
OCC-006 [L1] src/quota.ts:22-25 [pub_dist=2] — Pointless `CatchLogAndRethrowSame` wrapper in `computeRemaining`
OCC-007 [L2] src/quota.ts:31-33 [pub_dist=1] — Error-masking `SilentFallbackReturn` (`catch { return 0 }`) in `parseBonusSilently`
```

Type `/occam` in your coding agent:
1. **`parseQuotaHeader` is untouched**—Occam sees it is the external boundary (`pub_dist=0` on nullable `string | null`).
2. **`OCC-001..006` (`L1`) are cut automatically**, and `occam verify` runs your compiler and test suite (`tsc --noEmit`, `bun test`, `cargo test`, `pytest`, `go test`, etc.) to prove nothing broke:

```ts
export function parseQuotaHeader(rawHeader: string | null, rawOverride?: string): number | null {
  if (rawHeader === null || rawHeader.trim() === '') return null
  const [limit, used] = rawHeader.split(':').map(Number)
  if (!Number.isFinite(limit) || !Number.isFinite(used)) return null
  const bonus = rawOverride ? parseBonusSilently(rawOverride) : 0
  return computeRemaining(limit + bonus, used)
}

function computeRemaining(limit: number, used: number): number {
  return used >= limit ? 0 : limit - used
}
```

3. **`OCC-007` (`L2`) is never deleted behind your back**—removing `catch { return 0 }` around `JSON.parse` changes what happens on malformed JSON, so the agent shows a `Before -> After` option and waits for your call.

---

## Why Not Just `CLAUDE.md` or ESLint?

| Approach | Knows HTTP/CLI boundaries? | Cross-function call graph? | Holds up in 100k+ token sessions? | Safe auto-edit + test rollback? |
| :--- | :---: | :---: | :---: | :---: |
| **`CLAUDE.md` / Prompt rules** | Partial | No | Degrades as context fills | No |
| **ESLint / Ruff / Clippy** | No (single-file / local rules) | Limited | Yes | Lint-only |
| **Occam (`occam` + `/occam`)** | **Yes** (`.scm` boundary queries) | **Yes** (dual-seed BFS) | **Yes** (deterministic Rust binary) | **Yes** (`L1` + `occam verify`) |

---

## How It Works

Occam runs **zero background daemons and zero post-edit hooks**. It only runs when you invoke `occam` or `/occam`.

```text
  git diff / target path
            │
            ▼
┌──────────────────────────────────────────────────────────┐
│  1. occam analyze (Rust + Tree-sitter, ~50–200 ms)       │
│     • Skips generated code (OpenAPI/Protobuf/Thrift/IDL) │
│     • Resolves tsconfig extends / references & types     │
│     • Computes call-graph distance from entrypoints      │
└───────────┬──────────────────────────────┬───────────────┘
            │                              │
            ▼                              ▼
   [Tier L1: Proven Safe]         [Tier L2: Contract / Design]
   • Redundant null/typeof/       • Swallowed exceptions
     isinstance on strict types     (`catch { return null }`)
   • Single-use private wrappers  • Nullable sub-property chains
   • Duplicate AST blocks         • Rust `.clone()` bursts / `unsafe`
   • `catch { log; throw err }`   • 100+ line / high-complexity fns
   • Syntax-narrating comments             │
            │                              ▼
            ▼                     Presented as concise
   Auto-applied by Agent          Before -> After proposals
            │                     for developer sign-off
            ▼
┌───────────────────────────┐
│  2. occam verify          │
│     Runs compiler & tests │──► Fails? Revert edit & demote to L2
└───────────────────────────┘
```

### Soundness Guarantees on `L1`

An `L1` finding is only emitted when static proof holds:
- **TypeScript**: Requires `strictNullChecks: true` (or `strict: true` not overridden across `tsconfig.json` `extends` chains and Project References), non-optional, non-union, non-generic parameter types, and zero local variable reassignment or block shadowing.
- **Python**: Unwraps `Annotated[T, ...]`, distinguishes exact-type repetition (`u: User` -> `isinstance(u, User)`) from polymorphic subtype narrowing (`route: BaseRoute` -> `isinstance(route, APIRoute)`), and preserves multi-`except` rethrow filters (`except HTTPException: raise` before `except Exception:`).
- **Go**: `x == nil` checks are never marked `L1` (any compilable `== nil` operand in Go is a nilable interface, pointer, slice, map, chan, or func), and `godoc` comments (`// ExecuteC ...`) are preserved.
- **`SingleUseWrapper`**: Requires private visibility, a unique symbol definition, unpruned call count `== 1`, and exact lexical identifier conservation (`mentions == 2`: 1 declaration + 1 call) across all same-language ASTs—so JSX props (`onClick={fn}`), dispatch tables (`{ k: fn }`), shorthand objects (`{ fn }`), and `self._fn` callbacks are never misclassified.

---

## Quick Start

### 1. Install the CLI

**Via npm / pnpm / bun (prebuilt static binaries for macOS, Linux, Windows—no Rust required):**

```bash
npm install -g occam-code
# or with pnpm / bun:
pnpm add -g occam-code
bun add -g occam-code

# or run directly without a global install:
npx occam-code setup
```

**From source via Cargo (Rust `1.85+`):**

```bash
cargo install --git https://github.com/Chao-superw/occam --locked
```

### 2. Wire `/occam` into Your Coding Agent

```bash
# Global install: auto-detects Claude Code, Cursor, Codex, Pi, OpenCode, and Antigravity
occam setup

# Or install into a single repository only (.agents/skills + detected project agent dirs)
occam setup --project .
```

> `occam setup` installs **zero background hooks** and stamps managed files with an FNV-1a content hash so your manual customizations are never overwritten without `--force`. Remove anytime with `occam setup --uninstall`.

**(Optional) Register the native stdio MCP server** so your agent can call `occam_analyze` and `occam_verify` directly as structured tools:

```bash
# Pi coding agent
pi mcp add occam --exposure direct -- occam mcp

# Claude Code
claude mcp add occam -- occam mcp
```

### 3. Trim AI Bloat

Inside your coding agent after finishing a feature or PR:

```text
/occam
```

Or run the analyzer and verifier directly from your terminal:

```bash
# Analyze uncommitted git changes (staged + unstaged + untracked) with full-repo call graph
occam analyze --diff

# Analyze specific files or directories
occam analyze src/

# Run auto-detected compiler & test checks (Cargo, tsc, npm/pnpm/yarn/bun, pytest/mypy/pyright, go test, Maven/Gradle)
occam verify
```

---

## Benchmarks

### 1. Zero False-Positive Guard Cuts Across 5 Mature Open-Source Repos

Scanned `198,385` lines of production code on an Apple Silicon laptop in **`462 ms` total**:

| Repository | Language | Files | Functions | Lines | Scan Time | False-Positive `L1` Guard / Wrapper / Catch Cuts |
| :--- | :---: | ---: | ---: | ---: | ---: | :---: |
| [`honojs/hono`](https://github.com/honojs/hono) (`src/`) | TypeScript | 268 | 1,858 | 85,558 | `182 ms` | **0** |
| [`BurntSushi/ripgrep`](https://github.com/BurntSushi/ripgrep) (`crates/`) | Rust | 91 | 2,969 | 51,905 | `99 ms` | **0** |
| [`fastapi/fastapi`](https://github.com/fastapi/fastapi) (`fastapi/`) | Python | 54 | 462 | 23,948 | `76 ms` | **0** |
| [`google/gson`](https://github.com/google/gson) (`gson/src/main/java`) | Java | 87 | 993 | 20,209 | `44 ms` | **0** |
| [`spf13/cobra`](https://github.com/spf13/cobra) (`.`) | Go | 36 | 595 | 16,765 | `62 ms` | **0** |

### 2. End-to-End `/occam` Surgery on Wild AI-Built Repositories

Tested live with `pi` agent executing `/occam` directly on unmodified repositories built with Claude Code / AI agents:

| AI-Native Repository | Language | Target Modules | Net Line Delta | Upstream Test Suite Verification |
| :--- | :---: | :--- | :---: | :--- |
| [`stabgan/openrouter-mcp-multimodal`](https://github.com/stabgan/openrouter-mcp-multimodal) | TypeScript | `src/io/sandbox.ts`, `src/io/media.ts` | `-31 / +26` (**`-5`**) | `15/15` property & SSRF tests (**3,292 assertions**) passed |
| [`THU-Team-Eureka/EurekAgent`](https://github.com/THU-Team-Eureka/EurekAgent) | Python | `src/pipeline.py`, `src/runtime.py` | `-179 / +113` (**`-66`**) | `py_compile` + `5/5` async runtime event assertions passed |
| [`adamtwiss/coda`](https://github.com/adamtwiss/coda) | Rust | `src/attacks.rs`, `src/book.rs` | `-166 / +86` (**`-80`**, `-9.7%`) | `300/300` chess engine `cargo test`s + `--release` check passed |

---

## Language Coverage

<details>
<summary><strong>TypeScript / JavaScript</strong> — Redundant <code>typeof</code> & null guards, <code>as any</code> / <code>!</code> escapes, single-use wrappers, deep <code>?.</code> fallbacks</summary>

- **L1**: `typeof x !== 'string'` and `x === null || x === undefined` on proven strict non-null parameters; newly added private pass-through wrappers; intra-file AST clones; `as any` / `as unknown as` / `@ts-ignore` escapes; `catch (e) { console.error(e); throw e }`; syntax-narrating comments.
- **L2**: Silent `catch { return null / [] }` error swallowing; nullable sub-property checks (`order.coupon === null`); `a?.b?.c ?? ''` chains; high-complexity bloated functions.
</details>

<details>
<summary><strong>Python</strong> — Redundant exact-type <code>isinstance</code>, <code>is None</code> on typed params, duplicate recovery blocks, broad <code>except Exception</code></summary>

- **L1**: `if x is None:` and `isinstance(x, SameType)` on concrete non-Optional parameters; private single-use `_wrapper` functions; copy-pasted AST blocks; bare `# type: ignore` without error code; `except Exception as e: logger.error(...); raise`.
- **L2**: `except Exception: return None / pass`; static-literal `getattr(obj, "field", default)` reflection fallbacks; oversized functions.
</details>

<details>
<summary><strong>Go</strong> — Swallowed <code>if err != nil { return nil }</code>, discarded errors (<code>v, _ := strconv.Atoi</code>), single-impl interfaces</summary>

- **L1**: Private unexported single-caller pass-through wrappers; intra-file duplicate AST blocks; `. (interface{})` / `.(any)` empty-interface casts; non-`godoc` narrating comments.
- **L2**: `if err != nil { log.Println(err); return nil }` silent error swallowing; `v, _ := strconv.Atoi(...)` discarded errors (while idiomatic comma-ok map/type lookups `v, _ := m.Get(k)` are exempted); nil checks and bloated functions.
</details>

<details>
<summary><strong>Rust</strong> — Blanket <code>#[allow(...)]</code>, duplicate loops, <code>.clone()</code> bursts, <code>Result</code> masking via <code>let _ =</code> or <code>.unwrap_or_default()</code></summary>

- **L1**: Private single-use pass-through functions; intra-file duplicate AST blocks; `#[allow(dead_code / unused)]` suppressions; narrating comments.
- **L2**: `.clone()` bursts fighting the borrow checker; `Result`-swallowing `.unwrap_or_default()` / `.unwrap_or_else(|_| ...)` (standard `Option` chains like `.get()`, `.take()`, `.first()` are exempted); `let _ = fallible_call()`; `unsafe` blocks and `.unwrap()` in non-test code.
</details>

<details>
<summary><strong>Java</strong> — <code>@NonNull</code> redundant null checks, <code>@SuppressWarnings("unchecked")</code>, broad <code>catch (Exception)</code> fallbacks</summary>

- **L1**: Null checks on primitives or `@NonNull`/`@NotNull` parameters; `private` single-use pass-through methods; `@SuppressWarnings({"unchecked", "rawtypes"})`; `catch (Exception e) { log.error(...); throw e; }`; intra-file duplicate AST blocks.
- **L2**: Broad `catch (Exception | Throwable)` returning empty collections or `null`; unannotated reference null checks; bloated methods.
</details>

---

## CLI Reference

| Command | Description |
| :--- | :--- |
| `occam analyze [PATHS...]` | Scan target files or directories (defaults to `--root .`), skipping `.gitignore`, `.occamignore`, and generated code |
| `occam analyze --diff [--base <REV>]` | Build full-repo call graph, but emit findings only on lines touched in active git diff |
| `occam analyze --tier l1 --json` | Emit deterministic JSON (`OCC-001..OCC-NNN`) filtered by tier (`l1` or `l2`) |
| `occam analyze --exclude "<GLOB>"` | Exclude matching files or directories (repeatable; applies to both directories and explicit file targets) |
| `occam verify [--timeout-secs <N>]` | Run auto-detected project build & test checks in an isolated process group (override command via `--cmd`) |
| `occam setup [--project <DIR>]` | Install `/occam` and `SKILL.md` into detected coding agents (`--dry-run`, `--force`, `--uninstall`) |
| `occam mcp` | Start the zero-network JSON-RPC 2.0 MCP server over `stdio` (`occam_analyze`, `occam_verify`) |

---

## License

[MIT](./LICENSE)
