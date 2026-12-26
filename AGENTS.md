# Working on Latch with agents

[CONTRIBUTING.md](CONTRIBUTING.md) covers the build, the layout and pull
requests. This page is about sharing one machine with other agents.

- **Run heavy commands through a build slot.** That is any `cargo build`,
  `test`, `clippy` or `check`, and any script that calls them:

  ```bash
  python3 scripts/dev/build-slot.py cargo test -p latch-engine --lib
  ```

  It waits while the machine is full, so run it in the background or with a
  long timeout, and do not start a second copy because the first is waiting.
- **Check the crate you changed while you work**: `cargo clippy -p <crate>
  --all-targets` and `cargo test -p <crate>`. Run the `--workspace` commands
  once, when the change is finished.
- **Do not rerun a command when nothing changed since its last run.** Keep
  its output in a file and read that again.
- **Do not raise a timing limit or call a test flaky because it failed on a
  busy machine.** Run that test alone in a slot first.
- **Reuse your worktree and its `target`** for follow-up work. A new one
  starts with a full build and takes several gigabytes.
