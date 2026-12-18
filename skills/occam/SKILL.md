---
name: occam
description: Surgical removal of AI-generated over-defensive programming, silent error swallowing, premature wrappers, AST clones, and structural bloat across TypeScript/JS, Python, Go, Rust, and Java. Trigger explicitly via /occam or when asked to strip over-defensive AI bloat from a diff or path.
---
<!-- occam-managed-v1 -->

# Occam: Parse at the Boundary. Trust the Core. Cut Everything Else.

Occam pairs deterministic multi-language Tree-sitter AST evidence (`occam analyze --json`) with a disciplined two-tier surgical refactoring pass and deterministic build/test verification (`occam verify --json`).

## Core Engineering Philosophy

1. **Parse at the Boundary**: Validate, parse, and normalize untrusted input *once* at external system boundaries (HTTP/RPC handlers, CLI arguments, deserialization, external I/O).
2. **Trust the Core**: Inside internal call graphs (`boundary_distance >= 1`) where concrete non-null, non-union static types or upstream boundary parsers already establish invariants, delete redundant `typeof` / `isinstance` checks, cascaded `!= null` guards, and `getattr(..., None)` lookups.
3. **Fail Fast, Never Swallow**: Never wrap internal pure logic in broad `try/catch` or `except Exception` blocks that return empty fallbacks (`null`, `[]`, `None`, `nil`). Preserve clean error wrapping (`throw new DomainError(..., { cause })`).
4. **No Premature Indirection**: Inline single-use pass-through wrappers, collapse copy-pasted structural clones, replace magic literals with named domain constants, and delete comments that merely narrate syntax.

---

## Execution Protocol

### Step 1: Collect Deterministic AST Evidence

Run `occam` before reading full files or guessing:

```bash
# Default: inspect active git diff (staged + unstaged + untracked) while resolving whole-repo call graph
occam analyze --diff --json

# Or inspect a user-specified file or directory
occam analyze <path> --json
```

### Step 2: Semantic Triage (Isolated Surgeon Mindset)

If your agent harness supports subagents, delegate triage and file edits to a fresh **Surgeon Subagent** fed only the `EvidenceReport` JSON and targeted files.

For every finding in `findings`:
- Inspect `trust_context` (`boundary_distance`, `hard_boundary_distance`, `public_api_distance`, `nearest_root_kind`, `internal_callers`) and `evidence.proven_non_null_param`.
- **Keep** validation or error translation if the code genuinely sits on an untrusted boundary or narrows a legitimate Union/Optional type.
- **Cut** if upstream callers or concrete non-null static types already guarantee the invariant.

### Step 3: Tiered Surgery & Mandatory `occam verify` Gate

- **Tier `L1` (Behavior-Preserving Cuts — Apply Directly)**:
  - Redundant internal null/type checks on proven concrete non-null parameters;
  - Type-system escapes (`as any`, bare `# type: ignore`, `@SuppressWarnings("unchecked")`) replaceable with accurate types;
  - Newly added single-caller pure pass-through wrappers (`single_use_wrapper`);
  - Intra-file structural AST clones (`duplicate_ast_block`);
  - Syntax-narrating comments (`narrating_comment`), pathological verbose identifiers, and unexplained magic literals (`verbose_or_magic_noise`);
  - Pointless `catch -> log -> bare rethrow` wrappers.
  - **Mandatory Verification Gate**: Immediately run `occam verify --json` (or `occam verify --cmd "<project test command>" --json`). If any check fails, revert the offending edit immediately and demote it to `L2`.

- **Tier `L2` (Contract, Field-Schema, & Structural Changes — Propose for Sign-Off)**:
  - Removing `try/catch` / `except` / `if err != nil { return nil }` blocks that alter outward error propagation (`swallowed_exception`);
  - Deep optional-chain fallbacks (`a?.b?.c ?? ''`) or pointer guards where nested field non-nullability requires schema verification;
  - Rust borrow-refactoring (`.clone()` bursts / `.unwrap()`) or single-implementation `Interface + *Impl` consolidation;
  - Decomposing `bloated_function` findings (>55 lines, complexity >12, nesting >4) into cohesive modules.
  - **Do not apply `L2` silently** unless explicitly requested. Present a concise `Before -> After` sketch and one-sentence risk note for user confirmation.

### Step 4: Output the Surgical Report

```text
Occam Surgical Summary
- Scope: <diff or path> (<N> files)
- Net delta: -<removed> / +<added> lines (-<pct>%)
- L1 applied & verified: <count> cuts (`occam verify` passed)
  - <file>:<line> — <what was cut and why>
- L2 awaiting sign-off: <count> proposals
  - [OCC-XXX] <file>:<line> — <1-line invariant reason + proposed change>
```
