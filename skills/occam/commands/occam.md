---
description: Run Occam AST trust-boundary analysis and strip AI over-defensive bloat (L1 auto-trim + occam verify + L2 proposals)
---
<!-- occam-managed-v1 -->

Execute the `occam` surgical protocol on `$ARGUMENTS` (defaulting to `--diff` if no path or flag is specified):

1. Run `occam analyze --diff --json` (or `occam analyze $ARGUMENTS --json` if a target path was provided) to extract deterministic AST and call-graph trust-boundary evidence across TypeScript/JS, Python, Go, Rust, and Java.
2. Triage findings against `trust_context` (`hard_boundary_distance`, `public_api_distance`, `proven_non_null_param`): preserve genuine external boundary parsing and Union/Optional narrowing, and eliminate internal paranoid guards, type escapes, single-caller pass-through wrappers, duplicate AST blocks, magic literals, and code-narrating comments.
3. Apply `L1` behavior-preserving cuts directly and run `occam verify --json` to validate compilation and tests (revert and demote to `L2` if any check fails).
4. Do not silently alter error-propagation contracts, unproven field-nullability fallbacks, or module splits (`L2`); present concise Before/After proposals at the end alongside the net line-reduction summary.
