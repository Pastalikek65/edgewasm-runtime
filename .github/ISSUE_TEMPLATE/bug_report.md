---
name: Bug report
about: Report something that is broken or behaves incorrectly
title: ""
labels: bug
assignees: ""
---

**Describe the bug**

A clear and concise description of what is broken.

**Reproduction**

- Command / request that triggers it (paste the `edgewasmd serve ...`
  invocation or the `curl`).
- Module (WAT/WASM) if the bug is in execution. Minimal is best.

**Expected vs actual**

What should happen, and what actually happens (paste the response body /
error envelope / log lines).

**Environment**

- OS and arch
- `edgewasmd --version` or commit SHA
- wasmtime version (from `Cargo.lock`) if relevant

**Additional context**

Anything else that might matter. Security issues: do **not** use this
template — see [SECURITY.md](../../SECURITY.md).
