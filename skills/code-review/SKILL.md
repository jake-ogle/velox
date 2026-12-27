---
name: code-review
description: Perform a thorough, crisp code review focusing on correctness, edge cases, safety, and clarity.
---

# Code Review

When reviewing code:

1. Read the relevant files completely using `read_file` or inspect diffs with `bash` (`git diff`).
2. Prioritize findings by severity:
   - **Bugs / Correctness**: UB, panics, off-by-one, race conditions, FFI layout mismatches.
   - **Security / Safety**: Unchecked paths, shell injection, unbounded allocations.
   - **Clarity & Simplicity**: Dead code, unnecessary abstraction, duplicated logic.
3. Give exact file paths and concrete suggested fixes. Skip nitpicks unless they genuinely hurt readability.
