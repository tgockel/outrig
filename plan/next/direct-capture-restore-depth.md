# Enforce restore depth limits during direct capture

## Goal

Refuse a direct save before staging when a selected file's absolute path exceeds the restore
validator's 128-component depth bound.

## Background

The review of #770 identified this on the base branch: the direct reader in
`crates/outrig/src/harness/cut.rs` bounds recursion relative to each selected root, while
`restore_files.rs` bounds absolute path depth. A deeply nested file selected on its own can
therefore be saved in a package the restore validator rejects. Adapter validation already checks
absolute depth; changing the direct path is separate work.

## Acceptance

- Share or align the capture and restore depth rules, before staging or storage side effects.
- Cover a selected file deeper than 128 absolute components and a tree crossing that boundary.
- Verify the deepest accepted path can be restored and ordinary direct captures are unchanged.
