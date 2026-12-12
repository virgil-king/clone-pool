# Library and CLI

[lib.rs](lib.rs) owns the public handles, their wire formats, errors and
session API. Its unit tests exercise the private helpers together.
[main.rs](main.rs) implements the CLI. The [integration tests](../tests)
exercise external callers, concurrent operations and process interruption.

## Internal boundaries

- [git.rs](git.rs) runs and observes Git commands and parses probes.
  [git_env.rs](git_env.rs) isolates them from inherited repository settings.
- [lock.rs](lock.rs) owns file locks. Callers choose guard lifetimes and
  follow the [lock order](../docs/design.md#concurrency).
- [mirror.rs](mirror.rs) owns mirror publication and
  [object completeness](../docs/design.md#present-means-complete).
- [resolution.rs](resolution.rs) applies the
  [lookup policies](../docs/design.md#names-and-commits) for each caller.
- [retention.rs](retention.rs) manages retained work and the merge ledger.
  [refname.rs](refname.rs) encodes namespaces and [reftxn.rs](reftxn.rs)
  applies ref transactions.
- [ownership.rs](ownership.rs) verifies records and directory identity for
  [adoption and recovery](../docs/design.md#records-adoption-and-crash-recovery).
- [allocation.rs](allocation.rs) claims destinations and materializes the
  [pinned commit](../docs/design.md#allocating). [recycling.rs](recycling.rs)
  handles slot selection, cleanup, release and in-place reuse.
