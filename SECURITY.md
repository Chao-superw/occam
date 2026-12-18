# Security Policy

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities (such as path traversal, shell command injection in `occam verify`, or MCP protocol escapes).

Instead, report vulnerabilities privately via GitHub Security Advisories:

- **Private Report URL**: https://github.com/Chao-superw/occam/security/advisories/new

We aim to acknowledge reports within 48 hours and ship a verified patch before public disclosure.

## Release Integrity

- Official npm releases (`occam-code` and `@occam-code/cli-*`) are built exclusively on GitHub Actions from immutable `v*` tags and published with **npm SLSA Build Provenance** (`--provenance`).
- Third-party GitHub Actions in `.github/workflows/ci.yml` are pinned to full 40-character commit SHAs with least-privilege `GITHUB_TOKEN` permissions.
