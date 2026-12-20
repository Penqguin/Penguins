---
status: proposed
---

# Stage both macOS archives before publication

The installer resolves one latest tag for both architectures. Publishing the first successful build alone can break updates on the other architecture.

## Decision

Run locked checks on pull requests without write permissions. On a version tag verify the manifest version, then build aarch64-apple-darwin and x86_64-apple-darwin from the same commit. Each job produces penguins-<target>.tar.gz with a root executable named penguins and a matching .sha256 file referencing the archive basename.

Only the draft assembly job needs release write access. Require all four files, matching version output on each architecture, and Phase 1 smoke evidence before manual promotion. Never replace a published tag in place.

## Failure and recovery

Test install, update and uninstall in a temporary directory with fixture downloads. Missing files, invalid hashes and malformed archives must leave the old executable runnable. Verify staged binary identity before the same-directory rename. Keep incomplete drafts private. If public verification fails, restore the previous latest release and test fresh installation.
